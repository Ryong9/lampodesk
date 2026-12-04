//! When a screen that has stopped changing is encoded again, and when that stops, on Windows.
//!
//! The macOS host's rule (`video::refine`) holds the encoder to a finer quantizer pass by pass.
//! Quick Sync takes no quantizer while it runs, so here the only way to a finer picture is to
//! let the encoder spend more bytes on it.
//!
//! An encoder squeezes what changes into the bitrate it has, so a screen that changed a lot (a
//! window opened, a page scrolled) is coarse at the moment it stops, and stays coarse: with
//! nothing new on screen nothing new is sent. Giving the encoder the same picture again lets it
//! spend on it what it could not while the screen moved.
//!
//! How much that takes was measured on Intel Quick Sync (Windows, CBR, 2560x1600, a page of text
//! scrolled or a photograph opened, then still). Its rate control counts pictures, not time: each
//! pass gets about one picture's share of the bitrate, however far apart the passes are, and
//! nothing set while it runs (bitrate, coarsest quantizer, rate control mode) changes what it does.
//! So the picture gets better only with the bytes spent on it: about 1.6 MB brings text back to
//! within half a step of brightness of the screen, which takes 0.4 to 1 s at 20 Mbit/s and 2 to
//! 3 s at 5.4 Mbit/s. Three passes, what there were before, left it 5 to 16 steps off.
//!
//! The end cannot be told from the size of the passes: at a high bitrate the encoder keeps
//! spending its share on a picture that no longer gets better, and at a low one it gives passes of
//! almost nothing for most of a second and then spends again.

use std::time::{Duration, Instant};

/// How long the screen must not change before it counts as still.
pub const STILL_AFTER: Duration = Duration::from_millis(80);
/// Passes every still screen gets, however small the change before it.
pub const FEW_PASSES: u32 = 3;
/// A change that took at least this many pictures' shares of the bitrate is a large one, and is
/// refined for longer. Quick Sync spends about two thirds of a share on a picture where only a
/// caret blinked, at every bitrate measured (2 to 20 Mbit/s); a window that opens or a page that
/// scrolls takes 3 to 20 shares.
pub const LARGE_CHANGE: usize = 2;
/// What a still screen is given after a large change, in bytes a pixel: 1.6 MB at 2560x1600.
pub const BYTES_PER_PIXEL: f64 = 0.4;
/// The longest a still screen is encoded again for. Passes go at the capture rate, so this is
/// also the longest the bitrate is spent on a screen that does not change.
pub const LONGEST: Duration = Duration::from_secs(3);

/// Decides when the picture on a screen that has stopped changing is to be encoded again.
pub struct Refine {
    /// What a still screen is given after a large change.
    budget: usize,
    state: State,
}

enum State {
    /// Nothing changed since the last refining ended.
    Done,
    /// The screen changed at `last`; `sent` is what was encoded since it started changing.
    Moving { last: Instant, sent: usize },
    /// The screen has stood still since `since`.
    Still { since: Instant, passes: u32, spent: usize, large: bool },
}

impl Refine {
    pub fn new(width: u32, height: u32) -> Self {
        Self { budget: (width as f64 * height as f64 * BYTES_PER_PIXEL) as usize, state: State::Done }
    }

    /// The screen shows something new. Refining what was there before stops at once.
    pub fn changed(&mut self, now: Instant) {
        let sent = match self.state {
            State::Moving { sent, .. } => sent,
            _ => 0,
        };
        self.state = State::Moving { last: now, sent };
    }

    /// The encoder gave `bytes`.
    pub fn encoded(&mut self, bytes: usize) {
        match &mut self.state {
            State::Moving { sent, .. } => *sent += bytes,
            State::Still { spent, .. } => *spent += bytes,
            State::Done => {}
        }
    }

    /// Nothing is owed any more: the encoder starts over (a pause, a new encoder).
    pub fn reset(&mut self) {
        self.state = State::Done;
    }

