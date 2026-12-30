//! The macOS capture/encode loop.
//!
//! ScreenCaptureKit hands over pictures of the screen that are already on the GPU in the layout
//! the encoder takes, and VideoToolbox encodes them there: no picture passes through system
//! memory on the way. The picture of every display at once is the exception: see [`all`].

mod all;
mod capture;
mod cursor;

use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use lampodesk_core::config::USUAL_FPS;
use lampodesk_vt::Encoder;
use objc2::rc::autoreleasepool;

use self::all::All;
use self::capture::{Capture, Frame, Wake};
use self::cursor::Pointer;
use super::refine::Refine;
use super::{DisplayRect, EncodedFrame, VideoControl, VideoEvent, VideoSettings};

/// The hardware H.264 encoder takes pictures up to about this size. A larger display (5K, 6K) is
/// captured scaled down to it.
const MAX_LONG_SIDE: u32 = 3840;
/// And up to about this many pixels, which matters for a picture of several displays: as many
/// as the largest single display the encoder is given.
const MAX_PIXELS: u64 = 3840 * 2160;
/// How long the loop sleeps when nothing arrives. A request for a keyframe or to stop is noticed
/// within this time; a new picture wakes the loop at once.
const IDLE_WAIT: Duration = Duration::from_millis(16);
/// The same while nobody is watching.
const PAUSE_WAIT: Duration = Duration::from_millis(20);
/// Bitrate changes smaller than this fraction are not worth reprogramming the encoder for.
const BITRATE_STEP: f64 = 0.08;
const BITRATE_MIN_INTERVAL: Duration = Duration::from_millis(250);
/// How often the display is looked at for a change of resolution or position. The capture goes
/// on through such a change with the size it was started with, so nothing else would tell.
const GEOMETRY_CHECK: Duration = Duration::from_secs(1);
/// How often the pointer's shape is looked at. A change shows at the viewer this much late at
/// most; the pointer's movement does not wait for it.
const POINTER_CHECK: Duration = Duration::from_millis(33);
/// The least time between two keyframes that were asked for.
const KEYFRAME_MIN_INTERVAL: Duration = Duration::from_millis(250);
/// A capture that has to be started again and again without ever giving a picture is not going
/// to: after this many starts in a row the session is told, rather than the machine kept busy
/// stopping and starting captures and encoders for as long as the viewer stays.
const MAX_FRUITLESS_STARTS: u32 = 8;
/// The wait before the second start in a row, doubled for each one after it up to the maximum.
const RESTART_DELAY: Duration = Duration::from_millis(100);
const RESTART_DELAY_MAX: Duration = Duration::from_secs(2);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGGetActiveDisplayList(max_displays: u32, active_displays: *mut u32, display_count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
    fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: *mut c_void) -> usize;
    fn CGDisplayModeGetRefreshRate(mode: *mut c_void) -> f64;
    fn CGDisplayModeRelease(mode: *mut c_void);
}

/// A display as the window system describes it. Needs no permission to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Display {
    id: u32,
    /// Where it sits on the desktop, in points: the unit input is injected in.
    rect: DisplayRect,
    /// How many pixels it really has. On a Retina display that is twice the points or more.
    pixel_width: u32,
    pixel_height: u32,
}

/// The displays the desktop is drawn on, the main one first.
fn displays() -> Result<Vec<Display>> {
    const MOST: usize = 32;
    let mut ids = [0u32; MOST];
    let mut count = 0u32;
    // SAFETY: the buffer holds `MOST` IDs and the system is told so.
    let error = unsafe { CGGetActiveDisplayList(MOST as u32, ids.as_mut_ptr(), &mut count) };
    if error != 0 {
        bail!("the displays could not be listed (CGError {error})");
    }
    let mut displays = Vec::new();
    for &id in &ids[..(count as usize).min(MOST)] {
        // SAFETY: `id` came from the system; a display that went away since yields no mode.
        let (bounds, pixels) = unsafe {
            let mode = CGDisplayCopyDisplayMode(id);
            let pixels = if mode.is_null() {
                None
            } else {
                let pixels = (CGDisplayModeGetPixelWidth(mode), CGDisplayModeGetPixelHeight(mode));
                CGDisplayModeRelease(mode);
                Some(pixels)
            };
            (CGDisplayBounds(id), pixels)
        };
        let rect = DisplayRect {
            left: bounds.origin.x.round() as i32,
            top: bounds.origin.y.round() as i32,
            width: bounds.size.width.round() as i32,
            height: bounds.size.height.round() as i32,
        };
        if rect.width <= 0 || rect.height <= 0 {
            continue;
        }
        // A display that has no mode is one that is going away, or one that was connected
        // after this program first captured a screen: see [`late_pixels`].
        let Some(pixels) = pixels.or_else(|| late_pixels(id, rect)) else { continue };
        if pixels.0 == 0 || pixels.1 == 0 {
            continue;
        }
        displays.push(Display { id, rect, pixel_width: pixels.0 as u32, pixel_height: pixels.1 as u32 });
    }
    Ok(displays)
}

