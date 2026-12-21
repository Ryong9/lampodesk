//! A selection is complete when both the host reply and a picture from that capture
//! have arrived. Reliable control and RTP can reach the window in either order.
use lampodesk_proto::{DisplayState, MAX_DISPLAYS};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct Displays {
    pub state: Option<DisplayState>,
    pending: Option<u32>,
    first_capture_us: u64,
    presented_us: u64,
    pub recover_at: Option<Instant>,
    pub failed: bool,
}

impl Displays {
    pub fn busy(&self) -> bool {
        self.pending.is_some() || self.first_capture_us != 0
    }

    pub fn can_select(&self, number: u32) -> bool {
        !self.busy()
            && self
                .state
                .as_ref()
                .is_some_and(|state| number != state.active && number as usize <= state.displays.len())
    }

    pub fn selecting(&mut self, number: u32) {
        self.failed = false;
        if number != 0 {
            self.pending = Some(number);
        }
    }

    pub fn receive(&mut self, state: DisplayState) {
        if state.displays.len() > MAX_DISPLAYS
            || state.active == 0
            || state.active as usize > state.displays.len()
            || state.displays.iter().any(|size| size.width == 0 || size.height == 0)
        {
            return;
        }
        if state.requested != 0 {
            if self.pending != Some(state.requested) {
                return;
            }
            self.pending = None;
            self.failed = state.active != state.requested;
        }
        if state.first_capture_us > self.presented_us {
            self.first_capture_us = state.first_capture_us;
            // The first IDR can be completely lost on a display that then stays still.
            self.recover_at = Some(Instant::now() + Duration::from_secs(2));
        }
        self.state = Some(state);
    }

    pub fn presented(&mut self, capture_us: u64) -> bool {
        self.presented_us = capture_us;
        if self.first_capture_us != 0 && capture_us >= self.first_capture_us {
            self.first_capture_us = 0;
            self.recover_at = None;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lampodesk_proto::DisplaySize;

    fn state(requested: u32, active: u32, first_capture_us: u64) -> DisplayState {
        DisplayState {
            displays: vec![DisplaySize { width: 1920, height: 1080 }; 2],
            active,
            requested,
            first_capture_us,
        }
    }

    #[test]
    fn same_size_requires_a_new_picture_even_when_the_reply_arrives_first() {
        let mut picker = Displays::default();
        assert!(!picker.can_select(2));
        picker.receive(state(0, 1, 0));
        assert!(picker.can_select(2));
        assert!(!picker.can_select(1) && !picker.can_select(3));
        picker.selecting(2);
        picker.receive(state(0, 1, 0));
        assert!(picker.busy());
        picker.receive(state(2, 2, 100));
        assert!(picker.recover_at.is_some());
        assert!(!picker.presented(99) && picker.busy());
        assert!(picker.presented(101) && picker.can_select(1));
        assert!(picker.recover_at.is_none());
    }

    #[test]
    fn picture_can_precede_confirmation_and_a_rejection_keeps_the_previous_display() {
        let mut picker = Displays::default();
        picker.receive(state(0, 1, 0));
        picker.selecting(2);
        picker.presented(105);
        assert!(picker.busy());
        picker.receive(state(2, 2, 100));
        assert!(!picker.busy());
        picker.selecting(1);
        picker.receive(state(1, 2, 0));
        assert!(picker.failed && !picker.busy() && picker.can_select(1));
    }
}
