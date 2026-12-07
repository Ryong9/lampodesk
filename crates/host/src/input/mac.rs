//! Input injection with Core Graphics events (`CGEventPost`).
//!
//! Keys are injected as virtual key codes, which name a place on the keyboard and not a
//! character. That lets this Mac's own keyboard layout and input source interpret them — Hangul
//! composition and layout-dependent shortcuts behave as if the keyboard were plugged in here.
//!
//! macOS delivers none of this unless its user has allowed this program to control the machine
//! (System Settings > Privacy & Security > Accessibility). Events posted without that are dropped
//! without an error, which is why [`MacInjector::new`] asks first.
//!
//! Limits: input may not reach the login window or the lock screen, the media keys of the
//! consumer page are not injected, and Caps Lock is kept as this injector's own state rather
//! than the keyboard's (the light does not change).

use std::collections::HashSet;
use std::ffi::{c_char, c_void, CStr, CString};
use std::time::{Duration, Instant};

use keycode::KeyMap;
use lampodesk_proto as proto;

use super::{split_usb, unit, Injector};
use crate::video::DisplayRect;

const USB_PAGE_KEYBOARD: u16 = 0x07;

/// `kCGEventSourceStateHIDSystemState`: events made from this source look like hardware's.
const SOURCE_HID_SYSTEM: i32 = 1;
/// `kCGHIDEventTap`: where hardware events enter, so the pointer on the screen moves too.
const TAP_HID: u32 = 0;

// CGEventType
const LEFT_DOWN: u32 = 1;
const LEFT_UP: u32 = 2;
const RIGHT_DOWN: u32 = 3;
const RIGHT_UP: u32 = 4;
const MOUSE_MOVED: u32 = 5;
const LEFT_DRAGGED: u32 = 6;
const RIGHT_DRAGGED: u32 = 7;
const FLAGS_CHANGED: u32 = 12;
const OTHER_DOWN: u32 = 25;
const OTHER_UP: u32 = 26;
const OTHER_DRAGGED: u32 = 27;

// CGEventField
const FIELD_CLICK_STATE: u32 = 1;
const FIELD_DELTA_X: u32 = 4;
const FIELD_DELTA_Y: u32 = 5;
const FIELD_AUTOREPEAT: u32 = 8;

// CGEventFlags, and below them the bits that say which of a pair of modifier keys is down.
const FLAG_CAPS_LOCK: u64 = 0x1_0000;
const FLAG_SHIFT: u64 = 0x2_0000;
const FLAG_CONTROL: u64 = 0x4_0000;
const FLAG_OPTION: u64 = 0x8_0000;
const FLAG_COMMAND: u64 = 0x10_0000;
const FLAG_NUMERIC_PAD: u64 = 0x20_0000;
const FLAG_FUNCTION: u64 = 0x80_0000;

/// `kCGScrollEventUnitPixel`. Pixels rather than lines, so that the small steps of a touchpad at
/// the viewer scroll smoothly here.
const SCROLL_UNIT_PIXEL: u32 = 0;
/// How far one notch of a classic wheel scrolls.
const PIXELS_PER_NOTCH: f32 = 40.0;

/// Two presses of a button count as a double click when they are this close in time and place.
/// macOS does not count for injected events, and its own setting is only readable through
/// AppKit; this is that setting's default.
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);
const MULTI_CLICK_DISTANCE: f64 = 4.0;
/// How long the system is not believed about a flag this injector has said is held no longer.
/// What the system says is held runs behind the events posted to it: read right after a
/// modifier's release it still had the modifier 492 times in 500, for up to 3.3 ms (measured on
/// macOS 26.7). The time is much longer than that, for a system that is busy, and costs nothing:
/// the release itself already let go of the same modifier for anyone holding it at this Mac.
const SETTLE: Duration = Duration::from_secs(1);
/// The least time between two presses of the Hangul/English key that both count.
const LANGUAGE_KEY_INTERVAL: Duration = Duration::from_millis(150);

// Virtual key codes that the table does not have, or that need deciding here.
const VK_CAPS_LOCK: u16 = 0x39;
const VK_JIS_EISU: u16 = 0x66;
const VK_JIS_KANA: u16 = 0x68;
const VK_F13: u16 = 0x69;
const VK_F14: u16 = 0x6b;
const VK_F15: u16 = 0x71;
const VK_HELP: u16 = 0x72;
const VK_SPACE: u16 = 0x31;
const VK_FUNCTION: u16 = 0x3f;

/// The system's two shortcuts that change the input source, by their numbers in
/// `AppleSymbolicHotKeys`: "select the previous input source" and "select the next source in
/// the input menu".
const HOTKEY_PREVIOUS_SOURCE: u32 = 60;
const HOTKEY_NEXT_SOURCE: u32 = 61;
/// The flags that say where a key is on the keyboard. No key holds them down.
const PLACE_FLAGS: u64 = FLAG_NUMERIC_PAD | FLAG_FUNCTION;
/// The flags a shortcut can ask for.
const SHORTCUT_FLAGS: u64 = FLAG_SHIFT | FLAG_CONTROL | FLAG_OPTION | FLAG_COMMAND | FLAG_NUMERIC_PAD | FLAG_FUNCTION;
/// `kCFStringEncodingUTF8`.
const ENCODING_UTF8: u32 = 0x0800_0100;
/// `kCFNumberSInt64Type`.
const NUMBER_INT64: isize = 4;

const USB_CAPS_LOCK: u16 = 0x39;
const USB_LANG1: u16 = 0x90;
const USB_LANG2: u16 = 0x91;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> *mut c_void;
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: *mut c_void, seconds: f64);
    fn CGEventCreateMouseEvent(source: *mut c_void, mouse_type: u32, position: CGPoint, button: u32) -> *mut c_void;
    fn CGEventCreateKeyboardEvent(source: *mut c_void, virtual_key: u16, key_down: bool) -> *mut c_void;
    /// The form of `CGEventCreateScrollWheelEvent` without a variable argument list.
    fn CGEventCreateScrollWheelEvent2(
        source: *mut c_void,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> *mut c_void;
    fn CGEventSetType(event: *mut c_void, event_type: u32);
    fn CGEventSetFlags(event: *mut c_void, flags: u64);
    fn CGEventGetFlags(event: *mut c_void) -> u64;
    fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: *mut c_void);
    #[cfg(test)]
    fn CGEventCreate(source: *mut c_void) -> *mut c_void;
    #[cfg(test)]
    fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
    #[cfg(test)]
    fn CGEventSourceKeyState(state_id: i32, virtual_key: u16) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(object: *const c_void);
    fn CFStringCreateWithCString(allocator: *const c_void, text: *const c_char, encoding: u32) -> *const c_void;
    fn CFPreferencesAppSynchronize(application: *const c_void) -> u8;
    fn CFPreferencesCopyAppValue(key: *const c_void, application: *const c_void) -> *const c_void;
    fn CFGetTypeID(object: *const c_void) -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFDictionaryGetValue(dictionary: *const c_void, key: *const c_void) -> *const c_void;
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
    fn CFNumberGetValue(number: *const c_void, number_type: isize, value: *mut c_void) -> u8;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
}

/// A `CGEventSource`, released when dropped.
struct Source(*mut c_void);

