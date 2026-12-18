//! The decode thread and the state it shares with the window.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::decode::{self, Frame};
use crate::video_stats::Timing;

/// One access unit as it came off the network (or out of a file).
pub struct AccessUnit {
    pub data: Vec<u8>,
    pub timing: Option<Timing>,
    pub received: Instant,
}

/// A decoded picture waiting to be shown.
pub struct Decoded {
    pub frame: Frame,
    /// When the decoder input was assembled.
    pub received: Instant,
    pub decode_ms: f32,
    pub timing: Option<Timing>,
    pub started: Instant,
    pub finished: Instant,
}

impl std::borrow::Borrow<Frame> for Decoded {
    fn borrow(&self) -> &Frame {
        &self.frame
    }
}

/// How many access units may wait for the decoder: two seconds' worth at 60 a second. A decoder
/// that falls further behind than this is not going to catch up by decoding all of it.
pub const UNIT_QUEUE: usize = 120;

/// The queue of access units from the network (or a file) to the decoder.
pub fn unit_queue() -> (SyncSender<AccessUnit>, Receiver<AccessUnit>) {
    std::sync::mpsc::sync_channel(UNIT_QUEUE)
}

/// State shared between the network, decode and UI threads.
pub struct Shared {
    pub video_stats: Mutex<crate::video_stats::Window>,
    /// Set from AuthOk; sessions without an authenticated Mac use physical key mapping.
    macos_host: AtomicBool,
    /// Set from AuthOk: the host has let this viewer in.
    authenticated: AtomicBool,
    /// The newest decoded picture. The decoder overwrites it: if the UI falls behind, stale
    /// pictures are skipped rather than queued.
    latest: Mutex<Option<Decoded>>,
    /// Host clock minus viewer clock, in microseconds, as estimated from ping/pong. `i64::MIN`
    /// until the first estimate.
    clock_offset_us: AtomicI64,
    /// A recovering decoder and a receiver waiting for missing data must not cancel
    /// one another's requests. Each video track contributes at most one waiter.
    decoder_gap: Mutex<Option<Instant>>,
    waiting_tracks: AtomicUsize,
    /// Set while the window has been told of a new picture and has not looked yet.
    wake_pending: AtomicBool,
    decoder_name: Mutex<&'static str>,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            video_stats: Mutex::default(),
            macos_host: AtomicBool::new(false),
            authenticated: AtomicBool::new(false),
            latest: Mutex::new(None),
            clock_offset_us: AtomicI64::new(i64::MIN),
            decoder_gap: Mutex::new(None),
            waiting_tracks: AtomicUsize::new(0),
            wake_pending: AtomicBool::new(false),
            decoder_name: Mutex::new("none"),
        })
    }

    pub fn take_frame(&self) -> Option<Decoded> {
        self.latest.lock().unwrap().take()
    }

    pub fn set_host_os(&self, os: &str) {
        self.macos_host.store(os == "macos", Ordering::Relaxed);
        self.authenticated.store(true, Ordering::Relaxed);
    }

    /// Whether the host has let this viewer in.
    pub fn authenticated(&self) -> bool {
        self.authenticated.load(Ordering::Relaxed)
    }

    pub fn macos_host(&self) -> bool {
        self.macos_host.load(Ordering::Relaxed)
    }

    pub fn set_clock_offset(&self, offset_us: i64) {
        self.clock_offset_us.store(offset_us, Ordering::Relaxed);
    }

    pub fn clock_offset(&self) -> Option<i64> {
        match self.clock_offset_us.load(Ordering::Relaxed) {
            i64::MIN => None,
            v => Some(v),
        }
    }

    pub fn keyframe_needed(&self) -> bool {
        self.waiting_tracks.load(Ordering::Relaxed) != 0 || self.decoder_gap.lock().unwrap().is_some()
    }

    /// A decode error can be reported while a newer frame is being dropped by the sender
    /// to the decoder queue. Only a keyframe after the latest gap can repair both.
    pub fn note_gap(&self, received: Instant) {
        let mut gap = self.decoder_gap.lock().unwrap();
        *gap = Some(gap.map_or(received, |previous| previous.max(received)));
    }

    fn decoder_recovered(&self, received: Instant) {
        let mut gap = self.decoder_gap.lock().unwrap();
        if gap.is_some_and(|lost| received > lost) {
            *gap = None;
        }
    }

    pub fn track_recovery(&self) -> TrackRecovery<'_> {
        TrackRecovery { tracks: &self.waiting_tracks, waiting: false }
    }

    /// Whether the window has to be told of a new picture: false while it has been told and
    /// has not looked. One wake-up serves any number of pictures, since the window only ever
    /// takes the newest; one for each would queue up behind a window that is busy.
    pub fn wake_needed(&self) -> bool {
        !self.wake_pending.swap(true, Ordering::AcqRel)
    }

    /// The window is about to look; the next picture needs a wake-up of its own.
    pub fn wake_taken(&self) {
        self.wake_pending.store(false, Ordering::Release);
    }

    pub fn decoder_name(&self) -> &'static str {
        *self.decoder_name.lock().unwrap()
    }
}

