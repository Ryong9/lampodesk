//! Keys Windows keeps for itself, taken before it acts on them and sent to the host.
//!
//! Windows never gives a window the Windows key, Alt+Tab, Alt+Esc, Ctrl+Esc or Alt+Space: it
//! opens its own Start menu, switches its own windows or opens the window's own menu. A
//! low-level keyboard hook sees each key before Windows does, and a key it swallows reaches
//! neither Windows nor the window. The hook is only there while the viewer's window has the
//! focus of a session that sends input; at any other time those keys do what they always do.
//!
//! The hook is called on the thread that set it, from that thread's message loop, and has to
//! be back at once: Windows passes a key on without the hook when the thread does not answer in
//! time, and then quietly takes the hook away for good. The window's thread cannot promise
//! that (going to full screen, drawing a picture, a file dialog), so the hook has a thread of
//! its own that does nothing else. It only hands the key to the window's event loop, which
//! sends it as it sends any other key.
//!
//! Windows does not call the hook at all while the window in front belongs to a process that
//! takes the keyboard's raw input, which winit does unless told not to: see
//! [`crate::app::event_loop`].
//!
//! Alt+F4 is left to close the window and Ctrl+Alt+Enter to leave full screen. Ctrl+Alt+Del and
//! Windows+L cannot be taken: Windows acts on them before any hook.

#![cfg_attr(not(windows), allow(dead_code))]

use winit::keyboard::KeyCode;

const VK_TAB: u32 = 0x09;
const VK_ESCAPE: u32 = 0x1b;
const VK_SPACE: u32 = 0x20;
const VK_LWIN: u32 = 0x5b;
const VK_RWIN: u32 = 0x5c;

/// The keys that may be taken, by their place in [`Taking`]'s bits.
const KEYS: [(u32, KeyCode); 5] = [
    (VK_LWIN, KeyCode::SuperLeft),
    (VK_RWIN, KeyCode::SuperRight),
    (VK_TAB, KeyCode::Tab),
    (VK_ESCAPE, KeyCode::Escape),
    (VK_SPACE, KeyCode::Space),
];

/// The modifiers Windows can have down when a key is taken, by their place in [`Taken::held`].
pub const MODIFIERS: [KeyCode; 6] = [
    KeyCode::ControlLeft,
    KeyCode::ControlRight,
    KeyCode::AltLeft,
    KeyCode::AltRight,
    KeyCode::ShiftLeft,
    KeyCode::ShiftRight,
];

/// A key taken from Windows, for the host.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Taken {
    pub key: KeyCode,
    pub down: bool,
    pub repeat: bool,
    /// The modifiers Windows had down at the time, one bit for each of [`MODIFIERS`]. The window
    /// may not have been told of them yet: what the hook hands on can overtake a key that is
    /// still waiting in the window's queue, Alt before Tab when the window was busy drawing.
    pub held: u8,
}

impl Taken {
    /// The modifiers Windows had down when the key was taken.
    pub fn held(&self) -> impl Iterator<Item = KeyCode> + '_ {
        MODIFIERS.iter().enumerate().filter(|(bit, _)| self.held & (1 << bit) != 0).map(|(_, key)| *key)
    }
}

/// Whether Windows acts on this key itself, given the modifiers down with it.
fn kept_by_windows(vk: u32, alt: bool, ctrl: bool) -> bool {
    match vk {
        VK_LWIN | VK_RWIN => true,
        VK_TAB | VK_SPACE => alt,
        VK_ESCAPE => alt || ctrl,
        _ => false,
    }
}

/// Which keys are being taken: a key that was taken is taken until it is let go, whatever the
/// modifiers do meanwhile, so that its repeats and its release go where its press went.
#[derive(Debug, Default)]
pub struct Taking(u8);

impl Taking {
    /// Whether a key that went `down` (or up) is to be taken, and if so which and whether it is
    /// a repeat.
    pub fn key(&mut self, vk: u32, down: bool, alt: bool, ctrl: bool) -> Option<(KeyCode, bool)> {
        let place = KEYS.iter().position(|(code, _)| *code == vk)?;
        let key = KEYS[place].1;
        let bit = 1u8 << place;
        let taken = self.0 & bit != 0;
        if !down {
            self.0 &= !bit;
            return taken.then_some((key, false));
        }
        if taken {
            return Some((key, true));
        }
        if !kept_by_windows(vk, alt, ctrl) {
            return None;
        }
        self.0 |= bit;
        Some((key, false))
    }
}

#[cfg(windows)]
pub use hook::{in_front, SystemKeys};

#[cfg(windows)]
mod hook {
    use std::cell::RefCell;

    use std::sync::mpsc;
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_RCONTROL, VK_RMENU, VK_RSHIFT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetForegroundWindow, GetMessageW, PeekMessageW, PostThreadMessageW, SetWindowsHookExW,
        UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_UP, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WM_QUIT,
        WM_USER,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    use super::{Taken, Taking};

    type Hand = Arc<dyn Fn(Taken) + Send + Sync>;

