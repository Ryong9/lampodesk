//! Bringing a screen that stands still to full quality.
//!
//! While the screen changes, a picture gets the share of the bitrate that one frame is worth,
//! and the encoder makes it as coarse as that takes. When the screen then stands still nothing
//! more is sent, and what the viewer is left looking at is that last, coarse picture, traces of
//! what was there before included, until that part of the screen happens to change again.
//!
//! Giving the encoder the same picture again and nothing else is slow and dear: it spends the
//! whole bitrate and makes the picture finer only little by little (measured with VideoToolbox
//! in real time: 2560x1600 at 5.4 Mbit/s, off by 8.7 levels after one change, by 4.5 two
//! seconds later and by 1.7 after four seconds and 2.6 MB). It is better told how fine the
//! picture is to be. So the still picture is given again a few times, the encoder held to a
//! finer quantizer each time, and each pass waits for as long as the bytes of the one before
//! take at the bitrate: the link carries no more than it was promised, and the picture is clean
//! in half the time and data (the same screen: off by 2.3 after two and a half seconds and
//! 1.3 MB; a screen of text and windows takes far less than one of grain).
//!
//! This is the rule: when a pass is due and how fine it is. The capture loops of each platform
//! hold their encoder to the quantizer and feed it.

use std::time::Duration;

/// The quantizers the encoder is held to, one pass each, coarsest first. H.264's go from 0,
/// finest, to 51. The steps are small so that no single pass is a burst the link has to
/// swallow; the last is repeated, since the first pass at a quantizer does not get all of the
/// picture there.
pub const LADDER: [u32; 10] = [40, 38, 36, 34, 32, 30, 28, 26, 24, 24];

/// How long the screen has to stand still before the first pass: something that is still
/// moving, a frame late, is not worth refining.
pub const SETTLE: Duration = Duration::from_millis(100);
/// The least time between two passes.
pub const MIN_GAP: Duration = Duration::from_millis(33);
/// The wait after a pass the encoder left out to keep to its rate.
pub const RETRY_GAP: Duration = Duration::from_millis(50);
/// A picture that is not clean by now is left as it is: an encoder that leaves every pass out,
/// or a bitrate at which the passes would take for ever.
pub const GIVE_UP: Duration = Duration::from_secs(10);

/// Where the refining of the picture now on screen stands.
#[derive(Debug)]
pub struct Refine {
    /// The next of [`LADDER`]; its length when there is nothing left to do.
    step: usize,
    /// The least time between the last picture given to the encoder and the next pass.
    gap: Duration,
    /// The encoder is held to a quantizer and has to be let go before anything else is encoded.
    held: bool,
    /// The finest the next picture that is not a pass is to be: see [`Self::ease`].
    ease: Option<u32>,
}

impl Refine {
    /// Nothing to refine: before the first picture.
    pub fn idle() -> Self {
        Self { step: LADDER.len(), gap: MIN_GAP, held: false, ease: None }
    }

    /// The screen changed, or the encoder was given a keyframe to make: the picture that is
    /// there now is owed its passes from the start.
    pub fn screen_changed(&mut self) {
        self.step = 0;
        self.gap = MIN_GAP;
    }

    /// Nobody is watching, or the encoder is another one: nothing is owed.
    pub fn stop(&mut self) {
        self.step = LADDER.len();
    }

    /// The quantizer to hold the encoder to for a pass, if one is due: the screen has stood
    /// still for `still_for`, and the encoder was last given a picture `since_feed` ago.
    pub fn due(&self, still_for: Duration, since_feed: Duration) -> Option<u32> {
        let quantizer = *LADDER.get(self.step)?;
        (still_for >= SETTLE && still_for < GIVE_UP && since_feed >= self.gap).then_some(quantizer)
    }

    /// How long until a pass may be due, for a loop that sleeps: `None` when none is owed.
    pub fn wait(&self, still_for: Duration, since_feed: Duration) -> Option<Duration> {
        if self.step >= LADDER.len() || still_for >= GIVE_UP {
            return None;
        }
        Some(SETTLE.saturating_sub(still_for).max(self.gap.saturating_sub(since_feed)))
    }

    /// The encoder was held to the quantizer of the pass that was due.
    pub fn held(&mut self) {
        self.held = true;
    }

