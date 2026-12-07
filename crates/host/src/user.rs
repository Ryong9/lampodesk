//! The signed-in user, for a host that runs as SYSTEM (the Windows service, see
//! docs/windows-service-design.md).
//!
//! Such a host may write anywhere. Received files are written with the rights of the user
//! signed in at the console instead, into that user's Downloads: a user who points Downloads, or
//! a link inside it, somewhere only SYSTEM may write gets a refused file, not a file there.
//! A host that runs as the user itself does none of this.

use anyhow::{bail, Context, Result};
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    GetTokenInformation, ImpersonateLoggedOnUser, IsWellKnownSid, RevertToSelf, TokenUser, WinLocalSystemSid, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, OpenProcessToken};
use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG};

struct Handle(HANDLE);

// A kernel handle belongs to the process, not to the thread that opened it.
unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The token of the user signed in to this process's session.
pub struct User(Handle);

/// Whether this process runs as SYSTEM.
pub fn is_system() -> Result<bool> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.context("opening the process token")?;
    let token = Handle(token);
    let mut size = 0;
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut size) };
    if size == 0 {
        bail!("could not get the size of the token user");
    }
    // TOKEN_USER holds a pointer and must be aligned. Its SID points into the same buffer.
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    unsafe { GetTokenInformation(token.0, TokenUser, Some(buffer.as_mut_ptr().cast()), size, &mut size) }
        .context("reading the token user")?;
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    Ok(unsafe { IsWellKnownSid(user.User.Sid, WinLocalSystemSid) }.as_bool())
}

impl User {
    /// The user signed in to this process's session; an error when nobody is.
    pub fn signed_in() -> Result<Self> {
        let mut session = 0;
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }.context("finding this process's session")?;
        let mut token = HANDLE::default();
        unsafe { WTSQueryUserToken(session, &mut token) }.context("nobody is signed in")?;
        Ok(Self(Handle(token)))
    }

    /// The user's Downloads folder, wherever the user keeps it.
    pub fn downloads(&self) -> Result<std::path::PathBuf> {
        let path: PWSTR = unsafe { SHGetKnownFolderPath(&FOLDERID_Downloads, KNOWN_FOLDER_FLAG(0), Some(self.0 .0)) }
            .context("finding the user's Downloads folder")?;
        let text = unsafe { path.to_string() };
        unsafe { CoTaskMemFree(Some(path.0 as *const _)) };
        Ok(text.context("the Downloads folder's name")?.into())
    }

    /// Runs `work` on this thread with the user's rights. `work` must not wait for anything
    /// that would carry it to another thread: an async task is not one thread.
    pub fn act_as<T>(&self, work: impl FnOnce() -> T) -> Result<T> {
        unsafe { ImpersonateLoggedOnUser(self.0 .0) }.context("taking on the user's rights")?;
        let _back = Reverted;
        Ok(work())
    }
}

/// Gives the thread its own rights back, also when the work panics.
struct Reverted;

impl Drop for Reverted {
    fn drop(&mut self) {
        if let Err(e) = unsafe { RevertToSelf() } {
            // A thread of the pool left with someone else's rights would go on with them.
            log::error!("could not give up the user's rights: {e}");
            std::process::abort();
        }
    }
}
