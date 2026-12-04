//! The Windows capture/encode loop.

mod capture;
mod convert;
mod d3d;
mod encoder;
mod refine;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use lampodesk_core::config::USUAL_FPS;
use windows::core::PCWSTR;
use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};

use self::capture::{AcquireError, Capturer};
use self::convert::Converter;
use self::encoder::Encoder;
use self::refine::Refine;
use super::{EncodedFrame, VideoControl, VideoEvent, VideoSettings};

/// The desktop is polled, never waited on: `AcquireNextFrame` holds the device lock for the whole
/// of its timeout, and the encoder's worker threads need that same lock to do their job. Blocking
/// in it for even a few milliseconds per iteration starves the encoder (measured: 13 fps and
/// 100 ms of latency instead of 60 fps and a few milliseconds).
const ACQUIRE_TIMEOUT_MS: u32 = 0;
/// Sleep between polls when there was nothing to do. With the 1 ms timer resolution this bounds
/// the added capture latency at about a millisecond.
const IDLE_SLEEP: Duration = Duration::from_millis(1);
/// Bitrate changes smaller than this fraction are not worth reprogramming the encoder for.
const BITRATE_STEP: f64 = 0.08;
const BITRATE_MIN_INTERVAL: Duration = Duration::from_millis(250);
/// How often a paused loop looks whether it may carry on. Short enough that resuming feels
/// immediate, long enough that a paused capture costs no measurable CPU.
const PAUSE_SLEEP: Duration = Duration::from_millis(20);

/// Raises the system timer resolution to 1 ms for the lifetime of the loop, so short sleeps are
/// actually short.
struct TimerResolution;

impl TimerResolution {
    fn new() -> Self {
        unsafe { timeBeginPeriod(1) };
        Self
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        unsafe { timeEndPeriod(1) };
    }
}

/// Everything that depends on the display mode. Rebuilt when the mode changes or the duplication
/// is lost.
struct Stage {
    device: d3d::Device,
    capturer: Capturer,
    converter: Converter,
    encoder: Encoder,
    width: u32,
    height: u32,
    /// Pictures a second the converter and the encoder were opened for: what was asked, or the
    /// usual rate where the encoder refused more.
    fps: u32,
    /// The encoder has given a picture since it was opened.
    encoded: bool,
}

impl Stage {
    fn new(settings: &VideoSettings, fps: u32, control: &VideoControl, bitrate: u32) -> Result<Self> {
        let displays = d3d::enumerate_displays()?;
        let display = displays
            .get(settings.display)
            .ok_or_else(|| anyhow!("display {} does not exist ({} attached)", settings.display, displays.len()))?;
        let device = d3d::create_device(&display.adapter)?;
        let capturer = Capturer::new(&device, &display.output)?;
        // NV12 needs even dimensions; an odd display mode loses its last row/column.
        let (width, height) = (capturer.width & !1, capturer.height & !1);
        let (encoder, fps) = open_encoder(&device, width, height, fps, bitrate)?;
        let converter = Converter::new(&device, &capturer.frame, capturer.width, capturer.height, width, height, fps)?;
        control.set_display_rect(display.rect);
        log::info!(
            "capturing display {} ({}x{} on {}) at {fps} pictures a second, encoding with {}",
            settings.display,
            width,
            height,
            display.adapter_name,
            encoder.name()
        );
        Ok(Self { device, capturer, converter, encoder, width, height, fps, encoded: false })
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

    /// An error from the encoder, marked as [`RateRefused`] when it is the rate it would not take.
    fn encoder_error(&self, e: anyhow::Error) -> anyhow::Error {
        if lowers_the_rate(self.fps, self.encoded) {
            e.context(RateRefused { width: self.width, height: self.height, fps: self.fps })
        } else {
            e
        }
    }
}

/// An encoder opened for more pictures a second than the usual rate that failed before giving one.
#[derive(Debug)]
struct RateRefused {
    width: u32,
    height: u32,
    fps: u32,
}

impl std::fmt::Display for RateRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the encoder does not take {}x{} at {} pictures a second", self.width, self.height, self.fps)
    }
}

/// Whether an encoder that failed is to be opened at the usual rate next: when it was opened for
/// more and never gave a picture. One that worked and then failed did not fail over its rate.
fn lowers_the_rate(fps: u32, encoded: bool) -> bool {
    fps > USUAL_FPS && !encoded
}

