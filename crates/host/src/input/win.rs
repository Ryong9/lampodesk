//! Input injection with `SendInput`.
//!
//! Keys are injected as hardware scancodes rather than virtual keys or characters. That is what
//! lets the host's own keyboard layout and IME interpret them — Hangul composition, dead keys and
//! layout-dependent shortcuts all behave as if the keyboard were plugged into this machine.
//!
//! Limits inherent to `SendInput`: Windows does not deliver injected input to windows of a higher
//! integrity level (an elevated app, unless the host is elevated too), it does not reach the lock
//! screen or a UAC prompt unless the host runs as SYSTEM, and Ctrl+Alt+Del cannot be injected at
//! all. Windows+L cannot be injected either; the injector locks the PC for it.

use std::collections::HashSet;

use lampodesk_proto as proto;
use keycode::KeyMap;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP,
    MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use super::{split_usb, unit, Injector};
use crate::video::DisplayRect;

const WHEEL_DELTA: f32 = 120.0;
const USB_L: u32 = 0x07_000f;
const USB_LEFT_GUI: u32 = 0x07_00e3;
const USB_RIGHT_GUI: u32 = 0x07_00e7;

/// Whether this key press is Windows+L, which locks the PC. Windows reads that combination
/// before injected input reaches anything and does not act on an injected one, so the injector
/// locks the PC itself.
fn locks(usb: u32, down: bool, windows_key: bool) -> bool {
    usb == USB_L && down && windows_key
}

/// Locks the PC, as Windows+L does. Before that, a key that means nothing goes in between the
/// Windows key's press and its release, which come from the viewer: a Windows key pressed and
/// released alone opens the Start menu, which would then be open when the PC is unlocked.
fn lock() {
    // 0xE8 is unassigned; tools that mask the Windows key this way use it.
    let mask = |up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0xE8),
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    send(&[mask(false), mask(true)]);
    match unsafe { windows::Win32::System::Shutdown::LockWorkStation() } {
        Ok(()) => log::info!("locked the PC at a viewer's Windows+L"),
        Err(e) => log::warn!("could not lock the PC at a viewer's Windows+L: {e}"),
    }
}
const XBUTTON1: u32 = 1;
const XBUTTON2: u32 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum HeldInput {
    Key(u32),
    Button(proto::Button),
}

#[derive(Default)]
struct HeldInputs(HashSet<HeldInput>);

impl HeldInputs {
    fn update(&mut self, input: HeldInput, down: bool, events: &[INPUT], submit: impl FnOnce(&[INPUT]) -> usize) {
        if !down && !self.0.contains(&input) {
            return;
        }
        // For a mouse button the transition is the last event, after the pointer move.
        if submit(events) == events.len() {
            if down {
                self.0.insert(input);
            } else {
                self.0.remove(&input);
            }
        }
    }

    /// Whether either Windows key is down, as far as this injector put it there.
    fn windows_key(&self) -> bool {
        self.0.contains(&HeldInput::Key(USB_LEFT_GUI)) || self.0.contains(&HeldInput::Key(USB_RIGHT_GUI))
    }

    fn release_with(&mut self, submit: impl FnOnce(&[INPUT]) -> usize) {
        if self.0.is_empty() {
            return;
        }
        let mut releases = Vec::with_capacity(self.0.len());
        for &held in &self.0 {
            let (order, up) = match held {
                HeldInput::Key(usb) => {
                    let Some((scan, extended)) = scancode(usb) else { continue };
                    let modifier = matches!(usb, 0x07_00e0..=0x07_00e7);
                    (if modifier { 2 } else { 0 }, key_input(scan, extended, false))
                }
                HeldInput::Button(button) => {
                    let (flags, data) = button_flags(button, false);
                    (1, mouse_input(flags, 0, 0, data))
                }
            };
            releases.push((order, held, up));
        }
        // A drag ending at button-up must still see the modifiers that were held.
        releases.sort_unstable_by_key(|&(order, _, _)| order);
        let events: Vec<_> = releases.iter().map(|&(_, _, up)| up).collect();
        let sent = submit(&events);
        for (_, held, _) in releases.into_iter().take(sent) {
            self.0.remove(&held);
        }
    }
}

