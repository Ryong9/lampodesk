//! Translating local input into protocol messages.

use lampodesk_proto as proto;
use keycode::{KeyMap, KeyMapping};
use winit::event::MouseButton;
use winit::keyboard::{NativeKeyCode, PhysicalKey};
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

    let map = KeyMap::from_key_mapping(mapping).ok()?;
    // The table does not expose the usage page. Media keys live on the consumer page; a key is on
    // the keyboard page exactly when looking its code up there gives the same key back.
    let page = match KeyMap::from_usb_code(USB_PAGE_KEYBOARD, map.usb) {
        Ok(same) if same.id == map.id => USB_PAGE_KEYBOARD,
        _ => USB_PAGE_CONSUMER,
    };
    Some(((page as u32) << 16) | map.usb as u32)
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