    /// What the hook needs, kept on the thread it is called on.
    struct Hooked {
        /// The viewer's window: keys are taken only while it is the one in front.
        window: HWND,
        taking: Taking,
        send: Hand,
    }

    thread_local! {
        static HOOKED: RefCell<Option<Hooked>> = const { RefCell::new(None) };
    }

    /// Takes the keys Windows keeps for itself while it is on, and hands them to `send`.
    pub struct SystemKeys {
        send: Hand,
        /// The thread the hook is on, while there is one.
        thread: Option<(u32, JoinHandle<()>)>,
    }

    impl SystemKeys {
        pub fn new(send: impl Fn(Taken) + Send + Sync + 'static) -> Self {
            Self { send: Arc::new(send), thread: None }
        }

        /// Takes the keys from now on, for `window`, or stops.
        pub fn set(&mut self, on: bool, window: &Window) {
            match (on, self.thread.is_some()) {
                (true, false) => self.start(window),
                (false, true) => self.stop(),
                _ => {}
            }
        }

        pub fn is_on(&self) -> bool {
            self.thread.is_some()
        }
    }

    /// Whether `window` is the one the keyboard goes to. Not while the secure desktop is up
    /// (Ctrl+Alt+Del, the lock screen, a UAC prompt): the window is not always told it lost the
    /// keyboard then.
    pub fn in_front(window: &Window) -> bool {
        let Ok(RawWindowHandle::Win32(handle)) = window.window_handle().map(|handle| handle.as_raw()) else { return true };
        // SAFETY: no arguments to get wrong.
        unsafe { GetForegroundWindow() }.0 == handle.hwnd.get() as *mut _
    }

    impl SystemKeys {
        fn start(&mut self, window: &Window) {
            let Ok(RawWindowHandle::Win32(handle)) = window.window_handle().map(|handle| handle.as_raw()) else { return };
            let window = handle.hwnd.get();
            let send = self.send.clone();
            let (ready, started) = mpsc::channel();
            let thread = std::thread::Builder::new().name("system-keys".into()).spawn(move || {
                HOOKED.with(|hooked| {
                    *hooked.borrow_mut() = Some(Hooked { window: HWND(window as *mut _), taking: Taking::default(), send })
                });
                let mut message = MSG::default();
                // SAFETY: a message for this thread, and a hook procedure that lives as long as
                // the process. The peek gives the thread the queue `stop` posts to.
                let hook = unsafe {
                    let _ = PeekMessageW(&mut message, None, WM_USER, WM_USER, PM_NOREMOVE);
                    GetModuleHandleW(None).and_then(|module| SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_key), Some(module.into()), 0))
                };
                let hook = match hook {
                    Ok(hook) => hook,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                // SAFETY: no arguments to get wrong.
                let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
                // The hook is called from in here; WM_QUIT from `stop` ends it.
                // SAFETY: a message for this thread.
                while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {}
                // SAFETY: the hook set above, on this thread.
                if let Err(e) = unsafe { UnhookWindowsHookEx(hook) } {
                    log::warn!("could not give the system keys back to Windows: {e}");
                }
            });
            let thread = match thread {
                Ok(thread) => thread,
                Err(e) => return log::warn!("could not start taking the system keys: {e}"),
            };
            match started.recv() {
                Ok(Ok(id)) => {
                    log::debug!("taking the system keys");
                    self.thread = Some((id, thread));
                }
                Ok(Err(e)) => log::warn!("could not take the system keys from Windows: {e}"),
                Err(_) => log::warn!("the thread taking the system keys ended at once"),
            }
        }

        fn stop(&mut self) {
            let Some((id, thread)) = self.thread.take() else { return };
            // SAFETY: a message to the hook's thread, whose queue is there until it ends.
            match unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)) } {
                Ok(()) => {
                    let _ = thread.join();
                    log::debug!("system keys left to Windows");
                }
                Err(e) => log::warn!("could not stop taking the system keys: {e}"),
            }
        }
    }

    impl Drop for SystemKeys {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn is_down(key: VIRTUAL_KEY) -> bool {
        // SAFETY: no arguments to get wrong.
        unsafe { GetAsyncKeyState(key.0 as i32) as u16 & 0x8000 != 0 }
    }

    /// The hook. Only decides and hands on: Windows does not wait for long.
    unsafe extern "system" fn on_key(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            // SAFETY: for HC_ACTION, `lparam` points at the key's KBDLLHOOKSTRUCT.
            let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let taken = HOOKED.with(|hooked| {
                let Ok(mut hooked) = hooked.try_borrow_mut() else { return false };
                let Some(hooked) = hooked.as_mut() else { return false };
                let down = event.flags & LLKHF_UP != LLKHF_UP;
                // A key let go after the window lost the front still ends the press it took.
                // SAFETY: no arguments to get wrong.
                let in_front = unsafe { GetForegroundWindow() } == hooked.window;
                if down && !in_front {
                    return false;
                }
                let alt = event.flags & LLKHF_ALTDOWN == LLKHF_ALTDOWN;
                let Some((key, repeat)) = hooked.taking.key(event.vkCode, down, alt, is_down(VK_CONTROL)) else {
                    return false;
                };
                let mut held = 0;
                for (bit, modifier) in [VK_LCONTROL, VK_RCONTROL, VK_LMENU, VK_RMENU, VK_LSHIFT, VK_RSHIFT].into_iter().enumerate() {
                    if down && is_down(modifier) {
                        held |= 1 << bit;
                    }
                }
                (hooked.send)(Taken { key, down, repeat, held });
                true
            });
            if taken {
                return LRESULT(1);
            }
        }
        // SAFETY: passing the key on as it came.
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }
}