/// The pixels of a display the window system tells no mode of.
///
/// Once a program has captured a screen, macOS tells it of a display connected later where it
/// sits and that it is there, and nothing of its mode: not then and not after. (Measured on
/// macOS 26 with a display added while a capture was running; a program started afterwards is
/// told the mode at once.) A host that left such a display out would never offer a monitor
/// plugged in while it runs. The capture service does know it, and is asked.
///
/// That is a question to another process, where the rest of this is not, and this is called
/// every second while such a display is shared. The answer is kept for as long as the display
/// stays where it is.
fn late_pixels(id: u32, rect: DisplayRect) -> Option<(usize, usize)> {
    static KNOWN: std::sync::Mutex<Vec<(u32, DisplayRect, (u32, u32))>> = std::sync::Mutex::new(Vec::new());
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, _, pixels)) = known.iter().find(|(known_id, known_rect, _)| *known_id == id && *known_rect == rect) {
        return Some((pixels.0 as usize, pixels.1 as usize));
    }
    known.retain(|(known_id, _, _)| *known_id != id);
    match capture::pixel_size(id) {
        Ok(pixels) => {
            log::info!(
                "display {id} was connected while this program ran: {}x{} points, {}x{} pixels by the capture service",
                rect.width,
                rect.height,
                pixels.0,
                pixels.1
            );
            // A handful at most: one for each display connected since the start.
            if known.len() >= 32 {
                known.remove(0);
            }
            known.push((id, rect, pixels));
            Some((pixels.0 as usize, pixels.1 as usize))
        }
        Err(e) => {
            log::debug!("display {id} has no mode and the capture service does not tell its size: {e:#}");
            None
        }
    }
}

#[derive(Clone, Copy)]
enum DisplaySelection {
    Index(usize),
    Id(u32),
    /// Every display, in one picture.
    All,
}

impl DisplaySelection {
    fn current(self) -> Result<Display> {
        self.resolve(&displays()?)
    }

    fn resolve(self, displays: &[Display]) -> Result<Display> {
        match self {
            Self::Index(index) => displays.get(index).copied()
                .ok_or_else(|| anyhow!("display {index} does not exist ({} attached)", displays.len())),
            Self::Id(id) => displays.iter().copied().find(|display| display.id == id)
                .ok_or_else(|| anyhow!("the shared display {id} is no longer attached")),
            Self::All => Err(anyhow!("every display is not one display")),
        }
    }
}

/// Every display at once: where each sits, in points, and how many pixels it has. One call to
/// the system, so that the list is of one moment and its order is the one a selection by number
/// is resolved against.
pub(super) fn screens() -> Result<Vec<super::displays::Screen>> {
    Ok(displays()?
        .into_iter()
        .map(|display| super::displays::Screen { rect: display.rect, pixels: (display.pixel_width, display.pixel_height) })
        .collect())
}

pub fn display_rect(index: usize) -> Result<DisplayRect> {
    Ok(DisplaySelection::Index(index).current()?.rect)
}

/// How many times a second display `index` is refreshed in the mode it is in. `None` when the
/// display is not there or its mode does not tell: some panels answer zero.
pub fn refresh_hz(index: usize) -> Option<u32> {
    let display = DisplaySelection::Index(index).current().ok()?;
    // SAFETY: the ID came from the system; a display that went away since yields no mode.
    let rate = unsafe {
        let mode = CGDisplayCopyDisplayMode(display.id);
        if mode.is_null() {
            return None;
        }
        let rate = CGDisplayModeGetRefreshRate(mode);
        CGDisplayModeRelease(mode);
        rate
    };
    whole_hz(rate)
}

/// A refresh rate as a whole number: 59.94 is 60. `None` for one that says nothing.
fn whole_hz(rate: f64) -> Option<u32> {
    (rate.is_finite() && rate >= 1.0 && rate <= 1000.0).then(|| rate.round() as u32)
}

/// Whether an encoder that failed is to be opened at the usual rate next: when it was opened for
/// more and never gave a picture. One that worked and then failed did not fail over its rate.
fn lowers_the_rate(fps: u32, encoded: bool) -> bool {
    fps > USUAL_FPS && !encoded
}