// An event source is a reference-counted, immutable description; Core Graphics allows events to
// be made from it and posted on any thread.
unsafe impl Send for Source {}

impl Drop for Source {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

/// Fills in an event, posts it and lets go of it. A null event (Core Graphics could not make
/// one) is left out.
fn post(event: *mut c_void, fill: impl FnOnce(*mut c_void)) {
    if event.is_null() {
        log::debug!("an input event could not be made");
        return;
    }
    fill(event);
    unsafe {
        CGEventPost(TAP_HID, event);
        CFRelease(event);
    }
}

/// Puts the modifiers the viewer holds on a mouse or wheel event, and leaves the event as the
/// system made it when the viewer holds none, less the flags in `stale`.
///
/// An injected event that says "no modifiers" is believed: the system then takes every modifier
/// to be up, also one the person at this Mac is holding on its own keyboard (seen in a run: a
/// held Shift was gone after one such mouse movement). Movements are most of what a viewer
/// sends, and each would let go of the local person's Shift or Command. An event left alone
/// carries the modifiers the system knows of, the viewer's included.
///
/// It also carries what the system has not caught up on. An event made right after the viewer
/// let go of Command was made with Command 107 times in 200, and posted so, it put Command back
/// for good: the system believed it, and the keys typed next were shortcuts (94 times in 200).
/// `stale` is what this injector has just let go of, and is taken off.
///
/// # Safety
/// `event` is a valid event.
unsafe fn set_held_flags(event: *mut c_void, flags: u64, stale: u64) {
    if flags != 0 {
        CGEventSetFlags(event, flags);
        return;
    }
    let made = CGEventGetFlags(event);
    if made & stale != 0 {
        CGEventSetFlags(event, made & !stale);
    }
}

/// The flags this injector has said are held no longer, while the system may still say they are.
#[derive(Debug, Default)]
struct LetGo {
    flags: u64,
    at: Option<Instant>,
}

impl LetGo {
    /// These too, from `now`.
    fn add(&mut self, flags: u64, now: Instant) {
        self.flags = self.stale(now) | flags;
        self.at = Some(now);
    }

    /// Held again: what the system says of them is what this injector says.
    fn held(&mut self, flags: u64) {
        self.flags &= !flags;
    }

    /// What the system is not believed about at `now`.
    fn stale(&mut self, now: Instant) -> u64 {
        if self.at.is_none_or(|at| now.saturating_duration_since(at) >= SETTLE) {
            self.flags = 0;
        }
        self.flags
    }
}

/// What the system is told is held after an event that said more: what the viewer holds, and of
/// what the system took to be held before, the part that can be believed and that no key holds.
/// The rest of that is the person's at this Mac, or another program's.
fn restored(own: u64, system: u64, stale: u64) -> u64 {
    own | (system & !stale & !PLACE_FLAGS)
}

/// A Core Foundation object this code owns, released when dropped. It may be null.
struct Owned(*const c_void);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

fn cf_string(text: &CStr) -> Owned {
    Owned(unsafe { CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), ENCODING_UTF8) })
}

/// What `dictionary` has under `key`, or null: also when it is not a dictionary at all. The
/// value is the dictionary's, and lives as long as it.
unsafe fn entry(dictionary: *const c_void, key: &CStr) -> *const c_void {
    if dictionary.is_null() || CFGetTypeID(dictionary) != CFDictionaryGetTypeID() {
        return std::ptr::null();
    }
    let key = cf_string(key);
    if key.0.is_null() {
        return std::ptr::null();
    }
    CFDictionaryGetValue(dictionary, key.0)
}

/// A number or a truth value of a property list, as a number.
unsafe fn integer(value: *const c_void) -> Option<i64> {
    if value.is_null() {
        return None;
    }
    let kind = CFGetTypeID(value);
    if kind == CFBooleanGetTypeID() {
        return Some(CFBooleanGetValue(value) as i64);
    }
    if kind != CFNumberGetTypeID() {
        return None;
    }
    let mut number = 0i64;
    (CFNumberGetValue(value, NUMBER_INT64, (&mut number as *mut i64).cast()) != 0).then_some(number)
}

/// A key and the flags it is pressed with.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Shortcut {
    key: u16,
    flags: u64,
}

/// What this Mac's user has made of one of the system's shortcuts.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hotkey {
    /// Never touched: it is as the system comes.
    Unset,
    /// Turned off, or left without a key.
    Off,
    On(Shortcut),
}

/// One entry of `AppleSymbolicHotKeys` as it was read: whether it is enabled, its key and its
/// flags, each as far as the entry says. `None` for no entry.
type HotkeyEntry = Option<(Option<i64>, Option<i64>, Option<i64>)>;

fn hotkey(entry: HotkeyEntry) -> Hotkey {
    let Some((enabled, key, flags)) = entry else { return Hotkey::Unset };
    if enabled == Some(0) {
        return Hotkey::Off;
    }
    // A shortcut without a key has 65535 here. Virtual key codes end at 127.
    match (key.and_then(|k| u16::try_from(k).ok()).filter(|k| *k <= 0x7f), flags) {
        (Some(key), Some(flags)) => Hotkey::On(Shortcut { key, flags: flags as u64 & SHORTCUT_FLAGS }),
        _ => Hotkey::Off,
    }
}

/// The shortcut to press for the other input source: the first of the two that is not turned
/// off. One that was never touched is what the system comes with.
fn source_shortcut(previous: Hotkey, next: Hotkey) -> Option<Shortcut> {
    let defaults = [
        Shortcut { key: VK_SPACE, flags: FLAG_CONTROL },
        Shortcut { key: VK_SPACE, flags: FLAG_CONTROL | FLAG_OPTION },
    ];
    [previous, next].into_iter().zip(defaults).find_map(|(hotkey, default)| match hotkey {
        Hotkey::On(shortcut) => Some(shortcut),
        Hotkey::Unset => Some(default),
        Hotkey::Off => None,
    })
}

/// Reads one shortcut out of the table of them.
unsafe fn hotkey_entry(table: *const c_void, number: u32) -> HotkeyEntry {
    let name = CString::new(number.to_string()).ok()?;
    let found = entry(table, &name);
    if found.is_null() {
        return None;
    }
    let parameters = entry(entry(found, c"value"), c"parameters");
    let parameter = |index: isize| {
        if parameters.is_null() || CFGetTypeID(parameters) != CFArrayGetTypeID() || CFArrayGetCount(parameters) <= index {
            return None;
        }
        integer(CFArrayGetValueAtIndex(parameters, index))
    };
    // The parameters are a character, a virtual key code and the flags.
    Some((integer(entry(found, c"enabled")), parameter(1), parameter(2)))
}

/// The shortcut this Mac's user changes the input source with, read anew each time: it is
/// theirs to change while a viewer is connected. `None` when they have turned both off.
fn input_source_shortcut() -> Option<Shortcut> {
    let (application, key) = (cf_string(c"com.apple.symbolichotkeys"), cf_string(c"AppleSymbolicHotKeys"));
    if application.0.is_null() || key.0.is_null() {
        return source_shortcut(Hotkey::Unset, Hotkey::Unset);
    }
    unsafe {
        CFPreferencesAppSynchronize(application.0);
        let table = Owned(CFPreferencesCopyAppValue(key.0, application.0));
        source_shortcut(
            hotkey(hotkey_entry(table.0, HOTKEY_PREVIOUS_SOURCE)),
            hotkey(hotkey_entry(table.0, HOTKEY_NEXT_SOURCE)),
        )
    }
}

