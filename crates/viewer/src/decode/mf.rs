//! H.264 decoding with the Media Foundation decoder transform.
//!
//! The transform is run in its low-latency mode, where it emits each picture as soon as it is
//! decoded instead of holding a reorder buffer — correct for our stream, which has no B-frames.

use std::mem::ManuallyDrop;

use anyhow::{anyhow, bail, Context, Result};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFStartup, MFVideoArea, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_MixedInterlaceOrProgressive, CLSID_MSH264DecoderMFT, CODECAPI_AVLowLatencyMode,
    MFSTARTUP_FULL, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_VERSION,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

use super::{pack_rows, Frame, VideoDecoder};

/// Layout of the decoder's output buffers.
#[derive(Debug, Clone, Copy, Default)]
struct Geometry {
    /// Bytes per row of the luma plane.
    stride: usize,
    /// Rows in the luma plane, including codec padding (H.264 codes in 16-pixel macroblocks).
    coded_height: usize,
    /// The visible picture inside the coded one.
    crop_x: usize,
    crop_y: usize,
    width: usize,
    height: usize,
    buffer_size: u32,
    provides_samples: bool,
}

pub struct MfDecoder {
    transform: IMFTransform,
    geometry: Geometry,
}

impl MfDecoder {
    pub fn new() -> Result<Self> {
        unsafe {
            // S_FALSE / RPC_E_CHANGED_MODE just mean COM is already set up on this thread.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup")?;
        }
        let transform: IMFTransform = unsafe { CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
            .context("creating the H.264 decoder transform")?;

        let attributes: IMFAttributes = unsafe { transform.GetAttributes() }.context("GetAttributes")?;
        unsafe {
            attributes.SetUINT32(&CODECAPI_AVLowLatencyMode, 1).context("enabling low latency mode")?;
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
        }

        let input: IMFMediaType = unsafe { MFCreateMediaType() }.context("MFCreateMediaType")?;
        unsafe {
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_MixedInterlaceOrProgressive.0 as u32)?;
            transform.SetInputType(0, &input, 0).context("SetInputType(H264)")?;
        }

        let mut decoder = Self { transform, geometry: Geometry::default() };
        decoder.select_output_type()?;
        unsafe {
            let _ = decoder.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).context("BEGIN_STREAMING")?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).context("START_OF_STREAM")?;
        }
        Ok(decoder)
    }

    /// Picks NV12 from the transform's output types and records the buffer layout. Called at
    /// start-up and again whenever the stream's resolution changes.
    fn select_output_type(&mut self) -> Result<()> {
        for index in 0.. {
            let Ok(candidate) = (unsafe { self.transform.GetOutputAvailableType(0, index) }) else { break };
            if unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }.ok() != Some(MFVideoFormat_NV12) {
                continue;
            }
            unsafe { self.transform.SetOutputType(0, &candidate, 0) }.context("SetOutputType(NV12)")?;

            let size = unsafe { candidate.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
            let (coded_width, coded_height) = ((size >> 32) as usize, (size & 0xffff_ffff) as usize);
            let stride = unsafe { candidate.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                .map(|s| (s as i32).unsigned_abs() as usize)
                .unwrap_or(coded_width);

            let mut geometry = Geometry {
                stride: stride.max(coded_width),
                coded_height,
                crop_x: 0,
                crop_y: 0,
                width: coded_width,
                height: coded_height,
                ..Geometry::default()
            };
            let mut area = MFVideoArea::default();
            let area_bytes = unsafe {
                std::slice::from_raw_parts_mut((&mut area as *mut MFVideoArea).cast::<u8>(), size_of::<MFVideoArea>())
            };
            if unsafe { candidate.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, area_bytes, None) }.is_ok()
                && area.Area.cx > 0
                && area.Area.cy > 0
            {
                geometry.crop_x = area.OffsetX.value.max(0) as usize;
                geometry.crop_y = area.OffsetY.value.max(0) as usize;
                geometry.width = (area.Area.cx as usize).min(coded_width.saturating_sub(geometry.crop_x));
                geometry.height = (area.Area.cy as usize).min(coded_height.saturating_sub(geometry.crop_y));
            }
            // NV12 chroma is subsampled 2x2, so the visible picture must be even.
            geometry.crop_x &= !1;
            geometry.crop_y &= !1;
            geometry.width &= !1;
            geometry.height &= !1;

            let info = unsafe { self.transform.GetOutputStreamInfo(0) }.context("GetOutputStreamInfo")?;
            geometry.buffer_size = info.cbSize;
            geometry.provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
            self.geometry = geometry;
            return Ok(());
        }
        bail!("the H.264 decoder does not offer NV12 output")
    }

    fn make_input(&self, data: &[u8], timestamp_us: u64) -> Result<IMFSample> {
        unsafe {
            let buffer: IMFMediaBuffer = MFCreateMemoryBuffer(data.len() as u32).context("MFCreateMemoryBuffer")?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None).context("IMFMediaBuffer::Lock")?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample().context("MFCreateSample")?;
            sample.AddBuffer(&buffer)?;
            // The transform copies the sample time to the matching output, which is how a picture
            // finds its capture timestamp again.
            sample.SetSampleTime(timestamp_us as i64)?;
            Ok(sample)
        }
    }

    /// Pulls every finished picture out of the transform.
    fn drain(&mut self, out: &mut Vec<Frame>) -> Result<()> {
        loop {
            let sample = if self.geometry.provides_samples {
                None
            } else {
                unsafe {
                    let sample = MFCreateSample().context("MFCreateSample")?;
                    let buffer = MFCreateMemoryBuffer(self.geometry.buffer_size).context("MFCreateMemoryBuffer")?;
                    sample.AddBuffer(&buffer)?;
                    Some(sample)
                }
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample),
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
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.select_output_type()?;
                    continue;
                }
                Err(e) => return Err(e).context("ProcessOutput"),
            }
            let sample = sample.ok_or_else(|| anyhow!("decoder produced an empty output"))?;
            out.push(self.read_frame(&sample)?);
        }
    }

    fn read_frame(&self, sample: &IMFSample) -> Result<Frame> {
        let g = self.geometry;
        let timestamp_us = unsafe { sample.GetSampleTime() }.unwrap_or(0).max(0) as u64;
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }.context("ConvertToContiguousBuffer")?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        unsafe { buffer.Lock(&mut ptr, None, Some(&mut len)) }.context("IMFMediaBuffer::Lock")?;
        let data = unsafe { std::slice::from_raw_parts(ptr, len as usize) };

        let result = (|| {
            let luma_size = g.stride * g.coded_height;
            if g.width == 0 || g.height == 0 || data.len() < luma_size + luma_size / 2 {
                bail!("decoder output of {} bytes does not match its {g:?}", data.len());
            }
            let mut y = Vec::new();
            pack_rows(&data[g.crop_y * g.stride + g.crop_x..], g.stride, g.width, g.height, &mut y);
            let mut uv = Vec::new();
            let chroma = &data[luma_size + (g.crop_y / 2) * g.stride + g.crop_x..];
            pack_rows(chroma, g.stride, g.width, g.height / 2, &mut uv);
            Ok(Frame { width: g.width as u32, height: g.height as u32, y, uv, timestamp_us })
        })();
        unsafe {
            let _ = buffer.Unlock();
        }
        result
    }
}

impl VideoDecoder for MfDecoder {
    fn name(&self) -> &'static str {
        "Media Foundation H.264"
    }

    fn decode(&mut self, access_unit: &[u8], timestamp_us: u64, out: &mut Vec<Frame>) -> Result<()> {
        let sample = self.make_input(access_unit, timestamp_us)?;
        match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                // Output is pending; make room and try once more.
                self.drain(out)?;
                unsafe { self.transform.ProcessInput(0, &sample, 0) }.context("ProcessInput")?;
            }
            Err(e) => return Err(e).context("ProcessInput"),
        }
        self.drain(out)
    }
}