/// Opens an encoder for `fps` pictures a second. One that refuses more than the usual rate is
/// opened at the usual rate instead: a session with fewer pictures is better than none, and the
/// machine may be one nobody is sitting at to change the setting back.
fn open_encoder(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<(Encoder, u32)> {
    match Encoder::new(width, height, fps, bitrate) {
        Ok(encoder) => Ok((encoder, fps)),
        Err(e) if fps > USUAL_FPS => {
            log::warn!("the encoder does not take {width}x{height} at {fps} pictures a second ({e:#}); using {USUAL_FPS}");
            Ok((Encoder::new(width, height, USUAL_FPS, bitrate)?, USUAL_FPS))
        }
        Err(e) => Err(e),
    }
}

/// The size a display of `width` by `height` pixels is captured at: its own, made even for the
/// encoder, or scaled down in proportion when it is larger than the encoder takes.
fn capture_size(width: u32, height: u32) -> (u32, u32) {
    let long = width.max(height).max(1) as u64;
    let scale = |side: u32| {
        let scaled = if long > MAX_LONG_SIDE as u64 {
            (side as u64 * MAX_LONG_SIDE as u64 + long / 2) / long
        } else {
            side as u64
        };
        ((scaled as u32) & !1).max(2)
    };
    (scale(width), scale(height))
}

/// How many pixels a picture `picture_width` wide has to the point of a display `point_width`
/// points wide. One where the display's width is not known.
fn pixels_per_point(picture_width: u32, point_width: i32) -> f64 {
    if point_width > 0 && picture_width > 0 {
        picture_width as f64 / point_width as f64
    } else {
        1.0
    }
}

/// Where the pictures come from: one display, or every display put together.
enum Source {
    One(Capture),
    All(All),
}

impl Source {
    fn wait(&mut self, timeout: Duration) -> Wake {
        match self {
            Self::One(capture) => capture.wait(timeout),
            Self::All(all) => all.wait(timeout),
        }
    }
}

/// What is in the picture, as it was when the capture started.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Shown {
    One(Display),
    /// Every display there was, in the system's order.
    All(Vec<Display>),
}

impl Shown {
    /// Whether the system describes it differently now: another size or place, or with every
    /// display another display more or less.
    fn changed(&self) -> bool {
        match self {
            Self::One(display) => DisplaySelection::Id(display.id).current().ok().as_ref() != Some(display),
            Self::All(members) => displays().ok().as_ref() != Some(members),
        }
    }

    /// What a capture that replaces this one is opened on.
    fn selection(&self) -> DisplaySelection {
        match self {
            Self::One(display) => DisplaySelection::Id(display.id),
            Self::All(_) => DisplaySelection::All,
        }
    }
}

/// Everything that depends on the display and its mode. Rebuilt when either changes or the
/// capture is lost.
struct Stage {
    // The capture is declared, and so dropped, first: once it has stopped, no picture is on its
    // way to an encoder that is being closed.
    capture: Source,
    encoder: Encoder,
    shown: Shown,
    /// The part of the desktop the picture is of, in points.
    rect: DisplayRect,
    width: u32,
    height: u32,
    /// Pictures a second the capture and the encoder were opened for: what was asked, or the
    /// usual rate where the encoder refused more.
    fps: u32,
    /// The encoder has given a picture since it was opened.
    encoded: bool,
}

impl Stage {
    fn new(
        display: Display,
        settings: &VideoSettings,
        fps: u32,
        control: &VideoControl,
        bitrate: u32,
        pointer_in_picture: bool,
    ) -> Result<Self> {
        let (width, height) = capture_size(display.pixel_width, display.pixel_height);
        let (encoder, fps) = open_encoder(width, height, fps, bitrate)?;
        let capture = Capture::start(display.id, width, height, fps, pointer_in_picture)?;
        control.set_display_rect(display.rect);
        log::info!(
            "capturing display {} ({}x{} pixels as {width}x{height}) at {fps} pictures a second, encoding with {}",
            settings.display,
            display.pixel_width,
            display.pixel_height,
            encoder.name()
        );
        Ok(Self {
            capture: Source::One(capture),
            encoder,
            rect: display.rect,
            shown: Shown::One(display),
            width,
            height,
            fps,
            encoded: false,
        })
    }

    /// The same for every display in one picture, laid out as they stand on the desktop.
    fn all(displays: Vec<Display>, fps: u32, control: &VideoControl, bitrate: u32, pointer_in_picture: bool) -> Result<Self> {
        let screens: Vec<super::displays::Screen> = displays
            .iter()
            .map(|display| super::displays::Screen { rect: display.rect, pixels: (display.pixel_width, display.pixel_height) })
            .collect();
        let layout = super::displays::mosaic(&screens, MAX_LONG_SIDE, MAX_PIXELS)
            .context("the displays cannot be laid out in one picture")?;
        let (encoder, fps) = open_encoder(layout.width, layout.height, fps, bitrate)?;
        let ids: Vec<u32> = displays.iter().map(|display| display.id).collect();
        let capture = All::start(&ids, &layout.tiles, layout.width, layout.height, fps, pointer_in_picture)?;
        control.set_display_rect(layout.rect);
        log::info!(
            "capturing {} displays ({}x{} points of desktop as {}x{}) at {fps} pictures a second, encoding with {}",
            displays.len(),
            layout.rect.width,
            layout.rect.height,
            layout.width,
            layout.height,
            encoder.name()
        );
        Ok(Self {
            capture: Source::All(capture),
            encoder,
            shown: Shown::All(displays),
            rect: layout.rect,
            width: layout.width,
            height: layout.height,
            fps,
            encoded: false,
        })
    }

    /// How many pixels of the picture one point of the display takes: the scale the pointer's
    /// image is drawn at, so it is measured as the picture is.
    fn pixels_per_point(&self) -> f64 {
        pixels_per_point(self.width, self.rect.width)
    }

