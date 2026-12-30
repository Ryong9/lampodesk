//! Screen capture with ScreenCaptureKit.
//!
//! The system delivers a picture whenever the screen changed, already converted on the GPU to the
//! size and pixel layout asked for, on a queue of its own. Only the newest one is kept here: the
//! capture loop takes it when it is ready for it, and one it was too slow for is never encoded.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use lampodesk_vt::PixelBuffer;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_core_foundation::CFString;
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamErrorCode, SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType, SCWindow,
};

/// `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange`: what the encoder takes as it is, and the
/// range the viewer's colour conversion assumes.
const PIXEL_FORMAT_NV12_VIDEO_RANGE: u32 = 0x3432_3076;
/// How many pictures the system may have out at once. This side holds up to three (the newest,
/// the one being encoded, the last one encoded, kept for a keyframe of a screen that stands
/// still), and capture stalls when none is left to draw the next one into.
const QUEUE_DEPTH: isize = 6;
/// How long the system may take to answer a request that normally takes a few milliseconds.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long stopping may take before the capture is abandoned as it is.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGDisplayStreamYCbCrMatrix_ITU_R_709_2: &'static CFString;
    static kCGColorSpaceSRGB: &'static CFString;
}

/// One picture of the screen.
pub struct Frame {
    pub picture: PixelBuffer,
    /// When it arrived here, microseconds since the Unix epoch.
    pub capture_us: u64,
}

/// Why a capture ended without being asked to.
pub struct Ended {
    pub reason: String,
    /// The person at the Mac ended it from the system's own controls. That is a decision, and
    /// capture is not started again behind their back.
    pub by_user: bool,
}

pub enum Wake {
    Frame(Frame),
    Ended(Ended),
    /// Nothing happened within the time waited.
    Quiet,
}

#[derive(Default)]
struct State {
    /// The newest picture nobody has taken yet.
    frame: Option<Frame>,
    ended: Option<Ended>,
    /// Set when the capture is being taken down: what arrives after that is dropped.
    closed: bool,
}

/// Wakes one thread that waits on several captures at once: each rings it when it has a
/// picture or has ended, and the thread then looks at all of them.
#[derive(Default)]
pub struct Bell {
    rung: Mutex<bool>,
    changed: Condvar,
}

impl Bell {
    fn ring(&self) {
        *self.rung.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        self.changed.notify_all();
    }

    /// Waits until it is rung or `timeout` has passed. One rung since the last wait ends this
    /// one at once.
    pub fn wait(&self, timeout: Duration) {
        let mut rung = self.rung.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !*rung {
            rung = self.changed.wait_timeout(rung, timeout).unwrap_or_else(|poisoned| poisoned.into_inner()).0;
        }
        *rung = false;
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    /// Rung as well, where somebody waits on more than this capture.
    bell: Option<Arc<Bell>>,
}

impl Shared {
    /// These are locked on the system's queue too, where a panic may not happen, so a lock
    /// somebody panicked under is used as it is. The state is plain data and never half-written.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn wait(&self, timeout: Duration) -> Wake {
        let mut state = self.lock();
        if state.frame.is_none() && state.ended.is_none() {
            state = self.changed.wait_timeout(state, timeout).unwrap_or_else(|poisoned| poisoned.into_inner()).0;
        }
        // An end is reported first: pictures from a capture that has ended are of no use.
        if let Some(ended) = state.ended.take() {
            state.frame = None;
            return Wake::Ended(ended);
        }
        match state.frame.take() {
            Some(frame) => Wake::Frame(frame),
            None => Wake::Quiet,
        }
    }
}

