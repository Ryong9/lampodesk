//! The Windows capture/encode loop.

mod capture;
mod convert;
mod d3d;
mod encoder;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};

use self::capture::{AcquireError, Capturer};
use self::convert::Converter;
use self::encoder::Encoder;
use super::{EncodedFrame, VideoControl, VideoEvent, VideoSettings};

/// The desktop is polled, never waited on: `AcquireNextFrame` holds the device lock for the whole
/// of its timeout, and the encoder's worker threads need that same lock to do their job. Blocking
/// in it for even a few milliseconds per iteration starves the encoder (measured: 13 fps and
/// 100 ms of latency instead of 60 fps and a few milliseconds).
const ACQUIRE_TIMEOUT_MS: u32 = 0;
/// Sleep between polls when there was nothing to do. With the 1 ms timer resolution this bounds
/// the added capture latency at about a millisecond.
const IDLE_SLEEP: Duration = Duration::from_millis(1);
/// After the screen stops changing, the last frame is re-encoded this many times so the picture
/// converges to full quality instead of freezing at whatever the rate controller could afford in
/// the middle of motion.
const REFINE_PASSES: u32 = 3;
const REFINE_INTERVAL: Duration = Duration::from_millis(80);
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
}

impl Stage {
    fn new(settings: &VideoSettings, control: &VideoControl, bitrate: u32) -> Result<Self> {
        let displays = d3d::enumerate_displays()?;
        let display = displays
            .get(settings.display)
            .ok_or_else(|| anyhow!("display {} does not exist ({} attached)", settings.display, displays.len()))?;
        let device = d3d::create_device(&display.adapter)?;
        let capturer = Capturer::new(&device, &display.output)?;
        // NV12 needs even dimensions; an odd display mode loses its last row/column.
        let (width, height) = (capturer.width & !1, capturer.height & !1);
        let converter =
            Converter::new(&device, &capturer.frame, capturer.width, capturer.height, width, height, settings.fps)?;
        let encoder = Encoder::new(&device, width, height, settings.fps, bitrate)?;
        control.set_display_rect(display.rect);
        log::info!(
            "capturing display {} ({}x{} on {}), encoding with {}",
            settings.display,
            width,
            height,
            display.adapter_name,
            encoder.name()
        );
        Ok(Self { device, capturer, converter, encoder, width, height })
    }
}

pub fn run(settings: VideoSettings, control: Arc<VideoControl>, mut sink: impl FnMut(VideoEvent)) -> Result<()> {
    let _timer = TimerResolution::new();
    let frame_interval = Duration::from_secs_f64(1.0 / settings.fps.max(1) as f64);

    let initial_bitrate = control.target_bitrate.load(Ordering::Relaxed).clamp(100_000, 200_000_000) as u32;
    let mut stage = build_stage(&settings, &control, initial_bitrate)?;
    sink(VideoEvent::Config {
        width: stage.width,
        height: stage.height,
        fps: settings.fps,
        encoder: stage.encoder.name().to_string(),
    });

    // The frame in `capturer.frame` has not been encoded yet.
    let mut dirty = false;
    let mut capture_us = 0u64;
    let mut force_keyframe = true;
    let mut last_feed = Instant::now() - frame_interval;
    let mut last_change = Instant::now();
    let mut refine_left = 0u32;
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
            while stage.encoder.poll_output()?.is_some() {}
            dirty = false;
            refine_left = 0;
        }

        // Encoded output first: a finished frame should not wait behind the next capture.
        while let Some(out) = stage.encoder.poll_output()? {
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
                    last_change = Instant::now();
                    refine_left = REFINE_PASSES;
                }
            }
            Err(AcquireError::AccessLost) => {
                log::info!("desktop duplication lost (mode change or secure desktop); rebuilding");
                let bitrate = stage.encoder.bitrate();
                drop(stage);
                stage = build_stage(&settings, &control, bitrate)?;
                sink(VideoEvent::Config {
                    width: stage.width,
                    height: stage.height,
                    fps: settings.fps,
                    encoder: stage.encoder.name().to_string(),
                });
                dirty = false;
                force_keyframe = true;
                continue;
            }
            Err(AcquireError::Other(e)) => return Err(e),
        }

        if !stage.capturer.has_image() || !stage.encoder.wants_input()? {
            std::thread::sleep(IDLE_SLEEP);
            continue;
        }

        let due = last_feed.elapsed() >= frame_interval.mul_f64(0.9);
        // With nothing new on screen, a frame is still worth sending when a keyframe is owed or
        // the static picture can be refined.
        let refine = !dirty && refine_left > 0 && last_change.elapsed() >= REFINE_INTERVAL && {
            last_feed.elapsed() >= REFINE_INTERVAL
        };
        if !(dirty && due) && !force_keyframe && !refine {
            std::thread::sleep(IDLE_SLEEP);
            continue;
        }
        if !dirty {
            capture_us = lampodesk_core::clock::now_us();
            if refine {
                refine_left -= 1;
            }
        }

        let texture = stage.converter.convert()?;
        stage.encoder.encode(&texture, capture_us, force_keyframe)?;
        dirty = false;
        force_keyframe = false;
        last_feed = Instant::now();
    }
    Ok(())
}

/// Builds the capture stage, retrying for a while: right after a mode change, a UAC prompt or a
/// session switch the desktop is briefly not duplicable.
fn build_stage(settings: &VideoSettings, control: &VideoControl, bitrate: u32) -> Result<Stage> {
    let started = Instant::now();
    let mut delay = Duration::from_millis(50);
    loop {
        match Stage::new(settings, control, bitrate) {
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

pub fn display_rect(index: usize) -> Result<super::DisplayRect> {
    let displays = d3d::enumerate_displays()?;
    displays
        .get(index)
        .map(|d| d.rect)
        .ok_or_else(|| anyhow!("display {index} does not exist ({} attached)", displays.len()))
}
