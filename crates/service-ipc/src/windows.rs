use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io;
use std::mem::size_of;
use std::num::NonZeroU64;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{
    AsRawHandle, BorrowedHandle, FromRawHandle, IntoRawHandle, OwnedHandle,
};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use tokio::time::{sleep, timeout};
use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::{LocalFree, ERROR_PIPE_BUSY, HANDLE, HLOCAL, WAIT_TIMEOUT};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenLogonSid, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_GROUPS,
    TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_OVERLAPPED, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_WRITE_DATA,
    SECURITY_IDENTIFICATION, SYNCHRONIZE,
};
use windows::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};
use windows::Win32::System::Threading::{GetProcessId, OpenProcessToken, WaitForSingleObject};

use crate::{
    wire::{self, Kind},
    DEADLINE,
};

/// Generate before starting a helper; the ID is single-use and may be passed to the child.
pub fn instance_id() -> u128 {
    rand::random()
}

fn name(id: u128) -> String {
    format!(r"\\.\pipe\lampodesk-service-helper-{id:032x}")
}

struct LocalAllocation(*mut c_void);
impl Drop for LocalAllocation {
    fn drop(&mut self) {
        unsafe {
            LocalFree(Some(HLOCAL(self.0)));
        }
    }
}

fn logon_sid(process: BorrowedHandle<'_>) -> Result<String> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(HANDLE(process.as_raw_handle()), TOKEN_QUERY, &mut token) }?;
    // SAFETY: OpenProcessToken returned a new handle owned by the caller.
    let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
    let handle = HANDLE(token.as_raw_handle());
    let mut needed = 0;
    let _ = unsafe { GetTokenInformation(handle, TokenLogonSid, None, 0, &mut needed) };
    ensure!(
        needed >= size_of::<TOKEN_GROUPS>() as u32,
        "could not size the helper logon SID"
    );
    let mut buffer = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
    unsafe {
        GetTokenInformation(
            handle,
            TokenLogonSid,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }?;
    // SAFETY: TokenLogonSid returns an aligned TOKEN_GROUPS containing the logon SID.
    let groups = unsafe { &*buffer.as_ptr().cast::<TOKEN_GROUPS>() };
    ensure!(groups.GroupCount == 1, "expected one helper logon SID");
    let mut sid = PWSTR::null();
    unsafe { ConvertSidToStringSidW(groups.Groups[0].Sid, &mut sid) }?;
    let _allocation = LocalAllocation(sid.0.cast());
    Ok(unsafe { sid.to_string() }?)
}

fn listen(path: &str, helper: BorrowedHandle<'_>) -> Result<NamedPipeServer> {
    let sid = logon_sid(helper).context("identifying the expected helper logon")?;
    // A helper may read/write data but cannot create another pipe instance. In particular,
    // generic write would also grant FILE_CREATE_PIPE_INSTANCE on a named pipe.
    let access = client_access();
    let sddl = HSTRING::from(format!("D:P(A;;GA;;;SY)(A;;0x{access:x};;;{sid})"));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None)
    }?;
    let _allocation = LocalAllocation(sd.0);
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: sa and the self-relative descriptor remain valid throughout pipe creation.
    Ok(unsafe {
        ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(path, (&mut sa as *mut SECURITY_ATTRIBUTES).cast())
    }?)
}

fn client_access() -> u32 {
    (FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE).0
}

fn open(path: &str) -> io::Result<NamedPipeClient> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .access_mode(client_access())
        .security_qos_flags(SECURITY_IDENTIFICATION.0)
        .custom_flags(FILE_FLAG_OVERLAPPED.0)
        .open(path)?;
    // SAFETY: this is an owned overlapped pipe handle; Tokio takes ownership.
    unsafe { NamedPipeClient::from_raw_handle(file.into_raw_handle()) }
}

