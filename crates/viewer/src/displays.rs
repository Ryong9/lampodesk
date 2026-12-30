//! A selection is complete when both the host reply and a picture from that capture
//! have arrived. Reliable control and RTP can reach the window in either order.
use lampodesk_proto::{DisplayState, MAX_DISPLAYS};
use std::time::{Duration, Instant};

/// A display as the toolbar shows it. The host lists its displays with the primary one first;
/// the toolbar shows them as they stand on the host's desk, from the left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tab {
    /// What the tab says: 1 for the display furthest left.
    pub label: u32,
    /// The display's place in the host's list, which is what a selection asks for.
    pub number: u32,
    pub primary: bool,
    pub width: u32,
    pub height: u32,
}

/// What a selection is called by when it is of every display in one picture. No host has
/// this many displays: a list is at most [`MAX_DISPLAYS`] long.
pub(crate) const ALL: u32 = u32::MAX;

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

    /// Whether `number` can be asked for: a display's number, [`ALL`], or zero for the list.
    pub fn can_select(&self, number: u32) -> bool {
        !self.busy()
            && self.state.as_ref().is_some_and(|state| match number {
                ALL => state.all_offered && !state.all,
                // The display shown before every display was is not what is shown now.
                number => (state.all || number != state.active) && number as usize <= state.displays.len(),
            })
    }

    /// Whether the host has every display in one picture to offer, or is showing that.
    pub fn all_offered(&self) -> bool {
        self.state.as_ref().is_some_and(|state| state.all_offered || state.all)
    }

    /// The displays from left to right, and from the top down where one stands above another.
    /// A host that does not say where they stand has them all in one place, and they keep
    /// the host's order.
    pub fn tabs(&self) -> Vec<Tab> {
        let Some(state) = &self.state else { return Vec::new() };
        let mut order: Vec<usize> = (0..state.displays.len()).collect();
        order.sort_by_key(|&index| (state.displays[index].x, state.displays[index].y));
        order
            .into_iter()
            .enumerate()
            .map(|(place, index)| Tab {
                label: place as u32 + 1,
                number: index as u32 + 1,
                primary: index == 0,
                width: state.displays[index].width,
                height: state.displays[index].height,
            })
            .collect()
    }

    /// The display to show as chosen, by the host's number, or [`ALL`]: the one being
    /// switched to while a switch is under way, since that is where the person just pointed.
    pub fn chosen(&self) -> u32 {
        self.pending.unwrap_or_else(|| self.state.as_ref().map_or(0, |state| if state.all { ALL } else { state.active }))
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
        let requested = if state.all_requested { ALL } else { state.requested };
        if requested != 0 {
            if self.pending != Some(requested) {
                return;
            }
            self.pending = None;
            self.failed = if requested == ALL { !state.all } else { state.all || state.active != requested };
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
            displays: vec![DisplaySize { width: 1920, height: 1080, x: 0, y: 0 }; 2],
            active,
            requested,
            first_capture_us,
            ..Default::default()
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

    fn placed(at: &[(i32, i32)]) -> Displays {
        let mut picker = Displays::default();
        picker.receive(DisplayState {
            displays: at.iter().map(|&(x, y)| DisplaySize { width: 1920, height: 1080, x, y }).collect(),
            active: 1,
            ..Default::default()
        });
        picker
    }

    #[test]
    fn tabs_run_from_the_left_whatever_order_the_host_lists_its_displays_in() {
        // The primary display in the middle of three: the host lists it first.
        let tabs = placed(&[(0, 0), (1920, 0), (-1920, 0)]).tabs();
        assert_eq!(tabs.iter().map(|t| (t.label, t.number, t.primary)).collect::<Vec<_>>(),
            [(1, 3, false), (2, 1, true), (3, 2, false)]);
        // One above another at the same edge: the upper one first.
        let tabs = placed(&[(0, 0), (0, -1080)]).tabs();
        assert_eq!(tabs.iter().map(|t| (t.label, t.number)).collect::<Vec<_>>(), [(1, 2), (2, 1)]);
    }

    #[test]
    fn a_host_that_does_not_say_where_its_displays_stand_keeps_its_own_order() {
        let tabs = placed(&[(0, 0), (0, 0), (0, 0)]).tabs();
        assert_eq!(tabs.iter().map(|t| (t.label, t.number, t.primary)).collect::<Vec<_>>(),
            [(1, 1, true), (2, 2, false), (3, 3, false)]);
        assert!(Displays::default().tabs().is_empty());
    }

    #[test]
    fn the_display_pointed_at_is_the_chosen_one_while_it_is_being_opened() {
        let mut picker = placed(&[(0, 0), (1920, 0)]);
        assert_eq!(picker.chosen(), 1);
        picker.selecting(2);
        assert_eq!(picker.chosen(), 2);
        picker.receive(state(2, 1, 0));
        assert!(picker.failed);
        assert_eq!(picker.chosen(), 1);
    }

    #[test]
    fn every_display_is_chosen_like_a_display_where_the_host_offers_it() {
        let offered = |all, all_requested, first_capture_us| DisplayState {
            all,
            all_offered: true,
            all_requested,
            ..state(0, 1, first_capture_us)
        };
        // A host that does not say it offers it is not asked.
        let mut picker = placed(&[(0, 0), (1920, 0)]);
        assert!(!picker.all_offered() && !picker.can_select(ALL));

        picker.receive(offered(false, false, 0));
        assert!(picker.all_offered() && picker.can_select(ALL));
        picker.selecting(ALL);
        assert_eq!(picker.chosen(), ALL);
        // An answer to something else does not end the wait.
        picker.receive(state(2, 2, 50));
        assert!(picker.busy() && picker.chosen() == ALL);
        picker.receive(offered(true, true, 100));
        assert!(!picker.failed && picker.busy());
        assert!(picker.presented(100));
        assert_eq!(picker.chosen(), ALL);
        // Shown: not asked for again, and the display shown before can be gone back to.
        assert!(!picker.can_select(ALL));
        assert!(picker.can_select(1) && picker.can_select(2));
        picker.selecting(1);
        picker.receive(DisplayState { all_offered: true, ..state(1, 1, 200) });
        assert!(!picker.failed);
        assert!(picker.presented(200));
        assert_eq!(picker.chosen(), 1);

        // A host that could not open it says so, and what was shown stays chosen.
        picker.selecting(ALL);
        picker.receive(offered(false, true, 0));
        assert!(picker.failed && !picker.busy());
        assert_eq!(picker.chosen(), 1);
        // A display asked for while every display stays up was not opened either.
        let mut picker = placed(&[(0, 0), (1920, 0)]);
        picker.receive(offered(true, false, 0));
        picker.selecting(2);
        picker.receive(DisplayState { requested: 2, ..offered(true, false, 0) });
        assert!(picker.failed && picker.chosen() == ALL);
    }
}