    /// Whether the encoder is held to a quantizer and has to be let go: asked before anything
    /// that is not a pass is encoded, and when the passes are over.
    pub fn is_held(&self) -> bool {
        self.held
    }

    /// The encoder was let go. Not before it took that: one still held makes of a screen that
    /// moves pictures far larger than the rate allows, and has to be asked again.
    pub fn let_go(&mut self) {
        self.held = false;
    }

    /// What became of a pass: `bytes` of picture at `bitrate` bits a second, or `None` when the
    /// encoder left it out. The next pass waits for as long as those bytes take.
    pub fn passed(&mut self, bytes: Option<usize>, bitrate: u32) {
        match bytes {
            Some(bytes) => {
                let seconds = bytes as f64 * 8.0 / bitrate.max(1) as f64;
                let took = Duration::from_secs_f64(seconds.min(GIVE_UP.as_secs_f64()));
                // The first pass that cost more than pictures do at this rate: the picture was
                // coarser than its quantizer, and no coarser than the one before it.
                if took > MIN_GAP && self.ease.is_none() {
                    self.ease = Some(LADDER[self.step.saturating_sub(1).min(LADDER.len() - 1)]);
                }
                self.step += 1;
                self.gap = took.max(MIN_GAP);
            }
            // The same quantizer again, a little later.
            None => self.gap = RETRY_GAP,
        }
    }

    /// The finest the first picture of a screen that moves again is to be made, if the passes
    /// made the still one finer than the rate does: about as fine as the rate left it.
    ///
    /// An encoder goes on from the quantizer of its last picture and comes back to what the
    /// rate asks only over several pictures, each far larger than the rate allows; kept from
    /// being finer than this for one picture, it is back at once (measured with VideoToolbox
    /// in real time, 1280x720 at 1.2 Mbit/s: the first of a row of wholly new pictures 125 kB
    /// against 22 to 33 kB, where it is 9 to 53 kB after a screen left alone).
    ///
    /// Not after passes that cost next to nothing. At a rate that makes every picture fine
    /// there is nothing to come back from, and the floor would make the first picture of each
    /// movement coarser than all the others (seen in a session at 30 Mbit/s: 232 passes of
    /// some 900 bytes each).
    pub fn ease(&self) -> Option<u32> {
        self.ease
    }

    /// That picture has been made.
    pub fn eased(&mut self) {
        self.ease = None;
    }

