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
    /// The screen changed at `last`; `sent` is what was encoded since it started changing, and
    /// `owed` what is left of the refining of a large change that this one broke into. `whole`:
    /// the whole picture went again as a keyframe, which is refined as a large change.
    Moving { last: Instant, sent: usize, owed: Option<Owed>, whole: bool },
    /// The screen has stood still since `since`, after refining for `before` already.
    Still { since: Instant, before: Duration, passes: u32, spent: usize, large: bool },
}

/// How far the refining of a large change had got when a small change broke into it.
#[derive(Clone, Copy)]
struct Owed {
    spent: usize,
    refined: Duration,
}

impl Refine {
    pub fn new(width: u32, height: u32) -> Self {
        Self { budget: (width as f64 * height as f64 * BYTES_PER_PIXEL) as usize, state: State::Done }
    }

    /// The screen shows something new. Refining what was there before stops at once, and what
    /// was left of it is not forgotten: a scroll bar that fades, a caret that blinks or the last
    /// pixel of a scroll that eases out leaves the rest of the screen as coarse as it was.
    pub fn changed(&mut self, now: Instant) {
        let (sent, owed, whole) = match self.state {
            State::Moving { sent, owed, whole, .. } => (sent, owed, whole),
            State::Still { since, before, spent, large: true, .. } => {
                (0, Some(Owed { spent, refined: before + now.saturating_duration_since(since) }), false)
            }
            _ => (0, None, false),
        };
        self.state = State::Moving { last: now, sent, owed, whole };
    }

    /// The whole picture is sent again as a keyframe: one the viewer asked for after a loss, the
    /// first after a pause, or a new encoder's. It is as coarse as the bitrate makes a whole
    /// picture, whatever was refined before, and is refined in full as a large change. Without
    /// this, a keyframe on a still screen that had been refined stayed coarse until the screen
    /// changed, and one in the middle of refining spent the rest of its bytes.
    pub fn keyframe(&mut self, now: Instant) {
        self.state = State::Moving { last: now, sent: 0, owed: None, whole: true };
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
    /// only a few passes, or what was left of a large change it broke into.
    /// Call when a pass could be given (the encoder takes a picture, one is due); a pass that
    /// is then given is told with [`Refine::gave`].
    pub fn due(&mut self, now: Instant, share: usize) -> bool {
        if let State::Moving { last, sent, owed, whole } = self.state {
            if now.saturating_duration_since(last) < STILL_AFTER {
                return false;
            }
            let large = whole || sent >= LARGE_CHANGE * share;
            self.state = match owed {
                // A small change after a large one: the large one's refining carries on.
                Some(owed) if !large => {
                    State::Still { since: now, before: owed.refined, passes: 0, spent: owed.spent, large: true }
                }
                _ => State::Still { since: now, before: Duration::ZERO, passes: 0, spent: 0, large },
            };
        }
        let State::Still { since, before, passes, spent, large } = self.state else { return false };
        let refined = before + now.saturating_duration_since(since);
        let wanted = passes < FEW_PASSES || (large && spent < self.budget && refined < LONGEST);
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
    fn a_keyframe_on_a_still_screen_is_refined_in_full() {
        let mut refine = Refine::new(2560, 1600);
        let start = Instant::now();
        refine.changed(start);
        refine.encoded(7_312);
        let (_, took) = run(&mut refine, start + STILL_AFTER, 300);
        // Done refining a small change, the viewer asks for a keyframe; then, halfway through
        // refining that, another.
        let asked = start + STILL_AFTER + took + Duration::from_secs(1);
        refine.keyframe(asked);
        refine.encoded(15_000);
        assert!(refine.due(asked + STILL_AFTER, SHARE));
        for _ in 0..40 {
            refine.gave();
            refine.encoded(20_000);
        }
        let again = asked + Duration::from_secs(1);
        refine.keyframe(again);
        refine.encoded(900_000);
        // 1.6 MB in passes of 20 kB, the keyframe's own bytes not counted.
        assert_eq!(run(&mut refine, again + STILL_AFTER, 20_000).0, 82);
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
    }

    #[test]
    fn a_small_change_after_a_small_one_gets_a_few_passes_again() {
        let mut refine = Refine::new(2560, 1600);
        let start = Instant::now();
        refine.changed(start);
        refine.encoded(7_000);
        assert!(refine.due(start + STILL_AFTER, SHARE));
        refine.gave();
        let moved = start + STILL_AFTER + Duration::from_millis(16);
        refine.changed(moved);
        refine.encoded(200);
        assert_eq!(run(&mut refine, moved + STILL_AFTER, 200).0, FEW_PASSES);
    }

    #[test]
    fn a_small_change_does_not_forget_what_a_large_one_is_owed() {
        let mut refine = Refine::new(2560, 1600);
        let start = Instant::now();
        refine.changed(start);
        refine.encoded(45_000);
        // A second of refining, 500 kB of it.
        let mut now = start + STILL_AFTER;
        for _ in 0..50 {
            assert!(refine.due(now, SHARE));
            refine.gave();
            refine.encoded(10_000);
            now += Duration::from_millis(20);
        }
        // The scroll bar fades: a few hundred bytes.
        refine.changed(now);
        refine.encoded(400);
        now += STILL_AFTER;
        // What is left: the rest of the bytes, in the rest of the time.
        let (passes, took) = run(&mut refine, now, 10_000);
        assert_eq!(passes, 114, "1.6 MB less the 500 kB spent, in passes of 10 kB");
        assert!(took < LONGEST - Duration::from_secs(1), "{took:?}");
    }

    #[test]
    fn a_caret_that_keeps_blinking_does_not_make_refining_endless() {
        let mut refine = Refine::new(2560, 1600);
        let start = Instant::now();
        refine.changed(start);
        refine.encoded(45_000);
        let mut now = start;
        let mut passes = 0;
        // A blink every half second, and passes of almost nothing in between.
        for _ in 0..40 {
            now += STILL_AFTER;
            let blink = now + Duration::from_millis(450);
            while now < blink && refine.due(now, SHARE) {
                refine.gave();
                refine.encoded(152);
                passes += 1;
                now += Duration::from_millis(16);
            }
            now = blink;
            refine.changed(now);
            refine.encoded(7_000);
        }
        // Three seconds of refining, and then three passes for each blink.
        assert!(passes < 188 + 40 * FEW_PASSES + 30, "{passes}");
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