/// A press of a mouse button, remembered for counting the next one.
#[derive(Clone, Copy, Debug)]
struct Click {
    button: proto::Button,
    at: Instant,
    position: CGPoint,
    count: i64,
}

/// How many presses in a row this one is: 2 for a double click, 3 for a triple.
fn click_count(previous: Option<Click>, button: proto::Button, at: Instant, position: CGPoint) -> i64 {
    match previous {
        Some(p)
            if p.button == button
                && at.saturating_duration_since(p.at) <= MULTI_CLICK_INTERVAL
                && (position.x - p.position.x).abs() <= MULTI_CLICK_DISTANCE
                && (position.y - p.position.y).abs() <= MULTI_CLICK_DISTANCE =>
        {
            p.count.saturating_add(1)
        }
        _ => 1,
    }
}

/// Where a normalised position on the captured display is on the desktop, in the points
/// Core Graphics events use. The display's rectangle is in points too, so a capture that was
/// scaled down, or a Retina display, changes nothing here.
fn to_point(display: DisplayRect, x: f32, y: f32) -> CGPoint {
    CGPoint {
        x: display.left as f64 + unit(x) * (display.width.max(1) - 1) as f64,
        y: display.top as f64 + unit(y) * (display.height.max(1) - 1) as f64,
    }
}

/// (event when pressed, when released, when moved while held, button number)
fn button_events(button: proto::Button) -> (u32, u32, u32, u32) {
    match button {
        proto::Button::Left => (LEFT_DOWN, LEFT_UP, LEFT_DRAGGED, 0),
        proto::Button::Right => (RIGHT_DOWN, RIGHT_UP, RIGHT_DRAGGED, 1),
        proto::Button::Middle => (OTHER_DOWN, OTHER_UP, OTHER_DRAGGED, 2),
        proto::Button::Back => (OTHER_DOWN, OTHER_UP, OTHER_DRAGGED, 3),
        proto::Button::Forward => (OTHER_DOWN, OTHER_UP, OTHER_DRAGGED, 4),
    }
}

/// The event a movement of the pointer is, given the buttons held: with a button down it has to
/// be a drag of that button, or windows do not move and nothing is selected.
fn move_event(held: &HashSet<i32>) -> (u32, u32) {
    [proto::Button::Left, proto::Button::Right, proto::Button::Middle, proto::Button::Back, proto::Button::Forward]
        .into_iter()
        .find(|b| held.contains(&(*b as i32)))
        .map(|b| {
            let (_, _, dragged, number) = button_events(b);
            (dragged, number)
        })
        .unwrap_or((MOUSE_MOVED, 0))
}

/// The virtual key code for a USB key, for the keys that are sent as they are. `None` for keys
/// a Mac has no place for and for anything off the keyboard page.
fn virtual_key(usb: u32) -> Option<u16> {
    let (page, usage) = split_usb(usb);
    if page != USB_PAGE_KEYBOARD {
        return None;
    }
    match usage {
        // What these keys are on an Apple keyboard, where the table has nothing.
        0x46 => Some(VK_F13), // Print Screen
        0x47 => Some(VK_F14), // Scroll Lock
        0x48 => Some(VK_F15), // Pause
        0x75 => Some(VK_HELP),
        // Hanja. A Mac converts with Option+Return, which this key cannot stand for.
        USB_LANG2 => None,
        // Decided by the injector: see `language_key`.
        USB_LANG1 => None,
        _ => match KeyMap::from_usb_code(page, usage).ok()?.mac {
            0xffff => None,
            code => Some(code),
        },
    }
}

/// The flag a modifier key sets, and the bit that says which of the pair it is.
fn modifier_flags(usage: u16) -> Option<u64> {
    Some(match usage {
        0xe0 => FLAG_CONTROL | 0x0001,
        0xe1 => FLAG_SHIFT | 0x0002,
        0xe2 => FLAG_OPTION | 0x0020,
        0xe3 => FLAG_COMMAND | 0x0008,
        0xe4 => FLAG_CONTROL | 0x2000,
        0xe5 => FLAG_SHIFT | 0x0004,
        0xe6 => FLAG_OPTION | 0x0040,
        0xe7 => FLAG_COMMAND | 0x0010,
        _ => return None,
    })
}

/// The flags a key carries by being where it is on the keyboard, as hardware sets them.
fn position_flags(usage: u16) -> u64 {
    match usage {
        // Arrows.
        0x4f..=0x52 => FLAG_FUNCTION | FLAG_NUMERIC_PAD,
        // F1 to F12, Print Screen to Pause (F13 to F15 here), Insert to Page Down, F13 to F24, Help.
        0x3a..=0x4e | 0x68..=0x73 | 0x75 => FLAG_FUNCTION,
        // The numeric keypad.
        0x53..=0x63 | 0x67 => FLAG_NUMERIC_PAD,
        _ => 0,
    }
}

pub struct MacInjector {
    source: Source,
    held_keys: HashSet<u32>,
    held_buttons: HashSet<i32>,
    caps_lock: bool,
    /// The key the Hangul/English key was last sent as.
    language_key: u16,
    language_key_at: Option<Instant>,
    position: Option<CGPoint>,
    click: Option<Click>,
    /// Scrolling smaller than one pixel, carried over to the next event.
    wheel_remainder: (f32, f32),
    /// The modifiers the system was last told the viewer holds.
    told: u64,
    let_go: LetGo,
}

impl MacInjector {
    pub fn new() -> anyhow::Result<Self> {
        if !crate::permissions::accessibility() {
            anyhow::bail!(crate::permissions::ACCESSIBILITY_HELP);
        }
        let source = Source(unsafe { CGEventSourceCreate(SOURCE_HID_SYSTEM) });
        if source.0.is_null() {
            anyhow::bail!("Core Graphics gave no event source");
        }
        // By default the keyboard and mouse of this Mac are ignored for a quarter of a second
        // after each injected event. The person sitting at it keeps the use of both.
        unsafe { CGEventSourceSetLocalEventsSuppressionInterval(source.0, 0.0) };
        Ok(Self {
            source,
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
            caps_lock: false,
            language_key: VK_JIS_EISU,
            language_key_at: None,
            position: None,
            click: None,
            wheel_remainder: (0.0, 0.0),
            told: 0,
            let_go: LetGo::default(),
        })
    }

    /// The modifier flags of the keys held now.
    fn flags(&self) -> u64 {
        let held = self.held_keys.iter().filter_map(|usb| modifier_flags(split_usb(*usb).1)).fold(0, |a, b| a | b);
        held | if self.caps_lock { FLAG_CAPS_LOCK } else { 0 }
    }

    /// What the system may still say is held though this injector has let go of it.
    fn stale(&mut self) -> u64 {
        self.let_go.stale(Instant::now()) & !self.flags()
    }