fn matches_live_process(expected: BorrowedHandle<'_>, observed_pid: u32) -> bool {
    let process = HANDLE(expected.as_raw_handle());
    unsafe {
        observed_pid != 0
            && GetProcessId(process) == observed_pid
            && WaitForSingleObject(process, 0) == WAIT_TIMEOUT
    }
}

/// Service side of a mutually identified private connection.
pub struct ServiceChannel {
    pipe: NamedPipeServer,
    generation: NonZeroU64,
}

impl ServiceChannel {
    /// The handle is that of the helper this service launched (query and synchronize access).
    /// Never derive the expected process from a PID announced by the connecting client.
    pub async fn accept(
        id: u128,
        generation: NonZeroU64,
        helper: BorrowedHandle<'_>,
    ) -> Result<Self> {
        timeout(DEADLINE, async {
            let pipe = listen(&name(id), helper).context("creating the private helper pipe")?;
            loop {
                pipe.connect().await?;
                let mut pid = 0;
                unsafe { GetNamedPipeClientProcessId(HANDLE(pipe.as_raw_handle()), &mut pid) }?;
                if matches_live_process(helper, pid) {
                    break;
                }
                pipe.disconnect()?;
            }
            let mut pipe = pipe;
            wire::write(&mut pipe, Kind::Hello, generation).await?;
            let reply = wire::read(&mut pipe, Kind::Ready)
                .await?
                .context("helper closed before ready")?;
            wire::same_generation(reply, generation)?;
            Ok(Self { pipe, generation })
        })
        .await
        .context("helper connection timed out")?
    }

    /// Wait for the helper to finish cleanup. On failure or timeout the channel is dropped.
    pub async fn revoke(mut self) -> Result<()> {
        timeout(DEADLINE, async {
            wire::write(&mut self.pipe, Kind::Revoke, self.generation).await?;
            let reply = wire::read(&mut self.pipe, Kind::Released)
                .await?
                .context("helper closed before acknowledging cleanup")?;
            Ok(wire::same_generation(reply, self.generation)?)
        })
        .await
        .context("helper cleanup timed out")?
    }
}

/// Helper side; a channel and its generation are never reused after revoke or disconnect.
pub struct HelperChannel {
    pipe: NamedPipeClient,
    generation: NonZeroU64,
}

impl HelperChannel {
    /// Obtain the expected service process handle independently of this pipe (query and
    /// synchronize access). No application bytes are sent until the kernel's server PID matches.
    pub async fn connect(id: u128, service: BorrowedHandle<'_>) -> Result<Self> {
        timeout(DEADLINE, async {
            let path = name(id);
            let mut pipe = loop {
                match open(&path) {
                    Ok(pipe) => break pipe,
                    Err(e)
                        if e.kind() == io::ErrorKind::NotFound
                            || e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) =>
                    {
                        sleep(Duration::from_millis(20)).await;
                    }
                    Err(e) => return Err(e).context("opening the private helper pipe"),
                }
            };
            let mut pid = 0;
            unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut pid) }?;
            ensure!(
                matches_live_process(service, pid),
                "unexpected service process"
            );
            let generation = wire::read(&mut pipe, Kind::Hello)
                .await?
                .context("service closed before hello")?;
            wire::write(&mut pipe, Kind::Ready, generation).await?;
            Ok(Self { pipe, generation })
        })
        .await
        .context("service connection timed out")?
    }

    pub fn generation(&self) -> NonZeroU64 {
        self.generation
    }

    /// Wait while idle. Run cleanup on revoke, EOF, or protocol/I/O failure. Only acknowledge
    /// a matching revoke after cleanup succeeds. The caller must let this task finish.
    pub async fn until_revoked(mut self, cleanup: impl FnOnce() -> Result<()>) -> Result<()> {
        let revoke = wire::wait_for_revoke(&mut self.pipe, self.generation).await;
        cleanup()?;
        if revoke? {
            timeout(
                DEADLINE,
                wire::write(&mut self.pipe, Kind::Released, self.generation),
            )
            .await
            .context("writing the cleanup acknowledgement timed out")??;
        }
        Ok(())
    }
}
