//! The signed-in user, for a host that runs as SYSTEM (the Windows service, see
//! docs/windows-service-design.md).
//!
//! Such a host may write anywhere. Received files are written with the rights of the user
//! signed in at the console instead, into that user's Downloads: a user who points Downloads, or
//! a link inside it, somewhere only SYSTEM may write gets a refused file, not a file there.
//! A host that runs as the user itself does none of this.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use anyhow::{bail, Context, Result};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT};
use windows::Win32::Security::{
    GetTokenInformation, ImpersonateLoggedOnUser, IsWellKnownSid, RevertToSelf, TokenUser, WinLocalSystemSid, SECURITY_ATTRIBUTES,
    TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, DeleteProcThreadAttributeList, GetCurrentProcess, GetCurrentProcessId, InitializeProcThreadAttributeList,
    OpenProcessToken, ResumeThread, TerminateProcess, UpdateProcThreadAttribute, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};
use windows::core::GUID;
use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG};

struct Handle(HANDLE);

// A kernel handle belongs to the process, not to the thread that opened it.
unsafe impl Send for Handle {}
// The token is only read, by as many threads as take on its rights at once.
unsafe impl Sync for Handle {}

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
        self.folder(&FOLDERID_Downloads).context("finding the user's Downloads folder")
    }

    fn folder(&self, which: &GUID) -> Result<std::path::PathBuf> {
        let path: PWSTR = unsafe { SHGetKnownFolderPath(which, KNOWN_FOLDER_FLAG(0), Some(self.0 .0)) }?;
        let text = unsafe { path.to_string() };
        unsafe { CoTaskMemFree(Some(path.0 as *const _)) };
        Ok(text.context("the folder's name")?.into())
    }

    /// Runs `work` on this thread with the user's rights. `work` must not wait for anything
    /// that would carry it to another thread: an async task is not one thread.
    pub fn act_as<T>(&self, work: impl FnOnce() -> T) -> Result<T> {
        unsafe { ImpersonateLoggedOnUser(self.0 .0) }.context("taking on the user's rights")?;
        let _back = Reverted;
        Ok(work())
    }
}

impl User {
    /// Starts `exe` with `argument` as the user, on the user's desktop, with no console window.
    /// Returns the process and the reading end of its standard output, the one handle it is
    /// given: nothing else this process holds reaches it. The process is in `job`, if given,
    /// before it runs a single instruction.
    pub fn spawn(&self, exe: &std::path::Path, argument: &str, job: Option<&OwnedHandle>) -> Result<(OwnedHandle, std::fs::File)> {
        let token = self.0 .0;
        let wide = |text: &std::ffi::OsStr| text.encode_wide().chain(Some(0)).collect::<Vec<u16>>();

        let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
        let inherited = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, bInheritHandle: true.into(), ..Default::default() };
        unsafe { CreatePipe(&mut read, &mut write, Some(&inherited), 0) }.context("making a pipe")?;
        let (read, write) = unsafe { (OwnedHandle::from_raw_handle(read.0), OwnedHandle::from_raw_handle(write.0)) };
        unsafe { SetHandleInformation(HANDLE(read.as_raw_handle()), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }
            .context("keeping the pipe's reading end")?;
        let given = HANDLE(write.as_raw_handle());

        // Only the writing end is passed down, not every inheritable handle of this process.
        let mut size = 0;
        let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut size) };
        let mut list = vec![0usize; size.div_ceil(size_of::<usize>())];
        let attributes = LPPROC_THREAD_ATTRIBUTE_LIST(list.as_mut_ptr().cast());
        unsafe { InitializeProcThreadAttributeList(Some(attributes), 1, None, &mut size) }.context("making an attribute list")?;
        let _list = AttributeList(attributes);
        unsafe {
            UpdateProcThreadAttribute(
                attributes,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some((&given as *const HANDLE).cast()),
                size_of::<HANDLE>(),
                None,
                None,
            )
        }
        .context("naming the handle to pass down")?;

        let mut desktop = wide(std::ffi::OsStr::new("winsta0\\default"));
        let mut info = STARTUPINFOEXW::default();
        info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        info.StartupInfo.hStdOutput = given;
        info.StartupInfo.lpDesktop = PWSTR(desktop.as_mut_ptr());
        info.lpAttributeList = attributes;

        let mut environment = std::ptr::null_mut();
        unsafe { CreateEnvironmentBlock(&mut environment, Some(token), false) }.context("making the user's environment")?;
        let _environment = Environment(environment);

        let application = wide(exe.as_os_str());
        let mut line = wide(std::ffi::OsStr::new(&format!("\"{}\" {argument}", exe.display())));
        let mut process = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessAsUserW(
                Some(token),
                PCWSTR(application.as_ptr()),
                Some(PWSTR(line.as_mut_ptr())),
                None,
                None,
                true,
                CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED,
                Some(environment),
                PCWSTR::null(),
                &info.StartupInfo,
                &mut process,
            )
        }
        .context("starting a process as the user")?;
        let (started, thread) = unsafe { (OwnedHandle::from_raw_handle(process.hProcess.0), Handle(process.hThread)) };
        if let Some(job) = job {
            if let Err(e) = crate::pick::contain(job, &started) {
                // It still ends when the dialog is done with; only a host that dies leaves it.
                log::warn!("the process started as the user is not tied to this one: {e}");
            }
        }
        if unsafe { ResumeThread(thread.0) } == u32::MAX {
            let e = windows::core::Error::from_thread();
            let _ = unsafe { TerminateProcess(HANDLE(started.as_raw_handle()), 1) };
            return Err(e).context("letting the process started as the user run");
        }
        // The pipe ends when the process does, now that it holds the only writing end.
        drop(write);
        Ok((started, std::fs::File::from(read)))
    }
}

struct AttributeList(LPPROC_THREAD_ATTRIBUTE_LIST);

impl Drop for AttributeList {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.0) };
    }
}

struct Environment(*mut core::ffi::c_void);

impl Drop for Environment {
    fn drop(&mut self) {
        let _ = unsafe { DestroyEnvironmentBlock(self.0) };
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
