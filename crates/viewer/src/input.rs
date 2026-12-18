//! Translating local input into protocol messages.

use std::collections::HashMap;

use lampodesk_proto as proto;
use keycode::{KeyMap, KeyMapping};
use winit::event::MouseButton;
use winit::keyboard::{Key, NamedKey, NativeKeyCode, PhysicalKey};
use winit::platform::scancode::PhysicalKeyExtScancode;

const USB_PAGE_KEYBOARD: u16 = 0x07;
const USB_PAGE_CONSUMER: u16 = 0x0c;

/// Maps a physical key to its USB HID usage, encoded as `(usage page << 16) | usage`.
///
/// winit reports the platform's native scancode; the `keycode` table (derived from Chromium's)
/// turns that into the platform-neutral USB code the host understands.
pub fn usb_code(key: PhysicalKey) -> Option<u32> {
    let native = match key {
        // winit has no native macOS scancode for these consumer keys.
        // Preserve the physical key identity when the event already supplies it.
        #[cfg(target_os = "macos")]
        PhysicalKey::Code(winit::keyboard::KeyCode::MediaTrackNext) => return Some(0x0c_00b5),
        #[cfg(target_os = "macos")]
        PhysicalKey::Code(winit::keyboard::KeyCode::MediaPlayPause) => return Some(0x0c_00cd),
        PhysicalKey::Code(_) => key.to_scancode()?,
        PhysicalKey::Unidentified(NativeKeyCode::Windows(sc)) => sc as u32,
        PhysicalKey::Unidentified(NativeKeyCode::MacOS(sc)) => sc as u32,
        PhysicalKey::Unidentified(_) => return None,
    };
    let native = u16::try_from(native).ok()?;

    #[cfg(windows)]
    let mapping = KeyMapping::Win(native);
    #[cfg(target_os = "macos")]
    let mapping = KeyMapping::Mac(native);
    #[cfg(not(any(windows, target_os = "macos")))]
    let mapping = KeyMapping::Xkb(native);

    let map = KeyMap::from_key_mapping(mapping)
        .inspect_err(|_| log::debug!("unmapped physical={key:?}, lookup_scan={native:#06x}"))
        .ok()?;
    // The table does not expose the usage page. Media keys live on the consumer page; a key is on
    // the keyboard page exactly when looking its code up there gives the same key back.
    let page = match KeyMap::from_usb_code(USB_PAGE_KEYBOARD, map.usb) {
        Ok(same) if same.id == map.id => USB_PAGE_KEYBOARD,
        _ => USB_PAGE_CONSUMER,
    };
    Some(((page as u32) << 16) | map.usb as u32)
}

pub const USB_LANG1: u32 = 0x07_0090;
const USB_LANG2: u32 = 0x07_0091;

/// The Hangul/English and Hanja keys.
fn is_language_key(usb: u32) -> bool {
    matches!(usb, USB_LANG1 | USB_LANG2)
}

/// Whether this viewer's keyboard is laid out as a PC's: Control, Windows, Alt and then the
/// space bar. A Mac's has Control, Option, Command.
const PC_KEYBOARD: bool = !cfg!(target_os = "macos");

/// The key of a PC keyboard as the key in the same place on a Mac's: Alt, next to the space
/// bar, is Command, and the Windows key is Option. Alt+Tab is then the Mac's Command+Tab and
/// Alt+C its copy, under the same fingers. A Mac host takes the Windows key for Command by its
/// name, so the two are sent as each other.
fn in_the_place_on_a_mac(usb: u32) -> u32 {
    match usb {
        0x07_00e2 => 0x07_00e3,
        0x07_00e3 => 0x07_00e2,
        0x07_00e6 => 0x07_00e7,
        0x07_00e7 => 0x07_00e6,
        other => other,
    }
}

