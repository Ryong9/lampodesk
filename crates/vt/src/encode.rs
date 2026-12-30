//! H.264 encoding with VideoToolbox, for the host.
//!
//! Frames go in as pixel buffers that are already on the GPU (the screen capture hands them over
//! that way) and come out as Annex B access units. One frame is encoded at a time and the call
//! waits for it: a screen is encoded only when it changed, so there is never a second frame to
//! get on with while the first is in the encoder.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};

use crate::ffi::*;
use crate::{check, Owned};

/// More than this in one access unit is not a picture of a screen. A 3840x2160 keyframe at the
/// highest bitrate the host asks for is a few megabytes.
const MAX_ACCESS_UNIT_BYTES: usize = 32 * 1024 * 1024;
/// How long the data rate may be averaged over before the hard limit applies, and how far above
/// the average that limit sits. A keyframe of a busy screen needs the room.
const RATE_WINDOW_SECS: f64 = 1.0;
const RATE_HEADROOM: f64 = 1.5;
/// The hard limit is never below this. An encoder keeps to the limit by leaving pictures out,
/// and under a limit smaller than a keyframe of the screen it would leave out every keyframe:
/// the viewer would wait for a picture that cannot come.
const RATE_LIMIT_FLOOR_BYTES: i64 = 512 * 1024;

/// A pixel buffer (`CVPixelBuffer`) kept alive for as long as this value is.
pub struct PixelBuffer(pub(crate) NonNull<c_void>);

// A pixel buffer is reference counted with atomic counts, and nothing here writes to its pixels.
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

impl PixelBuffer {
    /// The picture a sample buffer carries, if it carries one.
    ///
    /// # Safety
    /// `sample` must be a valid `CMSampleBufferRef`.
    pub unsafe fn from_sample_buffer(sample: *const c_void) -> Option<Self> {
        let image = NonNull::new(CMSampleBufferGetImageBuffer(sample.cast_mut()))?;
        CFRetain(image.as_ptr().cast_const());
        Some(Self(image))
    }

    pub fn width(&self) -> u32 {
        unsafe { CVPixelBufferGetWidth(self.0.as_ptr()) as u32 }
    }

    pub fn height(&self) -> u32 {
        unsafe { CVPixelBufferGetHeight(self.0.as_ptr()) as u32 }
    }

    /// Whether this is the layout the encoder is given: two planes, 4:2:0, studio range.
    pub fn is_nv12(&self) -> bool {
        unsafe { CVPixelBufferGetPixelFormatType(self.0.as_ptr()) == K_CV_PIXEL_FORMAT_420V }
    }
}

#[cfg(test)]
impl PixelBuffer {
    /// A picture made here instead of captured: `luma(x, y)` for brightness, no colour.
    fn painted(width: usize, height: usize, luma: impl Fn(usize, usize) -> u8) -> Self {
        unsafe {
            // Backed by an IOSurface, as captured pictures are.
            let surface = dictionary(&[], &[]).unwrap();
            let attributes = dictionary(&[kCVPixelBufferIOSurfacePropertiesKey], &[surface.0.cast_const()]).unwrap();
            let mut buffer: CVImageBufferRef = ptr::null_mut();
            let status =
                CVPixelBufferCreate(ptr::null(), width, height, K_CV_PIXEL_FORMAT_420V, attributes.0.cast_const(), &mut buffer);
            assert_eq!(status, 0, "CVPixelBufferCreate");
            let buffer = Self(NonNull::new(buffer).unwrap());
            assert_eq!(CVPixelBufferLockBaseAddress(buffer.0.as_ptr(), 0), 0);
            for (plane, rows) in [(0, height), (1, height / 2)] {
                let base = CVPixelBufferGetBaseAddressOfPlane(buffer.0.as_ptr(), plane).cast::<u8>();
                let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer.0.as_ptr(), plane);
                for y in 0..rows {
                    let row = std::slice::from_raw_parts_mut(base.add(y * stride), width);
                    for (x, value) in row.iter_mut().enumerate() {
                        *value = if plane == 0 { luma(x, y) } else { 128 };
                    }
                }
            }
            CVPixelBufferUnlockBaseAddress(buffer.0.as_ptr(), 0);
            buffer
        }
    }
}

impl Clone for PixelBuffer {
    fn clone(&self) -> Self {
        unsafe { CFRetain(self.0.as_ptr().cast_const()) };
        Self(self.0)
    }
}

impl Drop for PixelBuffer {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0.as_ptr().cast_const()) };
    }
}

/// The whole number stored under `key` in what is attached to a sample buffer's first sample.
/// ScreenCaptureKit says there what kind of frame it delivered.
///
/// # Safety
/// `sample` must be a valid `CMSampleBufferRef` and `key` a valid `CFStringRef`.
pub unsafe fn sample_number(sample: *const c_void, key: *const c_void) -> Option<i64> {
    let value = sample_attachment(sample.cast_mut(), key)?;
    if CFGetTypeID(value) != CFNumberGetTypeID() {
        return None;
    }
    let mut number = 0i64;
    (CFNumberGetValue(value, K_CF_NUMBER_SINT64_TYPE, (&mut number as *mut i64).cast()) != 0).then_some(number)
}

unsafe fn sample_attachment(sample: CMSampleBufferRef, key: *const c_void) -> Option<*const c_void> {
    let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, 0);
    if attachments.is_null() || CFArrayGetCount(attachments) < 1 {
        return None;
    }
    let first = CFArrayGetValueAtIndex(attachments, 0);
    if first.is_null() {
        return None;
    }
    let value = CFDictionaryGetValue(first, key);
    (!value.is_null()).then_some(value)
}

/// One encoded access unit in Annex B. A keyframe starts with its parameter sets.
pub struct Encoded {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub timestamp_us: u64,
}

