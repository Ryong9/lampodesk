//! Hardware H.264 encoding through a Media Foundation transform.
//!
//! Every GPU vendor ships its encoder as an asynchronous MFT (Intel Quick Sync, NVIDIA NVENC, AMD
//! AMF), so this one code path covers them all. The transform is driven in its low-latency mode:
//! no B-frames, no lookahead, one frame out for each frame in.

use std::mem::ManuallyDrop;

use anyhow::{anyhow, bail, Context, Result};
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_High, ICodecAPI, IMFActivate, IMFAttributes,
    IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTransform,
    MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateSample, MFMediaType_Video, MFNominalRange_16_235,
    MFSampleExtension_CleanPoint, MFShutdown, MFStartup, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709, MFVideoTransferMatrix_BT709,
    METransformDrainComplete, METransformHaveOutput, METransformNeedInput, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, MFSTARTUP_FULL,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY, MF_MT_ALL_SAMPLES_INDEPENDENT,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

use super::d3d::Device;

/// Keyframes are sent on demand (viewer joined, viewer lost data), never on a timer: a periodic
/// IDR is a bitrate spike that buys nothing on a point-to-point link. The encoder still wants a
/// finite GOP length, so give it a very long one.
const GOP_SECONDS: u32 = 3600;

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

pub struct Output {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// The `timestamp_us` passed to [`Encoder::encode`] for the frame this output came from.
    pub timestamp_us: u64,
}

/// One reference on the process-wide Media Foundation platform, given back when dropped.
struct MediaFoundation;

impl MediaFoundation {
    fn start() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.context("MFStartup")?;
        Ok(Self)
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

pub struct Encoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: ICodecAPI,
    // Kept alive for as long as the transform uses the device.
    _manager: IMFDXGIDeviceManager,
    name: String,
    input_id: u32,
    output_id: u32,
    provides_samples: bool,
    fps: u32,
    bitrate: u32,
    /// How many `METransformNeedInput` events are waiting to be satisfied.
    need_input: u32,
    /// How many `METransformHaveOutput` events are waiting to be collected.
    have_output: u32,
    /// SPS/PPS as Annex B, for encoders that only publish them on the media type.
    sequence_header: Vec<u8>,
    /// The object that created `transform`. It keeps the transform alive until it is told to shut
    /// the transform down, so it has to stay around for that.
    activate: IMFActivate,
    // Declared last on purpose: fields drop in order, and the platform must outlive every
    // Media Foundation object above.
    _platform: MediaFoundation,
}

impl Encoder {
    pub fn new(device: &Device, width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self> {
        // Covers the enumeration below; an encoder that opens takes a reference of its own.
        let _platform = MediaFoundation::start()?;

        let mut reset_token = 0u32;
        let mut manager = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }.context("MFCreateDXGIDeviceManager")?;
        let manager = manager.ok_or_else(|| anyhow!("no DXGI device manager"))?;
        unsafe { manager.ResetDevice(&device.device, reset_token) }.context("IMFDXGIDeviceManager::ResetDevice")?;

        // A machine can expose several hardware encoders (one per GPU). Only the one living on the
        // adapter that owns the display accepts our device, so try them in order.
        let mut failures = Vec::new();
        for activate in enumerate_hardware_encoders()? {
            let name = friendly_name(&activate);
            match Self::open(&activate, &manager, name.clone(), width, height, fps, bitrate) {
                Ok(encoder) => return Ok(encoder),
                Err(e) => {
                    log::debug!("encoder '{name}' rejected: {e:#}");
                    failures.push(format!("{name}: {e:#}"));
                    unsafe {
                        let _ = activate.ShutdownObject();
                    }
                }
            }
        }
        if failures.is_empty() {
            bail!("this machine has no hardware H.264 encoder");
        }
        bail!("no hardware H.264 encoder accepted the stream: {}", failures.join("; "))
    }

