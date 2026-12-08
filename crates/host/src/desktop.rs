//! Follows the desktop that takes input: the ordinary one, or a secure one (the lock and sign-in
//! screen, a UAC prompt on the secure desktop).
//!
//! Screen duplication and `SendInput` only work for a thread on the input desktop. A process of
//! the signed-in user, elevated or not, cannot open a secure desktop, so for it this only says
//! whether the screen is its own. A SYSTEM process in the console session (see
//! docs/windows-service-design.md) can open it, and moves the calling thread there.
//!
//! A thread that owns a window or a hook cannot change desktops. Capture and input threads own
//! neither.

use std::cell::RefCell;

use windows::Win32::Foundation::GENERIC_ALL;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;

/// The desktop this module moved the thread to, closed when the thread moves on or ends. The one a
/// thread starts on belongs to Windows and is never closed here.
struct Moved(HDESK);

impl Drop for Moved {
    fn drop(&mut self) {
        let _ = unsafe { CloseDesktop(self.0) };
    }
}

thread_local! {
    static MOVED: RefCell<Option<Moved>> = const { RefCell::new(None) };
}

/// Moves the calling thread to the input desktop if it is elsewhere and this process may. True
/// when the thread is on the input desktop afterwards.
pub fn follow_input() -> bool {
    let Ok(input) = (unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0)) })
    else {
        return false;
    };
    let here = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok().and_then(name);
    let there = name(input);
    if there.is_some() && here == there {
        let _ = unsafe { CloseDesktop(input) };
        return true;
    }
    match unsafe { SetThreadDesktop(input) } {
        Ok(()) => {
            log::info!(
                "moved to the {} desktop from {}",
                there.as_deref().unwrap_or("unnamed"),
                here.as_deref().unwrap_or("an unnamed one")
            );
            // The one moved away from, if it was one of ours, is no longer in use.
            MOVED.with(|moved| *moved.borrow_mut() = Some(Moved(input)));
            true
        }
        Err(e) => {
            log::debug!("could not move to the input desktop: {e}");
            let _ = unsafe { CloseDesktop(input) };
            false
        }
    }
}

/// Whether the desktop that takes input is the ordinary one of whoever is signed in, not the lock
/// or sign-in screen or a UAC prompt. False when this process may not open it, which for a
/// process of the user means a secure desktop too.
pub fn input_is_ordinary() -> bool {
    let Ok(input) = (unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }) else {
        return false;
    };
    let ordinary = name(input).is_some_and(|name| name.eq_ignore_ascii_case("Default"));
    let _ = unsafe { CloseDesktop(input) };
    ordinary
}

fn name(desktop: HDESK) -> Option<String> {
    let mut buffer = [0u16; 256];
    let mut needed = 0u32;
    unsafe {
        GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(desktop.0),
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            std::mem::size_of_val(&buffer) as u32,
            Some(&mut needed),
        )
    }
    .ok()?;
    let length = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..length]))
}

#[cfg(test)]
mod tests {
    // Needs a signed-in, unlocked desktop, which test runners do not always have.
    #[test]
    #[ignore]
    fn the_ordinary_desktop_is_followed_without_a_move() {
        assert!(super::follow_input());
        assert!(super::follow_input());
        assert!(super::input_is_ordinary());
    }
}