/// What the output callback writes into. It runs on a thread of VideoToolbox's.
#[derive(Default)]
struct Output {
    frames: Vec<Encoded>,
    error: Option<String>,
}

pub struct Encoder {
    session: VTCompressionSessionRef,
    /// Boxed so its address stays put: the session holds a pointer to it.
    output: Box<Mutex<Output>>,
    width: u32,
    height: u32,
    /// The bitrate the encoder last took. Zero until it has taken one.
    bitrate: u32,
    /// Said once in the log, not every time the caller tries again.
    bitrate_refused: bool,
    low_latency: bool,
    started: Instant,
    last_pts: i64,
}

// The session is used from one thread at a time (`&mut self`), and VideoToolbox sessions may be
// called from any thread.
unsafe impl Send for Encoder {}

impl Encoder {
    /// Opens the hardware encoder. Fails when the machine has none for this size: software
    /// encoding of a screen at this rate would take the CPU the person at the Mac is using.
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self> {
        if width == 0 || height == 0 || (width | height) & 1 != 0 {
            bail!("the encoder needs even, non-zero dimensions (got {width}x{height})");
        }
        // Low-latency rate control puts out every frame as soon as it is encoded and keeps close
        // to the bitrate it is told, which is what a live screen needs. Where the system or the
        // encoder does not offer it, or does not get as far as being ready with it, the ordinary
        // real-time mode does.
        let mut failure = None;
        for low_latency in [true, false] {
            match Self::open(width, height, fps, bitrate, low_latency) {
                Ok(encoder) => return Ok(encoder),
                Err(e) => {
                    log::debug!("no encoder with low_latency={low_latency}: {e:#}");
                    failure = Some(e);
                }
            }
        }
        Err(failure.expect("two modes were tried")).with_context(|| format!("no hardware H.264 encoder for {width}x{height}"))
    }