/// Opens an encoder for `fps` pictures a second. One that refuses more than the usual rate is
/// opened at the usual rate instead: a session with fewer pictures is better than none, and the
/// machine may be one nobody is sitting at to change the setting back.
fn open_encoder(device: &d3d::Device, width: u32, height: u32, fps: u32, bitrate: u32) -> Result<(Encoder, u32)> {
    match Encoder::new(device, width, height, fps, bitrate) {
        Ok(encoder) => Ok((encoder, fps)),
        Err(e) if fps > USUAL_FPS => {
            log::warn!("the encoder does not take {width}x{height} at {fps} pictures a second ({e:#}); using {USUAL_FPS}");
            Ok((Encoder::new(device, width, height, USUAL_FPS, bitrate)?, USUAL_FPS))
        }
        Err(e) => Err(e),
    }
}

pub fn run(settings: VideoSettings, control: Arc<VideoControl>, mut sink: impl FnMut(VideoEvent)) -> Result<()> {
    let _timer = TimerResolution::new();
    let mut fps = settings.fps;
    loop {
        match capture(&settings, fps, &control, &mut sink) {
            // An encoder can be opened for more pictures a second than it then takes. Opening it
            // again at the same rate would fail the same way, so the session carries on at the
            // usual rate for as long as it lasts.
            Err(e) if e.downcast_ref::<RateRefused>().is_some() => {
                log::warn!("{e:#}; using {USUAL_FPS}");
                fps = USUAL_FPS;
            }
            result => return result,
        }
    }
}

/// Captures and encodes at `fps` pictures a second until stopped or an error that a new device
/// and encoder do not fix.
fn capture(settings: &VideoSettings, fps: u32, control: &VideoControl, sink: &mut impl FnMut(VideoEvent)) -> Result<()> {
    let initial_bitrate = control.target_bitrate.load(Ordering::Relaxed).clamp(100_000, 200_000_000) as u32;
    let mut stage = build_stage(settings, fps, control, initial_bitrate)?;
    let mut frame_interval = stage.frame_interval();
    sink(stage.config());

    // The frame in `capturer.frame` has not been encoded yet.
    let mut dirty = false;
    let mut capture_us = 0u64;
    let mut force_keyframe = true;
    let mut last_feed = Instant::now() - frame_interval;
    // After the screen stops changing, the last picture is encoded again until the encoder has
    // spent enough on it to make up for what it could not afford while the screen moved.
    let mut refine = Refine::new(stage.width, stage.height);
    let mut last_bitrate_change = Instant::now();
    let mut was_paused = false;

    while !control.stopped() {
        // Nobody is watching: keep the device, the duplication and the encoder, touch none of
        // them. Rebuilding them on every interruption costs about a third of a second and, on at
        // least one driver, leaks a little each time.
        if control.paused() {
            was_paused = true;
            std::thread::sleep(PAUSE_SLEEP);
            continue;
        }
        if was_paused {
            was_paused = false;
            // Whatever the encoder still held belongs to before the pause; the viewer gets a
            // fresh keyframe instead (requested by `resume`).
            while stage.encoder.poll_output().map_err(|e| stage.encoder_error(e))?.is_some() {
                stage.encoded = true;
            }
            dirty = false;
            refine.reset();
        }

        // Encoded output first: a finished frame should not wait behind the next capture.
        while let Some(out) = stage.encoder.poll_output().map_err(|e| stage.encoder_error(e))? {
            stage.encoded = true;
            refine.encoded(out.data.len());
            sink(VideoEvent::Frame(EncodedFrame {
                data: out.data,
                keyframe: out.keyframe,
                capture_us: out.timestamp_us,
            }));
        }

        if control.take_keyframe_request() {
            force_keyframe = true;
        }

        let target = control.target_bitrate.load(Ordering::Relaxed).clamp(100_000, 200_000_000) as u32;
        let current = stage.encoder.bitrate();
        if (target as f64 - current as f64).abs() > current as f64 * BITRATE_STEP
            && last_bitrate_change.elapsed() >= BITRATE_MIN_INTERVAL
        {
            stage.encoder.set_bitrate(target);
            last_bitrate_change = Instant::now();
        }

        match stage.capturer.acquire(&stage.device, ACQUIRE_TIMEOUT_MS) {
            Ok(acquired) => {
                if let Some(cursor) = acquired.cursor {
                    sink(VideoEvent::Cursor(cursor));
                }
                let synthetic = settings.constant_rate
                    && stage.capturer.has_image()
                    && !dirty
                    && last_feed.elapsed() >= frame_interval.mul_f64(0.9);
                if acquired.image_changed || synthetic {
                    dirty = true;
                    capture_us = lampodesk_core::clock::now_us();
                    refine.changed(Instant::now());
                }
            }
            Err(AcquireError::AccessLost) => {
                log::info!("desktop duplication lost (mode change or secure desktop); rebuilding");
                let bitrate = stage.encoder.bitrate();
                let stage_fps = stage.fps;
                drop(stage);
                // At the rate the last encoder took: a mode change is no reason to try more again.
                stage = build_stage(settings, stage_fps, control, bitrate)?;
                frame_interval = stage.frame_interval();
                refine = Refine::new(stage.width, stage.height);
                sink(stage.config());
                dirty = false;
                force_keyframe = true;
                continue;
            }
            Err(AcquireError::Other(e)) => return Err(e),
        }

        if !stage.capturer.has_image() || !stage.encoder.wants_input().map_err(|e| stage.encoder_error(e))? {
            std::thread::sleep(IDLE_SLEEP);
            continue;
        }

        let due = last_feed.elapsed() >= frame_interval.mul_f64(0.9);
        // With nothing new on screen, a frame is still worth sending when a keyframe is owed or
        // the still picture is to be refined. Refining goes at the capture rate: the encoder
        // spends one picture's share of the bitrate on each pass, so it is never more than what
        // a moving screen takes.
        let share = (stage.encoder.bitrate() / 8 / stage.fps.max(1)) as usize;
        let refining = !dirty && due && refine.due(Instant::now(), share);
        if !(dirty && due) && !force_keyframe && !refining {
            std::thread::sleep(IDLE_SLEEP);
            continue;
        }
        if !dirty {
            capture_us = lampodesk_core::clock::now_us();
            if refining {
                refine.gave();
            }
        }

        let texture = stage.converter.convert()?;
        stage.encoder.encode(&texture, capture_us, force_keyframe).map_err(|e| stage.encoder_error(e))?;
        dirty = false;
        force_keyframe = false;
        last_feed = Instant::now();
    }
    Ok(())
}

