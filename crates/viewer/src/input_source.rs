//! The input source of the viewer's own Mac, watched so that switching it switches the host's.
//!
//! The key a Mac switches input sources with never reaches a window: the system takes it as
//! its own shortcut, whichever key it is (the right Command turned into F18 by a remapping
//! tool, Caps Lock, Control+Space). A window that writes its key events down was given F13,
//! the right Command and the right Option, and nothing for the F18 that "select the previous
//! input source" was set to; the input source changed. So the viewer cannot send that key as
//! the Hangul/English key by seeing it pressed.
//!
//! What it can see is what the key did. The system tells every program when the input source
//! has changed, with no permission asked for, and the viewer takes that for a press of the
//! Hangul/English key and sends one to the host. The two machines are not kept in step: each
//! press switches both once, and what is typed on the host goes by the host's own state.
//!
//! Only while the window has the keyboard, and not right after it got it: a Mac set to keep an
//! input source for each window changes it by itself when the window comes to the front.

use std::time::Duration;

/// How long after the window got the keyboard a change of the input source is taken to be the
/// system's doing (a window's own input source being brought back) and not a key.
pub const SETTLE: Duration = Duration::from_millis(500);

/// Whether a change of this Mac's input source is passed on to the host as a press of the
/// Hangul/English key: the window has had the keyboard for `focused_for`, or does not have it,
/// and `sends_input` says whether keys go to the host at all.
pub fn passed_on(focused_for: Option<Duration>, sends_input: bool) -> bool {
    sends_input && focused_for.is_some_and(|had| had >= SETTLE)
}

/// The input source seen last. The system says "changed" twice for one change, and now and
/// then for none.
#[derive(Debug, Default)]
struct Seen(Option<String>);

impl Seen {
    /// Whether `now` is another input source than the one seen last. One that cannot be read
    /// is not a change, and is not remembered.
    fn changed_to(&mut self, now: Option<String>) -> bool {
        let Some(now) = now else { return false };
        let changed = self.0.as_deref() != Some(now.as_str());
        self.0 = Some(now);
        changed
    }
}

/// Watches this Mac's input source. Nothing to watch on other systems: there the key that
/// switches it reaches the window like any other.
pub struct InputSource {
    seen: Seen,
}

impl InputSource {
    /// Starts watching, on the thread the window's events are handled on. `told` is called
    /// whenever the system says the input source changed; it may be called twice for one
    /// change, so [`Self::changed`] is asked before anything is done about it.
    pub fn watch(told: impl Fn() + Send + Sync + 'static) -> Self {
        platform::watch(told);
        let mut seen = Seen::default();
        seen.changed_to(platform::current());
        Self { seen }
    }

    /// Whether the input source is another one than when this was last asked. On the thread
    /// the window's events are handled on.
    pub fn changed(&mut self) -> bool {
        self.seen.changed_to(platform::current())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{c_char, c_void, CStr};
    use std::sync::OnceLock;

    type CFStringRef = *const c_void;
    type Callback = extern "C" fn(*mut c_void, *mut c_void, CFStringRef, *const c_void, *const c_void);

    /// `kCFStringEncodingUTF8`.
    const UTF8: u32 = 0x0800_0100;
    /// `CFNotificationSuspensionBehaviorDeliverImmediately`.
    const DELIVER_IMMEDIATELY: isize = 4;

    #[link(name = "Carbon", kind = "framework")]
    extern "C" {
        static kTISNotifySelectedKeyboardInputSourceChanged: CFStringRef;
        static kTISPropertyInputSourceID: CFStringRef;
        fn TISCopyCurrentKeyboardInputSource() -> *mut c_void;
        fn TISGetInputSourceProperty(source: *mut c_void, key: CFStringRef) -> *const c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFNotificationCenterGetDistributedCenter() -> *mut c_void;
        fn CFNotificationCenterAddObserver(
            center: *mut c_void,
            observer: *const c_void,
            callback: Callback,
            name: CFStringRef,
            object: *const c_void,
            suspension_behavior: isize,
        );
        fn CFStringGetCString(string: CFStringRef, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
        fn CFRelease(object: *const c_void);
    }

    /// Who is told. There is one window to a viewer, so one is all there is.
    static TOLD: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

    extern "C" fn changed(_: *mut c_void, _: *mut c_void, _: CFStringRef, _: *const c_void, _: *const c_void) {
        if let Some(told) = TOLD.get() {
            told();
        }
    }

    pub fn watch(told: impl Fn() + Send + Sync + 'static) {
        if TOLD.set(Box::new(told)).is_err() {
            return;
        }
        // SAFETY: the system's own notification centre and one of its notification names; the
        // callback is a function that lives as long as the program, and takes no observer.
        // The centre calls it from the run loop of this thread, the window's.
        unsafe {
            let center = CFNotificationCenterGetDistributedCenter();
            if center.is_null() {
                log::debug!("this Mac's input source cannot be watched");
                return;
            }
            CFNotificationCenterAddObserver(
                center,
                std::ptr::null(),
                changed,
                kTISNotifySelectedKeyboardInputSourceChanged,
                std::ptr::null(),
                DELIVER_IMMEDIATELY,
            );
        }
    }

    /// The name the system has for the input source in use, such as
    /// `com.apple.inputmethod.Korean.2SetKorean`. These calls are for the main thread only.
    pub fn current() -> Option<String> {
        // SAFETY: the input source is ours to release; its name is its own and is copied out
        // before that.
        unsafe {
            let source = TISCopyCurrentKeyboardInputSource();
            if source.is_null() {
                return None;
            }
            let name = TISGetInputSourceProperty(source, kTISPropertyInputSourceID);
            let mut buffer = [0 as c_char; 256];
            let read = !name.is_null() && CFStringGetCString(name, buffer.as_mut_ptr(), buffer.len() as isize, UTF8) != 0;
            CFRelease(source);
            read.then(|| CStr::from_ptr(buffer.as_ptr()).to_string_lossy().into_owned())
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub fn watch(_told: impl Fn() + Send + Sync + 'static) {}

    pub fn current() -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_passed_on_only_while_the_window_has_had_the_keyboard_for_a_while() {
        let ms = Duration::from_millis;
        assert!(passed_on(Some(ms(5_000)), true));
        assert!(passed_on(Some(SETTLE), true));
        // Just come to the front: the system bringing this window's input source back.
        assert!(!passed_on(Some(ms(30)), true));
        assert!(!passed_on(Some(SETTLE - ms(1)), true));
        // Another program has the keyboard.
        assert!(!passed_on(None, true));
        // Watching only, or not let in yet.
        assert!(!passed_on(Some(ms(5_000)), false));
    }

    #[test]
    fn being_told_twice_of_one_change_is_one_change() {
        let (abc, korean) = (|| Some("com.apple.keylayout.ABC".to_string()), || Some("com.apple.inputmethod.Korean.2SetKorean".to_string()));
        let mut seen = Seen::default();
        // The first look is where things stand, and counts as a change from nothing.
        assert!(seen.changed_to(abc()));
        assert!(!seen.changed_to(abc()), "told with nothing changed");
        assert!(seen.changed_to(korean()));
        assert!(!seen.changed_to(korean()), "told a second time");
        assert!(seen.changed_to(abc()));
        // One that cannot be read is not a change, and what was seen before still stands.
        assert!(!seen.changed_to(None));
        assert!(!seen.changed_to(abc()));
        assert!(seen.changed_to(korean()));
    }
}