    fn post_mouse(&mut self, event_type: u32, button: u32, position: CGPoint, clicks: i64) {
        let (flags, stale) = (self.flags(), self.stale());
        let delta = self.position.map(|p| (position.x - p.x, position.y - p.y)).unwrap_or((0.0, 0.0));
        self.position = Some(position);
        post(unsafe { CGEventCreateMouseEvent(self.source.0, event_type, position, button) }, |event| unsafe {
            set_held_flags(event, flags, stale);
            CGEventSetIntegerValueField(event, FIELD_CLICK_STATE, clicks);
            // Some programs follow the movement rather than the position.
            CGEventSetIntegerValueField(event, FIELD_DELTA_X, delta.0.round() as i64);
            CGEventSetIntegerValueField(event, FIELD_DELTA_Y, delta.1.round() as i64);
        });
    }

    fn move_to(&mut self, position: CGPoint) {
        if self.position == Some(position) {
            return;
        }
        let (event_type, button) = move_event(&self.held_buttons);
        let clicks = if event_type == MOUSE_MOVED { 0 } else { self.click.map_or(1, |c| c.count) };
        self.post_mouse(event_type, button, position, clicks);
    }

    /// What the system takes to be held, before an event that says more than is held. It runs
    /// behind what was posted: see [`restored`].
    fn held_by_the_system() -> u64 {
        unsafe { CGEventSourceFlagsState(SOURCE_HID_SYSTEM) }
    }

    /// Tells the system what is held after an event that said more: what the viewer holds, and
    /// what the system took to be held `before` as far as that can be believed. `said` is what
    /// the event said beyond that.
    ///
    /// The system believes the flags of an injected key: after an arrow or F18 it takes the
    /// function key to be held, and after a shortcut the shortcut's modifiers, until an event
    /// says otherwise. Every event made in between, by this program or by another, is made
    /// with them: the keys typed next arrived as function key and letter (seen in a run). A
    /// keyboard sets these flags on the one event only.
    ///
    /// `before` is not taken as it is. With Command let go and an arrow let go right after it,
    /// `before` still had Command, and putting that back left Command held with no key down
    /// (89 times in 100). With Command pressed and an arrow right after it, `before` did not
    /// have Command yet, and putting that back let go of it under the viewer's finger (98 times
    /// in 100).
    fn restore_flags(&mut self, before: u64, said: u64) {
        let (own, stale) = (self.flags(), self.stale());
        post(unsafe { CGEventCreateKeyboardEvent(self.source.0, VK_FUNCTION, false) }, |event| unsafe {
            CGEventSetType(event, FLAGS_CHANGED);
            CGEventSetFlags(event, restored(own, before, stale));
        });
        // The system catches up on this event too: one made right after it is still made with
        // what the key said.
        self.let_go.add(said & !own, Instant::now());
    }

    fn post_key(&mut self, virtual_key: u16, down: bool, flags: u64, modifier: bool, repeat: bool) {
        if modifier {
            // `flags` is all the viewer holds from here on.
            self.let_go.add(self.told & !flags, Instant::now());
            self.let_go.held(flags);
            self.told = flags;
        }
        let placed = !modifier && flags & PLACE_FLAGS != 0;
        let before = if placed { Self::held_by_the_system() } else { 0 };
        self.post_key_event(virtual_key, down, flags, modifier, repeat);
        if placed {
            self.restore_flags(before, flags & PLACE_FLAGS);
        }
    }

    fn post_key_event(&mut self, virtual_key: u16, down: bool, flags: u64, modifier: bool, repeat: bool) {
        let stale = self.stale();
        post(unsafe { CGEventCreateKeyboardEvent(self.source.0, virtual_key, down) }, |event| unsafe {
            if modifier {
                // A modifier is not a key going down or up but the flags changing, and the
                // flags say which: they are set even when they say none is held.
                CGEventSetType(event, FLAGS_CHANGED);
                CGEventSetFlags(event, flags);
            } else {
                // Any other key goes like a mouse event: "no modifiers" would also let go of
                // one the person at this Mac is holding.
                set_held_flags(event, flags, stale);
            }
            if repeat {
                CGEventSetIntegerValueField(event, FIELD_AUTOREPEAT, 1);
            }
        });
    }

    /// The Hangul/English key. It has no place on a Mac's keyboard: it is sent as the shortcut
    /// this Mac's user changes the input source with, which is the same change by the same way
    /// as when they press it themselves.
    ///
    /// Where they have turned those shortcuts off, it is sent as the two keys of a Japanese
    /// keyboard that choose the other and the Latin input source, in turn. Those two are not
    /// the first choice: on macOS 26.7 they changed nothing with the Korean input source.
    ///
    /// Each press is sent whole, pressed and released, and nothing is remembered as held. On
    /// Windows this key is reported going down and never coming up, so a viewer there sends no
    /// release, and waiting for one would make every press after the first look like the key
    /// repeating.
    ///
    /// Presses closer together than a hand makes them are one press: a viewer whose system
    /// repeats the key while it is held, or one that means harm, does not get to flip this Mac's
    /// input source at the rate messages arrive.
    fn language_key(&mut self) {
        let now = Instant::now();
        if self.language_key_at.is_some_and(|at| now.saturating_duration_since(at) < LANGUAGE_KEY_INTERVAL) {
            return;
        }
        self.language_key_at = Some(now);
        if let Some(shortcut) = input_source_shortcut() {
            // With its own flags and no others: a shortcut is that key with exactly those, and
            // what the viewer holds besides would make it another.
            let before = Self::held_by_the_system();
            for down in [true, false] {
                post(unsafe { CGEventCreateKeyboardEvent(self.source.0, shortcut.key, down) }, |event| unsafe {
                    CGEventSetFlags(event, shortcut.flags);
                });
            }
            self.restore_flags(before, shortcut.flags);
            return;
        }
        self.language_key = next_language_key(self.language_key);
        let (key, flags) = (self.language_key, self.flags());
        self.post_key(key, true, flags, false, false);
        self.post_key(key, false, flags, false, false);
    }
}

/// The key the Hangul/English key is sent as after having been sent as `last`.
fn next_language_key(last: u16) -> u16 {
    if last == VK_JIS_KANA {
        VK_JIS_EISU
    } else {
        VK_JIS_KANA
    }
}

impl Injector for MacInjector {
    fn mouse_move(&mut self, display: DisplayRect, x: f32, y: f32) {
        self.move_to(to_point(display, x, y));
    }

    fn mouse_button(&mut self, display: DisplayRect, button: proto::Button, down: bool, x: f32, y: f32) {
        // A release on a screen that is not known any more happens where the pointer was left.
        // A press that cannot be placed is not made, and so not remembered as held either.
        let position = match (display.width > 0 && display.height > 0, self.position) {
            (true, _) => Some(to_point(display, x, y)),
            (false, last) => last,
        };
        if down {
            if position.is_none() {
                return;
            }
            self.held_buttons.insert(button as i32);
        } else if !self.held_buttons.remove(&(button as i32)) {
            return;
        }
        let Some(position) = position else { return };
        let (pressed, released, _, number) = button_events(button);
        let clicks = if down {
            let count = click_count(self.click, button, Instant::now(), position);
            self.click = Some(Click { button, at: Instant::now(), position, count });
            count
        } else {
            self.click.filter(|c| c.button == button).map_or(1, |c| c.count)
        };
        // The event carries its own position, so the click lands where it was made even when
        // the movement before it was lost.
        self.post_mouse(if down { pressed } else { released }, number, position, clicks);
    }