    /// The least time between two pictures.
    fn frame_interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / self.fps.max(1) as f64)
    }

    fn config(&self) -> VideoEvent {
        VideoEvent::Config {
            width: self.width,
            height: self.height,
            fps: self.fps,
            encoder: self.encoder.name().to_string(),
        }
    }
}

pub fn run(settings: VideoSettings, control: Arc<VideoControl>, mut sink: impl FnMut(VideoEvent)) -> Result<()> {
    // Only looked at here. Whoever starts sharing has asked the system to put the question; a
    // viewer connecting is not the moment for the system's window to come up.
    if !crate::permissions::screen_recording() {
        bail!(crate::permissions::SCREEN_RECORDING_HELP);
    }
    // This thread has no autorelease pool of its own, and lives as long as the session. What
    // the system's frameworks hand out on it (starting and stopping a capture, asking about
    // displays, reading the pointer) would stay until the thread ends. Each pass of the loop
    // gets a pool, and so do the start and the end.
    let mut pipeline = autoreleasepool(|_| Pipeline::start(&settings, &control, &mut sink))?;
    let result = loop {
        if control.stopped() {
            break Ok(());
        }
        if let Err(e) = autoreleasepool(|_| pipeline.step(&mut sink)) {
            break Err(e);
        }
    };
    autoreleasepool(|_| drop(pipeline));
    result
}

/// The loop's state between passes.
struct Pipeline<'a> {
    settings: &'a VideoSettings,
    control: &'a VideoControl,
    frame_interval: Duration,
    /// Pictures a second the next capture and encoder are opened for: what the session asked,
    /// until an encoder turned out not to take that many.
    fps: u32,
    /// Always there between passes; taken out only while one capture is replaced by another.
    stage: Option<Stage>,
    /// `None` where the system does not tell the pointer's shape.
    pointer: Option<Pointer>,
    /// The newest picture of the screen. Kept after it was encoded: a keyframe of a screen that
    /// stands still is made from it, since no new picture arrives then.
    newest: Option<Frame>,
    /// `newest` has not reached the viewer yet.
    dirty: bool,
    /// When the screen last changed.
    last_change: Instant,
    /// The passes that bring a screen that stands still to full quality.
    refine: Refine,
    /// The encoder is kept from making its pictures finer than a quantizer, for the first one
    /// of a screen that moves again: see [`Refine::ease`].
    floored: bool,
    force_keyframe: bool,
    last_feed: Instant,
    last_keyframe_asked: Option<Instant>,
    last_bitrate_change: Instant,
    last_geometry_check: Instant,
    last_pointer_check: Instant,
    /// Captures started in a row without one picture having been encoded in between.
    fruitless_starts: u32,
}

impl<'a> Pipeline<'a> {
    fn start(settings: &'a VideoSettings, control: &'a VideoControl, sink: &mut impl FnMut(VideoEvent)) -> Result<Self> {
        // The pointer's shape goes to the viewer on its own, and the viewer draws it. Where the
        // system does not tell the shape, the pointer is part of the picture instead: a viewer
        // without either would have nothing to aim with.
        let pointer = Pointer::new();
        if pointer.is_none() {
            log::info!("the pointer's shape cannot be read here; it is drawn into the picture");
        }
        let stage = build_stage(
            if settings.all { DisplaySelection::All } else { DisplaySelection::Index(settings.display) },
            settings,
            settings.fps,
            control,
            wanted_bitrate(control),
            pointer.is_none(),
        )?;
        sink(stage.config());
        let now = Instant::now();
        Ok(Self {
            settings,
            control,
            frame_interval: stage.frame_interval(),
            fps: stage.fps,
            stage: Some(stage),
            pointer,
            newest: None,
            dirty: false,
            last_change: now,
            refine: Refine::idle(),
            floored: false,
            force_keyframe: true,
            last_feed: now,
            last_keyframe_asked: None,
            last_bitrate_change: now,
            last_geometry_check: now,
            last_pointer_check: now - POINTER_CHECK,
            fruitless_starts: 0,
        })
    }

