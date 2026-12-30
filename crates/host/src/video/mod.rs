//! Screen capture and encoding.
//!
//! The pipeline runs on its own OS thread and stays entirely on the GPU where the platform allows
//! it: captured frame → colour conversion → hardware encoder, with no copy through system memory.
//! The rest of the host only sees [`VideoEvent`]s coming out and a [`VideoControl`] going in.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

pub(crate) mod displays;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub(crate) mod mac_stats;
// The rule the macOS host refines a still screen by. The Windows host has its own (`win::refine`):
// Quick Sync takes no quantizer while it runs.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod refine;
#[cfg(windows)]
mod win;
#[cfg(all(test, windows))]
pub(crate) use win::capture_timer_for_test;
// Exercise the portable send path alongside the viewer on non-Windows test builds.
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod stats;
#[cfg(any(windows, test))]
pub(crate) mod pacer;

/// One encoded access unit (Annex B), ready to be packetised.
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// Wall-clock time the frame was captured, microseconds since the Unix epoch.
    pub capture_us: u64,
    #[cfg(windows)]
    pub(crate) enqueued: Option<std::time::Instant>,
}

/// The host's pointer image, for the viewer to draw locally.
#[derive(Clone, PartialEq, Eq)]
pub struct CursorImage {
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    /// Straight-alpha RGBA. Empty when the pointer is hidden.
    pub rgba: Vec<u8>,
}

/// A capture that ended because the person at this machine ended it, as an error that says so.
/// No other display is opened in its place.
#[derive(Debug)]
pub(crate) struct Final(pub String);

impl std::fmt::Display for Final {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Final {}

pub enum VideoEvent {
    /// In the same FIFO as the pictures, immediately before the first one on a new display.
    /// With `all`, the picture is of every display, and `index` is the one shown before.
    DisplayChanged { index: usize, all: bool, capture_us: u64 },
    /// The stream geometry or encoder changed; the next frame is a keyframe.
    Config { width: u32, height: u32, fps: u32, encoder: String },
    Frame(EncodedFrame),
    Cursor(CursorImage),
}

/// Where the captured display sits on the virtual desktop, in the unit the system injects input
/// in: physical pixels on Windows, points on macOS. Input injection needs it to turn normalised
/// pointer coordinates into screen coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DisplayRect {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

/// Shared between the capture thread and the session that consumes its output.
pub struct VideoControl {
    #[cfg(target_os = "macos")]
    pub(crate) timing: std::sync::Mutex<mac_stats::SendWindow>,
    #[cfg(windows)]
    pub(crate) diagnostics: std::sync::OnceLock<stats::Stats>,
    stop: AtomicBool,
    /// One-based, or [`ALL_DISPLAYS`]. Interrupt only the current capture, leaving the
    /// session alive.
    next_display: AtomicUsize,
    /// Only armed while a new selection has a working display to fall back to.
    opening_until_us: AtomicU64,
    paused: AtomicBool,
    keyframe: AtomicBool,
    /// Target bitrate in bits per second; written by the congestion controller.
    pub target_bitrate: Arc<AtomicU64>,
    display_rect: std::sync::Mutex<DisplayRect>,
}

impl VideoControl {
    pub fn new(target_bitrate: Arc<AtomicU64>) -> Arc<Self> {
        Arc::new(Self {
            #[cfg(windows)]
            diagnostics: Default::default(),
            #[cfg(target_os = "macos")]
            timing: Default::default(),
            stop: AtomicBool::new(false),
            next_display: AtomicUsize::new(0),
            opening_until_us: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            keyframe: AtomicBool::new(false),
            target_bitrate,
            display_rect: std::sync::Mutex::new(DisplayRect::default()),
        })
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn stopped(&self) -> bool {
        let deadline = self.opening_until_us.load(Ordering::Relaxed);
        self.stop.load(Ordering::Relaxed)
            || self.next_display.load(Ordering::Acquire) != 0
            || (deadline != 0 && lampodesk_core::clock::now_us() >= deadline)
    }

    /// Stops looking at the screen and encoding without giving up the capture device or the
    /// encoder, so that carrying on later costs nothing. Used while nobody is watching.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
    }