    fn mouse_wheel(&mut self, dx: f32, dy: f32) {
        let finite = |v: f32| if v.is_finite() { v.clamp(-100.0, 100.0) } else { 0.0 };
        let total = (
            self.wheel_remainder.0 + finite(dx) * PIXELS_PER_NOTCH,
            self.wheel_remainder.1 + finite(dy) * PIXELS_PER_NOTCH,
        );
        let whole = (total.0.trunc(), total.1.trunc());
        self.wheel_remainder = (total.0 - whole.0, total.1 - whole.1);
        if whole == (0.0, 0.0) {
            return;
        }
        let (flags, stale) = (self.flags(), self.stale());
        // Up is positive for both. Sideways, Core Graphics counts to the left as positive and
        // the viewer to the right.
        let event = unsafe {
            CGEventCreateScrollWheelEvent2(self.source.0, SCROLL_UNIT_PIXEL, 2, whole.1 as i32, -(whole.0 as i32), 0)
        };
        post(event, |event| unsafe { set_held_flags(event, flags, stale) });
    }

    fn key(&mut self, usb: u32, down: bool) {
        let (page, usage) = split_usb(usb);
        if page == USB_PAGE_KEYBOARD && usage == USB_LANG1 {
            if down {
                self.language_key();
            }
            return;
        }
        let repeat = down && self.held_keys.contains(&usb);
        let Some(virtual_key) = virtual_key(usb) else {
            log::debug!("no key on a Mac for USB key {usb:#08x}");
            return;
        };
        if down {
            self.held_keys.insert(usb);
        } else if !self.held_keys.remove(&usb) {
            return;
        }
        if usage == USB_CAPS_LOCK {
            // Each press turns it over; the release changes nothing.
            if down && !repeat {
                self.caps_lock = !self.caps_lock;
                self.post_key(VK_CAPS_LOCK, true, self.flags(), true, false);
            }
            return;
        }
        if modifier_flags(usage).is_some() {
            if !repeat {
                // `held_keys` is already as it is after this event, and so are the flags.
                self.post_key(virtual_key, down, self.flags(), true, false);
            }
            return;
        }
        self.post_key(virtual_key, down, self.flags() | position_flags(usage), false, repeat);
    }

    fn release_all(&mut self) {
        // Ordinary keys and mouse buttons first, while the modifiers they were pressed with are
        // still down: a drag that ends here ends as the drag it was (Option held: still a copy).
        let (modifiers, others): (Vec<u32>, Vec<u32>) =
            self.held_keys.iter().copied().partition(|usb| modifier_flags(split_usb(*usb).1).is_some());
        for usb in others {
            self.key(usb, false);
        }
        for button in std::mem::take(&mut self.held_buttons) {
            let (Ok(button), Some(position)) = (proto::Button::try_from(button), self.position) else { continue };
            let (_, released, _, number) = button_events(button);
            let clicks = self.click.filter(|c| c.button == button).map_or(1, |c| c.count);
            self.post_mouse(released, number, position, clicks);
        }
        // Caps Lock is this injector's own state, and goes with it: the last event that says
        // what the modifiers are must not still say it is on.
        let caps_lock = std::mem::take(&mut self.caps_lock);
        for usb in &modifiers {
            self.key(*usb, false);
        }
        if caps_lock && modifiers.is_empty() {
            self.post_key(VK_CAPS_LOCK, false, 0, true, false);
        }
        self.held_keys.clear();
    }
}

impl Drop for MacInjector {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: u32 = 0x07_0000;

    #[test]
    fn common_keys_have_their_virtual_key_codes() {
        assert_eq!(virtual_key(KEY | 0x04), Some(0x00)); // A, whose code is zero
        assert_eq!(virtual_key(KEY | 0x28), Some(0x24)); // Return
        assert_eq!(virtual_key(KEY | 0x2c), Some(0x31)); // Space
        assert_eq!(virtual_key(KEY | 0x2a), Some(0x33)); // Backspace is Delete on a Mac
        assert_eq!(virtual_key(KEY | 0x4c), Some(0x75)); // Delete is Forward Delete
        assert_eq!(virtual_key(KEY | 0x29), Some(0x35)); // Escape
        assert_eq!(virtual_key(KEY | 0x2b), Some(0x30)); // Tab
        assert_eq!(virtual_key(KEY | 0x50), Some(0x7b)); // Left arrow
        assert_eq!(virtual_key(KEY | 0x52), Some(0x7e)); // Up arrow
        assert_eq!(virtual_key(KEY | 0x3a), Some(0x7a)); // F1
        assert_eq!(virtual_key(KEY | 0x45), Some(0x6f)); // F12
        assert_eq!(virtual_key(KEY | 0x58), Some(0x4c)); // Keypad Enter
        assert_eq!(virtual_key(KEY | 0x4a), Some(0x73)); // Home
        assert_eq!(virtual_key(KEY | 0x4d), Some(0x77)); // End
        assert_eq!(virtual_key(KEY | 0x4b), Some(0x74)); // Page Up
        assert_eq!(virtual_key(KEY | 0x4e), Some(0x79)); // Page Down
        assert_eq!(virtual_key(KEY | 0x39), Some(VK_CAPS_LOCK));
        assert_eq!(virtual_key(KEY | 0x49), Some(VK_HELP)); // Insert: where Help is
        assert_eq!(virtual_key(KEY | 0x53), Some(0x47)); // Num Lock: Clear
        assert_eq!(virtual_key(KEY | 0x65), Some(0x6e)); // The menu key
    }

    #[test]
    fn modifiers_land_on_the_keys_in_the_same_places() {
        // The Windows key is where Command is, and Alt where Option is.
        assert_eq!(virtual_key(KEY | 0xe0), Some(0x3b)); // Left Control
        assert_eq!(virtual_key(KEY | 0xe1), Some(0x38)); // Left Shift
        assert_eq!(virtual_key(KEY | 0xe2), Some(0x3a)); // Left Alt: Option
        assert_eq!(virtual_key(KEY | 0xe3), Some(0x37)); // Left Windows: Command
        assert_eq!(virtual_key(KEY | 0xe4), Some(0x3e)); // Right Control
        assert_eq!(virtual_key(KEY | 0xe5), Some(0x3c)); // Right Shift
        assert_eq!(virtual_key(KEY | 0xe6), Some(0x3d)); // Right Alt: Option
        assert_eq!(virtual_key(KEY | 0xe7), Some(0x36)); // Right Windows: Command
        assert_eq!(modifier_flags(0xe3), Some(FLAG_COMMAND | 0x08));
        assert_eq!(modifier_flags(0xe6), Some(FLAG_OPTION | 0x40));
        assert_eq!(modifier_flags(0x04), None);
    }

