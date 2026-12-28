//! Monitor selection belongs to one authenticated session. Reopen the platform capture
//! on its own thread, keeping the track, pacing, file transfers and statistics alive.
use super::{DisplayRect, VideoControl, VideoEvent, VideoSettings};
use lampodesk_proto::{DisplaySize, DisplayState, MAX_DISPLAYS};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A display as the session knows it: where it sits on the desktop, in the units input is
/// injected in, and how many pixels it has, which is what the viewer is told. The two differ
/// on macOS, where a Retina display's desktop is measured in points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Screen {
    pub rect: DisplayRect,
    pub pixels: (u32, u32),
}

impl From<DisplayRect> for Screen {
    /// A desktop measured in pixels: the size of the place is the size of the display.
    fn from(rect: DisplayRect) -> Self {
        Self { rect, pixels: (rect.width.max(0) as u32, rect.height.max(0) as u32) }
    }
}

/// The displays as they are now, the primary one first. Asked of the system once, so that
/// the list is of one moment.
fn layout() -> Vec<Screen> {
    #[cfg(windows)]
    let mut screens: Vec<Screen> = super::win::display_rects().unwrap_or_default().into_iter().map(Screen::from).collect();
    #[cfg(target_os = "macos")]
    let mut screens = super::mac::screens().unwrap_or_default();
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut screens: Vec<Screen> = Vec::new();
    screens.truncate(MAX_DISPLAYS);
    screens
}

pub(crate) struct Displays {
    active: usize,
    offered: Vec<Screen>,
    pending: Option<u32>,
    checked: Option<Instant>,
}

impl Displays {
    pub fn new(active: usize) -> Self {
        Self { active, offered: Vec::new(), pending: None, checked: None }
    }

    pub fn switching(&self) -> bool {
        self.pending.is_some()
    }

    fn state(&self, requested: u32, first_capture_us: u64) -> DisplayState {
        DisplayState {
            displays: self
                .offered
                .iter()
                .map(|screen| DisplaySize {
                    width: screen.pixels.0,
                    height: screen.pixels.1,
                    x: screen.rect.left,
                    y: screen.rect.top,
                })
                .collect(),
            active: self.active as u32 + 1,
            requested,
            first_capture_us,
        }
    }

    /// Recheck topology on selection so a stale list cannot silently select another output.
    /// Throttle expensive device enumeration even when a peer repeatedly asks for the list.
    pub fn request(&mut self, number: u32, control: &VideoControl) -> Option<DisplayState> {
        if self.switching() {
            return None;
        }
        let now = Instant::now();
        if number as usize > self.offered.len()
            || number as usize == self.active + 1
            || (number == 0 && self.checked.is_some_and(|t| now.duration_since(t) < Duration::from_secs(1)))
        {
            return Some(self.state(number, 0));
        }
        self.checked = Some(now);
        self.select(number, layout(), control)
    }

    fn select(&mut self, number: u32, screens: Vec<Screen>, control: &VideoControl) -> Option<DisplayState> {
        // A capture can follow its display when the system reorders them (macOS does, by the
        // display's ID). The number then goes with the display that is being shown.
        let shown = control.display_rect();
        if shown != DisplayRect::default() {
            if let Some(index) = screens.iter().position(|screen| screen.rect == shown) {
                self.active = index;
            }
        }
        let unchanged = self.offered == screens;
        // An output may disappear during recovery. Keep the last consistent list
        // until the capture thread tells us which screen replaced it.
        if self.active < screens.len() {
            self.offered = screens;
        }
        let Some(index) = (number as usize).checked_sub(1) else {
            return Some(self.state(0, 0));
        };
        if !unchanged || index == self.active || index >= self.offered.len() {
            return Some(self.state(number, 0));
        }
        self.pending = Some(number);
        control.next_display.store(number as usize, Ordering::Release);
        None
    }

    pub fn opened(&mut self, index: usize, capture_us: u64) -> DisplayState {
        self.active = index;
        let requested = self.pending.take().unwrap_or(0);
        let screens = layout();
        if index < screens.len() {
            self.offered = screens;
        }
        self.state(requested, capture_us)
    }
}

pub(crate) fn run(
    settings: VideoSettings,
    control: Arc<VideoControl>,
    sink: impl FnMut(VideoEvent),
) -> anyhow::Result<()> {
    drive(settings, control, sink, |mut settings, control, emit| {
        settings.fps = lampodesk_core::config::capture_fps(settings.fps, super::refresh_hz(settings.display));
        super::run(settings, control, emit)
    })
}

fn drive(
    mut settings: VideoSettings,
    control: Arc<VideoControl>,
    mut sink: impl FnMut(VideoEvent),
    mut capture: impl FnMut(VideoSettings, Arc<VideoControl>, &mut dyn FnMut(VideoEvent)) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut switching = false;
    let mut fallback = None;
    let initial = settings.display;
    loop {
        let result = capture(settings.clone(), control.clone(), &mut |event| {
            if control.stopped() {
                return;
            }
            if let VideoEvent::Frame(frame) = &event {
                if switching {
                    // Some hardware encoders omit the Media Foundation clean-point flag.
                    if !frame.keyframe && !lampodesk_core::h264::is_keyframe(&frame.data) {
                        control.request_keyframe();
                        return;
                    }
                    control.opening_until_us.store(0, Ordering::Relaxed);
                    sink(VideoEvent::DisplayChanged { index: settings.display, capture_us: frame.capture_us });
                    switching = false;
                    fallback = None;
                }
            }
            sink(event);
        });
        if control.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let next = control.next_display.swap(0, Ordering::AcqRel);
        let index = if next != 0 {
            fallback = Some(settings.display);
            // A display can open but never produce a picture. Interrupt that run as well.
            let deadline = lampodesk_core::clock::now_us().saturating_add(15_000_000);
            control.opening_until_us.store(deadline, Ordering::Relaxed);
            next - 1
        } else if result.as_ref().is_err_and(|e| e.downcast_ref::<super::Final>().is_some()) {
            // Ended on purpose at this machine. Another display is not tried: that would
            // undo what its user just did.
            control.opening_until_us.store(0, Ordering::Relaxed);
            return result;
        } else if let Some(previous) = fallback.take() {
            control.opening_until_us.store(0, Ordering::Relaxed);
            log::warn!("could not open display {}, resuming display {previous}", settings.display);
            previous
        } else if result.is_err() && settings.display != initial {
            log::warn!("lost display {}, returning to the original display", settings.display);
            initial
        } else {
            return result;
        };
        control.set_display_rect(DisplayRect::default());
        settings.display = index;
        control.request_keyframe();
        switching = true;
    }
}

#[cfg(test)]
mod tests;
