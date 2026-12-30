//! The Windows capture/encode loop.

mod all;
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

use self::all::All;
use self::capture::{AcquireError, Acquired, Capturer};
use self::convert::Converter;
use self::encoder::Encoder;
use self::refine::{Refine, STILL_AFTER};
use super::{EncodedFrame, VideoControl, VideoEvent, VideoSettings};

/// The hardware H.264 encoders take pictures up to this long a side (Quick Sync, NVENC and AMF
/// all stop at 4096), and decoders take as much. One display is never longer; the picture of
/// every display is scaled down to it.
const ALL_MAX_LONG_SIDE: u32 = 4096;
/// And up to this many pixels: the most an H.264 picture has at level 5.1 and 5.2 (36864
/// macroblocks), which is what the encoders and the viewers' decoders are made for.
const ALL_MAX_PIXELS: u64 = 4096 * 2304;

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
/// A bitrate this many times the one the encoder was opened at, or this many times smaller, is
/// worth a new encoder (see [`Reopen`]).
const REOPEN_RATIO: f64 = 1.5;
/// The least time between two new encoders for a lower bitrate: the link is losing what it
/// carries, and the keyframe a new encoder starts with is small at a low bitrate (56 kB at
/// 5.4 Mbit/s on a screen of grain, measured on Quick Sync).
const REOPEN_LOWER_AFTER: Duration = Duration::from_secs(2);
/// The least time between two new encoders for a higher bitrate. Its keyframe is large (1.8 MB at
/// 20 Mbit/s on the same screen), so it is not made more often than this.
const REOPEN_HIGHER_AFTER: Duration = Duration::from_secs(10);
/// How long a higher bitrate waits for the screen to stand still, where the keyframe holds up
/// nothing that moves, before the encoder is opened again anyway.
const REOPEN_HIGHER_WAITS: Duration = Duration::from_secs(5);
/// The longest a new encoder waits for the old one to give back what it was given.
const REOPEN_DRAIN: Duration = Duration::from_millis(200);

/// How often a paused loop looks whether it may carry on. Short enough that resuming feels
/// immediate, long enough that a paused capture costs no measurable CPU.
const PAUSE_SLEEP: Duration = Duration::from_millis(20);

/// Raises the system timer resolution to 1 ms for the lifetime of the loop, so short sleeps are
/// actually short.
struct TimerResolution;

