//! H.264 with Apple's VideoToolbox, the hardware codec on every Mac: decoding for the viewer and
//! encoding for the host.
//!
//! The crate is empty on other platforms so the workspace builds everywhere, and it depends on
//! nothing that needs a C toolchain, so it can be type-checked from any host with
//! `cargo check -p lampodesk-vt --target aarch64-apple-darwin`.
//!
//! The viewer falls back to the software decoder if the decoder here keeps failing, and
//! `--software-decoder` bypasses it entirely. The host has no such fallback: see [`Encoder::new`].

#![cfg(target_os = "macos")]

mod canvas;
mod encode;
mod ffi;

pub use canvas::Canvases;
pub use encode::{avcc_to_annex_b, sample_number, Encoded, Encoder, PixelBuffer};

use std::ffi::c_void;
use std::ptr;

use anyhow::{anyhow, bail, Result};
use lampodesk_proto::h264::{nal_units, NAL_AUD, NAL_PPS, NAL_SPS};

use ffi::*;

/// A decoded picture: NV12, rows tightly packed, BT.709 studio range.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
    pub timestamp_us: u64,
}

/// What the output callback writes into. Boxed so its address stays put for the session's life.
#[derive(Default)]
struct Sink {
    pictures: Vec<Picture>,
    error: Option<String>,
}

struct Session {
    session: VTDecompressionSessionRef,
    format: CMFormatDescriptionRef,
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            VTDecompressionSessionInvalidate(self.session);
            CFRelease(self.session.cast());
            CFRelease(self.format.cast());
        }
    }
}

pub struct Decoder {
    // Declared before `sink`: the session must be torn down while the sink it points to is alive.
    session: Option<Session>,
    sink: Box<Sink>,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

// The session is only ever used from the thread that owns the decoder, and decoding is
// synchronous, so the callback runs on that same thread.
unsafe impl Send for Decoder {}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Self { session: None, sink: Box::default(), sps: Vec::new(), pps: Vec::new() }
    }

    /// Decodes one Annex B access unit and returns the pictures it produced (normally one).
    pub fn decode(&mut self, access_unit: &[u8], timestamp_us: u64) -> Result<Vec<Picture>> {
        // Whatever a failed call left behind is not this call's to hand back.
        self.sink.pictures.clear();
        self.sink.error = None;
        // Parameter sets travel in band with every keyframe; a change means a new stream.
        let (mut sps, mut pps) = (None, None);
        for nal in nal_units(access_unit) {
            match nal.kind() {
                NAL_SPS => sps = Some(nal.data),
                NAL_PPS => pps = Some(nal.data),
                _ => {}
            }
        }
        if let (Some(sps), Some(pps)) = (sps, pps) {
            if self.session.is_none() || sps != self.sps.as_slice() || pps != self.pps.as_slice() {
                self.session = None;
                self.sps = sps.to_vec();
                self.pps = pps.to_vec();
                self.session = Some(self.create_session()?);
            }
        }
        let Some(session) = &self.session else {
            // Nothing can be decoded before the first keyframe.
            return Ok(Vec::new());
        };

        // VideoToolbox wants AVCC framing: each NAL prefixed by its 4-byte big-endian length,
        // with the parameter sets carried by the format description instead of the stream.
        let mut avcc = Vec::with_capacity(access_unit.len() + 16);
        for nal in nal_units(access_unit) {
            if matches!(nal.kind(), NAL_SPS | NAL_PPS | NAL_AUD) || nal.data.is_empty() {
                continue;
            }
            avcc.extend_from_slice(&(nal.data.len() as u32).to_be_bytes());
            avcc.extend_from_slice(nal.data);
        }
        if avcc.is_empty() {
            return Ok(Vec::new());
        }

        unsafe {
            let mut block: CMBlockBufferRef = ptr::null_mut();
            let status = CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                ptr::null_mut(), // let CoreMedia allocate the backing memory
                avcc.len(),
                ptr::null(),
                ptr::null(),
                0,
                avcc.len(),
                K_CM_BLOCK_BUFFER_ASSURE_MEMORY_NOW,
                &mut block,
            );
            check(status, "CMBlockBufferCreateWithMemoryBlock")?;
            let block = Owned(block.cast());
            check(
                CMBlockBufferReplaceDataBytes(avcc.as_ptr().cast(), block.0.cast(), 0, avcc.len()),
                "CMBlockBufferReplaceDataBytes",
            )?;

            let mut sample: CMSampleBufferRef = ptr::null_mut();
            let sample_size = avcc.len();
            let status = CMSampleBufferCreateReady(
                ptr::null(),
                block.0.cast(),
                session.format,
                1,
                0,
                ptr::null(),
                1,
                &sample_size,
                &mut sample,
            );
            check(status, "CMSampleBufferCreateReady")?;
            let sample = Owned(sample.cast());

            let mut info_flags = 0u32;
            // No asynchronous-decompression flag: the callback has run by the time this returns.
            let status = VTDecompressionSessionDecodeFrame(
                session.session,
                sample.0.cast(),
                0,
                timestamp_us as usize as *mut c_void,
                &mut info_flags,
            );
            if matches!(status, K_VT_INVALID_SESSION_ERR | K_VT_VIDEO_DECODER_MALFUNCTION_ERR) {
                // The system has given up on this session (after sleep, or a GPU switch). The
                // next keyframe makes a new one, rather than going on feeding a dead one.
                self.session = None;
            }
            check(status, "VTDecompressionSessionDecodeFrame")?;
        }

        if let Some(error) = self.sink.error.take() {
            bail!(error);
        }
        Ok(std::mem::take(&mut self.sink.pictures))
    }

    fn create_session(&mut self) -> Result<Session> {
        unsafe {
            let pointers = [self.sps.as_ptr(), self.pps.as_ptr()];
            let sizes = [self.sps.len(), self.pps.len()];
            let mut format: CMFormatDescriptionRef = ptr::null_mut();
            let status = CMVideoFormatDescriptionCreateFromH264ParameterSets(
                ptr::null(),
                2,
                pointers.as_ptr(),
                sizes.as_ptr(),
                4,
                &mut format,
            );
            check(status, "CMVideoFormatDescriptionCreateFromH264ParameterSets")?;
            let format_guard = Owned(format.cast());

            // Ask for NV12 in studio range: the layout the renderer uploads as-is.
            let pixel_format: i32 = K_CV_PIXEL_FORMAT_420V as i32;
            let number = Owned(
                CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32_TYPE, (&pixel_format as *const i32).cast()).cast_mut(),
            );
            if number.0.is_null() {
                bail!("CFNumberCreate failed");
            }
            let keys = [kCVPixelBufferPixelFormatTypeKey.cast::<c_void>()];
            let values = [number.0.cast_const()];
            let attributes = Owned(
                CFDictionaryCreate(
                    ptr::null(),
                    keys.as_ptr(),
                    values.as_ptr(),
                    1,
                    &kCFTypeDictionaryKeyCallBacks,
                    &kCFTypeDictionaryValueCallBacks,
                )
                .cast_mut()
                .cast(),
            );
            if attributes.0.is_null() {
                bail!("CFDictionaryCreate failed");
            }

            let callback = VTDecompressionOutputCallbackRecord {
                callback: output_callback,
                refcon: (&mut *self.sink as *mut Sink).cast(),
            };
            let mut session: VTDecompressionSessionRef = ptr::null_mut();
            let status = VTDecompressionSessionCreate(
                ptr::null(),
                format,
                ptr::null(),
                attributes.0.cast_const().cast(),
                &callback,
                &mut session,
            );
            check(status, "VTDecompressionSessionCreate")?;

            // Tell the decoder this is a live stream: favour latency over throughput.
            let _ = VTSessionSetProperty(session.cast(), kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue.cast());

            std::mem::forget(format_guard); // ownership moves into the Session
            Ok(Session { session, format })
        }
    }
}