/// The key of a Mac's keyboard as a PC is sent it. Control is Control, Option is Alt and the
/// left Command is the Windows key, each by its name, so nothing is changed there. The right
/// Command is the Hangul/English key, which is what a Korean PC keyboard has right of the space
/// bar.
///
/// Not by place, as a PC keyboard goes to a Mac host: by place the left Command would be Alt,
/// and Alt+Tab would be Command+Tab, which macOS takes before a window is given it (so does it
/// Command+Space). Option with Tab, F4 or Space reaches the window, and so the host as Alt.
fn from_a_mac_to_a_pc(usb: u32) -> u32 {
    match usb {
        0x07_00e7 => USB_LANG1,
        other => other,
    }
}

/// The key as it is sent to the host, from a keyboard that is a PC's or a Mac's.
fn for_the_host(usb: u32, pc_keyboard: bool, macos_host: bool) -> u32 {
    match (pc_keyboard, macos_host) {
        (true, true) => in_the_place_on_a_mac(usb),
        (false, false) => from_a_mac_to_a_pc(usb),
        // The host has the same keyboard.
        _ => usb,
    }
}

/// Key-up and repeat use the usage chosen at key-down, even if the input layout changes.
#[derive(Default)]
pub struct HeldKeys(HashMap<PhysicalKey, u32>);

impl HeldKeys {
    pub fn update(
        &mut self,
        physical: PhysicalKey,
        logical: &Key,
        down: bool,
        repeat: bool,
        macos_host: bool,
        emit: impl FnMut(proto::Key),
    ) {
        self.update_on(PC_KEYBOARD, physical, logical, down, repeat, macos_host, emit)
    }

    /// [`Self::update`] for a viewer whose keyboard is a PC's, or is not.
    #[allow(clippy::too_many_arguments)]
    fn update_on(
        &mut self,
        pc_keyboard: bool,
        physical: PhysicalKey,
        logical: &Key,
        down: bool,
        repeat: bool,
        macos_host: bool,
        mut emit: impl FnMut(proto::Key),
    ) {
        let usb = if !down {
            let Some(usb) = self.0.remove(&physical) else { return };
            usb
        } else if repeat {
            let Some(&usb) = self.0.get(&physical) else { return };
            // A Mac host switches input sources on each language-key press, so a held key is
            // one press there. A Windows host is given a keyboard's own language key as the
            // keyboard gives it, repeats and all; a key that only stands for one (the right
            // Command of a Mac's keyboard) is one press there too.
            let stands_in = usb_code(physical).is_some_and(|own| own != usb);
            if is_language_key(usb) && (macos_host || stands_in) {
                return;
            }
            usb
        } else {
            let mapped = match (macos_host, logical) {
                (true, Key::Named(NamedKey::HangulMode)) => Some(USB_LANG1),
                (true, Key::Named(NamedKey::HanjaMode)) => Some(USB_LANG2),
                _ => usb_code(physical).map(|usb| for_the_host(usb, pc_keyboard, macos_host)),
            };
            // Some language keys have no key-up. A new press can have a different meaning.
            if let Some(old) = self.0.remove(&physical).filter(|old| Some(*old) != mapped) {
                emit(proto::Key { usb: old, down: false });
            }
            let Some(usb) = mapped else { return };
            self.0.insert(physical, usb);
            usb
        };
        if matches!(usb, 0x07_0090 | 0x07_0091 | 0x07_00e0..=0x07_00e7) {
            log::debug!("physical={physical:?}, usb={usb:#08x}, down={down}, repeat={repeat}");
        }
        emit(proto::Key { usb, down });
    }

    /// Presses the host's Hangul/English key for a shortcut such as Shift+Space. The host
    /// still holds the Shift or Ctrl of the shortcut, which it was sent as they went down: they
    /// are let go there first, so that it gets the key as the keyboard's own key gives it.
    /// Their release here is then not sent, being of keys no longer held. Alt stays held: let
    /// go with nothing pressed since, it would open the menu of the window in front there.
    pub fn press_hangul(&mut self, macos_host: bool, mut emit: impl FnMut(proto::Key)) {
        use winit::keyboard::KeyCode::{ControlLeft, ControlRight, ShiftLeft, ShiftRight};
        for held in [ShiftLeft, ShiftRight, ControlLeft, ControlRight] {
            let held = PhysicalKey::Code(held);
            if self.holds(held) {
                self.update(held, &Key::Unidentified(winit::keyboard::NativeKey::Unidentified), false, false, macos_host, &mut emit);
            }
        }
        // Pressed and let go: every press is a switch, and nothing is left held.
        for down in [true, false] {
            emit(proto::Key { usb: USB_LANG1, down });
        }
    }