    fn open(width: u32, height: u32, fps: u32, bitrate: u32, low_latency: bool) -> Result<Self> {
        let output: Box<Mutex<Output>> = Box::default();
        let refcon = (&*output as *const Mutex<Output>).cast_mut().cast::<c_void>();
        let mut session: VTCompressionSessionRef = ptr::null_mut();
        let status = unsafe {
            let mut keys = vec![kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder];
            if low_latency {
                keys.push(kVTVideoEncoderSpecification_EnableLowLatencyRateControl);
            }
            let values = vec![kCFBooleanTrue; keys.len()];
            let specification = dictionary(&keys, &values)?;
            VTCompressionSessionCreate(
                ptr::null(),
                width as i32,
                height as i32,
                K_CM_VIDEO_CODEC_TYPE_H264,
                specification.0.cast_const(),
                ptr::null(),
                ptr::null(),
                Some(output_callback),
                refcon,
                &mut session,
            )
        };
        if status != 0 || session.is_null() {
            bail!("VTCompressionSessionCreate failed (OSStatus {status})");
        }

        // From here the session is the encoder's, and is let go of with it on every way out.
        let mut encoder = Self {
            session,
            output,
            width,
            height,
            bitrate: 0,
            bitrate_refused: false,
            low_latency,
            started: Instant::now(),
            last_pts: -1,
        };
        unsafe {
            encoder.set(kVTCompressionPropertyKey_RealTime, kCFBooleanTrue, "real-time");
            encoder.set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel, "profile");
            // No B-frames: they would hold a frame back until a later one arrives.
            if !encoder.set(kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse, "frame reordering") {
                log::warn!("the encoder may reorder frames, which delays every one of them");
            }
            // Keyframes only when asked for. A periodic one is a burst of data that shows as a
            // hitch, and a viewer that lost data asks for one itself.
            encoder.set_number(kVTCompressionPropertyKey_MaxKeyFrameInterval, i32::MAX, "keyframe interval");
            encoder.set_number(kVTCompressionPropertyKey_ExpectedFrameRate, fps.max(1) as i32, "frame rate");
        }
        encoder.set_bitrate(bitrate);
        check(unsafe { VTCompressionSessionPrepareToEncodeFrames(session) }, "VTCompressionSessionPrepareToEncodeFrames")?;
        Ok(encoder)
    }

    pub fn name(&self) -> &'static str {
        if self.low_latency {
            "VideoToolbox H.264 (hardware, low latency)"
        } else {
            "VideoToolbox H.264 (hardware)"
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    /// Asks for a new bitrate. `bitrate()` changes only when the encoder took it, so a caller
    /// that compares the two tries again.
    pub fn set_bitrate(&mut self, bitrate: u32) {
        let bitrate = bitrate.clamp(50_000, i32::MAX as u32);
        unsafe {
            if self.set_number(kVTCompressionPropertyKey_AverageBitRate, bitrate as i32, "average bitrate") {
                self.bitrate = bitrate;
                self.bitrate_refused = false;
            } else if !self.bitrate_refused {
                self.bitrate_refused = true;
                log::warn!(
                    "the encoder did not take a bitrate of {} kbit/s and keeps to {} kbit/s",
                    bitrate / 1000,
                    self.bitrate / 1000
                );
            }
            // The average alone is a wish; this is the limit. Low-latency rate control does not
            // take one and keeps to the average by itself.
            if !self.low_latency {
                let bytes = ((bitrate as f64 / 8.0 * RATE_WINDOW_SECS * RATE_HEADROOM) as i64).max(RATE_LIMIT_FLOOR_BYTES);
                let limits = [number_i64(bytes), number_f64(RATE_WINDOW_SECS)];
                if let [Some(bytes), Some(seconds)] = &limits {
                    let values = [bytes.0.cast_const(), seconds.0.cast_const()];
                    let array = Owned(CFArrayCreate(ptr::null(), values.as_ptr(), 2, &kCFTypeArrayCallBacks).cast_mut());
                    if !array.0.is_null() {
                        self.set(kVTCompressionPropertyKey_DataRateLimits, array.0.cast_const(), "data rate limit");
                    }
                }
            }
        }
    }

    /// Encodes one picture and waits for the result. `timestamp_us` comes back with it.
    ///
    /// `None` means the encoder left the picture out to keep to its data rate. A keyframe that was
    /// asked for has then not been made, and the caller asks again with the next picture.
    pub fn encode(&mut self, picture: &PixelBuffer, timestamp_us: u64, keyframe: bool) -> Result<Option<Encoded>> {
        if picture.width() != self.width || picture.height() != self.height {
            bail!(
                "a {}x{} picture was given to an encoder opened for {}x{}",
                picture.width(),
                picture.height(),
                self.width,
                self.height
            );
        }
        // The rate controller reads the time between pictures off these, so they are real time.
        // They must also only ever go up.
        let pts = (self.started.elapsed().as_micros() as i64).max(self.last_pts.saturating_add(1));
        self.last_pts = pts;

        // Nothing of an earlier call that failed half way is taken for this one's result.
        {
            let mut output = self.output.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            output.frames.clear();
            output.error = None;
        }

        unsafe {
            let properties = if keyframe {
                Some(dictionary(&[kVTEncodeFrameOptionKey_ForceKeyFrame], &[kCFBooleanTrue])?)
            } else {
                None
            };
            let status = VTCompressionSessionEncodeFrame(
                self.session,
                picture.0.as_ptr(),
                CMTime::micros(pts),
                CMTime::INVALID,
                properties.as_ref().map_or(ptr::null(), |p| p.0.cast_const()),
                timestamp_us as usize as *mut c_void,
                ptr::null_mut(),
            );
            check(status, "VTCompressionSessionEncodeFrame")?;
            // An invalid time means "everything": the callback has run when this returns.
            check(
                VTCompressionSessionCompleteFrames(self.session, CMTime::INVALID),
                "VTCompressionSessionCompleteFrames",
            )?;
        }

        let mut output = self.output.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(error) = output.error.take() {
            output.frames.clear();
            bail!(error);
        }
        // One went in, so at most one came out.
        let encoded = output.frames.pop();
        output.frames.clear();
        Ok(encoded)
    }

    /// Holds the encoder to a quantizer no coarser than `qp` (0 is finest, 51 coarsest), or
    /// lets it choose again with `None`. Returns whether the encoder took it: one that did not
    /// take being let go is still held, and makes of a screen that moves pictures far larger
    /// than the rate allows, so the caller asks again.
    ///
    /// Letting go is setting the coarsest quantizer there is, which holds the encoder to
    /// nothing. Taking the setting away (a null value, which the framework says restores the
    /// default) is refused by the hardware encoder with -50, and the encoder stays held
    /// (an M5 Pro, macOS 26.7: held to 24 and then given a moving screen, each picture was
    /// 177 kB either way).
    ///
    /// The key is named by its text and not by the framework's constant: the constant came
    /// with macOS 12, and a program that names it does not start on macOS 11.
    pub fn set_max_qp(&mut self, qp: Option<u32>) -> bool {
        self.set_quantizer(c"MaxAllowedFrameQP", qp.unwrap_or(51).min(51), "coarsest quantizer")
    }

    /// Keeps the pictures that follow no finer than `qp`, or with `None` lets the encoder
    /// choose again. Returns whether the encoder took it. The key came with macOS 13.
    ///
    /// For the first picture of a screen that moves after it was held to a quantizer. The
    /// encoder goes on from the quantizer of its last picture and comes back to what the rate
    /// asks only over several: after passes down to 24, the first of a row of wholly new
    /// pictures was 125 kB, then 78, 43, 21 and 8, where it is 9 kB after a screen left alone
    /// (an M5 Pro, 1280x720 at 1.2 Mbit/s, in real time). Kept no finer than 40 for that one
    /// picture it was 22 kB, and 8 after it. A typed letter is then drawn a little coarser for
    /// two or three letters (off by 12 where it is 8 to 10), and finer than ever after that.
    pub fn set_floor(&mut self, qp: Option<u32>) -> bool {
        self.set_quantizer(c"MinAllowedFrameQP", qp.unwrap_or(0).min(51), "finest quantizer")
    }

    fn set_quantizer(&self, key: &std::ffi::CStr, qp: u32, what: &str) -> bool {
        const UTF8: u32 = 0x0800_0100;
        unsafe {
            let key = Owned(CFStringCreateWithCString(ptr::null(), key.as_ptr(), UTF8).cast_mut());
            !key.0.is_null() && self.set_number(key.0.cast_const(), qp as i32, what)
        }
    }

    /// Sets a property the encoder may not have. That is not worth failing over: the encoder then
    /// works with its own choice, and the log says which.
    /// Returns whether the encoder took it.
    unsafe fn set(&self, key: CFStringRef, value: CFTypeRef, what: &str) -> bool {
        let status = VTSessionSetProperty(self.session, key, value);
        if status != 0 {
            log::debug!("the encoder did not take the {what} setting (OSStatus {status})");
        }
        status == 0
    }

    unsafe fn set_number(&self, key: CFStringRef, value: i32, what: &str) -> bool {
        let number = Owned(CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32_TYPE, (&value as *const i32).cast()).cast_mut());
        !number.0.is_null() && self.set(key, number.0.cast_const(), what)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // Nothing may write to `output` once it is gone, and it goes right after this. Asking
        // for every frame to be completed returns when the callbacks for them have; a call that
        // failed half way may have left one on its way. The session is then closed for good.
        unsafe {
            VTCompressionSessionCompleteFrames(self.session, CMTime::INVALID);
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session.cast_const());
        }
    }
}