/// Keep the request active across timer ticks, and release it when the track ends.
pub struct TrackRecovery<'a> {
    tracks: &'a AtomicUsize,
    waiting: bool,
}

impl TrackRecovery<'_> {
    pub fn set_waiting(&mut self, waiting: bool) {
        if self.waiting == waiting {
            return;
        }
        self.waiting = waiting;
        if waiting {
            self.tracks.fetch_add(1, Ordering::Relaxed);
        } else {
            self.tracks.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for TrackRecovery<'_> {
    fn drop(&mut self) {
        self.set_waiting(false);
    }
}

/// Runs the decoder until the sender side of `units` is dropped. `wake` is called after each new
/// picture has been stored in `shared`.
pub fn run_decoder(
    units: Receiver<AccessUnit>,
    shared: Arc<Shared>,
    force_software: bool,
    wake: impl Fn(),
) -> anyhow::Result<()> {
    let mut decoder = pooled(|| decode::create_decoder(force_software))?;
    *shared.decoder_name.lock().unwrap() = decoder.name();
    log::info!("decoder: {}", decoder.name());

    let mut out = Vec::with_capacity(2);
    let mut recovery = Recovery::default();
    let mut started_decoding = false;

    // A decoder can return a picture from a previous call. Do not associate a
    // delayed frame with the current packet's timestamps. Keep metadata only.
    let mut pending = std::collections::VecDeque::new();
    while let Ok(unit) = units.recv() {
        if unit.timing.is_some() {
            shared.video_stats.lock().unwrap().dequeued();
        }
        let gap = *shared.decoder_gap.lock().unwrap();
        if gap.is_some_and(|lost| unit.received <= lost) {
            shared.video_stats.lock().unwrap().skipped(false);
            continue;
        }
        if gap.is_some() && !crate::rtp::recovery_picture(&unit.data) {
            shared.video_stats.lock().unwrap().skipped(false);
            continue;
        }
        if !started_decoding && !lampodesk_core::h264::has_sps(&unit.data) {
            shared.video_stats.lock().unwrap().skipped(false);
            shared.note_gap(unit.received);
            continue;
        }

        let timestamp_us = unit.timing.map_or_else(
            || lampodesk_core::h264::parse_timing_sei(&unit.data).unwrap_or(0),
            |t| t.capture_us,
        );
        let started = Instant::now();
        match pooled(|| decoder.decode(&unit.data, timestamp_us, &mut out)) {
            Ok(()) => {
                recovery.decoded();
                started_decoding = true;
                if gap.is_some() {
                    shared.decoder_recovered(unit.received);
                }
            }
            Err(e) => {
                shared.video_stats.lock().unwrap().skipped(true);
                pending.clear();
                log::warn!("decode error: {e:#}");
                // The decoder's reference pictures are now suspect; only a keyframe fixes that.
                shared.note_gap(unit.received);
                if let Some(software) = recovery.failed(decoder.is_software()) {
                    let replacement = if software {
                        log::warn!("{} keeps failing; switching to the software decoder", decoder.name());
                        pooled(|| decode::create_decoder(true))
                    } else {
                        log::warn!("recreating the decoder after repeated errors");
                        // Of the same kind: a viewer that went over to software stays there.
                        let software = force_software || decoder.is_software();
                        pooled(|| decode::create_decoder(software))
                    };
                    match replacement {
                        // The old one goes in a pool too: tearing a platform decoder down hands
                        // out objects of its own.
                        Ok(replacement) => pooled(|| drop(std::mem::replace(&mut decoder, replacement))),
                        // Without a software decoder in this build, the one there is stays.
                        Err(e) => log::warn!("no other decoder: {e:#}"),
                    }
                    *shared.decoder_name.lock().unwrap() = decoder.name();
                    log::info!("decoder: {}", decoder.name());
                }
                continue;
            }
        }
        let finished = Instant::now();
        let elapsed = finished - started;
        let decode_ms = elapsed.as_secs_f32() * 1000.0;
        if let Some(timing) = unit.timing {
            if pending.len() == UNIT_QUEUE {
                pending.pop_front();
            }
            pending.push_back((timing, started));
        }
        let mut newest = None;
        {
            let mut stats = shared.video_stats.lock().unwrap();
            stats.queue_wait = stats.queue_wait.max(started - unit.received);
            stats.decode_time = stats.decode_time.max(elapsed);
            stats.replaced(out.len().saturating_sub(1));
            for frame in &out {
                newest = pending.iter().position(|(t, _)| t.capture_us == frame.timestamp_us)
                    .and_then(|i| pending.remove(i));
                stats.decoded(finished, unit.timing.is_none() || newest.is_some());
            }
        }

        // Only the newest picture matters; anything older in 'out' is already stale.
        if let Some(frame) = out.drain(..).last() {
            let decoded = Decoded {
                frame, received: unit.received, decode_ms,
                timing: newest.map(|(t, _)| t),
                started: newest.map_or(started, |(_, at)| at),
                finished,
            };
            let replaced = shared.latest.lock().unwrap().replace(decoded).is_some();
            if replaced {
                shared.video_stats.lock().unwrap().replaced(1);
            }
            wake();
        }
    }
    pooled(|| drop(decoder));
    Ok(())
}

/// Runs `f` in an autorelease pool of its own. The decode thread has none and lives as long as the
/// session, so what VideoToolbox hands out on it would otherwise pile up until the window closes.
#[cfg(target_os = "macos")]
fn pooled<R>(f: impl FnOnce() -> R) -> R {
    objc2::rc::autoreleasepool(|_| f())
}

#[cfg(not(target_os = "macos"))]
fn pooled<R>(f: impl FnOnce() -> R) -> R {
    f()
}

/// When to give up on a decoder that keeps failing, and what to put in its place.
#[derive(Default)]
struct Recovery {
    /// Errors since the last access unit that decoded.
    errors: u32,
    /// Whether the decoder was already made anew since the last access unit that decoded.
    renewed: bool,
}

impl Recovery {
    /// Errors in a row that a decoder is allowed before it is replaced.
    const ERRORS: u32 = 3;

    fn decoded(&mut self) {
        *self = Self::default();
    }

    /// Notes a failed access unit. Returns `None` to carry on with the same decoder, or whether
    /// its replacement should be the software decoder: a platform decoder is first made anew,
    /// which cures one that broke along the way (after sleep, say), and given up on only if the
    /// new one fails just the same, as on a machine whose hardware cannot take this stream.
    fn failed(&mut self, software_now: bool) -> Option<bool> {
        self.errors += 1;
        if self.errors < Self::ERRORS {
            return None;
        }
        let to_software = self.renewed && !software_now;
        self.errors = 0;
        self.renewed = true;
        Some(to_software)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_recovery_requests_end_with_their_source() {
        let shared = Shared::new();
        let mut first = shared.track_recovery();
        let mut second = shared.track_recovery();
        first.set_waiting(true);
        first.set_waiting(true);
        second.set_waiting(true);
        first.set_waiting(false);
        assert!(shared.keyframe_needed());
        drop(second);
        assert!(!shared.keyframe_needed());
        let now = Instant::now();
        shared.note_gap(now);
        first.set_waiting(true);
        first.set_waiting(false);
        assert!(shared.keyframe_needed());
    }

    #[test]
    fn an_older_queued_picture_cannot_clear_a_newer_gap() {
        let shared = Shared::new();
        let now = Instant::now();
        let step = std::time::Duration::from_millis(1);
        shared.note_gap(now + step);
        shared.note_gap(now);
        shared.decoder_recovered(now + step);
        assert!(shared.keyframe_needed());
        shared.decoder_recovered(now + 2 * step);
        assert!(!shared.keyframe_needed());
    }

    fn fail(recovery: &mut Recovery, times: u32, software_now: bool) -> Vec<Option<bool>> {
        (0..times).map(|_| recovery.failed(software_now)).collect()
    }

    #[test]
    fn a_failing_platform_decoder_is_renewed_once_then_given_up_on() {
        let mut recovery = Recovery::default();
        assert_eq!(fail(&mut recovery, 3, false), [None, None, Some(false)], "made anew first");
        assert_eq!(fail(&mut recovery, 3, false), [None, None, Some(true)], "then the software decoder");
    }

    #[test]
    fn one_good_access_unit_starts_over() {
        let mut recovery = Recovery::default();
        fail(&mut recovery, 3, false);
        recovery.decoded();
        assert_eq!(fail(&mut recovery, 3, false), [None, None, Some(false)], "a decoder that worked again is not blamed");
    }

    #[test]
    fn the_software_decoder_is_only_ever_made_anew() {
        let mut recovery = Recovery::default();
        assert_eq!(fail(&mut recovery, 6, true), [None, None, Some(false), None, None, Some(false)]);
    }
}