    /// Whether every pass has been made.
    pub fn finished(&self) -> bool {
        self.step >= LADDER.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn nothing_is_refined_before_the_screen_has_changed_and_stood_still() {
        let mut refine = Refine::idle();
        assert_eq!(refine.due(MS(5_000), MS(5_000)), None);
        assert_eq!(refine.wait(MS(5_000), MS(5_000)), None);
        assert!(refine.finished());

        refine.screen_changed();
        assert!(!refine.finished());
        // Still moving a moment ago.
        assert_eq!(refine.due(MS(20), MS(20)), None);
        assert_eq!(refine.wait(MS(20), MS(20)), Some(MS(80)));
        // Still for long enough.
        assert_eq!(refine.due(SETTLE, SETTLE), Some(LADDER[0]));
        assert_eq!(refine.wait(SETTLE, SETTLE), Some(Duration::ZERO));
    }

    #[test]
    fn each_pass_is_finer_and_waits_for_the_bytes_of_the_one_before() {
        let mut refine = Refine::idle();
        refine.screen_changed();
        let mut last = u32::MAX;
        for (pass, quantizer) in LADDER.iter().enumerate() {
            assert_eq!(refine.due(MS(1_000), MS(60_000)), Some(*quantizer), "pass {pass}");
            assert!(*quantizer <= last, "never coarser again");
            last = *quantizer;
            refine.held();
            // 100 000 bytes at 8 Mbit/s take 100 ms.
            refine.passed(Some(100_000), 8_000_000);
            if pass + 1 < LADDER.len() {
                assert_eq!(refine.due(MS(1_000), MS(99)), None, "not before the bytes are through");
                assert_eq!(refine.wait(MS(1_000), MS(60)), Some(MS(40)));
                assert!(refine.due(MS(1_000), MS(100)).is_some());
            }
        }
        assert!(refine.finished());
        assert_eq!(refine.due(MS(1_000), MS(60_000)), None);
        // Held to a quantizer until let go: an encoder that did not take that is asked again.
        assert!(refine.is_held());
        assert!(refine.is_held());
        refine.let_go();
        assert!(!refine.is_held());
    }

    #[test]
    fn a_small_pass_is_followed_soon_and_a_pass_left_out_is_tried_again() {
        let mut refine = Refine::idle();
        refine.screen_changed();
        // A few hundred bytes are through at once: the least gap still holds.
        refine.passed(Some(300), 8_000_000);
        assert_eq!(refine.due(MS(1_000), MS(32)), None);
        assert_eq!(refine.due(MS(1_000), MS(33)), Some(LADDER[1]));
        // Left out: the same quantizer, a little later.
        refine.passed(None, 8_000_000);
        assert_eq!(refine.due(MS(1_000), MS(49)), None);
        assert_eq!(refine.due(MS(1_000), MS(50)), Some(LADDER[1]));
    }

    #[test]
    fn the_first_moving_picture_is_eased_only_after_passes_that_cost_something() {
        // Passes of next to nothing: the picture was as fine as the rate makes it already.
        let mut refine = Refine::idle();
        refine.screen_changed();
        for _ in LADDER {
            refine.passed(Some(900), 30_000_000);
        }
        assert!(refine.finished());
        assert_eq!(refine.ease(), None);

        // 20 000 bytes at 1.2 Mbit/s take 133 ms: the picture was coarser than this pass's
        // quantizer, and the pass before it cost nothing, so no coarser than that one's.
        let mut refine = Refine::idle();
        refine.screen_changed();
        refine.passed(Some(300), 1_200_000);
        refine.passed(Some(400), 1_200_000);
        assert_eq!(refine.ease(), None);
        refine.passed(Some(20_000), 1_200_000);
        assert_eq!(refine.ease(), Some(LADDER[1]));
        // Later passes cost more still; where it began to cost is what counts.
        refine.passed(Some(60_000), 1_200_000);
        assert_eq!(refine.ease(), Some(LADDER[1]));
        // The screen moves: the floor is still owed to the picture that shows it, and to no other.
        refine.screen_changed();
        assert_eq!(refine.ease(), Some(LADDER[1]));
        refine.eased();
        assert_eq!(refine.ease(), None);

        // The very first pass costs: all that is known is "coarser than where the passes begin".
        let mut refine = Refine::idle();
        refine.screen_changed();
        refine.passed(Some(50_000), 1_200_000);
        assert_eq!(refine.ease(), Some(LADDER[0]));
        // A pass the encoder left out says nothing.
        let mut refine = Refine::idle();
        refine.screen_changed();
        refine.passed(None, 1_200_000);
        assert_eq!(refine.ease(), None);
    }

    #[test]
    fn a_screen_that_changes_starts_over_and_one_nobody_watches_stops() {
        let mut refine = Refine::idle();
        refine.screen_changed();
        refine.held();
        refine.passed(Some(10_000), 8_000_000);
        refine.passed(Some(10_000), 8_000_000);
        // The screen moves: whoever encodes the new picture lets the encoder go first.
        assert!(refine.is_held());
        refine.let_go();
        refine.screen_changed();
        assert_eq!(refine.due(SETTLE, MS(1_000)), Some(LADDER[0]));
        refine.stop();
        assert_eq!(refine.due(MS(1_000), MS(1_000)), None);
        assert!(refine.finished());
    }

    #[test]
    fn a_picture_that_cannot_be_made_clean_is_given_up() {
        let mut refine = Refine::idle();
        refine.screen_changed();
        // An encoder that leaves every pass out.
        for _ in 0..500 {
            refine.passed(None, 500_000);
        }
        assert_eq!(refine.due(GIVE_UP - MS(1), MS(1_000)), Some(LADDER[0]));
        assert_eq!(refine.due(GIVE_UP, MS(1_000)), None);
        assert_eq!(refine.wait(GIVE_UP, MS(1_000)), None);
        // A bitrate of nothing does not make the wait endless.
        refine.passed(Some(1_000_000), 0);
        assert!(refine.wait(MS(1_000), Duration::ZERO).unwrap() <= GIVE_UP);
    }
}