    #[test]
    fn keys_the_table_lacks_are_filled_in_or_left_out() {
        assert_eq!(virtual_key(KEY | 0x46), Some(VK_F13)); // Print Screen
        assert_eq!(virtual_key(KEY | 0x47), Some(VK_F14)); // Scroll Lock
        assert_eq!(virtual_key(KEY | 0x48), Some(VK_F15)); // Pause
        assert_eq!(virtual_key(KEY | 0x75), Some(VK_HELP));
        assert_eq!(virtual_key(KEY | 0x66), None); // Power
        assert_eq!(virtual_key(KEY | 0x91), None); // Hanja
        assert_eq!(virtual_key(KEY | 0xffff), None);
        // Media keys are on another page, and are not keyboard events on a Mac.
        assert_eq!(virtual_key(0x0c_00cd), None);
        assert_eq!(virtual_key(0x0c_0004), None, "a usage of another page is not the letter with the same number");
    }

    #[test]
    fn the_hangul_key_is_the_shortcut_for_the_other_input_source() {
        let f18 = Shortcut { key: 0x4f, flags: FLAG_FUNCTION };
        let control_space = Shortcut { key: VK_SPACE, flags: FLAG_CONTROL };
        let control_option_space = Shortcut { key: VK_SPACE, flags: FLAG_CONTROL | FLAG_OPTION };

        // As a Mac has them written down: enabled, the key and the flags.
        assert_eq!(hotkey(Some((Some(1), Some(0x4f), Some(0x80_0000)))), Hotkey::On(f18));
        assert_eq!(hotkey(Some((Some(1), Some(49), Some(0x4_0000)))), Hotkey::On(control_space));
        assert_eq!(hotkey(Some((Some(0), Some(49), Some(0x4_0000)))), Hotkey::Off);
        assert_eq!(hotkey(None), Hotkey::Unset);
        // Nothing says it is off: it is on.
        assert_eq!(hotkey(Some((None, Some(49), Some(0x4_0000)))), Hotkey::On(control_space));
        // A shortcut that was left without a key, and one that does not say what it is.
        assert_eq!(hotkey(Some((Some(1), Some(65535), Some(0)))), Hotkey::Off);
        assert_eq!(hotkey(Some((Some(1), Some(-1), Some(0)))), Hotkey::Off);
        assert_eq!(hotkey(Some((Some(1), None, None))), Hotkey::Off);
        // Only the flags of modifiers are taken.
        assert_eq!(hotkey(Some((Some(1), Some(49), Some(0x4_0000 | 0x101)))), Hotkey::On(control_space));

        // The first of the two that is not off; one never touched is as the system comes.
        assert_eq!(source_shortcut(Hotkey::On(f18), Hotkey::Unset), Some(f18));
        assert_eq!(source_shortcut(Hotkey::Unset, Hotkey::Unset), Some(control_space));
        assert_eq!(source_shortcut(Hotkey::Off, Hotkey::Unset), Some(control_option_space));
        assert_eq!(source_shortcut(Hotkey::Off, Hotkey::On(f18)), Some(f18));
        assert_eq!(source_shortcut(Hotkey::Off, Hotkey::Off), None);
    }

    #[test]
    fn the_shortcuts_of_this_mac_can_be_read() {
        // Whatever they are: reading them goes through a property list of unknown shape.
        let shortcut = input_source_shortcut();
        assert!(shortcut.is_none_or(|s| s.key <= 0x7f && s.flags & !SHORTCUT_FLAGS == 0), "{shortcut:?}");
    }

    /// The input source this Mac says is chosen.
    fn selected_input_source() -> String {
        let read = std::process::Command::new("/usr/bin/defaults")
            .args(["read", "com.apple.HIToolbox", "AppleSelectedInputSources"])
            .output()
            .expect("running defaults");
        String::from_utf8_lossy(&read.stdout).into_owned()
    }

    #[test]
    #[ignore = "changes the input source of this Mac and back, and needs the Accessibility permission"]
    fn the_hangul_key_changes_the_input_source() {
        let mut injector = MacInjector::new().expect("the Accessibility permission");
        let before = selected_input_source();
        injector.key(KEY | USB_LANG1 as u32, true);
        std::thread::sleep(Duration::from_millis(700));
        let changed = selected_input_source();
        // No release is waited for: a viewer on Windows sends none.
        injector.key(KEY | USB_LANG1 as u32, true);
        std::thread::sleep(Duration::from_millis(700));
        let back = selected_input_source();
        assert_ne!(before, changed, "the first press changed nothing; the shortcut is {:?}", input_source_shortcut());
        assert_eq!(before, back, "the second press did not come back");
        // The shortcut's own modifiers are not left held: the keys typed next would be typed with them.
        let held = unsafe { CGEventSourceFlagsState(SOURCE_HID_SYSTEM) };
        assert_eq!(held & SHORTCUT_FLAGS, 0, "{held:#x} is still held after the shortcut");
    }

    #[test]
    #[ignore = "presses F13 on this Mac, and needs the Accessibility permission"]
    fn a_key_leaves_the_flags_of_its_place_behind_on_no_other() {
        let mut injector = MacInjector::new().expect("the Accessibility permission");
        // Print Screen is F13 here, a key that says it is a function key.
        for down in [true, false] {
            injector.key(KEY | 0x46, down);
            std::thread::sleep(Duration::from_millis(200));
            let held = unsafe { CGEventSourceFlagsState(SOURCE_HID_SYSTEM) };
            assert_eq!(held & PLACE_FLAGS, 0, "the function key is taken to be held after F13 (down: {down})");
        }
    }

    #[test]
    fn the_hangul_key_is_two_keys_in_turn() {
        // The first press chooses the other input source, the next the Latin one.
        let first = next_language_key(VK_JIS_EISU);
        assert_eq!(first, VK_JIS_KANA);
        assert_eq!(next_language_key(first), VK_JIS_EISU);
        assert_eq!(next_language_key(VK_JIS_EISU), VK_JIS_KANA);
    }

    #[test]
    fn keys_carry_the_flags_of_their_place() {
        assert_eq!(position_flags(0x50), FLAG_FUNCTION | FLAG_NUMERIC_PAD); // Left arrow
        assert_eq!(position_flags(0x3a), FLAG_FUNCTION); // F1
        assert_eq!(position_flags(0x4a), FLAG_FUNCTION); // Home
        assert_eq!(position_flags(0x59), FLAG_NUMERIC_PAD); // Keypad 1
        assert_eq!(position_flags(0x04), 0); // A
        assert_eq!(position_flags(0x28), 0); // Return
    }

    #[test]
    fn positions_are_in_the_points_of_the_display() {
        // A Retina display: 1512x982 points, whatever the pixels are.
        let display = DisplayRect { left: 0, top: 0, width: 1512, height: 982 };
        assert_eq!(to_point(display, 0.0, 0.0), CGPoint { x: 0.0, y: 0.0 });
        assert_eq!(to_point(display, 1.0, 1.0), CGPoint { x: 1511.0, y: 981.0 });
        assert_eq!(to_point(display, 0.5, 0.5), CGPoint { x: 755.5, y: 490.5 });
        // A second display to the left of and above the main one has negative coordinates.
        let second = DisplayRect { left: -1920, top: -200, width: 1920, height: 1080 };
        assert_eq!(to_point(second, 0.0, 0.0), CGPoint { x: -1920.0, y: -200.0 });
        assert_eq!(to_point(second, 1.0, 1.0), CGPoint { x: -1.0, y: 879.0 });
        // Out-of-range input cannot leave the captured display.
        assert_eq!(to_point(second, 9.0, -4.0), CGPoint { x: -1.0, y: -200.0 });
        assert_eq!(to_point(second, f32::NAN, f32::NAN), CGPoint { x: -960.5, y: 339.5 });
    }

