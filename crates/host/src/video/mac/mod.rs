//! The macOS capture/encode loop.
//!
//! ScreenCaptureKit hands over pictures of the screen that are already on the GPU in the layout
//! the encoder takes, and VideoToolbox encodes them there: no picture passes through system
//! memory on the way.

mod capture;
mod cursor;

use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use lampodesk_vt::Encoder;

use self::capture::{Capture, Frame, Wake};
use self::cursor::Pointer;
use super::{DisplayRect, EncodedFrame, VideoControl, VideoEvent, VideoSettings};

/// The hardware H.264 encoder takes pictures up to about this size. A larger display (5K, 6K) is
/// captured scaled down to it.
const MAX_LONG_SIDE: u32 = 3840;
/// How long the loop sleeps when nothing arrives. A request for a keyframe or to stop is noticed
/// within this time; a new picture wakes the loop at once.
const IDLE_WAIT: Duration = Duration::from_millis(4);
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
            if mode.is_null() {
                continue;
            }
            let pixels = (CGDisplayModeGetPixelWidth(mode), CGDisplayModeGetPixelHeight(mode));
            CGDisplayModeRelease(mode);
            (CGDisplayBounds(id), pixels)
        };
        let rect = DisplayRect {
            left: bounds.origin.x.round() as i32,
            top: bounds.origin.y.round() as i32,
            width: bounds.size.width.round() as i32,
            height: bounds.size.height.round() as i32,
        };
        if rect.width <= 0 || rect.height <= 0 || pixels.0 == 0 || pixels.1 == 0 {
            continue;
        }
        displays.push(Display { id, rect, pixel_width: pixels.0 as u32, pixel_height: pixels.1 as u32 });
    }
    Ok(displays)
}

fn display(index: usize) -> Result<Display> {
    let displays = displays()?;
    displays
        .get(index)
        .copied()
        .ok_or_else(|| anyhow!("display {index} does not exist ({} attached)", displays.len()))
}