    fn open(
        activate: &IMFActivate,
        manager: &IMFDXGIDeviceManager,
        name: String,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self> {
        let platform = MediaFoundation::start()?;
        let transform: IMFTransform = unsafe { activate.ActivateObject() }.context("ActivateObject")?;

        let attributes: IMFAttributes = unsafe { transform.GetAttributes() }.context("GetAttributes")?;
        unsafe {
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).context("unlocking the async transform")?;
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
        }

        unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize) }
            .context("the encoder does not accept this Direct3D device")?;

        let codec: ICodecAPI = transform.cast().context("ICodecAPI")?;
        let set = |key: &GUID, value: VARIANT, what: &str| {
            if let Err(e) = unsafe { codec.SetValue(key, &value) } {
                log::debug!("{name}: {what} not applied: {e}");
            }
        };
        // Encoder modes go in before the media types; several drivers freeze them afterwards.
        set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32), "CBR");
        set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bitrate), "bitrate");
        set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true), "low latency mode");
        set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32), "B-frame count");
        set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(fps.max(1) * GOP_SECONDS), "GOP size");
        set(&CODECAPI_AVEncH264CABACEnable, VARIANT::from(true), "CABAC");

        let (mut input_id, mut output_id) = (0u32, 0u32);
        unsafe {
            // E_NOTIMPL means "the stream ids are 0 and 0".
            let _ = transform.GetStreamIDs(
                std::slice::from_mut(&mut input_id),
                std::slice::from_mut(&mut output_id),
            );
        }

        // Output type first: an encoder derives its acceptable inputs from it.
        let output_type: IMFMediaType = unsafe { MFCreateMediaType() }.context("MFCreateMediaType")?;
        unsafe {
            output_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            output_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            output_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            output_type.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
            output_type.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
            output_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            output_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            output_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            transform.SetOutputType(output_id, &output_type, 0).context("the encoder rejected the H.264 output type")?;
        }

        let input_type: IMFMediaType = unsafe { MFCreateMediaType() }.context("MFCreateMediaType")?;
        unsafe {
            input_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            input_type.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
            input_type.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
            input_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            input_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            input_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            // Describe the colour conversion done upstream so it ends up in the stream's VUI and
            // every decoder reverses it the same way.
            input_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            input_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            input_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            input_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            transform.SetInputType(input_id, &input_type, 0).context("the encoder rejected the NV12 input type")?;
        }

        let events: IMFMediaEventGenerator = transform.cast().context("IMFMediaEventGenerator")?;
        let stream_info = unsafe { transform.GetOutputStreamInfo(output_id) }.context("GetOutputStreamInfo")?;
        let provides_samples = stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;

        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).context("BEGIN_STREAMING")?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).context("START_OF_STREAM")?;
        }

        let mut encoder = Self {
            transform,
            events,
            codec,
            _manager: manager.clone(),
            name,
            input_id,
            output_id,
            provides_samples,
            fps,
            bitrate,
            need_input: 0,
            have_output: 0,
            sequence_header: Vec::new(),
            activate: activate.clone(),
            _platform: platform,
        };
        encoder.refresh_sequence_header();
        Ok(encoder)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    /// Changes the target bitrate on the fly, without a keyframe.
    pub fn set_bitrate(&mut self, bitrate: u32) {
        if bitrate == self.bitrate {
            return;
        }
        match unsafe { self.codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate)) } {
            Ok(()) => self.bitrate = bitrate,
            Err(e) => log::warn!("{}: bitrate change to {bitrate} failed: {e}", self.name),
        }
    }

    fn refresh_sequence_header(&mut self) {
        let Ok(output_type) = (unsafe { self.transform.GetOutputCurrentType(self.output_id) }) else { return };
        let Ok(size) = (unsafe { output_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }) else { return };
        let mut blob = vec![0u8; size as usize];
        if unsafe { output_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None) }.is_ok() {
            self.sequence_header = blob;
        }
    }

    /// Collects pending transform events without blocking.
    fn pump_events(&mut self) -> Result<()> {
        loop {
            let event = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e).context("IMFMediaEventGenerator::GetEvent"),
            };
            let kind = unsafe { event.GetType() }.context("IMFMediaEvent::GetType")?;
            if kind == METransformNeedInput.0 as u32 {
                self.need_input += 1;
            } else if kind == METransformHaveOutput.0 as u32 {
                self.have_output += 1;
            } else if kind == METransformDrainComplete.0 as u32 {
                // Only seen during shutdown.
            } else {
                let status = unsafe { event.GetStatus() }.context("IMFMediaEvent::GetStatus")?;
                status.ok().with_context(|| format!("{} reported an error (event {kind})", self.name))?;
            }
        }
    }

    /// True if the encoder is ready to take another frame right now.
    pub fn wants_input(&mut self) -> Result<bool> {
        self.pump_events()?;
        Ok(self.need_input > 0)
    }

    /// Submits one NV12 frame. Only call after [`Encoder::wants_input`] returned true.
    pub fn encode(&mut self, texture: &ID3D11Texture2D, timestamp_us: u64, keyframe: bool) -> Result<()> {
        if self.need_input == 0 {
            bail!("encoder is not ready for input");
        }
        if keyframe {
            if let Err(e) = unsafe { self.codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) } {
                log::warn!("{}: keyframe request failed: {e}", self.name);
            }
        }
        let sample: IMFSample = unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)
                .context("MFCreateDXGISurfaceBuffer")?;
            let sample = MFCreateSample().context("MFCreateSample")?;
            sample.AddBuffer(&buffer)?;
            // Sample times are in 100 ns units. Carrying the capture time here lets the output be
            // matched to its input without a side table.
            sample.SetSampleTime((timestamp_us as i64).saturating_mul(10))?;
            sample.SetSampleDuration(10_000_000 / self.fps.max(1) as i64)?;
            sample
        };
        unsafe { self.transform.ProcessInput(self.input_id, &sample, 0) }.context("ProcessInput")?;
        self.need_input -= 1;
        Ok(())
    }

    /// Returns the next finished frame, if one is ready.
    pub fn poll_output(&mut self) -> Result<Option<Output>> {
        self.pump_events()?;
        if self.have_output == 0 {
            return Ok(None);
        }
        if !self.provides_samples {
            bail!("{} expects caller-allocated output buffers, which is not supported", self.name);
        }

        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.output_id,
            pSample: ManuallyDrop::new(None),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let result = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
        let [buffer] = buffers;
        let sample = ManuallyDrop::into_inner(buffer.pSample);
        drop(ManuallyDrop::into_inner(buffer.pEvents));

        match result {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // The encoder settled on its real output format; adopt it and come back for the data.
                let new_type =
                    unsafe { self.transform.GetOutputAvailableType(self.output_id, 0) }.context("stream change")?;
                unsafe { self.transform.SetOutputType(self.output_id, &new_type, 0) }.context("stream change")?;
                self.refresh_sequence_header();
                return Ok(None);
            }
            Err(e) => return Err(e).context("ProcessOutput"),
        }
        self.have_output -= 1;

        let sample = sample.ok_or_else(|| anyhow!("{} produced an empty output", self.name))?;
        let keyframe = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
        let timestamp_us = (unsafe { sample.GetSampleTime() }.unwrap_or(0).max(0) / 10) as u64;

        let buffer = unsafe { sample.ConvertToContiguousBuffer() }.context("ConvertToContiguousBuffer")?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        unsafe { buffer.Lock(&mut ptr, None, Some(&mut len)) }.context("IMFMediaBuffer::Lock")?;
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };

        // A keyframe must be decodable on its own. Most encoders repeat SPS/PPS in band; for the
        // ones that only put them on the media type, splice them in.
        let mut data = Vec::with_capacity(bytes.len() + self.sequence_header.len());
        if keyframe && !lampodesk_core::h264::has_sps(bytes) {
            if self.sequence_header.is_empty() {
                self.refresh_sequence_header();
            }
            data.extend_from_slice(&self.sequence_header);
        }
        data.extend_from_slice(bytes);
        unsafe {
            let _ = buffer.Unlock();
        }

        Ok(Some(Output { data, keyframe, timestamp_us }))
    }
}

impl Drop for Encoder {
    /// Releasing the last reference does not free a hardware encoder. It is an asynchronous
    /// transform: its worker threads, its event queue and the object that activated it all hold
    /// references to it, so it stays alive (with its frame buffers and its Direct3D device) until
    /// it is shut down explicitly. Without this every session leaked about 130 MB.
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
    }
}

fn enumerate_hardware_encoders() -> Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )
    }
    .context("MFTEnumEx")?;

    let mut encoders = Vec::with_capacity(count as usize);
    if !list.is_null() {
        for i in 0..count as usize {
            // Take ownership of each reference out of the COM-allocated array.
            if let Some(activate) = unsafe { list.add(i).read() } {
                encoders.push(activate);
            }
        }
        unsafe { CoTaskMemFree(Some(list.cast())) };
    }
    Ok(encoders)
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut buffer = [0u16; 256];
    let mut len = 0u32;
    match unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buffer, Some(&mut len)) } {
        Ok(()) => String::from_utf16_lossy(&buffer[..(len as usize).min(buffer.len())]),
        Err(_) => "hardware H.264 encoder".to_string(),
    }
}