    #[test]
    fn presses_close_in_time_and_place_count_up() {
        let start = Instant::now();
        let here = CGPoint { x: 100.0, y: 100.0 };
        let left = proto::Button::Left;
        assert_eq!(click_count(None, left, start, here), 1);

        let first = Click { button: left, at: start, position: here, count: 1 };
        let soon = start + Duration::from_millis(200);
        assert_eq!(click_count(Some(first), left, soon, here), 2);
        assert_eq!(click_count(Some(first), left, soon, CGPoint { x: 103.0, y: 98.0 }), 2, "a hand is not that steady");
        let second = Click { count: 2, at: soon, ..first };
        assert_eq!(click_count(Some(second), left, soon + Duration::from_millis(200), here), 3);

        assert_eq!(click_count(Some(first), left, start + Duration::from_millis(900), here), 1, "too late");
        assert_eq!(click_count(Some(first), left, soon, CGPoint { x: 140.0, y: 100.0 }), 1, "somewhere else");
        assert_eq!(click_count(Some(first), proto::Button::Right, soon, here), 1, "another button");
        // A clock that went backwards is not a reason to panic.
        assert_eq!(click_count(Some(Click { at: soon, ..first }), left, start, here), 2);
    }

    /// Where the pointer of this Mac is now.
    fn pointer() -> CGPoint {
        unsafe {
            let event = CGEventCreate(std::ptr::null_mut());
            assert!(!event.is_null());
            let at = CGEventGetLocation(event);
            CFRelease(event);
            at
        }
    }

    /// Moves the real pointer and puts it back, so it runs only when asked for:
    /// `cargo test -p lampodesk-host -- --ignored --test-threads=1 the_pointer_goes`.
    ///
    /// One at a time: an event made at the very moment another test presses Shift still says
    /// "no modifiers", and the system believes whichever event it gets last.
    #[test]
    #[ignore = "moves the pointer of this Mac, and needs the Accessibility permission"]
    fn the_pointer_goes_where_it_is_sent() {
        assert!(crate::permissions::accessibility(), "{}", crate::permissions::ACCESSIBILITY_HELP);
        let display = crate::video::display_rect(0).unwrap();
        let before = pointer();
        let mut injector = MacInjector::new().unwrap();
        let settle = || std::thread::sleep(Duration::from_millis(120));
        for (x, y) in [(0.25, 0.25), (0.75, 0.5), (0.5, 0.5)] {
            injector.mouse_move(display, x, y);
            settle();
            let (at, wanted) = (pointer(), to_point(display, x, y));
            assert!(
                (at.x - wanted.x).abs() <= 1.0 && (at.y - wanted.y).abs() <= 1.0,
                "sent to {wanted:?}, and it is at {at:?}"
            );
        }
        injector.move_to(before);
        settle();
        let back = pointer();
        assert!((back.x - before.x).abs() <= 1.0 && (back.y - before.y).abs() <= 1.0, "left at {back:?}");
    }

    /// Presses and releases the left Shift key of this Mac, which on its own does nothing, and
    /// reads back what the system took the keyboard's state to be. Run like the test above.
    #[test]
    #[ignore = "presses Shift on this Mac, and needs the Accessibility permission"]
    fn a_modifier_reaches_the_system_and_is_let_go() {
        assert!(crate::permissions::accessibility(), "{}", crate::permissions::ACCESSIBILITY_HELP);
        const LEFT_SHIFT: u32 = KEY | 0xe1;
        let state = || unsafe { (CGEventSourceFlagsState(SOURCE_HID_SYSTEM), CGEventSourceKeyState(SOURCE_HID_SYSTEM, 0x38)) };
        let settle = || std::thread::sleep(Duration::from_millis(120));
        let mut injector = MacInjector::new().unwrap();

        injector.key(LEFT_SHIFT, true);
        settle();
        let (flags, down) = state();
        // Let go before anything is asserted: a failed test must not leave Shift held.
        injector.key(LEFT_SHIFT, false);
        settle();
        assert!(flags & FLAG_SHIFT != 0 && down, "after the press: flags {flags:#x}, key down {down}");
        let (flags, down) = state();
        assert!(flags & FLAG_SHIFT == 0 && !down, "after the release: flags {flags:#x}, key down {down}");

        // A session that ends with the key held lets go of it too.
        injector.key(LEFT_SHIFT, true);
        settle();
        drop(injector);
        settle();
        let (flags, down) = state();
        assert!(flags & FLAG_SHIFT == 0 && !down, "after the injector went: flags {flags:#x}, key down {down}");

        // Caps Lock is the injector's own state and does not outlive it either.
        let mut injector = MacInjector::new().unwrap();
        injector.key(KEY | 0x39, true);
        injector.key(KEY | 0x39, false);
        injector.key(LEFT_SHIFT, true);
        settle();
        drop(injector);
        settle();
        let (flags, down) = state();
        assert!(
            flags & (FLAG_SHIFT | FLAG_CAPS_LOCK) == 0 && !down,
            "after an injector with Caps Lock on went: flags {flags:#x}, key down {down}"
        );
    }

    /// Every modifier, alone and with others, and with a key that carries the flags of its
    /// place. Run like the tests above.
    #[test]
    #[ignore = "presses every modifier and F13 on this Mac, and needs the Accessibility permission"]
    fn every_modifier_is_held_and_let_go_as_it_is_sent() {
        assert!(crate::permissions::accessibility(), "{}", crate::permissions::ACCESSIBILITY_HELP);
        const MODIFIERS: u64 = FLAG_SHIFT | FLAG_CONTROL | FLAG_OPTION | FLAG_COMMAND | FLAG_CAPS_LOCK | PLACE_FLAGS;
        let held = || {
            std::thread::sleep(Duration::from_millis(120));
            (unsafe { CGEventSourceFlagsState(SOURCE_HID_SYSTEM) }) & MODIFIERS
        };
        let mut injector = MacInjector::new().unwrap();
        let mut seen = Vec::new();

        // Each of the eight, by itself.
        let each = [
            (0xe0, FLAG_CONTROL, 0x3b),
            (0xe1, FLAG_SHIFT, 0x38),
            (0xe2, FLAG_OPTION, 0x3a),
            (0xe3, FLAG_COMMAND, 0x37),
            (0xe4, FLAG_CONTROL, 0x3e),
            (0xe5, FLAG_SHIFT, 0x3c),
            (0xe6, FLAG_OPTION, 0x3d),
            (0xe7, FLAG_COMMAND, 0x36),
        ];
        for (usage, flag, virtual_key) in each {
            injector.key(KEY | usage, true);
            let (down, key_down) = (held(), unsafe { CGEventSourceKeyState(SOURCE_HID_SYSTEM, virtual_key) });
            injector.key(KEY | usage, false);
            let (up, key_up) = (held(), unsafe { CGEventSourceKeyState(SOURCE_HID_SYSTEM, virtual_key) });
            // The system keeps a key's own state for the left ones only: for a right one it says
            // "not down" however the event is made (tried with and without the bit that says
            // which side). Programs go by the flags, which are right for both.
            let left = usage <= 0xe3;
            seen.push((format!("{usage:#x} alone"), (down, key_down, up, key_up), (flag, left, 0, false)));
        }

        // Shift, then Command with it, then a key with the flags of its place (F13), then each
        // let go in the order they were pressed.
        let (shift, command, f13) = (KEY | 0xe1, KEY | 0xe3, KEY | 0x46);
        let mut steps = Vec::new();
        for (usb, down) in [(shift, true), (command, true), (f13, true), (f13, false), (shift, false), (command, false)] {
            injector.key(usb, down);
            steps.push(held());
        }
        let both = FLAG_SHIFT | FLAG_COMMAND;
        drop(injector);
        let after = held();

        let wrong: Vec<_> = seen.iter().filter(|(_, got, expected)| got != expected).collect();
        assert!(wrong.is_empty(), "flags and key state after the press, then after the release: {wrong:#x?}");
        assert_eq!(steps, [FLAG_SHIFT, both, both, both, FLAG_COMMAND, 0], "Shift, Command, F13 down and up, Shift up, Command up");
        assert_eq!(after, 0, "after the injector went");
    }

