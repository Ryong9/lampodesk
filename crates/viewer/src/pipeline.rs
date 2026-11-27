//! The decode thread and the state it shares with the window.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::decode::{self, Frame};

/// One access unit as it came off the network (or out of a file).
pub struct AccessUnit {
    pub data: Vec<u8>,
    pub received: Instant,
}

/// A decoded picture waiting to be shown.
pub struct Decoded {
    pub frame: Frame,
    /// When the last packet of this picture arrived.
    pub received: Instant,
    pub decode_ms: f32,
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
    /// The newest decoded picture. The decoder overwrites it: if the UI falls behind, stale
    /// pictures are skipped rather than queued.
    latest: Mutex<Option<Decoded>>,
    /// Host clock minus viewer clock, in microseconds, as estimated from ping/pong. `i64::MIN`
    /// until the first estimate.
    clock_offset_us: AtomicI64,
    /// Set by the decoder when it cannot continue without a fresh keyframe.
    keyframe_needed: AtomicBool,
    /// Set when access units were dropped before they reached the decoder.
    gap: AtomicBool,
    /// Set while the window has been told of a new picture and has not looked yet.
    wake_pending: AtomicBool,
    decoder_name: Mutex<&'static str>,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            latest: Mutex::new(None),
            clock_offset_us: AtomicI64::new(i64::MIN),
            keyframe_needed: AtomicBool::new(false),
            gap: AtomicBool::new(false),
            wake_pending: AtomicBool::new(false),
            decoder_name: Mutex::new("none"),
        })
    }

    pub fn take_frame(&self) -> Option<Decoded> {
        self.latest.lock().unwrap().take()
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

    /// Notes that the stream cannot be decoded until the host sends a keyframe.
    pub fn request_keyframe(&self) {
        self.keyframe_needed.store(true, Ordering::Relaxed);
    }

    pub fn take_keyframe_request(&self) -> bool {
        self.keyframe_needed.swap(false, Ordering::Relaxed)
    }

    /// Notes that access units were dropped on their way to the decoder. What follows cannot be
    /// decoded until the next keyframe, which is asked for.
    pub fn note_gap(&self) {
        self.gap.store(true, Ordering::Relaxed);
        self.request_keyframe();
    }

    fn take_gap(&self) -> bool {
        self.gap.swap(false, Ordering::Relaxed)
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

/// Runs the decoder until the sender side of `units` is dropped. `wake` is called after each new
/// picture has been stored in `shared`.
pub fn run_decoder(
    units: Receiver<AccessUnit>,
    shared: Arc<Shared>,
    force_software: bool,
    wake: impl Fn(),
) -> anyhow::Result<()> {
    let mut decoder = decode::create_decoder(force_software)?;
    *shared.decoder_name.lock().unwrap() = decoder.name();
    log::info!("decoder: {}", decoder.name());

    let mut out = Vec::with_capacity(2);
    let mut consecutive_errors = 0u32;
    // Nothing can be decoded until a keyframe with parameter sets arrives.
    let mut synced = false;

    while let Ok(unit) = units.recv() {
        if shared.take_gap() {
            synced = false;
        }
        if !synced {
            if !lampodesk_core::h264::has_sps(&unit.data) {
                shared.keyframe_needed.store(true, Ordering::Relaxed);
                continue;
            }
            synced = true;
        }

        let timestamp_us = lampodesk_core::h264::parse_timing_sei(&unit.data).unwrap_or(0);
        let started = Instant::now();
        match decoder.decode(&unit.data, timestamp_us, &mut out) {
            Ok(()) => consecutive_errors = 0,
            Err(e) => {
                consecutive_errors += 1;
                log::warn!("decode error: {e:#}");
                // The decoder's reference pictures are now suspect; only a keyframe fixes that.
                synced = false;
                shared.keyframe_needed.store(true, Ordering::Relaxed);
                if consecutive_errors >= 3 {
                    log::warn!("recreating the decoder after repeated errors");
                    decoder = decode::create_decoder(force_software)?;
                    *shared.decoder_name.lock().unwrap() = decoder.name();
                    consecutive_errors = 0;
                }
                continue;
            }
        }
        let decode_ms = started.elapsed().as_secs_f32() * 1000.0;

        // Only the newest picture matters; anything older in `out` is already stale.
        if let Some(frame) = out.drain(..).last() {
            *shared.latest.lock().unwrap() = Some(Decoded { frame, received: unit.received, decode_ms });
            wake();
        }
    }
    Ok(())
}