struct Ivars {
    shared: Arc<Shared>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `Receiver` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "LampodeskStreamReceiver"]
    #[ivars = Ivars]
    struct Receiver;

    unsafe impl NSObjectProtocol for Receiver {}

    unsafe impl SCStreamOutput for Receiver {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            let sample = (sample as *const CMSampleBuffer).cast::<c_void>();
            // The system also reports that nothing changed, or that the stream started; only a
            // complete frame carries a new picture.
            // SAFETY: the sample buffer is valid for this call, and an NSString is a CFString.
            let status = unsafe {
                let key = (SCStreamFrameInfoStatus as *const objc2_foundation::NSString).cast::<c_void>();
                lampodesk_vt::sample_number(sample, key)
            };
            if status != Some(SCFrameStatus::Complete.0 as i64) {
                return;
            }
            // SAFETY: as above.
            let picture = unsafe { PixelBuffer::from_sample_buffer(sample) };
            let Some(picture) = picture.filter(PixelBuffer::is_nv12) else {
                // A viewer would see nothing and the log would say nothing.
                if !UNUSABLE_FRAME_LOGGED.swap(true, Ordering::Relaxed) {
                    log::warn!("screen capture delivers pictures in a layout the encoder does not take; they are left out");
                }
                return;
            };
            let frame = Frame { picture, capture_us: lampodesk_core::clock::now_us() };
            let shared = &self.ivars().shared;
            let mut state = shared.lock();
            // A picture nobody came for is replaced, and goes back to the system once the lock
            // is let go of: releasing it is the system's work, not something to hold a lock over.
            let closed = state.closed;
            let unused = if closed {
                Some(frame)
            } else {
                shared.changed.notify_all();
                state.frame.replace(frame)
            };
            drop(state);
            drop(unused);
            if let (false, Some(bell)) = (closed, &shared.bell) {
                bell.ring();
            }
        }
    }

    unsafe impl SCStreamDelegate for Receiver {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            let ended = Ended {
                reason: describe(error),
                by_user: error.code() == SCStreamErrorCode::UserStopped.0,
            };
            let shared = &self.ivars().shared;
            let mut state = shared.lock();
            let closed = state.closed;
            if !closed {
                state.ended = Some(ended);
                shared.changed.notify_all();
            }
            drop(state);
            if let (false, Some(bell)) = (closed, &shared.bell) {
                bell.ring();
            }
        }
    }
);

impl Receiver {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars { shared });
        // SAFETY: NSObject's `init` takes no arguments and returns the object.
        unsafe { msg_send![super(this), init] }
    }
}

fn describe(error: &NSError) -> String {
    format!("{} (code {})", error.localizedDescription(), error.code())
}

/// Lets the system's answer about what can be shared reach the thread that waits for it. Sound
/// for this one object: it is a description the system hands out to be read, and it is used by
/// one thread after it was handed over.
struct Handed(Result<Retained<SCShareableContent>, String>);

unsafe impl Send for Handed {}

/// Whether the log has said that pictures arrive in a layout that cannot be used.
static UNUSABLE_FRAME_LOGGED: AtomicBool = AtomicBool::new(false);

/// A running capture of one display. Dropping it stops it.
pub struct Capture {
    stream: Retained<SCStream>,
    // The stream does not keep its delegate alive, and its queue only as long as it likes.
    _receiver: Retained<Receiver>,
    _queue: DispatchRetained<DispatchQueue>,
    shared: Arc<Shared>,
}

impl Capture {
    /// Starts capturing display `display_id` as pictures of `width` by `height` pixels, at most
    /// `fps` of them a second.
    pub fn start(display_id: u32, width: u32, height: u32, fps: u32, show_pointer: bool) -> Result<Self> {
        Self::start_with(display_id, width, height, fps, show_pointer, None)
    }