    #[test]
    fn what_was_just_let_go_is_not_believed_of_the_system() {
        let start = Instant::now();
        let command = FLAG_COMMAND | 0x08;
        let mut let_go = LetGo::default();
        assert_eq!(let_go.stale(start), 0);

        let_go.add(command, start);
        assert_eq!(let_go.stale(start), command);
        assert_eq!(let_go.stale(start + Duration::from_millis(900)), command);
        // Another, a little later: both from then on.
        let later = start + Duration::from_millis(900);
        let_go.add(PLACE_FLAGS, later);
        assert_eq!(let_go.stale(later + Duration::from_millis(900)), command | PLACE_FLAGS);
        // Pressed again: what the system says of it is what this injector says.
        let_go.held(command);
        assert_eq!(let_go.stale(later), PLACE_FLAGS);
        // The system has had its time.
        assert_eq!(let_go.stale(later + SETTLE), 0);
        let_go.add(FLAG_SHIFT, later + SETTLE * 2);
        assert_eq!(let_go.stale(later + SETTLE * 2), FLAG_SHIFT, "what ran out does not come back with the next");
        // A clock that went backwards is not a reason to panic.
        assert_eq!(let_go.stale(start), FLAG_SHIFT);
    }

    #[test]
    fn the_flags_put_back_after_a_key_are_the_viewers_and_what_can_be_believed() {
        let command = FLAG_COMMAND | 0x08;
        let arrow = FLAG_FUNCTION | FLAG_NUMERIC_PAD;
        // Command let go and the arrow let go right after: the system still says Command.
        assert_eq!(restored(0, command, command), 0);
        // Command pressed and the arrow right after: the system does not say Command yet.
        assert_eq!(restored(command, 0, 0), command);
        // An arrow right after an arrow: the system still says what the first one said.
        assert_eq!(restored(0, arrow, arrow), 0);
        // The flags of a key's place are never put back, stale or not.
        assert_eq!(restored(command, command | arrow, 0), command);
        // Shift held at this Mac's own keyboard stays, with or without the viewer's Command.
        assert_eq!(restored(0, FLAG_SHIFT | 0x02, command), FLAG_SHIFT | 0x02);
        assert_eq!(restored(command, FLAG_SHIFT | 0x02, 0), command | FLAG_SHIFT | 0x02);
    }

    /// Command and a key with the flags of its place (F13), sent with no time between them, as
    /// they arrive when the network delivers a viewer's keys in a bunch. Run like the tests
    /// above, with no viewer connected and nobody at the keyboard: their events are made with
    /// what the system says at that moment, Command included.
    #[test]
    #[ignore = "presses Command and F13 on this Mac many times, and needs the Accessibility permission"]
    fn a_modifier_and_a_key_sent_at_once_leave_what_the_viewer_holds() {
        assert!(crate::permissions::accessibility(), "{}", crate::permissions::ACCESSIBILITY_HELP);
        let (command, f13) = (KEY | 0xe3, KEY | 0x46);
        let held = || {
            std::thread::sleep(Duration::from_millis(100));
            (unsafe { CGEventSourceFlagsState(SOURCE_HID_SYSTEM) }) & (FLAG_COMMAND | PLACE_FLAGS)
        };
        let mut injector = MacInjector::new().unwrap();
        let rounds = 40;
        let (mut left_held, mut lost, mut left_held_in_order) = (0, 0, 0);
        for _ in 0..rounds {
            // Command let go before the key is: before the fix, held on 89 times in 100.
            for (usb, down) in [(command, true), (f13, true), (command, false), (f13, false)] {
                injector.key(usb, down);
            }
            left_held += u32::from(held() != 0);
            // The key right after Command: before the fix, Command was gone 98 times in 100.
            injector.key(command, true);
            injector.key(f13, true);
            lost += u32::from(held() != FLAG_COMMAND);
            injector.key(f13, false);
            injector.key(command, false);
            left_held_in_order += u32::from(held() != 0);
        }
        drop(injector);
        assert_eq!(
            (left_held, lost, left_held_in_order),
            (0, 0, 0),
            "in {rounds} rounds: held after Command was let go first, Command gone while held, held after the key was let go first"
        );
    }

    /// A movement of the pointer right after Command is let go. It is left with the flags the
    /// system made it with, which before the fix still had Command 107 times in 200 and left it
    /// held 94 times. Run like the test above.
    #[test]
    #[ignore = "presses Command on this Mac many times, and needs the Accessibility permission"]
    fn an_event_right_after_a_modifier_is_let_go_does_not_bring_it_back() {
        assert!(crate::permissions::accessibility(), "{}", crate::permissions::ACCESSIBILITY_HELP);
        let command = KEY | 0xe3;
        let mut injector = MacInjector::new().unwrap();
        let rounds = 60;
        let mut left_held = 0;
        for round in 0..rounds {
            let at = pointer();
            injector.key(command, true);
            // Every other round the press has settled and only the release is fresh.
            if round % 2 == 1 {
                std::thread::sleep(Duration::from_millis(30));
            }
            injector.key(command, false);
            // To where the pointer is: nothing moves.
            injector.post_mouse(MOUSE_MOVED, 0, at, 0);
            std::thread::sleep(Duration::from_millis(100));
            left_held += u32::from((unsafe { CGEventSourceFlagsState(SOURCE_HID_SYSTEM) }) & FLAG_COMMAND != 0);
        }
        drop(injector);
        assert_eq!(left_held, 0, "Command was held after the movement in {left_held} of {rounds} rounds");
    }

    #[test]
    fn moving_with_a_button_down_is_a_drag_of_that_button() {
        let mut held = HashSet::new();
        assert_eq!(move_event(&held), (MOUSE_MOVED, 0));
        held.insert(proto::Button::Right as i32);
        assert_eq!(move_event(&held), (RIGHT_DRAGGED, 1));
        held.insert(proto::Button::Left as i32);
        assert_eq!(move_event(&held), (LEFT_DRAGGED, 0), "the left button comes first");
        let mut other = HashSet::new();
        other.insert(proto::Button::Back as i32);
        assert_eq!(move_event(&other), (OTHER_DRAGGED, 3));
    }
}