pub(crate) unsafe fn dictionary(keys: &[CFStringRef], values: &[CFTypeRef]) -> Result<Owned> {
    debug_assert_eq!(keys.len(), values.len());
    let dictionary = Owned(
        CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            keys.len() as isize,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
        .cast_mut(),
    );
    if dictionary.0.is_null() {
        bail!("CFDictionaryCreate failed");
    }
    Ok(dictionary)
}

pub(crate) unsafe fn number_i64(value: i64) -> Option<Owned> {
    let number = CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT64_TYPE, (&value as *const i64).cast());
    (!number.is_null()).then(|| Owned(number.cast_mut()))
}

unsafe fn number_f64(value: f64) -> Option<Owned> {
    let number = CFNumberCreate(ptr::null(), K_CF_NUMBER_FLOAT64_TYPE, (&value as *const f64).cast());
    (!number.is_null()).then(|| Owned(number.cast_mut()))
}

extern "C" fn output_callback(
    refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    sample: CMSampleBufferRef,
) {
    // SAFETY: `refcon` is the encoder's boxed output, which outlives the session.
    let output = unsafe { &*refcon.cast::<Mutex<Output>>() };
    // Nothing that can panic runs with the lock held, and a panic must not cross into C.
    let result = std::panic::catch_unwind(|| {
        if status != 0 {
            return Err(anyhow!("VideoToolbox could not encode the frame (OSStatus {status})"));
        }
        if sample.is_null() || info_flags & K_VT_ENCODE_INFO_FRAME_DROPPED != 0 {
            return Ok(None);
        }
        unsafe { read_sample(sample, source_frame_refcon as usize as u64) }.map(Some)
    });
    let mut output = output.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match result {
        Ok(Ok(Some(encoded))) => output.frames.push(encoded),
        Ok(Ok(None)) => {}
        Ok(Err(e)) => output.error = Some(format!("{e:#}")),
        Err(_) => output.error = Some("reading the encoder's output failed".into()),
    }
}

/// Copies an encoded sample out of CoreMedia and into Annex B.
unsafe fn read_sample(sample: CMSampleBufferRef, timestamp_us: u64) -> Result<Encoded> {
    // A sample is a keyframe unless it says it is not.
    let keyframe = match sample_attachment(sample, kCMSampleAttachmentKey_NotSync) {
        Some(not_sync) => not_sync == kCFBooleanFalse,
        None => true,
    };

    let format = CMSampleBufferGetFormatDescription(sample);
    if format.is_null() {
        bail!("the encoder's output has no format description");
    }
    let mut count = 0usize;
    let mut length_size = 0i32;
    check(
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            format,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut count,
            &mut length_size,
        ),
        "CMVideoFormatDescriptionGetH264ParameterSetAtIndex",
    )?;
    let mut parameter_sets: Vec<&[u8]> = Vec::new();
    if keyframe {
        // Two in practice, one SPS and one PPS; the bound is against a count that makes no sense.
        for index in 0..count.min(64) {
            let (mut data, mut size) = (ptr::null::<u8>(), 0usize);
            check(
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    format,
                    index,
                    &mut data,
                    &mut size,
                    ptr::null_mut(),
                    ptr::null_mut(),
                ),
                "CMVideoFormatDescriptionGetH264ParameterSetAtIndex",
            )?;
            if data.is_null() || size == 0 {
                bail!("the encoder's parameter set {index} is empty");
            }
            // SAFETY: the format description owns these bytes and outlives this function.
            parameter_sets.push(std::slice::from_raw_parts(data, size));
        }
    }

    let block = CMSampleBufferGetDataBuffer(sample);
    if block.is_null() {
        bail!("the encoder's output has no data");
    }
    let length = CMBlockBufferGetDataLength(block);
    if length == 0 || length > MAX_ACCESS_UNIT_BYTES {
        bail!("the encoder's output is {length} bytes");
    }
    let mut avcc = vec![0u8; length];
    check(CMBlockBufferCopyDataBytes(block, 0, length, avcc.as_mut_ptr().cast()), "CMBlockBufferCopyDataBytes")?;

    let data = avcc_to_annex_b(&avcc, length_size as usize, &parameter_sets)?;
    Ok(Encoded { data, keyframe, timestamp_us })
}