/// Nothing to take where the system does not keep such keys from the window, or where taking
/// them needs more than this viewer has (macOS: an event tap and the accessibility permission).
#[cfg(not(windows))]
pub struct SystemKeys;

#[cfg(not(windows))]
pub fn in_front(_window: &winit::window::Window) -> bool {
    true
}

#[cfg(not(windows))]
impl SystemKeys {
    pub fn new(_send: impl Fn(Taken) + 'static) -> Self {
        Self
    }

    pub fn set(&mut self, _on: bool, _window: &winit::window::Window) {}

    pub fn is_on(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Presses or lets go of `vk` with Alt or Ctrl down, and says what is taken.
    fn press(taking: &mut Taking, vk: u32, down: bool, alt: bool, ctrl: bool) -> Option<(KeyCode, bool)> {
        taking.key(vk, down, alt, ctrl)
    }

    #[test]
    fn the_keys_windows_keeps_are_taken_and_others_are_not() {
        for (vk, alt, ctrl, taken) in [
            (VK_LWIN, false, false, Some(KeyCode::SuperLeft)),
            (VK_RWIN, false, false, Some(KeyCode::SuperRight)),
            (VK_TAB, true, false, Some(KeyCode::Tab)),
            (VK_ESCAPE, true, false, Some(KeyCode::Escape)),
            (VK_ESCAPE, false, true, Some(KeyCode::Escape)),
            (VK_SPACE, true, false, Some(KeyCode::Space)),
            // The same keys on their own are the window's.
            (VK_TAB, false, false, None),
            (VK_TAB, false, true, None),
            (VK_ESCAPE, false, false, None),
            (VK_SPACE, false, false, None),
            (VK_SPACE, false, true, None),
            // Alt+F4 closes the viewer, Ctrl+Alt+Enter leaves full screen.
            (0x73, true, false, None),
            (0x0d, true, true, None),
            (0x41, true, false, None),
        ] {
            let mut taking = Taking::default();
            assert_eq!(press(&mut taking, vk, true, alt, ctrl).map(|(key, _)| key), taken, "{vk:#x}, alt={alt}, ctrl={ctrl}");
        }
    }

    #[test]
    fn a_taken_key_repeats_and_is_let_go_where_its_press_went() {
        let mut taking = Taking::default();
        // Alt+Tab, Tab held, Alt let go before Tab.
        assert_eq!(press(&mut taking, VK_TAB, true, true, false), Some((KeyCode::Tab, false)));
        assert_eq!(press(&mut taking, VK_TAB, true, true, false), Some((KeyCode::Tab, true)));
        assert_eq!(press(&mut taking, VK_TAB, true, false, false), Some((KeyCode::Tab, true)));
        assert_eq!(press(&mut taking, VK_TAB, false, false, false), Some((KeyCode::Tab, false)));
        // Then Tab alone is the window's again, press and release.
        assert_eq!(press(&mut taking, VK_TAB, true, false, false), None);
        assert_eq!(press(&mut taking, VK_TAB, false, false, false), None);
    }

    #[test]
    fn a_key_pressed_before_the_modifier_is_taken_from_its_next_repeat() {
        let mut taking = Taking::default();
        // Tab went to the window; Alt comes; Tab's repeat would open the window switcher.
        assert_eq!(press(&mut taking, VK_TAB, true, false, false), None);
        assert_eq!(press(&mut taking, VK_TAB, true, true, false), Some((KeyCode::Tab, false)));
        assert_eq!(press(&mut taking, VK_TAB, false, true, false), Some((KeyCode::Tab, false)));
    }

    #[test]
    fn the_windows_key_is_taken_on_its_own_and_with_others() {
        let mut taking = Taking::default();
        assert_eq!(press(&mut taking, VK_LWIN, true, false, false), Some((KeyCode::SuperLeft, false)));
        // Windows+D: Windows never saw the Windows key, so D is an ordinary key for the window.
        assert_eq!(press(&mut taking, 0x44, true, false, false), None);
        assert_eq!(press(&mut taking, 0x44, false, false, false), None);
        assert_eq!(press(&mut taking, VK_LWIN, false, false, false), Some((KeyCode::SuperLeft, false)));
    }

    #[test]
    fn the_modifiers_held_are_told_by_name() {
        let taken = Taken { key: KeyCode::Tab, down: true, repeat: false, held: 0b10_0100 };
        assert_eq!(taken.held().collect::<Vec<_>>(), [KeyCode::AltLeft, KeyCode::ShiftRight]);
    }
}
