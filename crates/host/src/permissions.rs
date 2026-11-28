//! What the person at this machine has to allow before it can be shared.
//!
//! macOS asks its user, per program, before a program may look at the screen or act as keyboard
//! and mouse. Nothing here can grant either: it can only find out, and bring up the system's own
//! question. Windows has no such permissions, so everything is allowed there.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

/// The system is asked once in the life of a process. The checks around the requests run every
/// time sharing is switched on, a setting is changed or a viewer connects, and someone who
/// answered no (to watch-only, say) is not to be asked again each time.
static SCREEN_RECORDING_ASKED: AtomicBool = AtomicBool::new(false);
static ACCESSIBILITY_ASKED: AtomicBool = AtomicBool::new(false);

/// What to tell someone whose Mac has not allowed the screen to be recorded.
pub const SCREEN_RECORDING_HELP: &str = "this Mac has not allowed its screen to be recorded by this program. Allow it in \
     System Settings > Privacy & Security > Screen & System Audio Recording, then start the program again";

/// Whether this process may capture the screen.
pub fn screen_recording() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { mac::CGPreflightScreenCaptureAccess() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Has the system ask its user to allow screen recording, and puts this program on the list in
/// System Settings. The system asks once; after that this does nothing. The answer does not
/// reach a program that is already running, so the result is only what was true before.
pub fn request_screen_recording() -> bool {
    if SCREEN_RECORDING_ASKED.swap(true, Ordering::Relaxed) {
        return screen_recording();
    }
    #[cfg(target_os = "macos")]
    {
        unsafe { mac::CGRequestScreenCaptureAccess() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Fails, with what to do about it, when the screen may not be captured. Asks the system to put
/// the question to its user on the way.
pub fn require_screen_recording() -> Result<()> {
    if screen_recording() || request_screen_recording() {
        return Ok(());
    }
    anyhow::bail!(SCREEN_RECORDING_HELP)
}

/// What to tell someone whose Mac has not allowed this program to act as keyboard and mouse.
pub const ACCESSIBILITY_HELP: &str = "this Mac has not allowed this program to control it. Allow it in System Settings > \
     Privacy & Security > Accessibility, then start the program again";

/// Whether this process may inject keyboard and mouse input.
pub fn accessibility() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { mac::AXIsProcessTrusted() != 0 || mac::CGPreflightPostEventAccess() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Has the system ask its user to allow this program to control the machine, and puts it on the
/// list in System Settings. As with the screen, the answer does not reach a program that is
/// already running.
pub fn request_accessibility() -> bool {
    if ACCESSIBILITY_ASKED.swap(true, Ordering::Relaxed) {
        return accessibility();
    }
    #[cfg(target_os = "macos")]
    {
        unsafe { mac::CGRequestPostEventAccess() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Whether viewers will be able to use this machine and not only see it. When they will not,
/// asks the system to put the question to its user, and returns what to tell them.
pub fn check_accessibility() -> Result<(), &'static str> {
    if accessibility() || request_accessibility() {
        return Ok(());
    }
    Err(ACCESSIBILITY_HELP)
}

#[cfg(target_os = "macos")]
mod mac {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub fn CGPreflightScreenCaptureAccess() -> bool;
        pub fn CGRequestScreenCaptureAccess() -> bool;
        pub fn CGPreflightPostEventAccess() -> bool;
        pub fn CGRequestPostEventAccess() -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        /// Returns a `Boolean`, which is an unsigned char.
        pub fn AXIsProcessTrusted() -> u8;
    }
}