    /// One pass: waits a moment for a picture, and encodes what is due.
    fn step(&mut self, sink: &mut impl FnMut(VideoEvent)) -> Result<()> {
        let paused = self.control.paused();
        let stage = self.stage.as_mut().context("the capture is gone")?;

        let mut wait = if paused { PAUSE_WAIT } else { IDLE_WAIT };
        if self.settings.constant_rate && !paused && self.newest.is_some() {
            // Up in time for the next picture that is owed, not up to a whole wait late.
            wait = wait.min(self.frame_interval.saturating_sub(self.last_feed.elapsed())).max(Duration::from_micros(200));
        }
        let since_feed = self.last_feed.elapsed();
        if let (false, Some(until)) = (paused, self.refine.wait(self.last_change.elapsed(), since_feed)) {
            // And in time for the next pass over a still screen.
            wait = wait.min(until_a_pass(until, self.frame_interval, since_feed)).max(Duration::from_micros(200));
        }
        let mut restart = None;
        let mut fresh = false;
        match stage.capture.wait(wait) {
            Wake::Frame(frame) => {
                self.newest = Some(frame);
                self.dirty = true;
                fresh = true;
                // What was being refined is gone; this picture is owed its passes when the
                // screen stands still again.
                self.last_change = Instant::now();
                self.refine.screen_changed();
            }
            Wake::Quiet => {}
            Wake::Ended(ended) if ended.by_user => {
                // Final: whoever stopped it meant the sharing, not this one display of it.
                return Err(super::Final(format!("sharing the screen was stopped at this Mac: {}", ended.reason)).into());
            }
            Wake::Ended(ended) => restart = Some(format!("screen capture ended ({})", ended.reason)),
        }

        if restart.is_none() && self.last_geometry_check.elapsed() >= GEOMETRY_CHECK {
            self.last_geometry_check = Instant::now();
            // A display that is gone for the moment (lid closed, cable pulled) is for the restart
            // to wait out or give up on.
            if stage.shown.changed() {
                restart = Some("the display changed".into());
            }
        }
        // A picture of another size than the encoder was opened for means the same thing.
        if let (None, Some(frame)) = (&restart, &self.newest) {
            let size = (frame.picture.width(), frame.picture.height());
            if size != (stage.width, stage.height) {
                restart = Some(format!("pictures arrive as {}x{}, not {}x{}", size.0, size.1, stage.width, stage.height));
            }
        }
        if let Some(why) = restart {
            return self.restart(&why, sink);
        }

        // Nobody is watching: the capture and the encoder are kept, and nothing is encoded. The
        // newest picture is still taken above, so that carrying on starts from the screen as it
        // is then.
        if paused {
            // A viewer that returns needs a new decoding point even if it missed
            // only part of the usual interval between keyframe requests.
            self.last_keyframe_asked = None;
            self.refine.stop();
            let_go(&mut self.refine, &mut stage.encoder);
            return Ok(());
        }

        if self.last_pointer_check.elapsed() >= POINTER_CHECK {
            self.last_pointer_check = Instant::now();
            let scale = stage.pixels_per_point();
            if let Some(image) = self.pointer.as_mut().and_then(|pointer| pointer.changed(scale)) {
                sink(VideoEvent::Cursor(image));
            }
        }

        if self.control.take_keyframe_request() {
            self.force_keyframe = true;
        }

        let target = wanted_bitrate(self.control);
        let current = stage.encoder.bitrate();
        if (target as f64 - current as f64).abs() > current as f64 * BITRATE_STEP
            && self.last_bitrate_change.elapsed() >= BITRATE_MIN_INTERVAL
        {
            stage.encoder.set_bitrate(target);
            self.last_bitrate_change = Instant::now();
        }

        let Some(frame) = self.newest.as_mut() else { return Ok(()) };
        let since_feed = self.last_feed.elapsed();
        // A keyframe is a whole picture and a burst of data. Whoever asks for them faster than
        // this (a viewer that keeps asking, a queue that keeps overflowing) gets them at this pace.
        let keyframe = self.force_keyframe && self.last_keyframe_asked.is_none_or(|at| at.elapsed() >= KEYFRAME_MIN_INTERVAL);
        // For measuring only: the same picture again, as if the screen had changed.
        let synthetic = self.settings.constant_rate && !self.dirty;
        // The screen stands still: the picture the viewer has is made finer, a pass at a time.
        let pass = (!self.dirty && !keyframe && !synthetic)
            .then(|| self.refine.due(self.last_change.elapsed(), since_feed))
            .flatten();
        if !self.dirty && !keyframe && !synthetic && pass.is_none() {
            return Ok(());
        }
        // A picture that did not arrive just now is not given to the encoder again sooner than
        // one frame after the last: the system paces new pictures, and nothing else would pace
        // these.
        if !fresh && since_feed < self.frame_interval {
            return Ok(());
        }
        if !self.dirty {
            // An old picture sent now shows the screen as it is now.
            frame.capture_us = lampodesk_core::clock::now_us();
        }
        match pass {
            // Held to a quantizer for this pass. An encoder that does not take one makes of
            // the pass what it will, which is little, and the passes run out.
            Some(quantizer) => {
                if stage.encoder.set_max_qp(Some(quantizer)) {
                    self.refine.held();
                }
            }
            // A picture of a screen that changed, or a keyframe: as coarse as the rate asks,
            // and the first after a pass no finer than the passes began at.
            None => {
                if let_go(&mut self.refine, &mut stage.encoder) && !self.floored {
                    if let Some(quantizer) = self.refine.ease() {
                        self.floored = stage.encoder.set_floor(Some(quantizer));
                        // An encoder that takes no floor is not asked for every picture.
                        if !self.floored {
                            self.refine.eased();
                        }
                    }
                }
            }
        }
        // Counted from before the encoder's work, so that the pace does not depend on how long
        // that takes.
        self.last_feed = Instant::now();
        if keyframe {
            self.last_keyframe_asked = Some(self.last_feed);
            // A keyframe is the whole picture again at the rate's quality: its passes start over.
            self.last_change = self.last_feed;
            self.refine.screen_changed();
        }

        match stage.encoder.encode(&frame.picture, frame.capture_us, keyframe) {
            Ok(Some(encoded)) => {
                stage.encoded = true;
                self.dirty = false;
                self.fruitless_starts = 0;
                if let Some(quantizer) = pass {
                    log::debug!("a still screen, held to quantizer {quantizer}: {} bytes", encoded.data.len());
                    self.refine.passed(Some(encoded.data.len()), stage.encoder.bitrate());
                    if self.refine.finished() {
                        let_go(&mut self.refine, &mut stage.encoder);
                    }
                } else if self.floored && stage.encoder.set_floor(None) {
                    // The one picture has been made; from here the encoder chooses again.
                    self.floored = false;
                    self.refine.eased();
                }
                if encoded.keyframe {
                    self.force_keyframe = false;
                }
                sink(VideoEvent::Frame(EncodedFrame {
                    data: encoded.data,
                    keyframe: encoded.keyframe,
                    capture_us: encoded.timestamp_us,
                }));
                Ok(())
            }
            // The encoder left this picture out to keep to its rate. It is still the newest and
            // still not shown, and a screen that now stands still sends no other: it is given
            // again a frame later. A keyframe that was owed is still owed.
            Ok(None) => {
                log::debug!("the encoder left a frame out");
                if pass.is_some() {
                    self.refine.passed(None, stage.encoder.bitrate());
                }
                Ok(())
            }
            // An encoder can stop working while the machine carries on (after sleep, or when the
            // system's encoder service restarts). A new one may well work.
            Err(e) => {
                // An encoder can be opened for more pictures a second than it then takes: at a
                // large size the hardware refuses the first picture. Trying again at the same
                // rate would end the session after a few starts, so the next start is at the
                // usual rate, for as long as this session lasts.
                if lowers_the_rate(stage.fps, stage.encoded) {
                    log::warn!(
                        "the encoder does not take {}x{} at {} pictures a second; using {USUAL_FPS}",
                        stage.width,
                        stage.height,
                        stage.fps
                    );
                    self.fps = USUAL_FPS;
                }
                self.restart(&format!("the encoder failed: {e:#}"), sink)
            }
        }
    }

