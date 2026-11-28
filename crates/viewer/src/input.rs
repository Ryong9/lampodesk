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

const USB_LANG1: u32 = 0x07_0090;
const USB_LANG2: u32 = 0x07_0091;

/// The Hangul/English and Hanja keys.
fn is_language_key(usb: u32) -> bool {
    matches!(usb, USB_LANG1 | USB_LANG2)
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
        mut emit: impl FnMut(proto::Key),
    ) {
        let usb = if !down {
            let Some(usb) = self.0.remove(&physical) else { return };
            usb
        } else if repeat {
            let Some(&usb) = self.0.get(&physical) else { return };
            // A language key is a switch, not a key that types: every press the host is told
            // of turns the input source over. Held a little long (where right Alt is the
            // Hangul key, Windows repeats it after half a second), it would turn it over and
            // back again.
            if is_language_key(usb) {
                return;
            }
            usb
        } else {
            let mapped = match (macos_host, logical) {
                (true, Key::Named(NamedKey::HangulMode)) => Some(USB_LANG1),
                (true, Key::Named(NamedKey::HanjaMode)) => Some(USB_LANG2),
                _ => usb_code(physical),
            };
            // Some language keys have no key-up. A new press can have a different meaning.
            if let Some(old) = self.0.remove(&physical).filter(|old| Some(*old) != mapped) {
                emit(proto::Key { usb: old, down: false });
            }
            let Some(usb) = mapped else { return };
            self.0.insert(physical, usb);
            usb
        };
        if matches!(usb, 0x07_0090 | 0x07_0091 | 0x07_00e4 | 0x07_00e6) {
            log::debug!("physical={physical:?}, usb={usb:#08x}, down={down}, repeat={repeat}");
        }
        emit(proto::Key { usb, down });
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
                keys.update(physical.into(), &Key::Named(logical), true, false, macos, |k| sent.push(k.usb));
                assert_eq!(sent, [expected], "{physical:?}, {logical:?}, macOS={macos}");
            }
        }
        let unknown = PhysicalKey::Unidentified(NativeKeyCode::Unidentified);
        let mut sent = Vec::new();
        for macos in [false, true] {
            HeldKeys::default().update(unknown, &Key::Named(NamedKey::HangulMode), true, false, macos, |k| sent.push(k.usb));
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
            keys.update(physical, &Key::Named(logical), down, repeat, true, |k| sent.push((k.usb, k.down)));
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
                keys.update(physical.into(), &Key::Named(logical), down, repeat, macos, |k| sent.push((k.usb, k.down)));
            }
            assert_eq!(sent, expected, "{physical:?}, {logical:?}, macOS={macos}");
        }
    }

    #[test]
    fn a_fresh_press_can_follow_a_language_key_with_no_release() {
        let mut keys = HeldKeys::default();
        let mut sent = Vec::new();
        for logical in [NamedKey::HangulMode, NamedKey::HangulMode, NamedKey::Alt] {
            keys.update(KeyCode::AltRight.into(), &Key::Named(logical), true, false, true, |k| sent.push((k.usb, k.down)));
        }
        assert_eq!(sent, [(0x07_0090, true), (0x07_0090, true), (0x07_0090, false), (0x07_00e6, true)]);
        assert_eq!(keys.into_usages().collect::<Vec<_>>(), [0x07_00e6]);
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