/// Releases a Core Foundation object when dropped.
struct Owned(*mut c_void);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0.cast_const()) };
        }
    }
}

/// `kVTInvalidSessionErr`: the session is gone and cannot be used again.
const K_VT_INVALID_SESSION_ERR: OSStatus = -12903;
/// `kVTVideoDecoderMalfunctionErr`: the decoder behind the session has failed.
const K_VT_VIDEO_DECODER_MALFUNCTION_ERR: OSStatus = -12911;

fn check(status: OSStatus, what: &str) -> Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(anyhow!("{what} failed with OSStatus {status}"))
    }
}

extern "C" fn output_callback(
    output_refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image: CVImageBufferRef,
    _presentation_time: CMTime,
    _duration: CMTime,
) {
    // SAFETY: `output_refcon` is the decoder's boxed `Sink`, which outlives the session.
    let sink = unsafe { &mut *output_refcon.cast::<Sink>() };
    if status != 0 || image.is_null() {
        sink.error = Some(format!("VideoToolbox could not decode the frame (OSStatus {status})"));
        return;
    }
    match unsafe { copy_picture(image, source_frame_refcon as usize as u64) } {
        Ok(picture) => sink.pictures.push(picture),
        Err(e) => sink.error = Some(format!("{e:#}")),
    }
}

/// Copies a bi-planar pixel buffer into tightly packed NV12.
unsafe fn copy_picture(image: CVImageBufferRef, timestamp_us: u64) -> Result<Picture> {
    if CVPixelBufferGetPixelFormatType(image) != K_CV_PIXEL_FORMAT_420V || CVPixelBufferGetPlaneCount(image) != 2 {
        bail!("VideoToolbox produced an unexpected pixel format");
    }
    check(CVPixelBufferLockBaseAddress(image, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY), "CVPixelBufferLockBaseAddress")?;
    let result = (|| {
        let width = CVPixelBufferGetWidth(image) & !1;
        let height = CVPixelBufferGetHeight(image) & !1;
        if width == 0 || height == 0 {
            bail!("VideoToolbox produced an empty picture");
        }
        let plane = |index: usize, row_bytes: usize, rows: usize| -> Result<Vec<u8>> {
            let base = CVPixelBufferGetBaseAddressOfPlane(image, index).cast::<u8>();
            let stride = CVPixelBufferGetBytesPerRowOfPlane(image, index);
            if base.is_null() || stride < row_bytes || CVPixelBufferGetHeightOfPlane(image, index) < rows {
                bail!("VideoToolbox plane {index} is smaller than the picture");
            }
            let mut out = Vec::with_capacity(row_bytes * rows);
            for row in 0..rows {
                // SAFETY: the buffer is locked and each row holds at least `row_bytes` bytes.
                out.extend_from_slice(std::slice::from_raw_parts(base.add(row * stride), row_bytes));
            }
            Ok(out)
        };
        Ok(Picture {
            width: width as u32,
            height: height as u32,
            y: plane(0, width, height)?,
            uv: plane(1, width, height / 2)?,
            timestamp_us,
        })
    })();
    CVPixelBufferUnlockBaseAddress(image, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
    result
}
