use std::fs::{File, OpenOptions};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::Path;
use std::ptr::null_mut;

use anyhow::{ensure, Result};
use windows::core::Owned;
use windows::Win32::Foundation::{HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows::Win32::Security::{
    EqualSid, GetAce, GetTokenInformation, IsWellKnownSid, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    PSID, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, READ_CONTROL};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub(super) fn check(path: &Path, file: &File) -> Result<()> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }?;
    let token = unsafe { Owned::new(token) };
    let mut size = 0;
    let _ = unsafe { GetTokenInformation(*token, TokenUser, None, 0, &mut size) };
    ensure!(size > 0, "could not size process token");
    let mut buf = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    unsafe { GetTokenInformation(*token, TokenUser, Some(buf.as_mut_ptr().cast()), size, &mut size) }?;
    let user = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let directory = OpenOptions::new()
        .access_mode(READ_CONTROL.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(parent)?;
    for item in [file, &directory] {
        check_acl(HANDLE(item.as_raw_handle()), user)?;
    }
    Ok(())
}

fn check_acl(handle: HANDLE, user: PSID) -> Result<()> {
    let mut owner = PSID::default();
    let mut acl: *mut ACL = null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut acl),
            None,
            Some(&mut descriptor),
        )
    }
    .ok()?;
    let _descriptor = unsafe { Owned::new(HLOCAL(descriptor.0)) };
    let trusted = |sid| unsafe {
        EqualSid(sid, user).is_ok()
            || IsWellKnownSid(sid, WinLocalSystemSid).as_bool()
            || IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
    };
    ensure!(!owner.0.is_null() && trusted(owner), "untrusted policy owner");
    ensure!(!acl.is_null(), "policy has a null DACL");
    for index in 0..unsafe { (*acl).AceCount } {
        let mut ptr = null_mut();
        unsafe { GetAce(acl, index.into(), &mut ptr) }?;
        let header = unsafe { &*ptr.cast::<ACE_HEADER>() };
        // Inherit-only entries do not grant access to this object; deny entries grant nothing.
        if header.AceFlags & 0x08 != 0 || header.AceType == 1 {
            continue;
        }
        ensure!(header.AceType == 0, "unsupported policy access entry");
        let ace = unsafe { &*ptr.cast::<ACCESS_ALLOWED_ACE>() };
        const READ_EXECUTE: u32 = 0x0012_00a9 | 0x8000_0000 | 0x2000_0000;
        if ace.Mask & !READ_EXECUTE != 0 {
            ensure!(
                trusted(PSID(std::ptr::addr_of!(ace.SidStart).cast_mut().cast())),
                "another principal may change the device policy"
            );
        }
    }
    Ok(())
}