    /// The same, ringing `bell` whenever a picture arrives or the capture ends: for a thread
    /// that waits on several captures.
    pub fn start_with(
        display_id: u32,
        width: u32,
        height: u32,
        fps: u32,
        show_pointer: bool,
        bell: Option<Arc<Bell>>,
    ) -> Result<Self> {
        let display = shareable_display(display_id, ANSWER_TIMEOUT)?;
        let shared = Arc::new(Shared { bell, ..Default::default() });
        let receiver = Receiver::new(shared.clone());
        let queue = DispatchQueue::new("lampodesk.capture", None);

        // SAFETY: plain Objective-C calls with objects of the types they take, all alive for the
        // calls; the statics are constants of CoreGraphics.
        let stream = unsafe {
            let filter =
                SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &NSArray::<SCWindow>::new());

            let configuration = SCStreamConfiguration::new();
            configuration.setWidth(width as usize);
            configuration.setHeight(height as usize);
            // Without this a size other than the display's own would crop instead of scale.
            configuration.setScalesToFit(true);
            configuration.setMinimumFrameInterval(CMTime {
                value: 1,
                timescale: fps.max(1) as i32,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            });
            configuration.setPixelFormat(PIXEL_FORMAT_NV12_VIDEO_RANGE);
            configuration.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
            // A wide-gamut display is converted to what the viewer shows.
            configuration.setColorSpaceName(kCGColorSpaceSRGB);
            configuration.setShowsCursor(show_pointer);
            configuration.setQueueDepth(QUEUE_DEPTH);

            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &configuration,
                Some(ProtocolObject::from_ref(&*receiver)),
            );
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*receiver),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| anyhow!("the capture could not be given somewhere to deliver to: {}", describe(&e)))?;
            stream
        };

        // Made before it is started: whichever way this function is left from here, dropping it
        // asks the stream to stop. A start the system answers too late would otherwise leave a
        // capture running that nothing ever stops.
        let capture = Self { stream, _receiver: receiver, _queue: queue, shared };
        let (answer, answered) = mpsc::sync_channel::<Option<String>>(1);
        let completion = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: the system passes a valid error or null.
            let _ = answer.try_send(unsafe { error.as_ref() }.map(describe));
        });
        // SAFETY: the block is alive for the call, and the system copies it.
        unsafe { capture.stream.startCaptureWithCompletionHandler(Some(&completion)) };
        match answered.recv_timeout(ANSWER_TIMEOUT) {
            Ok(None) => {}
            Ok(Some(error)) => bail!("screen capture did not start: {error}"),
            Err(_) => bail!("screen capture did not start: the system did not answer"),
        }
        Ok(capture)
    }

    /// Waits for the next picture, for the capture to end, or for `timeout` to pass.
    pub fn wait(&self, timeout: Duration) -> Wake {
        self.shared.wait(timeout)
    }

    /// What has happened since it was last asked, without waiting.
    pub fn poll(&self) -> Wake {
        self.shared.wait(Duration::ZERO)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let unused = {
            let mut state = self.shared.lock();
            state.closed = true;
            state.frame.take()
        };
        drop(unused);
        // Waited for, so that a capture started right after this one does not overlap it.
        let (answer, answered) = mpsc::sync_channel::<()>(1);
        let completion = RcBlock::new(move |_error: *mut NSError| {
            let _ = answer.try_send(());
        });
        // SAFETY: as in `start`.
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&completion)) };
        if answered.recv_timeout(STOP_TIMEOUT).is_err() {
            log::warn!("the system did not confirm that screen capture stopped");
            // The stream may still be running and may still call the receiver on its queue.
            // Both are kept alive for good rather than freed under it: a few bytes, against a
            // call into freed memory. The receiver drops what arrives, since `closed` is set.
            std::mem::forget(self._receiver.clone());
            std::mem::forget(self._queue.clone());
            return;
        }
        // Stopped: the stream lets go of the receiver before it is freed.
        // SAFETY: the receiver was added for this type in `start` and is alive for the call.
        if let Err(e) =
            unsafe { self.stream.removeStreamOutput_type_error(ProtocolObject::from_ref(&*self._receiver), SCStreamOutputType::Screen) }
        {
            log::debug!("could not detach the capture's receiver: {}", describe(&e));
        }
    }
}

/// Asks the system what can be shared and picks the display out of the answer. This is the call
/// that fails when screen recording has not been allowed.
/// How long the capture service is waited for when it is only asked about a display.
const ASK_TIMEOUT: Duration = Duration::from_secs(2);

/// How many pixels display `display_id` has, as the capture service tells it: its size in
/// points times the pixels it has to a point.
///
/// For a display that was connected after this program first captured a screen. Of such a one
/// the window system tells this process where it sits and not its mode, and the mode is where
/// the pixels are otherwise read from. The capture service is asked each time and knows.
pub fn pixel_size(display_id: u32) -> Result<(u32, u32)> {
    let display = shareable_display(display_id, ASK_TIMEOUT)?;
    // SAFETY: plain Objective-C calls on objects of the types they take, alive for the calls.
    let (width, height, scale) = unsafe {
        let filter =
            SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &NSArray::<SCWindow>::new());
        // From macOS 14. Before that a point is taken for a pixel: the picture is then the
        // size of the desktop, and coarser than the display on a Retina one.
        let scale = if filter.respondsToSelector(objc2::sel!(pointPixelScale)) { filter.pointPixelScale() as f64 } else { 1.0 };
        (display.width() as f64, display.height() as f64, scale)
    };
    let scale = if scale.is_finite() && (0.5..=8.0).contains(&scale) { scale } else { 1.0 };
    let pixels = ((width * scale).round(), (height * scale).round());
    if !(1.0..=65_536.0).contains(&pixels.0) || !(1.0..=65_536.0).contains(&pixels.1) {
        bail!("display {display_id} is told as {width}x{height} points at {scale} pixels a point");
    }
    Ok((pixels.0 as u32, pixels.1 as u32))
}