    /// Whether this key is held, as far as the host knows.
    pub fn holds(&self, physical: PhysicalKey) -> bool {
        self.0.contains_key(&physical)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn into_usages(self) -> impl Iterator<Item = u32> {
        self.0.into_values()
    }
}

pub fn button(button: MouseButton) -> Option<proto::Button> {
    Some(match button {
        MouseButton::Left => proto::Button::Left,
        MouseButton::Right => proto::Button::Right,
        MouseButton::Middle => proto::Button::Middle,
        MouseButton::Back => proto::Button::Back,
        MouseButton::Forward => proto::Button::Forward,
        MouseButton::Other(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::keyboard::KeyCode;

    #[test]
    fn korean_logical_keys_are_translated_only_for_mac_hosts() {
        for (physical, logical, physical_usb, language_usb) in [
            (KeyCode::AltRight, NamedKey::HangulMode, 0x07_00e6, 0x07_0090),
            (KeyCode::ControlRight, NamedKey::HanjaMode, 0x07_00e4, 0x07_0091),
            (KeyCode::ControlRight, NamedKey::HangulMode, 0x07_00e4, 0x07_0090),
            (KeyCode::AltRight, NamedKey::Alt, 0x07_00e6, 0x07_00e6),
            (KeyCode::ControlRight, NamedKey::Control, 0x07_00e4, 0x07_00e4),
        ] {
            for (macos, expected) in [(false, physical_usb), (true, language_usb)] {
                let mut keys = HeldKeys::default();
                let mut sent = Vec::new();
                // From the keyboard the host has too, so that no modifier changes its place.
                keys.update_on(!macos, physical.into(), &Key::Named(logical), true, false, macos, |k| sent.push(k.usb));
                assert_eq!(sent, [expected], "{physical:?}, {logical:?}, macOS={macos}");
            }
        }
        let unknown = PhysicalKey::Unidentified(NativeKeyCode::Unidentified);
        let mut sent = Vec::new();
        for macos in [false, true] {
            HeldKeys::default().update_on(false, unknown, &Key::Named(NamedKey::HangulMode), true, false, macos, |k| sent.push(k.usb));
        }
        assert_eq!(sent, [0x07_0090]);
    }

    #[test]
    fn repeat_and_release_keep_the_original_usage() {
        let mut keys = HeldKeys::default();
        let physical = KeyCode::AltRight.into();
        let mut sent = Vec::new();
        for (logical, down, repeat) in [
            (NamedKey::HangulMode, true, false),
            (NamedKey::Alt, true, true),
            (NamedKey::Alt, false, false),
            (NamedKey::Alt, false, false), // unmatched release
            (NamedKey::Alt, true, true),   // repeat after focus loss
        ] {
            keys.update_on(false, physical, &Key::Named(logical), down, repeat, true, |k| sent.push((k.usb, k.down)));
        }
        // The repeat is not sent: to the host every press of this key is a switch.
        assert_eq!(sent, [(0x07_0090, true), (0x07_0090, false)]);
        assert_eq!(keys.into_usages().count(), 0);
    }

    #[test]
    fn an_ordinary_key_repeats_and_a_language_key_does_not() {
        for (physical, logical, macos, expected) in [
            // Right Alt as itself repeats, as every key did before.
            (KeyCode::AltRight, NamedKey::Alt, true, vec![(0x07_00e6, true), (0x07_00e6, true), (0x07_00e6, true), (0x07_00e6, false)]),
            // Right Alt as the Hangul key, held: one press reaches a Mac host.
            (KeyCode::AltRight, NamedKey::HangulMode, true, vec![(0x07_0090, true), (0x07_0090, false)]),
            (KeyCode::ControlRight, NamedKey::HanjaMode, true, vec![(0x07_0091, true), (0x07_0091, false)]),
            // A Windows host gets the key by its place, repeats and all.
            (KeyCode::AltRight, NamedKey::HangulMode, false, vec![(0x07_00e6, true), (0x07_00e6, true), (0x07_00e6, true), (0x07_00e6, false)]),
        ] {
            let mut keys = HeldKeys::default();
            let mut sent = Vec::new();
            for (down, repeat) in [(true, false), (true, true), (true, true), (false, false)] {
                // From the keyboard the host has too, so that no modifier changes its place.
                keys.update_on(!macos, physical.into(), &Key::Named(logical), down, repeat, macos, |k| sent.push((k.usb, k.down)));
            }
            assert_eq!(sent, expected, "{physical:?}, {logical:?}, macOS={macos}");
        }
    }

    #[test]
    fn held_language_keys_repeat_for_windows_hosts() {
        for (physical, usb) in [(KeyCode::Lang1, USB_LANG1), (KeyCode::Lang2, USB_LANG2)] {
            let physical = PhysicalKey::Code(physical);
            let mut keys = HeldKeys::default();
            // Start after key-down so this also exercises repeats on viewers whose
            // native scan-code table has no entry for the physical language keys.
            keys.0.insert(physical, usb);
            let mut sent = Vec::new();
            for (down, repeat) in [(true, true), (true, true), (false, false)] {
                keys.update_on(false, physical, &Key::Named(NamedKey::Alt), down, repeat, false, |key| {
                    sent.push((key.usb, key.down));
                });
            }
            assert_eq!(sent, [(usb, true), (usb, true), (usb, false)]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn raw_windows_language_keys_repeat_for_windows_hosts() {
        for (scan, logical, usb) in [
            (0x72, NamedKey::HangulMode, USB_LANG1),
            (0x71, NamedKey::HanjaMode, USB_LANG2),
        ] {
            let physical = PhysicalKey::Unidentified(NativeKeyCode::Windows(scan));
            let mut keys = HeldKeys::default();
            let mut sent = Vec::new();
            for (down, repeat) in [(true, false), (true, true), (true, true), (false, false)] {
                keys.update_on(false, physical, &Key::Named(logical), down, repeat, false, |key| {
                    sent.push((key.usb, key.down));
                });
            }
            assert_eq!(sent, [(usb, true), (usb, true), (usb, true), (usb, false)]);
        }
    }

    #[test]
    fn a_fresh_press_can_follow_a_language_key_with_no_release() {
        let mut keys = HeldKeys::default();
        let mut sent = Vec::new();
        for logical in [NamedKey::HangulMode, NamedKey::HangulMode, NamedKey::Alt] {
            keys.update_on(false, KeyCode::AltRight.into(), &Key::Named(logical), true, false, true, |k| sent.push((k.usb, k.down)));
        }
        assert_eq!(sent, [(0x07_0090, true), (0x07_0090, true), (0x07_0090, false), (0x07_00e6, true)]);
        assert_eq!(keys.into_usages().collect::<Vec<_>>(), [0x07_00e6]);
    }

    #[test]
    fn a_pc_keyboard_has_command_where_a_mac_has_it() {
        for (physical, logical, to_windows, to_mac) in [
            (KeyCode::AltLeft, NamedKey::Alt, 0x07_00e2, 0x07_00e3),
            (KeyCode::SuperLeft, NamedKey::Super, 0x07_00e3, 0x07_00e2),
            (KeyCode::AltRight, NamedKey::Alt, 0x07_00e6, 0x07_00e7),
            (KeyCode::SuperRight, NamedKey::Super, 0x07_00e7, 0x07_00e6),
            // The others are in the same places on both.
            (KeyCode::ControlLeft, NamedKey::Control, 0x07_00e0, 0x07_00e0),
            (KeyCode::ShiftLeft, NamedKey::Shift, 0x07_00e1, 0x07_00e1),
            (KeyCode::Tab, NamedKey::Tab, 0x07_002b, 0x07_002b),
            // The Hangul key is still that key, whichever key the keyboard has it on.
            (KeyCode::AltRight, NamedKey::HangulMode, 0x07_00e6, 0x07_0090),
        ] {
            for (macos, expected) in [(false, to_windows), (true, to_mac)] {
                let mut keys = HeldKeys::default();
                let mut sent = Vec::new();
                for down in [true, false] {
                    keys.update_on(true, physical.into(), &Key::Named(logical), down, false, macos, |k| sent.push((k.usb, k.down)));
                }
                // The release is of the key that was pressed.
                assert_eq!(sent, [(expected, true), (expected, false)], "{physical:?}, {logical:?}, macOS={macos}");
            }
            // A Mac's keyboard is sent to a Mac as it is.
            let mut sent = Vec::new();
            HeldKeys::default().update_on(false, physical.into(), &Key::Named(NamedKey::Alt), true, false, true, |k| sent.push(k.usb));
            assert_eq!(sent, [to_windows], "{physical:?} from a Mac");
        }
    }

    #[test]
    fn a_mac_keyboard_is_sent_to_a_pc_by_name_with_the_right_command_for_hangul() {
        for (physical, to_mac, to_windows) in [
            // Control, Option and the left Command are Control, Alt and the Windows key.
            (KeyCode::ControlLeft, 0x07_00e0, 0x07_00e0),
            (KeyCode::ControlRight, 0x07_00e4, 0x07_00e4),
            (KeyCode::AltLeft, 0x07_00e2, 0x07_00e2),
            (KeyCode::AltRight, 0x07_00e6, 0x07_00e6),
            (KeyCode::SuperLeft, 0x07_00e3, 0x07_00e3),
            // Right of the space bar a Korean PC keyboard has the Hangul/English key.
            (KeyCode::SuperRight, 0x07_00e7, 0x07_0090),
            // The rest are the same keys.
            (KeyCode::ShiftLeft, 0x07_00e1, 0x07_00e1),
            (KeyCode::Tab, 0x07_002b, 0x07_002b),
            (KeyCode::KeyC, 0x07_0006, 0x07_0006),
        ] {
            for (macos, expected) in [(true, to_mac), (false, to_windows)] {
                let mut keys = HeldKeys::default();
                let mut sent = Vec::new();
                let unknown = Key::Unidentified(winit::keyboard::NativeKey::Unidentified);
                for down in [true, false] {
                    keys.update_on(false, physical.into(), &unknown, down, false, macos, |k| sent.push((k.usb, k.down)));
                }
                // The release is of the key that was pressed.
                assert_eq!(sent, [(expected, true), (expected, false)], "{physical:?}, macOS={macos}");
            }
        }
        // A PC's keyboard is sent to a PC as it is.
        for usb in [0x07_00e0, 0x07_00e2, 0x07_00e3, 0x07_00e6, 0x07_00e7] {
            assert_eq!(for_the_host(usb, true, false), usb);
        }
    }

    #[test]
    fn the_right_command_held_is_one_press_of_the_hangul_key_on_a_pc() {
        let unknown = Key::Unidentified(winit::keyboard::NativeKey::Unidentified);
        let mut keys = HeldKeys::default();
        let mut sent = Vec::new();
        for (down, repeat) in [(true, false), (true, true), (true, true), (false, false)] {
            keys.update_on(false, KeyCode::SuperRight.into(), &unknown, down, repeat, false, |k| sent.push((k.usb, k.down)));
        }
        assert_eq!(sent, [(0x07_0090, true), (0x07_0090, false)], "every press is a switch: the repeats are not sent");
        assert_eq!(keys.into_usages().count(), 0);
        // Option held with Tab is Alt held with it, repeats and all: Alt+Tab.
        let mut keys = HeldKeys::default();
        let mut sent = Vec::new();
        for (physical, down, repeat) in [
            (KeyCode::AltLeft, true, false),
            (KeyCode::Tab, true, false),
            (KeyCode::Tab, true, true),
            (KeyCode::Tab, false, false),
            (KeyCode::AltLeft, false, false),
        ] {
            keys.update_on(false, physical.into(), &unknown, down, repeat, false, |k| sent.push((k.usb, k.down)));
        }
        assert_eq!(sent, [(0x07_00e2, true), (0x07_002b, true), (0x07_002b, true), (0x07_002b, false), (0x07_00e2, false)]);
    }

    #[test]
    fn a_shortcut_for_hangul_lets_go_of_its_shift_and_presses_the_key_once() {
        const SHIFT: u32 = 0x07_00e1;
        const ALT: u32 = 0x07_00e2;
        let unknown = Key::Unidentified(winit::keyboard::NativeKey::Unidentified);
        for macos in [false, true] {
            let mut held = HeldKeys::default();
            let mut sent = Vec::new();
            let mut emit = |key: proto::Key| sent.push((key.usb, key.down));
            // Shift+Space: Shift went to the host as it went down, Space is not sent.
            held.update_on(true, PhysicalKey::Code(KeyCode::ShiftLeft), &unknown, true, false, macos, &mut emit);
            held.press_hangul(macos, &mut emit);
            // Shift repeats while it is held, and is let go in the end.
            held.update_on(true, PhysicalKey::Code(KeyCode::ShiftLeft), &unknown, true, true, macos, &mut emit);
            held.update_on(true, PhysicalKey::Code(KeyCode::ShiftLeft), &unknown, false, false, macos, &mut emit);
            assert_eq!(sent, [(SHIFT, true), (SHIFT, false), (USB_LANG1, true), (USB_LANG1, false)], "macos host: {macos}");
            assert!(held.is_empty());
        }
        // Alt is left as it is, and let go when the hand lets go.
        let mut held = HeldKeys::default();
        let mut sent = Vec::new();
        let mut emit = |key: proto::Key| sent.push((key.usb, key.down));
        held.update_on(true, PhysicalKey::Code(KeyCode::AltLeft), &unknown, true, false, false, &mut emit);
        held.press_hangul(false, &mut emit);
        held.update_on(true, PhysicalKey::Code(KeyCode::AltLeft), &unknown, false, false, false, &mut emit);
        assert_eq!(sent, [(ALT, true), (USB_LANG1, true), (USB_LANG1, false), (ALT, false)]);
    }

    #[test]
    fn common_keys_map_to_their_usb_usages() {
        // USB HID keyboard page: A = 0x04, Enter = 0x28, Left Ctrl = 0xE0, Right Alt = 0xE6.
        assert_eq!(usb_code(PhysicalKey::Code(KeyCode::KeyA)), Some(0x07_0004));
        assert_eq!(usb_code(PhysicalKey::Code(KeyCode::Enter)), Some(0x07_0028));
        assert_eq!(usb_code(PhysicalKey::Code(KeyCode::ControlLeft)), Some(0x07_00e0));
        assert_eq!(usb_code(PhysicalKey::Code(KeyCode::AltRight)), Some(0x07_00e6));
        assert_eq!(usb_code(PhysicalKey::Code(KeyCode::ArrowLeft)), Some(0x07_0050));
        assert_eq!(usb_code(PhysicalKey::Code(KeyCode::SuperLeft)), Some(0x07_00e3));
    }

    #[test]
    fn media_keys_land_on_the_consumer_page() {
        assert_eq!(usb_code(PhysicalKey::Code(KeyCode::MediaTrackNext)), Some(0x0c_00b5));
        assert_eq!(usb_code(PhysicalKey::Code(KeyCode::MediaPlayPause)), Some(0x0c_00cd));
    }
}