    /// Stops the capture and the encoder and starts new ones.
    fn restart(&mut self, why: &str, sink: &mut impl FnMut(VideoEvent)) -> Result<()> {
        self.fruitless_starts += 1;
        if self.fruitless_starts > MAX_FRUITLESS_STARTS {
            bail!("screen capture was started {MAX_FRUITLESS_STARTS} times without giving a picture; the last time: {why}");
        }
        log::info!("{why}; starting screen capture again");
        let old = self.stage.as_ref().context("the capture is gone")?;
        let selection = old.shown.selection();
        let bitrate = match old.encoder.bitrate() {
            0 => wanted_bitrate(self.control),
            bitrate => bitrate,
        };
        self.control.set_display_rect(DisplayRect::default());
        // Out of the old capture's hands, and the old capture stopped, before the new one starts.
        self.newest = None;
        self.dirty = false;
        self.stage = None;
        // The new encoder is held to nothing, and its first picture is a keyframe.
        self.refine = Refine::idle();
        self.floored = false;
        // The first restart is at once: a display changed its mode, and a new capture is all it
        // takes. One that follows without a picture in between is something that keeps going
        // wrong, and is not worth the machine's whole attention.
        if self.fruitless_starts > 1 {
            let delay = RESTART_DELAY * 2u32.pow(self.fruitless_starts.min(6) - 2);
            let until = Instant::now() + delay.min(RESTART_DELAY_MAX);
            while Instant::now() < until && !self.control.stopped() {
                std::thread::sleep(PAUSE_WAIT);
            }
        }
        let stage = build_stage(selection, self.settings, self.fps, self.control, bitrate, self.pointer.is_none())?;
        sink(stage.config());
        // A display of another size may be one the encoder takes at another rate.
        self.frame_interval = stage.frame_interval();
        self.fps = stage.fps;
        self.stage = Some(stage);
        self.force_keyframe = true;
        self.last_keyframe_asked = None;
        self.last_geometry_check = Instant::now();
        Ok(())
    }
}

/// How long until a pass over a still screen can be made, the rule saying it is due in `rule`.
/// A pass is a picture given again, and none is given sooner than one frame after the last: at
/// fewer than 30 pictures a second that is later than the rule's own least gap, and a loop that
/// woke for the rule alone would wake every 200 µs for nothing until then (33 ms of that after
/// each pass at 15 pictures a second).
fn until_a_pass(rule: Duration, frame_interval: Duration, since_feed: Duration) -> Duration {
    rule.max(frame_interval.saturating_sub(since_feed))
}

/// Lets the encoder choose its quantizer again, if it is held to one, and says whether it is
/// held to none now. An encoder that does not take being let go is still held: it is asked
/// again before the next picture, and until it gives way a screen that moves is encoded far
/// larger than the rate allows.
fn let_go(refine: &mut Refine, encoder: &mut Encoder) -> bool {
    if !refine.is_held() {
        return true;
    }
    if encoder.set_max_qp(None) {
        refine.let_go();
    } else {
        // Asked again as often as a picture is encoded: said once.
        static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            log::warn!("the encoder did not let go of the quantizer it was held to; asking again before each picture");
        }
    }
    !refine.is_held()
}