fn shareable_display(display_id: u32, patience: Duration) -> Result<Retained<SCDisplay>> {
    let (answer, answered) = mpsc::sync_channel::<Handed>(1);
    let completion = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        // SAFETY: the system passes valid objects or null.
        let result = match unsafe { Retained::retain(content) } {
            Some(content) => Ok(content),
            None => Err(unsafe { error.as_ref() }.map(describe).unwrap_or_else(|| "no reason given".into())),
        };
        let _ = answer.try_send(Handed(result));
    });
    // SAFETY: the block is alive for the call, and the system copies it.
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&completion) };
    let content = answered
        .recv_timeout(patience)
        .map_err(|_| anyhow!("the system did not answer"))
        .and_then(|Handed(result)| result.map_err(|e| anyhow!(e)))
        .context("asking the system which screens can be shared")?;

    // SAFETY: reading properties of objects the system handed over.
    let displays = unsafe { content.displays() };
    displays
        .iter()
        .find(|display| unsafe { display.displayID() } == display_id)
        .ok_or_else(|| anyhow!("the system does not offer display {display_id} for sharing"))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use objc2::sel;

    use super::*;

    /// Defining the class checks each method against the protocol it is declared for, so a
    /// signature the system would call wrongly fails here and not in the middle of a session.
    #[test]
    fn the_receiver_is_what_the_system_expects_to_call() {
        let receiver = Receiver::new(Arc::new(Shared::default()));
        assert!(receiver.respondsToSelector(sel!(stream:didOutputSampleBuffer:ofType:)));
        assert!(receiver.respondsToSelector(sel!(stream:didStopWithError:)));
        let _: &ProtocolObject<dyn SCStreamOutput> = ProtocolObject::from_ref(&*receiver);
        let _: &ProtocolObject<dyn SCStreamDelegate> = ProtocolObject::from_ref(&*receiver);
    }

    #[test]
    fn waiting_ends_by_itself_and_reports_an_end_once() {
        let shared = Arc::new(Shared::default());
        let started = Instant::now();
        assert!(matches!(shared.wait(Duration::from_millis(30)), Wake::Quiet));
        assert!(started.elapsed() >= Duration::from_millis(25));

        // An end that arrives while somebody waits wakes them.
        let waker = shared.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            waker.lock().ended = Some(Ended { reason: "gone".into(), by_user: true });
            waker.changed.notify_all();
        });
        let started = Instant::now();
        match shared.wait(Duration::from_secs(10)) {
            Wake::Ended(ended) => assert!(ended.by_user && ended.reason == "gone"),
            _ => panic!("the end was not reported"),
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        thread.join().unwrap();
        assert!(matches!(shared.wait(Duration::from_millis(1)), Wake::Quiet));
    }

    /// The real thing, where this process is allowed it. Without the permission nothing is
    /// asked of the system here: asking is what makes it put its question on the screen.
    #[test]
    fn the_main_display_is_captured_where_that_is_allowed() {
        if !crate::permissions::screen_recording() {
            eprintln!("skipped: this process may not record the screen");
            return;
        }
        let Some(display) = super::super::displays().unwrap().first().copied() else { return };
        let (width, height) = super::super::capture_size(display.pixel_width, display.pixel_height);
        let capture = Capture::start(display.id, width, height, 60, true).unwrap();
        // The system delivers the screen as it is right after starting, changed or not.
        let deadline = Instant::now() + Duration::from_secs(5);
        let frame = loop {
            match capture.wait(Duration::from_millis(100)) {
                Wake::Frame(frame) => break frame,
                Wake::Ended(ended) => panic!("the capture ended: {}", ended.reason),
                Wake::Quiet => assert!(Instant::now() < deadline, "no picture arrived"),
            }
        };
        assert_eq!((frame.picture.width(), frame.picture.height()), (width, height));
        assert!(frame.picture.is_nv12());
    }
}
