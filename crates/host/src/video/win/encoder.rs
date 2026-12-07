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
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute,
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
    /// The bitrate last asked for.
    bitrate: u32,
    /// The bitrate the encoder was opened at. Some encoders keep to it whatever they are asked
    /// later (see [`Encoder::opened_bitrate`]).
    opened_bitrate: u32,
    /// Whether this encoder is one of those (see [`Encoder::keeps_opened_bitrate`]).
    keeps_opened_bitrate: bool,
    /// Pictures given and not given back yet.
    in_flight: u32,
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

        let keeps_opened_bitrate = keeps_opened_bitrate(&vendor_id(activate), &name);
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
            opened_bitrate: bitrate,
            keeps_opened_bitrate,
            in_flight: 0,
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

    /// The bitrate the encoder was opened at. Asking a running encoder for another one is not
    /// enough everywhere: Intel Quick Sync takes the request, says it did, and keeps to the
    /// bitrate it was opened at (measured with `a_bitrate_changed_while_running`, also by ending
    /// and beginning the stream around the request, or flushing it). Only a new encoder changes it.
    pub fn opened_bitrate(&self) -> u32 {
        self.opened_bitrate
    }

    /// Whether this encoder keeps to the bitrate it was opened at, so that only a new encoder
    /// changes it: Intel's. NVIDIA's and AMD's are documented to take a new bitrate while they
    /// run, and opening one again costs a keyframe and about a fifth of a second of capture.
    /// (Neither was at hand to measure.)
    pub fn keeps_opened_bitrate(&self) -> bool {
        self.keeps_opened_bitrate
    }

    /// The bitrate the encoder keeps to: the one it was opened at, or the one last asked for.
    pub fn kept_bitrate(&self) -> u32 {
        if self.keeps_opened_bitrate {
            self.opened_bitrate
        } else {
            self.bitrate
        }
    }

    /// Whether every picture given has come back.
    pub fn idle(&self) -> bool {
        self.in_flight == 0
    }

    /// Changes the target bitrate on the fly, without a keyframe, on encoders that take it.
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
        self.in_flight += 1;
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
        self.in_flight = self.in_flight.saturating_sub(1);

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

/// The hardware vendor of the encoder as Media Foundation lists it, such as `VEN_8086`.
fn vendor_id(activate: &IMFActivate) -> String {
    let mut buffer = [0u16; 64];
    let mut len = 0u32;
    match unsafe { activate.GetString(&MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, &mut buffer, Some(&mut len)) } {
        Ok(()) => String::from_utf16_lossy(&buffer[..(len as usize).min(buffer.len())]),
        Err(_) => String::new(),
    }
}