/// Builds the capture stage, retrying for a while: right after a mode change, a UAC prompt or a
/// session switch the desktop is briefly not duplicable.
fn build_stage(settings: &VideoSettings, fps: u32, control: &VideoControl, bitrate: u32) -> Result<Stage> {
    let started = Instant::now();
    let mut delay = Duration::from_millis(50);
    loop {
        match Stage::new(settings, fps, control, bitrate) {
            Ok(stage) => return Ok(stage),
            Err(e) if started.elapsed() < Duration::from_secs(15) && !control.stopped() => {
                log::debug!("capture not available yet: {e:#}");
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(500));
            }
            Err(e) => return Err(e).context("starting screen capture"),
        }
    }
}

/// How many times a second display `index` is refreshed in the mode it is in. `None` when the
/// display is not there or the system gives its "hardware default" (0 or 1) instead of a rate.
pub fn refresh_hz(index: usize) -> Option<u32> {
    let displays = d3d::enumerate_displays().ok()?;
    let display = displays.get(index)?;
    let mut mode = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    // SAFETY: the name is the NUL-terminated one DXGI gave for this monitor, and `mode` is a
    // DEVMODEW whose size field says so, which the call fills in.
    let found = unsafe { EnumDisplaySettingsW(PCWSTR(display.device_name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode) };
    if !found.as_bool() {
        return None;
    }
    known_hz(mode.dmDisplayFrequency)
}

/// A refresh rate the system reported, or `None` for one that means "whatever the hardware does".
fn known_hz(frequency: u32) -> Option<u32> {
    (2..=1000).contains(&frequency).then_some(frequency)
}

pub fn display_rect(index: usize) -> Result<super::DisplayRect> {
    let displays = d3d::enumerate_displays()?;
    displays
        .get(index)
        .map(|d| d.rect)
        .ok_or_else(|| anyhow!("display {index} does not exist ({} attached)", displays.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_rate_above_the_usual_one_that_never_gave_a_picture_is_lowered() {
        assert!(lowers_the_rate(120, false));
        assert!(!lowers_the_rate(120, true), "an encoder that worked failed for another reason");
        assert!(!lowers_the_rate(USUAL_FPS, false), "there is nothing lower to fall back to");
        assert!(!lowers_the_rate(30, false));
    }

    #[test]
    fn a_refused_rate_is_told_apart_from_other_encoder_errors() {
        let mut stage_like = (120u32, false);
        let marked = |(fps, encoded): (u32, bool)| {
            let e = anyhow!("ProcessOutput failed");
            if lowers_the_rate(fps, encoded) { e.context(RateRefused { width: 2560, height: 1600, fps }) } else { e }
        };
        assert!(marked(stage_like).downcast_ref::<RateRefused>().is_some());
        stage_like.1 = true;
        assert!(marked(stage_like).downcast_ref::<RateRefused>().is_none());
        assert_eq!(
            format!("{:#}", marked((120, false))),
            "the encoder does not take 2560x1600 at 120 pictures a second: ProcessOutput failed"
        );
    }

    #[test]
    fn the_hardware_default_is_no_refresh_rate() {
        assert_eq!(known_hz(0), None);
        assert_eq!(known_hz(1), None);
        assert_eq!(known_hz(59), Some(59));
        assert_eq!(known_hz(120), Some(120));
    }
}