/// Turns length-prefixed NAL units (AVCC, what VideoToolbox puts out) into start-code-prefixed
/// ones (Annex B, what the rest of lampodesk uses), with `parameter_sets` in front.
pub fn avcc_to_annex_b(avcc: &[u8], length_size: usize, parameter_sets: &[&[u8]]) -> Result<Vec<u8>> {
    const START_CODE: [u8; 4] = [0, 0, 0, 1];
    if !(1..=4).contains(&length_size) {
        bail!("NAL units cannot have a {length_size}-byte length");
    }
    let extra: usize = parameter_sets.iter().map(|set| set.len() + START_CODE.len()).sum();
    // With a four-byte length each prefix is replaced by a start code of the same size.
    let mut out = Vec::with_capacity(avcc.len() + extra + 16);
    for set in parameter_sets {
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(set);
    }
    let mut rest = avcc;
    while !rest.is_empty() {
        if rest.len() < length_size {
            bail!("the encoder's output ends inside a NAL unit's length");
        }
        let (prefix, after) = rest.split_at(length_size);
        let length = prefix.iter().fold(0usize, |length, byte| (length << 8) | *byte as usize);
        if length > after.len() {
            bail!("a NAL unit of {length} bytes does not fit in the {} bytes that are left", after.len());
        }
        let (nal, after) = after.split_at(length);
        // An empty unit says nothing, and a start code with nothing behind it would only confuse
        // whoever splits the stream again.
        if !nal.is_empty() {
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(nal);
        }
        rest = after;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use lampodesk_proto::h264::{is_keyframe, nal_units, NAL_IDR, NAL_PPS, NAL_SLICE, NAL_SPS};

    use super::*;

    fn avcc(units: &[&[u8]], length_size: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for unit in units {
            out.extend_from_slice(&(unit.len() as u32).to_be_bytes()[4 - length_size..]);
            out.extend_from_slice(unit);
        }
        out
    }

    /// The real encoder, and the real decoder to judge what it made. Needs no permission: the
    /// pictures are painted here.
    #[test]
    fn what_the_encoder_makes_the_decoder_shows() {
        const WIDTH: usize = 1280;
        const HEIGHT: usize = 720;
        // Studio range, smooth, and different in every frame.
        let luma = |frame: usize| move |x: usize, y: usize| (16 + (x / 8 + y / 4 + frame * 40) % 200) as u8;

        let mut encoder = Encoder::new(WIDTH as u32, HEIGHT as u32, 60, 8_000_000).unwrap();
        assert!(encoder.name().contains("hardware"));
        let mut decoder = crate::Decoder::new();
        // (asked for a keyframe, is expected to be one)
        for (frame, keyframe) in [true, false, false, true, false].into_iter().enumerate() {
            if frame == 2 {
                encoder.set_bitrate(2_000_000);
                assert_eq!(encoder.bitrate(), 2_000_000);
            }
            let picture = PixelBuffer::painted(WIDTH, HEIGHT, luma(frame));
            assert!(picture.is_nv12());
            let stamp = 1_000 + frame as u64;
            let encoded = encoder.encode(&picture, stamp, keyframe).unwrap().expect("no frame is left out at this rate");
            assert_eq!(encoded.timestamp_us, stamp);
            assert_eq!(encoded.keyframe, keyframe, "frame {frame}");
            assert_eq!(is_keyframe(&encoded.data), keyframe, "frame {frame}");
            assert_eq!(lampodesk_proto::h264::has_sps(&encoded.data), keyframe, "frame {frame}");

            let shown = decoder.decode(&encoded.data, stamp).unwrap();
            assert_eq!(shown.len(), 1, "frame {frame}: every frame can be shown as soon as it arrives");
            let shown = &shown[0];
            assert_eq!((shown.width as usize, shown.height as usize), (WIDTH, HEIGHT));
            let wanted = luma(frame);
            let error: u64 = (0..HEIGHT)
                .flat_map(|y| (0..WIDTH).map(move |x| (x, y)))
                .map(|(x, y)| (shown.y[y * WIDTH + x] as i64 - wanted(x, y) as i64).unsigned_abs())
                .sum();
            let mean = error as f64 / (WIDTH * HEIGHT) as f64;
            assert!(mean < 4.0, "frame {frame}: the picture is off by {mean:.1} levels on average");
        }

        // A picture of another size is refused, not stretched.
        let other = PixelBuffer::painted(640, 480, |_, _| 100);
        assert!(encoder.encode(&other, 0, false).is_err());
        assert!(Encoder::new(1281, 720, 60, 1_000_000).is_err());
    }

    /// The brightness at (x, y) of something like a photograph under text: grain that differs
    /// from pixel to pixel, on slow slopes of brightness, with small blocks of dark with sharp
    /// edges over the left half. Every `page` is another one, with nothing of the one before
    /// to build on.
    fn photo_page(width: usize, page: usize) -> impl Fn(usize, usize) -> u8 {
        move |x: usize, y: usize| {
            let mix = |a: usize, b: usize, c: usize| {
                (a.wrapping_mul(2_654_435_761) ^ b.wrapping_mul(40_503) ^ c.wrapping_mul(97_531)).wrapping_mul(2_246_822_519) >> 9
            };
            let slope = 110 + ((x + page * 173) % 512) as i64 / 8 + ((y + page * 59) % 384) as i64 / 8;
            let grain = (mix(x / 2, y / 2, page) % 49) as i64 - 24;
            let (column, row) = (x / 7, y / 15);
            let ink = x < width / 2 && mix(column, row, page) % 3 == 0 && y % 15 < 11 && x % 7 < 5;
            if ink { 40 } else { (slope + grain).clamp(16, 235) as u8 }
        }
    }

    /// How far what the decoder shows is from `page`, in levels of brightness on average.
    fn off_by(shown: &crate::Picture, width: usize, height: usize, page: usize) -> f64 {
        let truth = photo_page(width, page);
        let total: u64 = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .map(|(x, y)| (shown.y[y * width + x] as i64 - truth(x, y) as i64).unsigned_abs())
            .sum();
        total as f64 / (width * height) as f64
    }

    /// What is left of a still picture's coarseness after `passes` more of the same picture,
    /// 33 ms apart in real time, the encoder held to the quantizers of `ladder` one after
    /// another or, with an empty ladder, left to itself.
    fn still_picture_after(passes: usize, ladder: &[u32]) -> f64 {
        const WIDTH: usize = 1280;
        const HEIGHT: usize = 720;
        // What 5.4 Mbit/s is to 2560x1600.
        let mut encoder = Encoder::new(WIDTH as u32, HEIGHT as u32, 60, 1_200_000).unwrap();
        let mut decoder = crate::Decoder::new();
        let mut stamp = 1_000u64;
        // A first page until it has settled, then another, once.
        let first = PixelBuffer::painted(WIDTH, HEIGHT, photo_page(WIDTH, 0));
        let second = PixelBuffer::painted(WIDTH, HEIGHT, photo_page(WIDTH, 1));
        let begun = Instant::now();
        for pass in 0..30 {
            in_real_time(begun, stamp);
            if let Some(encoded) = encoder.encode(&first, stamp, pass == 0).unwrap() {
                decoder.decode(&encoded.data, stamp).unwrap();
            }
            stamp += 33_000;
        }
        let mut off = f64::MAX;
        let mut step = 0;
        for pass in 0..=passes {
            // The first of these is the change itself, as coarse as the rate asks.
            if pass > 0 {
                if let Some(quantizer) = ladder.get(step) {
                    assert!(encoder.set_max_qp(Some(*quantizer)), "the encoder takes a quantizer to keep to");
                }
            }
            in_real_time(begun, stamp);
            if let Some(encoded) = encoder.encode(&second, stamp, false).unwrap() {
                let shown = decoder.decode(&encoded.data, stamp).unwrap();
                off = off_by(&shown[0], WIDTH, HEIGHT, 1);
                if pass > 0 {
                    step += 1;
                }
            }
            stamp += 33_000;
        }
        off
    }

    /// The reason a host holds the encoder to a quantizer over a screen that stands still:
    /// given the same picture again and nothing else, the encoder makes it finer only slowly;
    /// held to finer and finer quantizers, it has it clean in the same number of pictures.
    #[test]
    fn a_still_picture_gets_clean_sooner_when_the_encoder_is_held_to_a_quantizer() {
        // Not every encoder takes a quantizer to keep to (none before macOS 12), and a host
        // with one that does not refines nothing: there is nothing to check here then.
        let mut encoder = Encoder::new(640, 480, 60, 1_000_000).unwrap();
        if !encoder.set_max_qp(Some(24)) {
            println!("{} takes no quantizer to keep to: not checked", encoder.name());
            return;
        }
        let left_alone = still_picture_after(24, &[]);
        let held = still_picture_after(24, &[40, 38, 36, 34, 32, 30, 28, 26, 24, 24]);
        // How coarse and how clean differs from one Mac's encoder to another's. That held is
        // cleaner after as many pictures is the point.
        println!("left alone: off by {left_alone:.2}; held: off by {held:.2}");
        assert!(held < left_alone, "held to a quantizer the picture is cleaner: {held:.2} against {left_alone:.2}");
        // And the encoder is let go again: a picture after that is made as the rate asks.
        assert!(encoder.set_max_qp(None));
        // Where the encoder takes a floor (from macOS 13), it also gives it up again.
        if encoder.set_floor(Some(40)) {
            assert!(encoder.set_floor(None));
        }
        let picture = PixelBuffer::painted(640, 480, photo_page(640, 3));
        assert!(encoder.encode(&picture, 1, true).unwrap().is_some());
    }

    /// Sleeps until the clock is `stamp_us` past `begun`: the measurements below give the
    /// encoder its pictures when their stamps say, as a host does.
    ///
    /// The encoder's rate control goes by the clock and not by the stamps. Given two seconds
    /// of pictures in a few milliseconds it takes the rate to be far overspent: after the
    /// passes over a still screen it then left out all but 3 to 15 of the next 120 pictures,
    /// and went on doing so for as long as it was fed that way. In real time it leaves none
    /// out. A measurement that does not wait measures something a host never does.
    fn in_real_time(begun: Instant, stamp_us: u64) {
        if let Some(left) = std::time::Duration::from_micros(stamp_us).checked_sub(begun.elapsed()) {
            std::thread::sleep(left);
        }
    }

    /// A screen that moves again after it stood still: what the encoder makes of the first
    /// pictures when the still screen was left alone, when it was made finer the way the host
    /// does it, and when the first picture after that is kept no finer than the quantizer
    /// before the first pass that cost more than 33 ms of the rate, as the host does. In real
    /// time; prints a table, and takes a minute. Run with `--ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check: prints what the encoder does with a screen that moves after a still one"]
    fn a_screen_that_moves_after_a_still_one() {
        const WIDTH: usize = 1280;
        const HEIGHT: usize = 720;
        const BITRATE: u32 = 1_200_000;
        const LETTER: (usize, usize) = (16, 24);
        // `page` with `typed` letters on it: blocks of other ink, in a row.
        let screen = |page: usize, typed: usize| {
            let (base, other) = (photo_page(WIDTH, page), photo_page(WIDTH, 9));
            move |x: usize, y: usize| {
                let letter = (300..300 + LETTER.1).contains(&y) && (10..10 + typed).contains(&(x / LETTER.0));
                if letter { 255 - other(x, y) } else { base(x, y) }
            }
        };
        // Painted ahead: painting one takes longer than the time between two.
        let settled = PixelBuffer::painted(WIDTH, HEIGHT, screen(0, 0));
        let still = PixelBuffer::painted(WIDTH, HEIGHT, screen(1, 0));
        let letters: Vec<PixelBuffer> = (1..=20).map(|typed| PixelBuffer::painted(WIDTH, HEIGHT, screen(1, typed))).collect();
        let pages: Vec<PixelBuffer> = (2..=121).map(|page| PixelBuffer::painted(WIDTH, HEIGHT, screen(page, 0))).collect();

        for moves in ["new pictures", "typing"] {
            for (before, floor) in [("left alone", false), ("made finer", false), ("made finer, floor", true)] {
                let mut encoder = Encoder::new(WIDTH as u32, HEIGHT as u32, 60, BITRATE).unwrap();
                let mut decoder = crate::Decoder::new();
                let begun = Instant::now();
                let mut stamp = 0u64;
                let mut give = |picture: &PixelBuffer, stamp: u64, keyframe: bool, encoder: &mut Encoder| {
                    in_real_time(begun, stamp);
                    let encoded = encoder.encode(picture, stamp, keyframe).unwrap()?;
                    let mut shown = decoder.decode(&encoded.data, stamp).unwrap();
                    Some((encoded.data.len(), shown.remove(0)))
                };
                // A screen that has settled, another one once, and that one standing still.
                for pass in 0..180 {
                    give(&settled, stamp, pass == 0, &mut encoder);
                    stamp += 16_667;
                }
                while give(&still, stamp, false, &mut encoder).is_none() {
                    stamp += 16_667;
                }
                stamp += 100_000;
                let mut refined = 0;
                let mut eased = None;
                if before == "left alone" {
                    stamp += 2_000_000;
                } else {
                    let ladder = [40, 38, 36, 34, 32, 30, 28, 26, 24, 24];
                    for (step, quantizer) in ladder.into_iter().enumerate() {
                        assert!(encoder.set_max_qp(Some(quantizer)), "the encoder takes a quantizer to keep to");
                        for _ in 0..100 {
                            match give(&still, stamp, false, &mut encoder) {
                                Some((bytes, _)) => {
                                    refined += bytes;
                                    if bytes as u64 * 8 * 1_000_000 / BITRATE as u64 > 33_000 {
                                        eased.get_or_insert(ladder[step.saturating_sub(1)]);
                                    }
                                    stamp += (bytes as u64 * 8 * 1_000_000 / BITRATE as u64).max(33_000);
                                    break;
                                }
                                None => stamp += 50_000,
                            }
                        }
                    }
                    assert!(encoder.set_max_qp(None));
                    if floor {
                        assert!(encoder.set_floor(eased), "the encoder takes a floor");
                    }
                }
                // Two seconds: something new in every picture, or a letter every tenth of a
                // second, given again until the encoder keeps it.
                let (mut kept, mut bytes, mut firsts, mut owed) = (0usize, 0usize, Vec::new(), false);
                for frame in 1..=120usize {
                    let typed = frame.div_ceil(6);
                    let (due, picture) = match moves {
                        "typing" => ((frame - 1) % 6 == 0, &letters[typed - 1]),
                        _ => (true, &pages[frame - 1]),
                    };
                    if due || owed {
                        match give(picture, stamp, false, &mut encoder) {
                            Some((size, shown)) => {
                                kept += 1;
                                owed = false;
                                bytes += size;
                                if floor && kept == 1 {
                                    assert!(encoder.set_floor(None));
                                }
                                // How far the newest letter is from the one typed.
                                let off = (moves == "typing").then(|| {
                                    let truth = screen(1, typed);
                                    let (left, top) = ((10 + typed - 1) * LETTER.0, 300);
                                    let total: u64 = (top..top + LETTER.1)
                                        .flat_map(|y| (left..left + LETTER.0).map(move |x| (x, y)))
                                        .map(|(x, y)| (shown.y[y * WIDTH + x] as i64 - truth(x, y) as i64).unsigned_abs())
                                        .sum();
                                    format!(" (off by {:.0})", total as f64 / (LETTER.0 * LETTER.1) as f64)
                                });
                                if firsts.len() < 6 {
                                    firsts.push(format!("{size}{}", off.unwrap_or_default()));
                                }
                            }
                            None => owed = true,
                        }
                    }
                    stamp += 16_667;
                }
                let before = match (floor, eased) {
                    (true, Some(quantizer)) => format!("{before} {quantizer}"),
                    _ => before.to_string(),
                };
                println!(
                    "{moves:12} after a still screen {before:20} ({:3} kB of passes): {kept:3} kept, {:4} kbit/s, first {}",
                    refined / 1000,
                    bytes * 8 / 2 / 1000,
                    firsts.join(", ")
                );
            }
        }
    }

    /// A screen that shows one thing, then another, then stands still: what the encoder does
    /// with the same picture given again, how large each pass is and how far what the decoder
    /// shows is from the screen. In real time. Prints a table; run with `--ignored --nocapture`.
    /// `LAMPODESK_STILL` names "width,height,fps,bitrate,changes": `changes` is how many
    /// pictures in a row show something new before the screen stands still (1 is a window
    /// opening, 30 is half a second of video at 60).
    #[test]
    #[ignore = "a measurement, not a check: prints what the encoder does with a still screen"]
    fn a_still_screen_given_again_and_again() {
        let wanted = std::env::var("LAMPODESK_STILL").unwrap_or_else(|_| "2560,1600,60,5400000,1".into());
        let numbers: Vec<usize> = wanted.split(',').map(|n| n.trim().parse().unwrap()).collect();
        let (width, height, fps, bitrate, changes) = (numbers[0], numbers[1], numbers[2] as u32, numbers[3] as u32, numbers[4].max(1));
        let screen = |page: usize| photo_page(width, page);
        let mut encoder = Encoder::new(width as u32, height as u32, fps, bitrate).unwrap();
        let mut decoder = crate::Decoder::new();
        let interval = 1_000_000 / fps as u64;
        let off = |shown: &crate::Picture, page: usize| off_by(shown, width, height, page);
        println!("{width}x{height} at {fps} pictures a second, {} kbit/s: {} bytes a picture", bitrate / 1000, bitrate / 8 / fps);
        // Painted ahead: painting one takes longer than the time between two.
        let first = PixelBuffer::painted(width, height, screen(0));
        let new_pages: Vec<PixelBuffer> = (1..=changes).map(|page| PixelBuffer::painted(width, height, screen(page))).collect();
        let begun = Instant::now();
        let mut stamp = 1_000u64;
        // A first page until it is as good as it gets.
        for pass in 0..90 {
            in_real_time(begun, stamp);
            if let Some(encoded) = encoder.encode(&first, stamp, pass == 0).unwrap() {
                let shown = decoder.decode(&encoded.data, stamp).unwrap();
                if pass == 89 {
                    println!("first page, settled: off by {:5.2}", off(&shown[0], 0));
                }
            }
            stamp += 33_000;
        }
        // Then new pages, one a picture.
        let mut page = 0;
        for change in 1..=changes {
            page = change;
            stamp += interval;
            in_real_time(begun, stamp);
            match encoder.encode(&new_pages[change - 1], stamp, false).unwrap() {
                Some(encoded) => {
                    let shown = decoder.decode(&encoded.data, stamp).unwrap();
                    if change == changes || change % 10 == 0 {
                        println!("page   {change:3}: {:7} bytes, off by {:5.2}", encoded.data.len(), off(&shown[0], page));
                    }
                }
                None => println!("page   {change:3}: left out"),
            }
        }
        // Then the last page again. `LAMPODESK_REFINE` names what is done to make the encoder
        // spend on it: "qp=N" holds it to that quantizer, "rate=N" gives it N times the
        // bitrate, "ladder=A,B,C" holds it to one quantizer after another, a pass each. A pass
        // follows the one before by the time its bytes take at the bitrate, 33 ms at least.
        let still = &new_pages[page - 1];
        let how = std::env::var("LAMPODESK_REFINE").unwrap_or_default();
        let mut ladder: Vec<u32> = Vec::new();
        if let Some(qp) = how.strip_prefix("qp=") {
            println!("held to quantizer {qp}: taken = {}", encoder.set_max_qp(Some(qp.parse().unwrap())));
        } else if let Some(times) = how.strip_prefix("rate=") {
            encoder.set_bitrate(bitrate * times.parse::<u32>().unwrap());
            println!("given {} kbit/s", encoder.bitrate() / 1000);
        } else if let Some(steps) = how.strip_prefix("ladder=") {
            ladder = steps.split(',').map(|n| n.trim().parse().unwrap()).collect();
        }
        let (mut sent, mut took_us, mut step) = (0usize, 0u64, 0usize);
        let passes = if ladder.is_empty() { 120 } else { ladder.len() * 8 };
        for pass in 1..=passes {
            let mut held = String::new();
            if let Some(qp) = ladder.get(step) {
                encoder.set_max_qp(Some(*qp));
                held = format!(" at {qp}");
            } else if !ladder.is_empty() {
                break;
            }
            stamp += 33_000;
            took_us += 33_000;
            in_real_time(begun, stamp);
            let Some(encoded) = encoder.encode(still, stamp, false).unwrap() else {
                if pass <= 12 || !ladder.is_empty() {
                    println!("still  {pass:3}{held}: left out");
                }
                continue;
            };
            step += 1;
            sent += encoded.data.len();
            let pace = (encoded.data.len() as u64 * 8 * 1_000_000 / bitrate as u64).saturating_sub(33_000);
            if !ladder.is_empty() {
                stamp += pace;
                took_us += pace;
            }
            let shown = decoder.decode(&encoded.data, stamp).unwrap();
            if pass <= 6 || pass % 6 == 0 || !ladder.is_empty() {
                println!(
                    "still  {pass:3}{held}: {:7} bytes, off by {:5.2}, {:8} bytes and {:5} ms since it stopped",
                    encoded.data.len(),
                    off(&shown[0], page),
                    sent,
                    took_us / 1000
                );
            }
        }
    }

    #[test]
    fn a_keyframe_starts_with_its_parameter_sets() {
        let (sps, pps, idr) = ([0x67u8, 1, 2, 3], [0x68u8, 4], [0x65u8, 9, 9, 9, 9]);
        let out = avcc_to_annex_b(&avcc(&[&idr], 4), 4, &[&sps, &pps]).unwrap();
        let kinds: Vec<u8> = nal_units(&out).map(|nal| nal.kind()).collect();
        assert_eq!(kinds, [NAL_SPS, NAL_PPS, NAL_IDR]);
        let units: Vec<&[u8]> = nal_units(&out).map(|nal| nal.data).collect();
        assert_eq!(units, [&sps[..], &pps[..], &idr[..]]);
        assert!(is_keyframe(&out));
    }

    #[test]
    fn every_unit_of_a_frame_is_kept_in_order() {
        let (sei, first, second) = ([0x06u8, 5, 5], [0x41u8, 1], [0x41u8, 2, 2]);
        for length_size in 1..=4 {
            let out = avcc_to_annex_b(&avcc(&[&sei, &first, &second], length_size), length_size, &[]).unwrap();
            let units: Vec<&[u8]> = nal_units(&out).map(|nal| nal.data).collect();
            assert_eq!(units, [&sei[..], &first[..], &second[..]], "length size {length_size}");
            assert_eq!(nal_units(&out).last().unwrap().kind(), NAL_SLICE);
            assert!(!is_keyframe(&out));
        }
    }

    #[test]
    fn empty_units_leave_no_start_code_behind() {
        let slice = [0x41u8, 7];
        let out = avcc_to_annex_b(&avcc(&[&[], &slice, &[]], 4), 4, &[]).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x41, 7]);
        assert!(avcc_to_annex_b(&[], 4, &[]).unwrap().is_empty());
    }

    #[test]
    fn output_that_is_cut_short_is_refused() {
        // A length that promises more than there is.
        assert!(avcc_to_annex_b(&[0, 0, 0, 5, 0x41, 1], 4, &[]).is_err());
        // The length itself is cut.
        assert!(avcc_to_annex_b(&[0, 0, 0, 1, 0x41, 0, 0], 4, &[]).is_err());
        // The largest length there is must not wrap around into something that fits.
        assert!(avcc_to_annex_b(&[0xff, 0xff, 0xff, 0xff, 0x41], 4, &[]).is_err());
        // Lengths of no bytes, or of more than four, do not exist.
        assert!(avcc_to_annex_b(&[0x41], 0, &[]).is_err());
        assert!(avcc_to_annex_b(&[0, 0, 0, 0, 1, 0x41], 5, &[]).is_err());
    }
}