pub struct WinInjector {
    held: HeldInputs,
    /// Wheel motion smaller than one unit, carried over to the next event.
    wheel_remainder: (f32, f32),
}

impl WinInjector {
    pub fn new() -> Self {
        Self { held: HeldInputs::default(), wheel_remainder: (0.0, 0.0) }
    }
}

fn send(inputs: &[INPUT]) -> usize {
    if inputs.is_empty() {
        return 0;
    }
    // Input goes to the desktop of the calling thread. A SYSTEM process follows a switch to the
    // lock screen or a UAC prompt; for any other the call only looks.
    crate::desktop::follow_input();
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        // Typically UIPI: the foreground window belongs to a more privileged process.
        log::debug!("SendInput delivered {sent} of {} events", inputs.len());
    }
    sent as usize
}

fn mouse_input(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

/// Maps a normalised position on the captured display to `SendInput`'s absolute coordinates,
/// which span the whole virtual desktop as 0..=65535.
fn absolute(display: DisplayRect, x: f32, y: f32) -> (i32, i32) {
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    to_absolute(display, (vx, vy, vw, vh), x, y)
}

fn to_absolute(display: DisplayRect, virtual_desktop: (i32, i32, i32, i32), x: f32, y: f32) -> (i32, i32) {
    let (vx, vy, vw, vh) = virtual_desktop;
    let px = display.left as f64 + unit(x) * (display.width.max(1) - 1) as f64;
    let py = display.top as f64 + unit(y) * (display.height.max(1) - 1) as f64;
    let scale = |pos: f64, origin: i32, extent: i32| -> i32 {
        let span = (extent.max(2) - 1) as f64;
        (((pos - origin as f64) / span) * 65535.0).round().clamp(0.0, 65535.0) as i32
    };
    (scale(px, vx, vw), scale(py, vy, vh))
}

fn move_input(display: DisplayRect, x: f32, y: f32) -> INPUT {
    let (ax, ay) = absolute(display, x, y);
    mouse_input(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, ax, ay, 0)
}

fn button_flags(button: proto::Button, down: bool) -> (MOUSE_EVENT_FLAGS, u32) {
    match (button, down) {
        (proto::Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (proto::Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (proto::Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (proto::Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (proto::Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (proto::Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (proto::Button::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
        (proto::Button::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1),
        (proto::Button::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
        (proto::Button::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2),
    }
}

/// Resolves a USB code to a set-1 scancode and whether it carries the E0 prefix.
fn scancode(usb: u32) -> Option<(u16, bool)> {
    let (page, usage) = split_usb(usb);
    let win = KeyMap::from_usb_code(page, usage).ok()?.win;
    match win {
        0 => None,
        code if code & 0xff00 == 0xe000 => Some((code & 0x00ff, true)),
        // Anything else with a high byte (Pause is E1-prefixed) cannot be expressed here.
        code if code > 0x00ff => None,
        code => Some((code, false)),
    }
}

fn key_input(scan: u16, extended: bool, down: bool) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

impl Injector for WinInjector {
    fn mouse_move(&mut self, display: DisplayRect, x: f32, y: f32) {
        send(&[move_input(display, x, y)]);
    }

    fn mouse_button(&mut self, display: DisplayRect, button: proto::Button, down: bool, x: f32, y: f32) {
        let (flags, data) = button_flags(button, down);
        // Position and click travel together so the click lands exactly where it was made.
        let events = [move_input(display, x, y), mouse_input(flags, 0, 0, data)];
        self.held.update(HeldInput::Button(button), down, &events, send);
    }

    fn mouse_wheel(&mut self, dx: f32, dy: f32) {
        let finite = |v: f32| if v.is_finite() { v.clamp(-100.0, 100.0) } else { 0.0 };
        let total = (self.wheel_remainder.0 + finite(dx) * WHEEL_DELTA, self.wheel_remainder.1 + finite(dy) * WHEEL_DELTA);
        let whole = (total.0.trunc(), total.1.trunc());
        self.wheel_remainder = (total.0 - whole.0, total.1 - whole.1);
        let mut inputs = Vec::with_capacity(2);
        if whole.1 != 0.0 {
            inputs.push(mouse_input(MOUSEEVENTF_WHEEL, 0, 0, whole.1 as i32 as u32));
        }
        if whole.0 != 0.0 {
            inputs.push(mouse_input(MOUSEEVENTF_HWHEEL, 0, 0, whole.0 as i32 as u32));
        }
        send(&inputs);
    }

    fn key(&mut self, usb: u32, down: bool) {
        // Its L is not put in, so neither is its release: the injector never held it.
        if locks(usb, down, self.held.windows_key()) {
            lock();
            return;
        }
        let Some((scan, extended)) = scancode(usb) else {
            log::debug!("no scancode for USB key {usb:#08x}");
            return;
        };
        self.held.update(HeldInput::Key(usb), down, &[key_input(scan, extended, down)], send);
    }

    fn release_all(&mut self) {
        self.held.release_with(send);
    }
}

impl Drop for WinInjector {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_keys_then_buttons_then_left_and_right_modifiers() {
        let mut held = HeldInputs::default();
        held.0.insert(HeldInput::Key(0x07_0004)); // A
        held.0.extend((0x07_00e0..=0x07_00e7).map(HeldInput::Key));
        held.0.insert(HeldInput::Button(proto::Button::Left));
        let mut batch = Vec::new();
        held.release_with(|events| {
            batch.extend_from_slice(events);
            events.len()
        });
        assert_eq!(batch.len(), 10);
        assert_eq!(batch[0].r#type, INPUT_KEYBOARD);
        assert_eq!(batch[1].r#type, INPUT_MOUSE);
        // SAFETY: the INPUT tags above identify the active union fields.
        assert_eq!(unsafe { batch[0].Anonymous.ki.wScan }, 0x1e);
        assert_eq!(unsafe { batch[0].Anonymous.ki.dwFlags }, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP);
        assert_eq!(unsafe { batch[1].Anonymous.mi.dwFlags }, MOUSEEVENTF_LEFTUP);
        let mut modifiers = HashSet::new();
        for input in &batch[2..] {
            assert_eq!(input.r#type, INPUT_KEYBOARD);
            // SAFETY: this INPUT is a keyboard event.
            let ki = unsafe { input.Anonymous.ki };
            assert!(ki.dwFlags.contains(KEYEVENTF_KEYUP));
            modifiers.insert((ki.wScan, ki.dwFlags.contains(KEYEVENTF_EXTENDEDKEY)));
        }
        let expected: HashSet<_> = (0x07_00e0..=0x07_00e7).map(|usb| scancode(usb).unwrap()).collect();
        assert_eq!(modifiers, expected);
        assert!(held.0.is_empty());
    }

    #[test]
    fn blocked_input_is_not_counted_as_delivered() {
        let mut held = HeldInputs::default();
        let key = HeldInput::Key(0x07_0004);
        let button = HeldInput::Button(proto::Button::Left);
        let key_events = [INPUT::default()];
        let mouse_events = [INPUT::default(); 2];
        held.update(key, true, &key_events, |_| 0);
        held.update(button, true, &mouse_events, |_| 1); // only the move succeeded
        held.update(key, false, &key_events, |_| panic!("unmatched key up"));
        held.update(button, false, &mouse_events, |_| panic!("unmatched button up"));
        held.update(key, true, &key_events, |_| 1);
        held.update(button, true, &mouse_events, |_| 2);
        held.update(key, false, &key_events, |_| 0);
        held.update(button, false, &mouse_events, |_| 1);
        held.release_with(|events| {
            assert_eq!(events.len(), 2);
            1
        });
        held.release_with(|events| {
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].r#type, INPUT_MOUSE);
            1
        });
        held.release_with(|_| panic!("all releases were delivered"));
    }

    #[test]
    fn blocked_repeat_does_not_forget_an_accepted_press() {
        let mut held = HeldInputs::default();
        let key = HeldInput::Key(0x07_00e6);
        let events = [INPUT::default()];
        let mut submitted = Vec::new();
        for (down, delivered) in [(true, 1), (true, 0), (true, 1), (false, 1)] {
            held.update(key, down, &events, |_| {
                submitted.push(down);
                delivered
            });
        }
        assert_eq!(submitted, [true, true, true, false]);
        held.release_with(|_| panic!("key was already released"));
    }

    #[test]
    fn only_l_pressed_with_a_windows_key_locks() {
        assert!(locks(USB_L, true, true));
        assert!(!locks(USB_L, true, false), "L alone is typed");
        assert!(!locks(USB_L, false, true), "a release locks nothing");
        assert!(!locks(0x07_0010, true, true), "Windows+M is another shortcut");

        let mut held = HeldInputs::default();
        assert!(!held.windows_key());
        held.update(HeldInput::Key(USB_RIGHT_GUI), true, &[], |_| 0);
        assert!(held.windows_key(), "an empty batch counts as delivered");
    }

    #[test]
    fn scancodes_for_common_keys() {
        assert_eq!(scancode(0x07_0004), Some((0x1e, false))); // A
        assert_eq!(scancode(0x07_0028), Some((0x1c, false))); // Enter
        assert_eq!(scancode(0x07_00e0), Some((0x1d, false))); // Left Ctrl
        assert_eq!(scancode(0x07_00e4), Some((0x1d, true))); // Right Ctrl: same code, E0 prefix
        assert_eq!(scancode(0x07_00e6), Some((0x38, true))); // Right Alt (the Han/Yeong key on Korean layouts)
        assert_eq!(scancode(0x07_0050), Some((0x4b, true))); // Left arrow
        assert_eq!(scancode(0x07_00e3), Some((0x5b, true))); // Left Windows
        assert_eq!(scancode(0x07_ffff), None);
    }

    #[test]
    fn absolute_coordinates_single_display() {
        let display = DisplayRect { left: 0, top: 0, width: 2560, height: 1600 };
        let desktop = (0, 0, 2560, 1600);
        assert_eq!(to_absolute(display, desktop, 0.0, 0.0), (0, 0));
        assert_eq!(to_absolute(display, desktop, 1.0, 1.0), (65535, 65535));
        let (cx, cy) = to_absolute(display, desktop, 0.5, 0.5);
        assert!((cx - 32768).abs() <= 1 && (cy - 32768).abs() <= 1);
    }

    #[test]
    fn absolute_coordinates_secondary_display_left_of_primary() {
        // Virtual desktop: a 1920x1080 display at x = -1920, the 2560x1600 primary at the origin.
        let desktop = (-1920, 0, 4480, 1600);
        let secondary = DisplayRect { left: -1920, top: 0, width: 1920, height: 1080 };
        assert_eq!(to_absolute(secondary, desktop, 0.0, 0.0), (0, 0));
        // The secondary's right edge is pixel -1 of the desktop, i.e. 1919 pixels in.
        let (x, y) = to_absolute(secondary, desktop, 1.0, 1.0);
        assert_eq!(x, ((1919.0 / 4479.0) * 65535.0f64).round() as i32);
        assert_eq!(y, ((1079.0 / 1599.0) * 65535.0f64).round() as i32);
        // Out-of-range input cannot escape the captured display.
        assert_eq!(to_absolute(secondary, desktop, 9.0, -4.0), (x, 0));
    }
}
