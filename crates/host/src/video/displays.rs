//! Monitor selection belongs to one authenticated session. Reopen the platform capture
//! on its own thread, keeping the track, pacing, file transfers and statistics alive.
use super::{DisplayRect, VideoControl, VideoEvent, VideoSettings, ALL_DISPLAYS};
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

/// Where one display goes in the picture of all of them, in the picture's pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tile {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Every display in one picture: the part of the desktop the picture covers, in the units
/// input is injected in, the picture's size, and where each display goes in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mosaic {
    pub rect: DisplayRect,
    pub width: u32,
    pub height: u32,
    /// One for each screen, in the order the screens were given in.
    pub tiles: Vec<Tile>,
}

/// Lays `screens` out in one picture as they stand on the desktop.
///
/// The picture has as many pixels to a unit of the desktop as the finest display has, so
/// that none is shown coarser than it is, unless that makes a picture longer than
/// `max_long_side` or of more than `max_pixels`: then all of it is scaled down in
/// proportion. Every edge is on an even pixel, which is what a 4:2:0 picture is put together
/// from, and two displays that touch on the desktop touch in the picture.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) fn mosaic(screens: &[Screen], max_long_side: u32, max_pixels: u64) -> Option<Mosaic> {
    if screens.is_empty() || screens.iter().any(|screen| screen.rect.width <= 0 || screen.rect.height <= 0) {
        return None;
    }
    let left = screens.iter().map(|s| s.rect.left as i64).min()?;
    let top = screens.iter().map(|s| s.rect.top as i64).min()?;
    let right = screens.iter().map(|s| s.rect.left as i64 + s.rect.width as i64).max()?;
    let bottom = screens.iter().map(|s| s.rect.top as i64 + s.rect.height as i64).max()?;
    let (across, down) = ((right - left) as f64, (bottom - top) as f64);
    let mut scale = screens
        .iter()
        .map(|s| (s.pixels.0 as f64 / s.rect.width as f64).max(s.pixels.1 as f64 / s.rect.height as f64))
        .fold(0.0, f64::max);
    if !(scale.is_finite() && scale > 0.0) {
        scale = 1.0;
    }
    let long = across.max(down) * scale;
    if long > max_long_side as f64 {
        scale *= max_long_side as f64 / long;
    }
    let pixels = across * down * scale * scale;
    if pixels > max_pixels as f64 {
        scale *= (max_pixels as f64 / pixels).sqrt();
    }
    // Down to an even pixel: an edge is never past the limits the scale was chosen for.
    let edge = |units: i64| ((units as f64 * scale).floor().max(0.0) as u32) & !1;
    let (width, height) = (edge(right - left), edge(bottom - top));
    let tiles: Vec<Tile> = screens
        .iter()
        .map(|s| {
            let (x, y) = (edge(s.rect.left as i64 - left), edge(s.rect.top as i64 - top));
            let across = edge(s.rect.left as i64 + s.rect.width as i64 - left).min(width);
            let down = edge(s.rect.top as i64 + s.rect.height as i64 - top).min(height);
            Tile { x, y, width: across.saturating_sub(x), height: down.saturating_sub(y) }
        })
        .collect();
    if width < 2 || height < 2 || tiles.iter().any(|tile| tile.width < 2 || tile.height < 2) {
        return None;
    }
    Some(Mosaic {
        rect: DisplayRect { left: left as i32, top: top as i32, width: (right - left) as i32, height: (bottom - top) as i32 },
        width,
        height,
        tiles,
    })
}

/// What a viewer asked to be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wanted {
    /// Nothing: the list of displays only.
    List,
    /// One display, by its number in the list, from 1.
    One(u32),
    All,
}

impl Wanted {
    fn number(self) -> u32 {
        match self {
            Self::One(number) => number,
            Self::List | Self::All => 0,
        }
    }
}

pub(crate) struct Displays {
    active: usize,
    /// The picture is of every display. `active` is then the one shown before.
    all: bool,
    offered: Vec<Screen>,
    pending: Option<Wanted>,
    checked: Option<Instant>,
}

impl Displays {
    pub fn new(active: usize) -> Self {
        Self { active, all: false, offered: Vec::new(), pending: None, checked: None }
    }

    pub fn switching(&self) -> bool {
        self.pending.is_some()
    }