    /// Whether the picture is to be encoded again now. `share` is one picture's share of the
    /// bitrate: a change that took less than [`LARGE_CHANGE`] of them was not squeezed, and gets
    /// only a few passes.
    /// Call when a pass could be given (the encoder takes a picture, one is due); a pass that
    /// is then given is told with [`Refine::gave`].
    pub fn due(&mut self, now: Instant, share: usize) -> bool {
        if let State::Moving { last, sent } = self.state {
            if now.saturating_duration_since(last) < STILL_AFTER {
                return false;
            }
            self.state = State::Still { since: now, passes: 0, spent: 0, large: sent >= LARGE_CHANGE * share };
        }
        let State::Still { since, passes, spent, large } = self.state else { return false };
        let wanted = passes < FEW_PASSES
            || (large && spent < self.budget && now.saturating_duration_since(since) < LONGEST);
        if !wanted {
            self.state = State::Done;
        }
        wanted
    }

    /// A pass was given.
    pub fn gave(&mut self) {
        if let State::Still { passes, .. } = &mut self.state {
            *passes += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHARE: usize = 11_250;

    /// Gives passes every 16 ms while they are due, each of `bytes`, and says how many there were
    /// and how long they took.
    fn run(refine: &mut Refine, mut now: Instant, bytes: usize) -> (u32, Duration) {
        let started = now;
        let mut passes = 0;
        while refine.due(now, SHARE) {
            refine.gave();
            refine.encoded(bytes);
            passes += 1;
            now += Duration::from_millis(16);
            assert!(passes < 10_000);
        }
        (passes, now - started)
    }

    #[test]
    fn nothing_is_refined_before_anything_changed() {
        let mut refine = Refine::new(2560, 1600);
        assert!(!refine.due(Instant::now(), SHARE));
    }

    #[test]
    fn a_screen_that_still_moves_is_not_refined() {
        let mut refine = Refine::new(2560, 1600);
        let start = Instant::now();
        refine.changed(start);
        assert!(!refine.due(start + STILL_AFTER / 2, SHARE));
        assert!(refine.due(start + STILL_AFTER, SHARE));
    }

    #[test]
    fn a_small_change_gets_a_few_passes() {
        let mut refine = Refine::new(2560, 1600);
        let start = Instant::now();
        refine.changed(start);
        // A caret that blinked, as Quick Sync encodes it with room to spare.
        refine.encoded(7_312);
        assert_eq!(run(&mut refine, start + STILL_AFTER, 300).0, FEW_PASSES);
        assert!(!refine.due(start + Duration::from_secs(1), SHARE), "it is done until the screen changes again");
    }

    #[test]
    fn a_large_change_is_refined_until_its_bytes_are_spent() {
        let mut refine = Refine::new(2560, 1600);
        let start = Instant::now();
        refine.changed(start);
        refine.encoded(45_000);
        // 1.6 MB in passes of 20 kB.
        assert_eq!(run(&mut refine, start + STILL_AFTER, 20_000).0, 82);
    }

    #[test]
    fn a_large_change_is_refined_for_three_seconds_at_most() {
        let mut refine = Refine::new(2560, 1600);
        let start = Instant::now();
        refine.changed(start);
        refine.encoded(45_000);
        let (passes, took) = run(&mut refine, start + STILL_AFTER, 152);
        assert!(took >= LONGEST && took < LONGEST + Duration::from_millis(20), "{took:?}");
        assert_eq!(passes, 188);
    }

    #[test]
    fn many_small_changes_together_are_a_large_one() {
        let mut refine = Refine::new(2560, 1600);
        let start = Instant::now();
        for n in 0..30 {
            refine.changed(start + Duration::from_millis(16 * n));
            refine.encoded(1_000);
        }
        assert!(run(&mut refine, start + Duration::from_secs(1), 20_000).0 > FEW_PASSES);
    }

    #[test]
    fn a_change_stops_refining_at_once() {
        let mut refine = Refine::new(2560, 1600);
        let start = Instant::now();
        refine.changed(start);
        refine.encoded(45_000);
        assert!(refine.due(start + STILL_AFTER, SHARE));
        refine.gave();
        let moved = start + STILL_AFTER + Duration::from_millis(16);
        refine.changed(moved);
        assert!(!refine.due(moved + Duration::from_millis(16), SHARE));
        // And what that change sent decides what comes after it, not what was spent before.
        refine.encoded(200);
        assert_eq!(run(&mut refine, moved + STILL_AFTER, 200).0, FEW_PASSES);
    }

    #[test]
    fn a_reset_owes_nothing() {
        let mut refine = Refine::new(2560, 1600);
        let start = Instant::now();
        refine.changed(start);
        refine.encoded(45_000);
        refine.reset();
        assert!(!refine.due(start + Duration::from_secs(1), SHARE));
    }
}
