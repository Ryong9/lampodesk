//! What the person at this machine has to allow before it can be shared.
//!
//! macOS asks its user, per program, before a program may look at the screen or act as keyboard
//! and mouse. Nothing here can grant either: it can only find out, and bring up the system's own
//! question. Windows has no such permissions, so everything is allowed there.

use anyhow::Result;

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

/// Whether this process may inject keyboard and mouse input.
pub fn accessibility() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { mac::AXIsProcessTrusted() != 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

#[cfg(target_os = "macos")]
mod mac {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub fn CGPreflightScreenCaptureAccess() -> bool;
        pub fn CGRequestScreenCaptureAccess() -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        /// Returns a `Boolean`, which is an unsigned char.
        pub fn AXIsProcessTrusted() -> u8;
    }
}