    /// Carries on after [`VideoControl::pause`]. Whoever watches now has missed frames, so the
    /// first one sent is a keyframe.
    pub fn resume(&self) {
        self.request_keyframe();
        self.paused.store(false, Ordering::Relaxed);
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Asks for the next encoded frame to be a keyframe (viewer joined, or it lost data).
    pub fn request_keyframe(&self) {
        self.keyframe.store(true, Ordering::Relaxed);
    }

    pub(crate) fn take_keyframe_request(&self) -> bool {
        self.keyframe.swap(false, Ordering::Relaxed)
    }

    pub fn display_rect(&self) -> DisplayRect {
        *self.display_rect.lock().unwrap()
    }

    // Cleared while opening another display.
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    fn set_display_rect(&self, rect: DisplayRect) {
        *self.display_rect.lock().unwrap() = rect;
    }
}

/// What `next_display` holds when every display is asked for in one picture.
pub(crate) const ALL_DISPLAYS: usize = usize::MAX;

/// Whether the capture of this platform can put every display into one picture. On Windows that
/// depends on the machine: its displays have to be driven by one graphics adapter.
pub(crate) fn shows_all() -> bool {
    #[cfg(windows)]
    {
        win::shows_all()
    }
    #[cfg(not(windows))]
    {
        cfg!(target_os = "macos")
    }
}

#[derive(Debug, Clone)]
pub struct VideoSettings {
    pub fps: u32,
    /// Index into the list of attached displays; 0 is the primary display.
    pub display: usize,
    /// Every display in one picture, laid out as they stand on the desktop. `display` is then
    /// the one to go back to.
    pub all: bool,
    /// Encode at a constant frame rate even when nothing on screen changes. Only for measuring
    /// the pipeline; a real session sends nothing while the screen is static.
    pub constant_rate: bool,
}

/// Runs the capture/encode loop on the calling thread until `control.stop()` is called or an
/// unrecoverable error occurs. `sink` is invoked from this thread for every event; it must not
/// block for long, since the next frame waits behind it.
pub fn run(
    settings: VideoSettings,
    control: Arc<VideoControl>,
    sink: impl FnMut(VideoEvent),
) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        win::run(settings, control, sink)
    }
    #[cfg(target_os = "macos")]
    {
        mac::run(settings, control, sink)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (settings, control, sink);
        anyhow::bail!("screen capture is not implemented for this platform yet")
    }
}

/// How many times a second display `index` is refreshed: the most pictures a second a capture
/// of it gives. `None` where the system does not tell, or this platform does not ask yet.
pub fn refresh_hz(index: usize) -> Option<u32> {
    #[cfg(windows)]
    {
        win::refresh_hz(index)
    }
    #[cfg(target_os = "macos")]
    {
        mac::refresh_hz(index)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = index;
        None
    }
}

/// Where display `index` sits on the virtual desktop.
pub fn display_rect(index: usize) -> anyhow::Result<DisplayRect> {
    #[cfg(windows)]
    {
        win::display_rect(index)
    }
    #[cfg(target_os = "macos")]
    {
        mac::display_rect(index)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = index;
        anyhow::bail!("display enumeration is not implemented for this platform yet")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resuming_asks_for_a_keyframe() {
        let control = VideoControl::new(Arc::new(AtomicU64::new(1_000_000)));
        assert!(!control.paused());
        control.pause();
        assert!(control.paused());
        assert!(!control.take_keyframe_request(), "pausing alone asks for nothing");
        control.resume();
        assert!(!control.paused());
        assert!(control.take_keyframe_request(), "a viewer that was away needs a whole picture");
        assert!(!control.stopped());
    }
}