#[cfg(test)]
pub(crate) fn capture_timer_for_test() -> impl Drop {
    TimerResolution::new()
}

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
    source: Source,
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
        Ok(Self { device, source: Source::One(capturer), converter, encoder, width, height, fps, encoded: false })
    }

    /// The same for every display in one picture, laid out as they stand on the desktop:
    /// whichever displays there are at this moment.
    fn all(fps: u32, control: &VideoControl, bitrate: u32) -> Result<Self> {
        let mut displays = d3d::enumerate_displays()?;
        let rects: Vec<super::DisplayRect> = displays.iter().map(|display| display.rect).collect();
        // As many as the session lists.
        displays.truncate(lampodesk_proto::MAX_DISPLAYS);
        let screens: Vec<super::displays::Screen> = displays.iter().map(|display| display.rect.into()).collect();
        let layout = super::displays::mosaic(&screens, ALL_MAX_LONG_SIDE, ALL_MAX_PIXELS)
            .context("the displays cannot be laid out in one picture")?;
        let device = d3d::create_device(&displays[0].adapter)?;
        // The duplications first: a secure desktop refuses them, and that is told apart by it.
        let all = All::new(&device, &displays, rects, &layout, fps)?;
        let (encoder, fps) = open_encoder(&device, layout.width, layout.height, fps, bitrate)?;
        let converter =
            Converter::new(&device, &all.picture, layout.width, layout.height, layout.width, layout.height, fps)?;
        control.set_display_rect(layout.rect);
        log::info!(
            "capturing {} displays ({}x{} of desktop as {}x{} on {}) at {fps} pictures a second, encoding with {}",
            displays.len(),
            layout.rect.width,
            layout.rect.height,
            layout.width,
            layout.height,
            displays[0].adapter_name,
            encoder.name()
        );
        Ok(Self {
            device,
            source: Source::All(all),
            converter,
            encoder,
            width: layout.width,
            height: layout.height,
            fps,
            encoded: false,
        })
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

/// Where the image the converter reads comes from: one display, or every display put together.
enum Source {
    One(Capturer),
    All(All),
}

impl Source {
    fn acquire(&mut self, device: &d3d::Device, timeout_ms: u32) -> Result<Acquired, AcquireError> {
        match self {
            Self::One(capturer) => capturer.acquire(device, timeout_ms),
            Self::All(all) => all.acquire(device, timeout_ms),
        }
    }

    /// True once there is an image to encode.
    fn has_image(&self) -> bool {
        match self {
            Self::One(capturer) => capturer.has_image(),
            Self::All(all) => all.has_image(),
        }
    }

    /// Brings the image the converter reads up to date with what was acquired.
    fn compose(&mut self) -> Result<()> {
        match self {
            Self::One(_) => Ok(()),
            Self::All(all) => all.compose(),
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
    let mut reopen = Reopen::new(Instant::now());
    // Since when a new encoder has been waiting for the old one to give back its pictures.
    let mut draining: Option<Instant> = None;
    let mut last_change = Instant::now();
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
            if let Some(stats) = control.diagnostics.get() {
                stats.encoded(out.timestamp_us, out.keyframe, out.data.len());
            }
            stage.encoded = true;
            refine.encoded(out.data.len());
            sink(VideoEvent::Frame(EncodedFrame {
                data: out.data,
                keyframe: out.keyframe,
                capture_us: out.timestamp_us,
                enqueued: None,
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
        let still = !dirty && last_change.elapsed() >= STILL_AFTER;
        let keeps = stage.encoder.keeps_opened_bitrate();
        if keeps && reopen.due(Instant::now(), stage.encoder.opened_bitrate(), target, still) {
            let waited = *draining.get_or_insert_with(Instant::now);
            if stage.encoder.idle() || waited.elapsed() >= REOPEN_DRAIN {
                draining = None;
                let (from, started) = (stage.encoder.opened_bitrate(), Instant::now());
                match Encoder::new(&stage.device, stage.width, stage.height, stage.fps, target) {
                    Ok(encoder) => {
                        stage.encoder = encoder;
                        log::info!(
                            "encoder opened again for {} kbit/s instead of {} kbit/s: {} ms",
                            target / 1000,
                            from / 1000,
                            started.elapsed().as_millis()
                        );
                        // A new encoder starts with a keyframe: the whole picture again, and
                        // as coarse as the new bitrate makes it. It is refined as any keyframe.
                        force_keyframe = true;
                    }
                    Err(e) => log::warn!("the encoder could not be opened again for {} kbit/s: {e:#}", target / 1000),
                }
                reopen.reopened(Instant::now());
            }
        } else {
            draining = None;
        }

        match stage.source.acquire(&stage.device, ACQUIRE_TIMEOUT_MS) {
            Ok(acquired) => {
                if acquired.image_changed {
                    if let Some(stats) = control.diagnostics.get() {
                        stats.captured();
                    }
                }
                if let Some(cursor) = acquired.cursor {
                    sink(VideoEvent::Cursor(cursor));
                }
                let synthetic = settings.constant_rate
                    && stage.source.has_image()
                    && !dirty
                    && last_feed.elapsed() >= frame_interval.mul_f64(0.9);
                if acquired.image_changed || synthetic {
                    dirty = true;
                    capture_us = lampodesk_core::clock::now_us();
                    last_change = Instant::now();
                    refine.changed(last_change);
                }
            }
            Err(AcquireError::AccessLost) => {
                log::info!("desktop duplication lost (mode change, secure desktop or another layout); rebuilding");
                let bitrate = stage.encoder.bitrate();
                let stage_fps = stage.fps;
                drop(stage);
                // At the rate the last encoder took: a mode change is no reason to try more again.
                stage = build_stage(settings, stage_fps, control, bitrate)?;
                frame_interval = stage.frame_interval();
                refine = Refine::new(stage.width, stage.height);
                reopen.reopened(Instant::now());
                sink(stage.config());
                dirty = false;
                force_keyframe = true;
                continue;
            }
            Err(AcquireError::Other(e)) => return Err(e),
        }

        if !stage.source.has_image() || !stage.encoder.wants_input().map_err(|e| stage.encoder_error(e))? {
            std::thread::sleep(IDLE_SLEEP);
            continue;
        }

        // While a new encoder waits to take over, the old one is given nothing more, so that it
        // can give back what it has.
        if draining.is_some() {
            std::thread::sleep(IDLE_SLEEP);
            continue;
        }

        let due = last_feed.elapsed() >= frame_interval.mul_f64(0.9);
        // With nothing new on screen, a frame is still worth sending when a keyframe is owed or
        // the still picture is to be refined. Refining goes at the capture rate: the encoder
        // spends one picture's share of the bitrate on each pass, so it is never more than what
        // a moving screen takes.
        let share = (stage.encoder.kept_bitrate() / 8 / stage.fps.max(1)) as usize;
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

        if force_keyframe {
            refine.keyframe(Instant::now());
        }
        stage.source.compose()?;
        let texture = stage.converter.convert()?;
        if let Some(stats) = control.diagnostics.get() {
            stats.submitting(capture_us);
        }
        stage.encoder.encode(&texture, capture_us, force_keyframe).map_err(|e| stage.encoder_error(e))?;
        dirty = false;
        force_keyframe = false;
        last_feed = Instant::now();
    }
    Ok(())
}

/// When the encoder is opened again for the bitrate the link is given now. A running encoder is
/// asked for every change, and one that takes that has it at once. Quick Sync does not (it keeps
/// to the bitrate it was opened at, see [`Encoder::opened_bitrate`]), so Intel's encoder, and
/// only it ([`Encoder::keeps_opened_bitrate`]), is opened again when it runs at a bitrate far from
/// the link's. That costs a keyframe and about a fifth of a second, so it is done for large
/// changes only, a lower bitrate soon and a higher one rarely, when the screen stands still if it
/// does.
struct Reopen {
    /// When the encoder was last opened.
    last: Instant,
    /// Since when the link has been given a bitrate far above the encoder's.
    higher_since: Option<Instant>,
}

impl Reopen {
    fn new(now: Instant) -> Self {
        Self { last: now, higher_since: None }
    }

    /// Whether the encoder, opened at `opened`, is to be opened again for `target`; `still` says
    /// the screen stands still.
    fn due(&mut self, now: Instant, opened: u32, target: u32, still: bool) -> bool {
        let since = now.saturating_duration_since(self.last);
        if target as f64 * REOPEN_RATIO <= opened as f64 {
            self.higher_since = None;
            return since >= REOPEN_LOWER_AFTER;
        }
        if target as f64 >= opened as f64 * REOPEN_RATIO {
            let higher_for = now.saturating_duration_since(*self.higher_since.get_or_insert(now));
            return since >= REOPEN_HIGHER_AFTER && (still || higher_for >= REOPEN_HIGHER_WAITS);
        }
        self.higher_since = None;
        false
    }

    /// The encoder was opened again, or that was tried.
    fn reopened(&mut self, now: Instant) {
        *self = Self::new(now);
    }
}

/// Builds the capture stage, retrying for a while: right after a mode change, a UAC prompt or a
/// session switch the desktop is briefly not duplicable.
///
/// While the screen is on a secure desktop (locked, signing in, a UAC prompt) it waits without a
/// limit instead, for as long as the session lasts: that is the screen of a machine somebody may
/// unlock, not a failure. A process of the signed-in user cannot show that desktop or type on it,
/// and its input meanwhile reaches nothing. A SYSTEM process moves to that desktop instead and
/// shows it (see [`crate::desktop`]).
fn build_stage(settings: &VideoSettings, fps: u32, control: &VideoControl, bitrate: u32) -> Result<Stage> {
    let mut started = Instant::now();
    let mut delay = Duration::from_millis(50);
    let mut secure_since: Option<Instant> = None;
    loop {
        // A SYSTEM process moves to the input desktop, whichever it is, and captures it.
        let on_input_desktop = crate::desktop::follow_input();
        // While the desktop cannot even be opened, a new device and duplication would fail the
        // same way. They are not made over and over: on some drivers each one leaks a little.
        if secure_since.is_some() && !on_input_desktop {
            if control.stopped() {
                return Err(anyhow!("the screen was on a secure desktop until the session ended"));
            }
            std::thread::sleep(SECURE_DESKTOP_POLL);
            continue;
        }
        let stage = if settings.all { Stage::all(fps, control, bitrate) } else { Stage::new(settings, fps, control, bitrate) };
        match stage {
            Ok(stage) => {
                if let Some(since) = secure_since {
                    log::info!("the screen came back from a secure desktop after {} s", since.elapsed().as_secs());
                }
                return Ok(stage);
            }
            Err(e) if !control.stopped() && on_secure_desktop(&e) => {
                if secure_since.is_none() {
                    log::info!("the screen is on a secure desktop (locked, signing in, or a UAC prompt); waiting for it");
                    secure_since = Some(Instant::now());
                }
                // The usual retries count from when the desktop is back.
                started = Instant::now();
                delay = Duration::from_millis(50);
                std::thread::sleep(SECURE_DESKTOP_POLL);
            }
            Err(e) if started.elapsed() < Duration::from_secs(15) && !control.stopped() => {
                log::debug!("capture not available yet: {e:#}");
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(500));
            }
            Err(e) => return Err(e).context("starting screen capture"),
        }
    }
}

/// How often a secure desktop is looked at to see whether the screen is back.
const SECURE_DESKTOP_POLL: Duration = Duration::from_millis(500);

/// Whether capture failed because the screen is on a desktop this process may not see:
/// `DuplicateOutput` answers access denied for the secure desktop, and only for it.
fn on_secure_desktop(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<windows::core::Error>())
        .any(|cause| cause.code() == windows::Win32::Foundation::E_ACCESSDENIED)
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

/// Whether every display can be put into one picture here: they are all driven by one adapter.
/// Asked with every list of displays that is sent, so the answer is kept for a moment.
pub(super) fn shows_all() -> bool {
    static KNOWN: std::sync::Mutex<Option<(Instant, bool)>> = std::sync::Mutex::new(None);
    let mut known = KNOWN.lock().unwrap();
    match *known {
        Some((at, answer)) if at.elapsed() < Duration::from_secs(1) => answer,
        _ => {
            let answer = d3d::enumerate_displays().is_ok_and(|displays| all::on_one_adapter(&displays));
            *known = Some((Instant::now(), answer));
            answer
        }
    }
}

pub(super) fn display_rects() -> Result<Vec<super::DisplayRect>> {
    Ok(d3d::enumerate_displays()?.into_iter().map(|d| d.rect).collect())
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

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// The capture loop on the real screen while the link's bitrate goes from 5.4 to 20 Mbit/s
    /// and back: when the encoder is opened again, and how large its keyframes are. Prints a
    /// table; run with `--ignored --nocapture`.
    #[test]
    #[ignore = "a measurement on the real screen, not a check"]
    fn the_encoder_follows_the_links_bitrate() {
        use std::sync::atomic::AtomicU64;
        let target = Arc::new(AtomicU64::new(5_400_000));
        let control = VideoControl::new(target.clone());
        let started = Instant::now();
        let driver = {
            let (control, target) = (control.clone(), target.clone());
            std::thread::spawn(move || {
                for (at, bitrate) in [(1_000, 20_000_000), (13_000, 5_400_000), (17_000, 0)] {
                    std::thread::sleep(MS(at).saturating_sub(started.elapsed()));
                    if bitrate == 0 {
                        control.stop();
                    } else {
                        target.store(bitrate, Ordering::Relaxed);
                        println!("{:6} ms: the link is given {} kbit/s", started.elapsed().as_millis(), bitrate / 1000);
                    }
                }
            })
        };
        let (mut second, mut bytes, mut frames) = (0u128, 0usize, 0usize);
        let settings = VideoSettings { fps: 60, display: 0, all: false, constant_rate: false };
        run(settings, control, |event| {
            if let VideoEvent::Frame(frame) = event {
                let at = started.elapsed().as_millis();
                if frame.keyframe {
                    println!("{at:6} ms: keyframe of {} bytes", frame.data.len());
                }
                if at / 1000 != second {
                    if frames > 0 {
                        println!("{:6} ms: {frames} pictures, {bytes} bytes in the second before", second * 1000);
                    }
                    (second, bytes, frames) = (at / 1000, 0, 0);
                }
                bytes += frame.data.len();
                frames += 1;
            }
        })
        .unwrap();
        driver.join().unwrap();
    }

    /// Which picture sizes this machine's encoder opens for, around the limits the picture of
    /// every display is held to. Prints a table; run with `--ignored --nocapture`.
    #[test]
    #[ignore = "a measurement on this machine's encoder, not a check"]
    fn the_picture_sizes_the_encoder_opens_for() {
        let displays = d3d::enumerate_displays().unwrap();
        let device = d3d::create_device(&displays[0].adapter).unwrap();
        for (width, height) in [(3840, 800), (4096, 852), (4096, 2304), (4098, 854), (5120, 1066), (7680, 1600), (8192, 1706)] {
            match Encoder::new(&device, width, height, 60, 8_000_000) {
                Ok(encoder) => println!("{width}x{height}: opened by {}", encoder.name()),
                Err(e) => println!("{width}x{height}: refused ({e:#})"),
            }
        }
        // The picture of every display asks for the displays again once a second, on the
        // capture thread.
        let started = Instant::now();
        for _ in 0..20 {
            display_rects().unwrap();
        }
        println!("asking for the displays: {:.2} ms", started.elapsed().as_secs_f64() * 1000.0 / 20.0);
    }

    #[test]
    fn a_bitrate_close_to_the_encoders_keeps_it() {
        let start = Instant::now();
        let mut reopen = Reopen::new(start);
        let later = start + MS(60_000);
        assert!(!reopen.due(later, 6_000_000, 8_000_000, true));
        assert!(!reopen.due(later, 6_000_000, 4_500_000, true));
    }

    #[test]
    fn a_much_lower_bitrate_opens_the_encoder_again_soon() {
        let start = Instant::now();
        let mut reopen = Reopen::new(start);
        assert!(!reopen.due(start + MS(1_000), 20_000_000, 6_000_000, false));
        assert!(reopen.due(start + REOPEN_LOWER_AFTER, 20_000_000, 6_000_000, false), "moving or not");
    }

    #[test]
    fn a_much_higher_bitrate_waits_for_a_still_screen_for_a_while() {
        let start = Instant::now();
        let mut reopen = Reopen::new(start);
        let after = start + REOPEN_HIGHER_AFTER;
        assert!(!reopen.due(after - MS(1), 5_400_000, 20_000_000, true), "not that soon after the last");
        assert!(!reopen.due(after, 5_400_000, 20_000_000, false), "the screen moves");
        assert!(reopen.due(after + MS(100), 5_400_000, 20_000_000, true), "it stands still");
        // The wait counts from when the higher bitrate was first seen.
        let seen = after - MS(1);
        assert!(!reopen.due(seen + REOPEN_HIGHER_WAITS - MS(1), 5_400_000, 20_000_000, false));
        assert!(reopen.due(seen + REOPEN_HIGHER_WAITS, 5_400_000, 20_000_000, false), "it never stands still");
        reopen.reopened(seen + REOPEN_HIGHER_WAITS);
        assert!(!reopen.due(seen + REOPEN_HIGHER_WAITS + MS(100), 5_400_000, 20_000_000, true));
    }

    #[test]
    fn a_higher_bitrate_that_comes_and_goes_starts_its_wait_over() {
        let start = Instant::now();
        let mut reopen = Reopen::new(start);
        let after = start + REOPEN_HIGHER_AFTER;
        assert!(!reopen.due(after, 5_400_000, 20_000_000, false));
        assert!(!reopen.due(after + MS(1_000), 5_400_000, 6_000_000, false));
        assert!(!reopen.due(after + REOPEN_HIGHER_WAITS, 5_400_000, 20_000_000, false));
    }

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
    fn only_access_denied_means_a_secure_desktop() {
        use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL};
        let denied: Result<()> = Err(windows::core::Error::from(E_ACCESSDENIED)).context("DuplicateOutput");
        assert!(on_secure_desktop(&denied.unwrap_err()), "the lock screen, sign-in or a UAC prompt");
        let other: Result<()> = Err(windows::core::Error::from(E_FAIL)).context("DuplicateOutput");
        assert!(!on_secure_desktop(&other.unwrap_err()), "any other failure keeps its time limit");
        assert!(!on_secure_desktop(&anyhow!("no display")));
    }

    #[test]
    fn the_hardware_default_is_no_refresh_rate() {
        assert_eq!(known_hz(0), None);
        assert_eq!(known_hz(1), None);
        assert_eq!(known_hz(59), Some(59));
        assert_eq!(known_hz(120), Some(120));
    }
}