/// Whether the encoder is Intel's (Quick Sync), by its vendor (`VEN_8086`) or else its name.
fn keeps_opened_bitrate(vendor_id: &str, name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    vendor_id.eq_ignore_ascii_case("VEN_8086") || name.contains("intel") || name.contains("quick sync")
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut buffer = [0u16; 256];
    let mut len = 0u32;
    match unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buffer, Some(&mut len)) } {
        Ok(()) => String::from_utf16_lossy(&buffer[..(len as usize).min(buffer.len())]),
        Err(_) => "hardware H.264 encoder".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    #[test]
    #[ignore = "needs this PC's encoder: prints which it is and whether it is opened again"]
    fn the_encoder_here_is_told_apart() {
        let display = super::super::d3d::enumerate_displays().unwrap().into_iter().next().unwrap();
        let device = super::super::d3d::create_device(&display.adapter).unwrap();
        let encoder = super::Encoder::new(&device, 1280, 720, 60, 5_000_000).unwrap();
        println!("{}: keeps the bitrate it was opened at: {}", encoder.name(), encoder.keeps_opened_bitrate());
    }

    #[test]
    fn only_intels_encoder_is_opened_again_for_a_new_bitrate() {
        use super::keeps_opened_bitrate;
        assert!(keeps_opened_bitrate("VEN_8086", "hardware H.264 encoder"));
        assert!(keeps_opened_bitrate("", "Intel® Quick Sync Video H.264 Encoder MFT"));
        assert!(!keeps_opened_bitrate("VEN_10DE", "NVIDIA H.264 Encoder MFT"));
        assert!(!keeps_opened_bitrate("VEN_1002", "AMDh264Encoder"));
    }

    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
    use windows::Win32::Media::MediaFoundation::{
        eAVEncCommonRateControlMode_Quality, CODECAPI_AVEncCommonQuality, CODECAPI_AVEncVideoEncodeQP,
        CODECAPI_AVEncVideoMaxQP,
    };

    use super::*;
    use super::super::refine::{Refine, STILL_AFTER};
    use crate::video::win::d3d;

    /// An NV12 picture whose brightness is `luma` and whose colour is grey.
    fn painted(device: &Device, width: usize, height: usize, luma: impl Fn(usize, usize) -> u8) -> ID3D11Texture2D {
        let mut bytes = vec![128u8; width * height * 3 / 2];
        for y in 0..height {
            for x in 0..width {
                bytes[y * width + x] = luma(x, y);
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width as u32,
            Height: height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let data = D3D11_SUBRESOURCE_DATA { pSysMem: bytes.as_ptr().cast(), SysMemPitch: width as u32, SysMemSlicePitch: 0 };
        let mut texture = None;
        unsafe { device.device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)) }.unwrap();
        texture.unwrap()
    }

    /// Gives the encoder one picture and waits for what it makes of it.
    fn pass(encoder: &mut Encoder, picture: &ID3D11Texture2D, stamp: u64, keyframe: bool) -> Output {
        let started = Instant::now();
        while !encoder.wants_input().unwrap() {
            assert!(started.elapsed() < Duration::from_secs(2), "the encoder takes no picture");
            std::thread::sleep(Duration::from_millis(1));
        }
        encoder.encode(picture, stamp, keyframe).unwrap();
        loop {
            if let Some(out) = encoder.poll_output().unwrap() {
                assert_eq!(out.timestamp_us, stamp, "the encoder gave back another picture than the one just given");
                return out;
            }
            assert!(started.elapsed() < Duration::from_secs(2), "the encoder gives nothing back");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A screen that shows one thing, then another, then stands still: what the encoder does
    /// with the same picture given again, how large each pass is and how far what a decoder
    /// shows is from the screen (the mean difference in brightness). The same measurement as
    /// the macOS encoder's, on the same pictures. Prints a table; run with
    /// `--ignored --nocapture`.
    ///
    /// - `LAMPODESK_STILL` names "width,height,fps,bitrate,changes[,interval_ms]": `changes` is
    ///   how many pictures in a row show something new before the screen stands still (1 is a
    ///   window opening, 30 half a second of scrolling at 60), `interval_ms` how far apart the
    ///   still passes are (a picture's time when left out; Quick Sync does the same whatever it is).
    /// - `LAMPODESK_SCREEN=desktop` shows text on flat colours instead of a photograph.
    /// - `LAMPODESK_REFINE` names what is done to make the encoder spend on the still screen:
    ///   "qp=N" holds it to that coarsest quantizer, "cqp=N" turns it to a constant quantizer,
    ///   "quality=N" to its quality mode, "rate=N" gives it N times the bitrate; ",key" after any
    ///   of them makes the first still pass a keyframe. "policy" gives the passes the host gives.
    ///   Quick Sync took every one of these settings and did nothing different.
    /// - `LAMPODESK_TRACE` names a file to write every still pass to.
    #[test]
    #[ignore = "a measurement, not a check: prints what the encoder does with a still screen"]
    fn a_still_screen_given_again_and_again() {
        let wanted = std::env::var("LAMPODESK_STILL").unwrap_or_else(|_| "2560,1600,60,5400000,1".into());
        let numbers: Vec<usize> = wanted.split(',').map(|n| n.trim().parse().unwrap()).collect();
        let (width, height, fps, bitrate, changes) = (numbers[0], numbers[1], numbers[2] as u32, numbers[3] as u32, numbers[4]);
        let still_interval = numbers.get(5).map(|ms| *ms as u64 * 1000).unwrap_or(1_000_000 / fps as u64);
        let desktop = std::env::var("LAMPODESK_SCREEN").is_ok_and(|kind| kind == "desktop");
        let screen = |page: usize| {
            move |x: usize, y: usize| {
                if desktop {
                    // Windows of flat colour with lines of text, the way a document or a list
                    // looks: every page is scrolled by 37 lines.
                    let mix = |a: usize, b: usize| (a.wrapping_mul(2_654_435_761) ^ b.wrapping_mul(40_503)).wrapping_mul(2_246_822_519) >> 9;
                    let line = (y + page * 37 * 18) / 18;
                    let in_window = (x / 640) % 2 == 0 || (y / 400) % 2 == 1;
                    let ink = in_window && y % 18 < 13 && x % 640 > 24 && x % 640 < 24 + (mix(line, x / 640) % 560) && mix(x / 8, line) % 5 != 0 && (x % 8) < 6 && (mix(x / 8 * 8 + x % 8, (y % 18) + line * 31) % 3 != 0);
                    return if ink { 30 } else if in_window { 235 } else { 120 + ((x + y) % 64) as u8 / 4 };
                }
                let mix = |a: usize, b: usize, c: usize| {
                    (a.wrapping_mul(2_654_435_761) ^ b.wrapping_mul(40_503) ^ c.wrapping_mul(97_531)).wrapping_mul(2_246_822_519) >> 9
                };
                let slope = 110 + ((x + page * 173) % 512) as i64 / 8 + ((y + page * 59) % 384) as i64 / 8;
                let grain = (mix(x / 2, y / 2, page) % 49) as i64 - 24;
                let (column, row) = (x / 7, y / 15);
                let ink = x < width / 2 && mix(column, row, page) % 3 == 0 && y % 15 < 11 && x % 7 < 5;
                if ink { 40 } else { (slope + grain).clamp(16, 235) as u8 }
            }
        };
        let display = d3d::enumerate_displays().unwrap().into_iter().next().unwrap();
        let device = d3d::create_device(&display.adapter).unwrap();
        let mut encoder = Encoder::new(&device, width as u32, height as u32, fps, bitrate).unwrap();
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let off = |data: &[u8], decoder: &mut openh264::decoder::Decoder, page: usize| -> f64 {
            use openh264::formats::YUVSource;
            let yuv = decoder.decode(data).unwrap().expect("the decoder shows nothing");
            let (stride, _, _) = yuv.strides();
            let truth = screen(page);
            let plane = yuv.y();
            let total: u64 = (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .map(|(x, y)| (plane[y * stride + x] as i64 - truth(x, y) as i64).unsigned_abs())
                .sum();
            total as f64 / (width * height) as f64
        };
        println!("{}", encoder.name());
        for (what, key) in [
            ("coarsest quantizer", CODECAPI_AVEncVideoMaxQP),
            ("constant quantizer", CODECAPI_AVEncVideoEncodeQP),
            ("quality", CODECAPI_AVEncCommonQuality),
            ("rate control mode", CODECAPI_AVEncCommonRateControlMode),
            ("mean bitrate", CODECAPI_AVEncCommonMeanBitRate),
        ] {
            let supported = unsafe { encoder.codec.IsSupported(&key) }.is_ok();
            let modifiable = unsafe { encoder.codec.IsModifiable(&key) }.is_ok();
            println!("  {what:18} supported {supported:5} modifiable {modifiable:5}");
        }
        println!("{width}x{height} at {fps} pictures a second, {} kbit/s: {} bytes a picture", bitrate / 1000, bitrate / 8 / fps);
        let interval = 1_000_000 / fps as u64;
        let mut stamp = 1_000u64;

        // A first page until it is as good as it gets.
        let first = painted(&device, width, height, screen(0));
        for round in 0..90 {
            let out = pass(&mut encoder, &first, stamp, round == 0);
            let error = off(&out.data, &mut decoder, 0);
            if round == 89 {
                println!("first page, settled: off by {error:5.2}");
            }
            stamp += 33_000;
        }
        // Then new pages, one a picture. What the host decides about refining is followed on a
        // clock of its own, as if every pass took exactly its time.
        let mut refine = Refine::new(width as u32, height as u32);
        let share = bitrate as usize / 8 / fps as usize;
        let (base, mut clock) = (Instant::now(), Duration::ZERO);
        let mut page = 0;
        for change in 1..=changes {
            page = change;
            stamp += interval;
            clock += Duration::from_micros(interval);
            let picture = painted(&device, width, height, screen(page));
            refine.changed(base + clock);
            let out = pass(&mut encoder, &picture, stamp, false);
            refine.encoded(out.data.len());
            let error = off(&out.data, &mut decoder, page);
            if change == changes || change % 10 == 0 {
                println!("page   {change:3}: {:7} bytes, off by {error:5.2}", out.data.len());
            }
        }
        // Then the last page again.
        let still = painted(&device, width, height, screen(page));
        let how = std::env::var("LAMPODESK_REFINE").unwrap_or_default();
        let set = |encoder: &Encoder, key: &GUID, value: VARIANT| unsafe { encoder.codec.SetValue(key, &value) }.map_err(|e| e.to_string());
        if let Some(qp) = how.strip_prefix("qp=") {
            let qp: u32 = qp.split(',').next().unwrap().parse().unwrap();
            println!("held to quantizer {qp}: {:?}", set(&encoder, &CODECAPI_AVEncVideoMaxQP, VARIANT::from(qp)));
        } else if let Some(qp) = how.strip_prefix("cqp=") {
            let qp: u64 = qp.split(',').next().unwrap().parse().unwrap();
            println!(
                "constant quantizer {qp}: mode {:?}, quantizer {:?}",
                set(&encoder, &CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32)),
                set(&encoder, &CODECAPI_AVEncVideoEncodeQP, VARIANT::from(qp))
            );
        } else if let Some(quality) = how.strip_prefix("quality=") {
            let quality: u32 = quality.split(',').next().unwrap().parse().unwrap();
            println!(
                "quality {quality}: mode {:?}, quality {:?}",
                set(&encoder, &CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32)),
                set(&encoder, &CODECAPI_AVEncCommonQuality, VARIANT::from(quality))
            );
        } else if let Some(times) = how.strip_prefix("rate=") {
            encoder.set_bitrate(bitrate * times.split(',').next().unwrap().parse::<u32>().unwrap());
            println!("given {} kbit/s", encoder.bitrate() / 1000);
        }
        // Three seconds of the still screen, at the rate the screen is captured at.
        let rounds = fps as usize * 3 + 10;
        let shown: Vec<usize> = [1, 2, 3, 4, 6, 12, fps as usize / 4, fps as usize / 2, fps as usize, fps as usize * 2, rounds]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let (mut sent, mut largest, mut under_5, mut under_3, mut last) = (0usize, 0usize, None, None, 0.0);
        // As "pass,bytes,error".
        let mut trace = std::env::var("LAMPODESK_TRACE").ok().map(|path| std::fs::File::create(path).unwrap());
        // "policy" gives the passes the host gives, and stops where it stops.
        let policy = how == "policy";
        let stood = clock;
        for round in 1..=rounds {
            stamp += still_interval;
            clock += if round == 1 { STILL_AFTER } else { Duration::from_micros(interval) };
            if policy {
                if !refine.due(base + clock, share) {
                    println!(
                        "the host stops after {} passes ({} ms): {sent} bytes, off by {last:.2}",
                        round - 1,
                        (clock - stood - STILL_AFTER).as_millis()
                    );
                    break;
                }
                refine.gave();
            }
            let key = round == 1 && how.contains(",key");
            let out = pass(&mut encoder, &still, stamp, key);
            refine.encoded(out.data.len());
            sent += out.data.len();
            largest = largest.max(out.data.len());
            let error = off(&out.data, &mut decoder, page);
            last = error;
            if let Some(trace) = trace.as_mut() {
                use std::io::Write;
                writeln!(trace, "{round},{},{error:.3}", out.data.len()).unwrap();
            }
            if under_5.is_none() && error <= 5.0 {
                under_5 = Some((round, sent));
            }
            if under_3.is_none() && error <= 3.0 {
                under_3 = Some((round, sent));
            }
            if shown.contains(&round) {
                println!(
                    "still  {round:3} ({:5} ms): {:7} bytes, off by {error:5.2}, {sent:8} bytes since it stopped",
                    round as u64 * 1000 / fps as u64,
                    out.data.len()
                );
            }
        }
        println!("largest {largest} bytes; off by 5 or less after {under_5:?}, by 3 or less after {under_3:?} (passes, bytes)");
    }

    /// Whether the encoder takes a new bitrate while it runs, and by which means. A screen of
    /// grain that changes every picture is encoded at one bitrate, then at another; what each
    /// picture takes says which bitrate the encoder keeps to. Run with `--ignored --nocapture`.
    ///
    /// `LAMPODESK_RATE` names "fps,from,to,how": `how` is "set" (the mean bitrate, as the host
    /// sets it), "all" (the mean, the peak and the buffer), "restream" (the mean, between ending
    /// the stream and beginning it again) or "new" (a new encoder).
    #[test]
    #[ignore = "a measurement, not a check: prints which bitrate the encoder keeps to"]
    fn a_bitrate_changed_while_running() {
        use windows::Win32::Media::MediaFoundation::{CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate};
        let wanted = std::env::var("LAMPODESK_RATE").unwrap_or_else(|_| "60,5400000,20000000,set".into());
        let parts: Vec<&str> = wanted.split(',').collect();
        let (fps, from, to, how) = (parts[0].parse::<u32>().unwrap(), parts[1].parse::<u32>().unwrap(), parts[2].parse::<u32>().unwrap(), parts[3]);
        let (width, height) = (2560usize, 1600usize);
        let display = d3d::enumerate_displays().unwrap().into_iter().next().unwrap();
        let device = d3d::create_device(&display.adapter).unwrap();
        let pages: Vec<ID3D11Texture2D> = (0..6usize)
            .map(|page| {
                painted(&device, width, height, move |x, y| {
                    let mix = (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503) ^ page.wrapping_mul(97_531)).wrapping_mul(2_246_822_519) >> 9;
                    (60 + (x + y + page * 37) % 120 + mix % 40) as u8
                })
            })
            .collect();
        let mut encoder = Encoder::new(&device, width as u32, height as u32, fps, from).unwrap();
        println!("{}: {fps} pictures a second, {} kbit/s, then {} kbit/s by \"{how}\"", encoder.name(), from / 1000, to / 1000);
        let interval = 1_000_000 / fps as u64;
        let mut stamp = 1_000u64;
        let mut run = |encoder: &mut Encoder, what: &str, first_key: bool| {
            let mut sizes = Vec::new();
            for n in 0..(fps as usize * 2) {
                stamp += interval;
                let out = pass(encoder, &pages[n % pages.len()], stamp, first_key && n == 0);
                sizes.push(out.data.len());
            }
            let tail = &sizes[sizes.len() / 2..];
            println!(
                "{what:7}: first {:7} bytes, then {:7} bytes a picture on average over the last second ({} kbit/s); a picture's share is {}",
                sizes[0],
                tail.iter().sum::<usize>() / tail.len(),
                tail.iter().sum::<usize>() * 8 * fps as usize / tail.len() / 1000,
                encoder.bitrate() / 8 / fps
            );
        };
        run(&mut encoder, "before", true);
        let started = Instant::now();
        let set = |encoder: &Encoder, key: &GUID, value: u32| unsafe { encoder.codec.SetValue(key, &VARIANT::from(value)) }.map_err(|e| e.to_string());
        match how {
            "set" => encoder.set_bitrate(to),
            "all" => {
                println!(
                    "  mean {:?}, peak {:?}, buffer {:?}",
                    set(&encoder, &CODECAPI_AVEncCommonMeanBitRate, to),
                    set(&encoder, &CODECAPI_AVEncCommonMaxBitRate, to),
                    set(&encoder, &CODECAPI_AVEncCommonBufferSize, to / fps)
                );
                encoder.bitrate = to;
            }
            "restream" => unsafe {
                let t = &encoder.transform;
                println!("  end {:?}", t.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0).map_err(|e| e.to_string()));
                println!("  mean {:?}", set(&encoder, &CODECAPI_AVEncCommonMeanBitRate, to));
                println!("  begin {:?}", t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(|e| e.to_string()));
                encoder.bitrate = to;
            },
            "flush" => unsafe {
                let t = &encoder.transform;
                println!("  flush {:?}", t.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0).map_err(|e| e.to_string()));
                println!("  mean {:?}", set(&encoder, &CODECAPI_AVEncCommonMeanBitRate, to));
                println!("  start {:?}", t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(|e| e.to_string()));
                encoder.bitrate = to;
            },
            "new" => {
                drop(encoder);
                encoder = Encoder::new(&device, width as u32, height as u32, fps, to).unwrap();
            }
            other => panic!("no such way: {other}"),
        }
        println!("  took {} ms", started.elapsed().as_millis());
        run(&mut encoder, "after", how == "new");
    }
}
