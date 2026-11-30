use std::fs::{File, OpenOptions};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;

use anyhow::{ensure, Context, Result};
use windows::core::{HSTRING, Owned, PWSTR};
use windows::Win32::Foundation::{GENERIC_WRITE, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetVolumeInformationByHandleW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

fn owner_descriptor() -> Result<Owned<HLOCAL>> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.context("opening the process token")?;
    let token = unsafe { Owned::new(token) };
    let mut size = 0;
    let _ = unsafe { GetTokenInformation(*token, TokenUser, None, 0, &mut size) };
    ensure!(size > 0, "could not get the size of the token user");
    // TOKEN_USER contains a pointer and must be aligned. Its SID points into the same buffer.
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    unsafe { GetTokenInformation(*token, TokenUser, Some(buffer.as_mut_ptr().cast()), size, &mut size) }?;
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut sid = PWSTR::null();
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid) }?;
    let _sid_allocation = unsafe { Owned::new(HLOCAL(sid.0.cast())) };
    let sid = unsafe { sid.to_string() }?;
    let sddl = HSTRING::from(format!("O:{sid}D:P(A;;FRFW;;;{sid})"));
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut descriptor, None) }
        .context("building the relay configuration security descriptor")?;
    Ok(unsafe { Owned::new(HLOCAL(descriptor.0)) })
}

pub(super) fn create_private(path: &Path) -> Result<File> {
    let name = path.file_name().context("expected a configuration filename")?;
    // Alternate data streams share the base file's security descriptor.
    ensure!(!name.encode_wide().any(|c| c == b':' as u16), "the configuration must be a file, not a named stream");
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).canonicalize()?;
    // FAT/exFAT can accept a security descriptor without enforcing it. Check the destination
    // before creating anything and keep the directory open without delete sharing during creation.
    let directory = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
        .open(&parent)?;
    let mut flags = 0;
    unsafe { GetVolumeInformationByHandleW(HANDLE(directory.as_raw_handle()), None, None, None, Some(&mut flags), None) }
        .context("checking the configuration volume's ACL support")?;
    ensure!(flags & FILE_PERSISTENT_ACLS != 0, "the configuration volume does not support persistent ACLs");

    let path = HSTRING::from(parent.join(name).as_os_str());
    ensure!(!path.contains(&0), "the configuration path contains a null character");
    let descriptor = owner_descriptor()?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let handle = unsafe {
        CreateFileW(&path, GENERIC_WRITE.0, FILE_SHARE_READ, Some(&attributes), CREATE_NEW, FILE_ATTRIBUTE_NORMAL, None)
    }?;
    Ok(unsafe { File::from_raw_handle(handle.0) })
}