fn wanted_bitrate(control: &VideoControl) -> u32 {
    control.target_bitrate.load(Ordering::Relaxed).clamp(100_000, 200_000_000) as u32
}

/// Builds the capture stage, retrying for a while: right after a display was connected, woke up
/// or changed its mode, it is briefly not there to be captured.
fn build_stage(
    mut selection: DisplaySelection,
    settings: &VideoSettings,
    fps: u32,
    control: &VideoControl,
    bitrate: u32,
    pointer_in_picture: bool,
) -> Result<Stage> {
    let started = Instant::now();
    let mut delay = Duration::from_millis(50);
    loop {
        let stage = match selection {
            // Whichever displays there are at this moment: one that went away since is not
            // waited for, and one that came is in the picture.
            DisplaySelection::All => displays().and_then(|all| {
                if all.is_empty() {
                    bail!("no display is attached");
                }
                Stage::all(all, fps, control, bitrate, pointer_in_picture)
            }),
            _ => selection.current().and_then(|display| {
                // Even a failed first open has picked a physical display. A retry must
                // never start sharing a different screen that moved into its slot.
                selection = DisplaySelection::Id(display.id);
                Stage::new(display, settings, fps, control, bitrate, pointer_in_picture)
            }),
        };
        match stage {
            Ok(stage) => return Ok(stage),
            // Waiting does not grant a permission.
            Err(e) if !crate::permissions::screen_recording() => return Err(e).context("starting screen capture"),
            Err(e) if started.elapsed() < patience(selection) && !control.stopped() => {
                log::debug!("capture not available yet: {e:#}");
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(500));
            }
            Err(e) => return Err(e).context("starting screen capture"),
        }
    }
}

/// How long a capture that does not start is tried again.
///
/// A display that woke up, or changed its mode, is back within moments, and so is every display
/// of a machine that slept: those are waited for. A display that is gone while others are still
/// there was unplugged or switched off. Waiting for it only keeps a viewer looking at a picture
/// that stands still, when the session has another display to go back to.
fn patience(selection: DisplaySelection) -> Duration {
    let unplugged = match (selection, displays()) {
        (DisplaySelection::Id(id), Ok(all)) => gone_alone(id, &all),
        _ => false,
    };
    if unplugged {
        Duration::from_secs(3)
    } else {
        Duration::from_secs(15)
    }
}