pub fn display_rect(index: usize) -> Result<DisplayRect> {
    Ok(display(index)?.rect)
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

/// Everything that depends on the display and its mode. Rebuilt when either changes or the
/// capture is lost.
struct Stage {
    // The capture is declared, and so dropped, first: once it has stopped, no picture is on its
    // way to an encoder that is being closed.
    capture: Capture,
    encoder: Encoder,
    display: Display,
    width: u32,
    height: u32,
}

impl Stage {
    fn new(settings: &VideoSettings, control: &VideoControl, bitrate: u32, pointer_in_picture: bool) -> Result<Self> {
        let display = display(settings.display)?;
        let (width, height) = capture_size(display.pixel_width, display.pixel_height);
        let encoder = Encoder::new(width, height, settings.fps, bitrate)?;
        let capture = Capture::start(display.id, width, height, settings.fps, pointer_in_picture)?;
        control.set_display_rect(display.rect);
        log::info!(
            "capturing display {} ({}x{} pixels as {width}x{height}), encoding with {}",
            settings.display,
            display.pixel_width,
            display.pixel_height,
            encoder.name()
        );
        Ok(Self { capture, encoder, display, width, height })
    }

    fn config(&self, settings: &VideoSettings) -> VideoEvent {
        VideoEvent::Config {
            width: self.width,
            height: self.height,
            fps: settings.fps,
            encoder: self.encoder.name().to_string(),
        }
    }
}

pub fn run(settings: VideoSettings, control: Arc<VideoControl>, mut sink: impl FnMut(VideoEvent)) -> Result<()> {
    crate::permissions::require_screen_recording()?;
    let frame_interval = Duration::from_secs_f64(1.0 / settings.fps.max(1) as f64);
    let wanted_bitrate = || control.target_bitrate.load(Ordering::Relaxed).clamp(100_000, 200_000_000) as u32;

    // The pointer's shape goes to the viewer on its own, and the viewer draws it. Where the
    // system does not tell the shape, the pointer is part of the picture instead: a viewer
    // without either would have nothing to aim with.
    let mut pointer = Pointer::new();
    let pointer_in_picture = pointer.is_none();
    if pointer_in_picture {
        log::info!("the pointer's shape cannot be read here; it is drawn into the picture");
    }
    let mut last_pointer_check = Instant::now() - POINTER_CHECK;

    let mut stage = build_stage(&settings, &control, wanted_bitrate(), pointer_in_picture)?;
    sink(stage.config(&settings));

    // The newest picture of the screen. Kept after it was encoded: a keyframe of a screen that
    // stands still is made from it, since no new picture arrives then.
    let mut newest: Option<Frame> = None;
    // `newest` has not been encoded yet.
    let mut dirty = false;
    let mut force_keyframe = true;
    let mut last_feed = Instant::now();
    let mut last_bitrate_change = Instant::now();
    let mut last_geometry_check = Instant::now();

    while !control.stopped() {
        let paused = control.paused();
        let mut rebuild = false;
        let mut wait = if paused { PAUSE_WAIT } else { IDLE_WAIT };
        if settings.constant_rate && !paused {
            // Up in time for the next picture that is owed, not up to a whole wait late.
            wait = wait.min(frame_interval.saturating_sub(last_feed.elapsed())).max(Duration::from_micros(200));
        }
        match stage.capture.wait(wait) {
            Wake::Frame(frame) => {
                newest = Some(frame);
                dirty = true;
            }
            Wake::Quiet => {}
            Wake::Ended(ended) if ended.by_user => {
                bail!("sharing the screen was stopped at this Mac: {}", ended.reason)
            }
            Wake::Ended(ended) => {
                log::info!("screen capture ended ({}); starting it again", ended.reason);
                rebuild = true;
            }
        }

        if !rebuild && last_geometry_check.elapsed() >= GEOMETRY_CHECK {
            last_geometry_check = Instant::now();
            // A display that is gone for the moment (lid closed, cable pulled) is for the rebuild
            // to wait out or give up on.
            if display(settings.display).ok() != Some(stage.display) {
                log::info!("the display changed; starting screen capture again");
                rebuild = true;
            }
        }
        // A picture of another size than the encoder was opened for means the same thing.
        if let Some(frame) = &newest {
            rebuild |= (frame.picture.width(), frame.picture.height()) != (stage.width, stage.height);
        }
        if rebuild {
            let bitrate = stage.encoder.bitrate();
            // Out of the old capture's hands before the new one starts.
            newest = None;
            dirty = false;
            drop(stage);
            stage = build_stage(&settings, &control, bitrate, pointer_in_picture)?;
            sink(stage.config(&settings));
            force_keyframe = true;
            last_geometry_check = Instant::now();
            continue;
        }

        // Nobody is watching: the capture and the encoder are kept, and nothing is encoded. The
        // newest picture is still taken above, so that carrying on starts from the screen as it
        // is then.
        if paused {
            continue;
        }

        if last_pointer_check.elapsed() >= POINTER_CHECK {
            last_pointer_check = Instant::now();
            if let Some(image) = pointer.as_mut().and_then(Pointer::changed) {
                sink(VideoEvent::Cursor(image));
            }
        }

        if control.take_keyframe_request() {
            force_keyframe = true;
        }

        let target = wanted_bitrate();
        let current = stage.encoder.bitrate();
        if (target as f64 - current as f64).abs() > current as f64 * BITRATE_STEP
            && last_bitrate_change.elapsed() >= BITRATE_MIN_INTERVAL
        {
            stage.encoder.set_bitrate(target);
            last_bitrate_change = Instant::now();
        }

        let Some(frame) = newest.as_mut() else { continue };
        // For measuring only: the same picture again, as if the screen had changed.
        let synthetic = settings.constant_rate && !dirty && last_feed.elapsed() >= frame_interval;
        if !dirty && !force_keyframe && !synthetic {
            continue;
        }
        if !dirty {
            // An old picture sent now shows the screen as it is now.
            frame.capture_us = lampodesk_core::clock::now_us();
        }
        // Counted from before the encoder's work, so that the pace does not depend on how long
        // that takes.
        last_feed = Instant::now();

        match stage.encoder.encode(&frame.picture, frame.capture_us, force_keyframe)? {
            Some(encoded) => {
                force_keyframe = false;
                sink(VideoEvent::Frame(EncodedFrame {
                    data: encoded.data,
                    keyframe: encoded.keyframe,
                    capture_us: encoded.timestamp_us,
                }));
            }
            // The encoder left this picture out to keep to its rate. A keyframe that was owed is
            // still owed, and the next picture brings the screen up to date.
            None => log::debug!("the encoder left a frame out"),
        }
        dirty = false;
    }
    Ok(())
}

/// Builds the capture stage, retrying for a while: right after a display was connected, woke up
/// or changed its mode, it is briefly not there to be captured.
fn build_stage(
    settings: &VideoSettings,
    control: &VideoControl,
    bitrate: u32,
    pointer_in_picture: bool,
) -> Result<Stage> {
    let started = Instant::now();
    let mut delay = Duration::from_millis(50);
    loop {
        match Stage::new(settings, control, bitrate, pointer_in_picture) {
            Ok(stage) => return Ok(stage),
            // Waiting does not grant a permission.
            Err(e) if !crate::permissions::screen_recording() => return Err(e).context("starting screen capture"),
            Err(e) if started.elapsed() < Duration::from_secs(15) && !control.stopped() => {
                log::debug!("capture not available yet: {e:#}");
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(500));
            }
            Err(e) => return Err(e).context("starting screen capture"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