    fn state(&self, requested: Wanted, first_capture_us: u64) -> DisplayState {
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
            requested: requested.number(),
            first_capture_us,
            all: self.all,
            all_offered: super::shows_all() && self.offered.len() > 1,
            all_requested: requested == Wanted::All,
        }
    }

    /// Recheck topology on selection so a stale list cannot silently select another output.
    /// Throttle expensive device enumeration even when a peer repeatedly asks for the list.
    /// `all` asks for every display in one picture; the number is then not looked at.
    pub fn request(&mut self, number: u32, all: bool, control: &VideoControl) -> Option<DisplayState> {
        if self.switching() {
            return None;
        }
        let wanted = match (all, number) {
            (true, _) => Wanted::All,
            (false, 0) => Wanted::List,
            (false, number) => Wanted::One(number),
        };
        let now = Instant::now();
        let settled = match wanted {
            Wanted::List => self.checked.is_some_and(|t| now.duration_since(t) < Duration::from_secs(1)),
            Wanted::One(number) => number as usize > self.offered.len() || (!self.all && number as usize == self.active + 1),
            Wanted::All => self.all || !super::shows_all(),
        };
        if settled {
            return Some(self.state(wanted, 0));
        }
        self.checked = Some(now);
        self.select(wanted, layout(), control)
    }

    fn select(&mut self, wanted: Wanted, screens: Vec<Screen>, control: &VideoControl) -> Option<DisplayState> {
        // A capture can follow its display when the system reorders them (macOS does, by the
        // display's ID). The number then goes with the display that is being shown. A picture
        // of every display is of no one of them.
        let shown = control.display_rect();
        if shown != DisplayRect::default() && !self.all {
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
        let next = match wanted {
            Wanted::List => return Some(self.state(wanted, 0)),
            Wanted::One(number) => {
                let index = number as usize - 1;
                if !unchanged || (!self.all && index == self.active) || index >= self.offered.len() {
                    return Some(self.state(wanted, 0));
                }
                number as usize
            }
            Wanted::All => {
                if !unchanged || self.all || self.offered.len() < 2 {
                    return Some(self.state(wanted, 0));
                }
                ALL_DISPLAYS
            }
        };
        self.pending = Some(wanted);
        control.next_display.store(next, Ordering::Release);
        None
    }

    /// The capture thread has a picture from what it opened: display `index`, or with `all`
    /// every display, `index` then being the one it showed before.
    pub fn opened(&mut self, index: usize, all: bool, capture_us: u64) -> DisplayState {
        self.shown(index, all, capture_us, layout())
    }

    fn shown(&mut self, index: usize, all: bool, capture_us: u64, screens: Vec<Screen>) -> DisplayState {
        self.active = index;
        self.all = all;
        let requested = self.pending.take().unwrap_or(Wanted::List);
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
        // A picture of every display is paced by the main one.
        let paced_by = if settings.all { 0 } else { settings.display };
        settings.fps = lampodesk_core::config::capture_fps(settings.fps, super::refresh_hz(paced_by));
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
    let name = |settings: &VideoSettings| {
        if settings.all { "every display".to_string() } else { format!("display {}", settings.display) }
    };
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
                    sink(VideoEvent::DisplayChanged { index: settings.display, all: settings.all, capture_us: frame.capture_us });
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
        if next != 0 {
            fallback = Some((settings.display, settings.all));
            // A display can open but never produce a picture. Interrupt that run as well.
            let deadline = lampodesk_core::clock::now_us().saturating_add(15_000_000);
            control.opening_until_us.store(deadline, Ordering::Relaxed);
            // Every display leaves the one shown where it is: that is the one to go back to.
            settings.all = next == ALL_DISPLAYS;
            if !settings.all {
                settings.display = next - 1;
            }
        } else if result.as_ref().is_err_and(|e| e.downcast_ref::<super::Final>().is_some()) {
            // Ended on purpose at this machine. Another display is not tried: that would
            // undo what its user just did.
            control.opening_until_us.store(0, Ordering::Relaxed);
            return result;
        } else if let Some((display, all)) = fallback.take() {
            control.opening_until_us.store(0, Ordering::Relaxed);
            let failed = name(&settings);
            (settings.display, settings.all) = (display, all);
            log::warn!("could not open {failed}, resuming {}", name(&settings));
        } else if result.is_err() && settings.all {
            log::warn!("lost the picture of every display, returning to display {}", settings.display);
            settings.all = false;
        } else if result.is_err() && settings.display != initial {
            log::warn!("lost display {}, returning to the original display", settings.display);
            settings.display = initial;
        } else {
            return result;
        }
        control.set_display_rect(DisplayRect::default());
        control.request_keyframe();
        switching = true;
    }
}

#[cfg(test)]
mod tests;