/// Whether display `id` is missing from a list that still has other displays in it.
fn gone_alone(id: u32, all: &[Display]) -> bool {
    !all.is_empty() && !all.iter().any(|display| display.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_display_that_left_others_behind_is_not_waited_for_as_long() {
        let display = |id| Display { id, rect: DisplayRect { left: 0, top: 0, width: 1512, height: 982 }, pixel_width: 3024, pixel_height: 1964 };
        // Unplugged: the others are still there.
        assert!(gone_alone(7, &[display(1)]));
        assert!(gone_alone(7, &[display(1), display(2)]));
        // There, or everything is gone for the moment, as when the machine sleeps.
        assert!(!gone_alone(1, &[display(1), display(2)]));
        assert!(!gone_alone(7, &[]));
        // By number, a display is whichever is there: the wait is the long one.
        assert_eq!(patience(DisplaySelection::Index(0)), Duration::from_secs(15));
    }

    #[test]
    fn a_pass_is_not_waited_for_sooner_than_a_picture_may_be_given_again() {
        let ms = Duration::from_millis;
        // 15 pictures a second, a pass due by the rule 33 ms after the last picture.
        let frame = Duration::from_micros(66_667);
        assert_eq!(until_a_pass(Duration::ZERO, frame, ms(33)), frame - ms(33));
        assert_eq!(until_a_pass(Duration::ZERO, frame, ms(70)), Duration::ZERO);
        // The rule asks for longer than a frame: the rule's wait.
        assert_eq!(until_a_pass(ms(80), frame, ms(10)), ms(80));
        // 60 pictures a second: a frame has long passed when the rule's least gap has.
        assert_eq!(until_a_pass(Duration::ZERO, Duration::from_micros(16_667), ms(33)), Duration::ZERO);
    }

    #[test]
    fn an_encoder_that_never_took_a_higher_rate_is_opened_at_the_usual_one() {
        assert!(lowers_the_rate(120, false));
        // It gave pictures at that rate: whatever failed, it was not the rate.
        assert!(!lowers_the_rate(120, true));
        // Nothing lower to go to.
        assert!(!lowers_the_rate(60, false));
        assert!(!lowers_the_rate(30, false));
    }

    #[test]
    fn a_refresh_rate_is_a_whole_number_or_nothing() {
        assert_eq!(whole_hz(60.0), Some(60));
        assert_eq!(whole_hz(59.94), Some(60));
        assert_eq!(whole_hz(119.88), Some(120));
        // What a panel that does not tell answers, and what nothing answers.
        assert_eq!(whole_hz(0.0), None);
        assert_eq!(whole_hz(f64::NAN), None);
        assert_eq!(whole_hz(1e9), None);
    }

    /// Reading the mode needs no permission. A machine without a display has none to ask.
    #[test]
    fn the_main_display_tells_a_refresh_rate_that_makes_sense() {
        if let Some(hz) = refresh_hz(0) {
            assert!((24..=500).contains(&hz), "{hz}");
        }
        assert_eq!(refresh_hz(10_000), None);
    }

    #[test]
    fn the_pointer_is_measured_in_the_pixels_of_the_picture() {
        // A Retina display captured at its own size, one that is not, and one scaled down for
        // the encoder.
        assert_eq!(pixels_per_point(3024, 1512), 2.0);
        assert_eq!(pixels_per_point(1920, 1920), 1.0);
        assert_eq!(pixels_per_point(3840, 2560), 1.5);
        // A display whose width is not known.
        assert_eq!(pixels_per_point(1920, 0), 1.0);
        assert_eq!(pixels_per_point(0, 1920), 1.0);
    }

    #[test]
    fn a_display_is_captured_at_its_own_size_when_the_encoder_takes_it() {
        assert_eq!(capture_size(1920, 1080), (1920, 1080));
        assert_eq!(capture_size(3456, 2234), (3456, 2234));
        assert_eq!(capture_size(3840, 2160), (3840, 2160));
        // Upright displays count by their long side too.
        assert_eq!(capture_size(2160, 3840), (2160, 3840));
    }

    #[test]
    fn odd_sizes_lose_a_row_or_column() {
        assert_eq!(capture_size(3024, 1964), (3024, 1964));
        assert_eq!(capture_size(1367, 769), (1366, 768));
    }

    #[test]
    fn a_larger_display_is_scaled_down_in_proportion() {
        assert_eq!(capture_size(5120, 2880), (3840, 2160));
        assert_eq!(capture_size(6016, 3384), (3840, 2160));
        assert_eq!(capture_size(2880, 5120), (2160, 3840));
        let (width, height) = capture_size(5120, 2160);
        assert_eq!((width, height), (3840, 1620));
        // Nothing becomes zero, whatever is asked.
        assert_eq!(capture_size(100_000, 1), (3840, 2));
        assert_eq!(capture_size(0, 0), (2, 2));
    }

    #[test]
    #[ignore = "requires a live display, Screen Recording permission and the hardware encoder"]
    fn capture_resumes_with_a_keyframe_and_the_new_bitrate() {
        let settings = VideoSettings { fps: 30, display: 0, all: false, constant_rate: true };
        let control = VideoControl::new(Arc::new(std::sync::atomic::AtomicU64::new(6_000_000)));
        autoreleasepool(|_| {
            let mut pipeline = Pipeline::start(&settings, &control, &mut |_| {}).unwrap();
            let next_frame = |pipeline: &mut Pipeline<'_>| {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut key = None;
                while key.is_none() && Instant::now() < deadline {
                    autoreleasepool(|_| pipeline.step(&mut |event| {
                        if let VideoEvent::Frame(frame) = event {
                            key = Some(frame.keyframe);
                        }
                    })).unwrap();
                }
                key.expect("capture produced a frame")
            };
            assert!(next_frame(&mut pipeline));
            control.pause();
            control.target_bitrate.store(2_000_000, Ordering::Relaxed);
            let until = Instant::now() + Duration::from_millis(350);
            while Instant::now() < until {
                autoreleasepool(|_| pipeline.step(&mut |event| {
                    assert!(!matches!(event, VideoEvent::Frame(_)), "encoded while paused");
                })).unwrap();
            }
            control.resume();
            assert!(next_frame(&mut pipeline));
            assert_eq!(pipeline.stage.as_ref().unwrap().encoder.bitrate(), 2_000_000);
            control.pause();
            pipeline.step(&mut |_| {}).unwrap();
            control.resume();
            assert!(next_frame(&mut pipeline), "short pause after a keyframe");
        });
    }

    #[test]
    fn capture_restarts_on_the_same_display_after_reordering() {
        let original = Display { id: 5, rect: DisplayRect::default(), pixel_width: 1920, pixel_height: 1080 };
        let other = Display { id: 8, ..original };
        let first = DisplaySelection::Index(0).resolve(&[original, other]).unwrap();
        let pinned = DisplaySelection::Id(first.id);
        let resized = Display { pixel_width: 1280, ..original };
        assert_eq!(pinned.resolve(&[other, resized]).unwrap(), resized);
        assert!(pinned.resolve(&[other]).is_err());
    }

    #[test]
    fn this_machine_has_a_main_display() {
        // Reading the display list needs no permission. A machine without a display (a build
        // server) has none, and that is not what this checks.
        let displays = displays().unwrap();
        let Some(main) = displays.first() else { return };
        assert_eq!((main.rect.left, main.rect.top), (0, 0), "the main display is the origin of the desktop");
        assert!(main.pixel_width as i32 >= main.rect.width && main.pixel_height as i32 >= main.rect.height);
        assert_eq!(display_rect(0).unwrap(), main.rect);
        assert!(display_rect(displays.len()).is_err());
    }
}
