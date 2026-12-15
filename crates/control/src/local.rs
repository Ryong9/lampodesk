//! The transport: something only this user on this machine can reach.
//!
//! A TCP port is deliberately not used. Other accounts on the machine, and scripts in web pages,
//! can connect to a port; they cannot open another user's socket or pipe.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;

use crate::{Client, Handler};

/// Where the agent listens unless told otherwise.
///
/// On Unix this is a socket file. On Windows nothing is created at this path: it is only the
/// name the agent's named pipe is derived from (see `pipe_name` in the Windows half below).
pub fn default_endpoint() -> PathBuf {
    dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".")).join("lampodesk").join("agent.sock")
}

/// Where the agent of the Windows service listens: one pipe for the whole machine, owned by
/// SYSTEM, that every user signed in at this machine may talk to (see
/// docs/windows-service-design.md). There is no service elsewhere, and this is
/// [`default_endpoint`] there.
pub fn service_endpoint() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(SERVICE_PIPE)
    } else {
        default_endpoint()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServiceInfo {
    pub installed: bool,
    /// None while Windows is starting or stopping the service, or cannot query it.
    pub running: Option<bool>,
    /// None when Windows cannot read the startup type.
    pub automatic: Option<bool>,
}

#[cfg(not(windows))]
pub fn service_info() -> ServiceInfo { ServiceInfo::default() }

#[cfg(windows)]
pub fn service_info() -> ServiceInfo {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceConfigW, QueryServiceStatus,
        QUERY_SERVICE_CONFIGW, SC_MANAGER_CONNECT, SERVICE_AUTO_START, SERVICE_QUERY_CONFIG,
        SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS, SERVICE_STOPPED,
    };
    // An inaccessible service is not an invitation to install over it.
    let mut info = ServiceInfo { installed: true, ..Default::default() };
    let Ok(manager) = (unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }) else {
        return info;
    };
    let name = HSTRING::from(SERVICE_NAME);
    let service = unsafe { OpenServiceW(manager, &name, SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG) };
    let _ = unsafe { CloseServiceHandle(manager) };
    let service = match service {
        Ok(service) => service,
        Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => return ServiceInfo::default(),
        Err(_) => return info,
    };
    let mut status = SERVICE_STATUS::default();
    if unsafe { QueryServiceStatus(service, &mut status) }.is_ok() {
        info.running = match status.dwCurrentState {
            SERVICE_RUNNING => Some(true),
            SERVICE_STOPPED => Some(false),
            _ => None,
        };
    }
    // QueryServiceConfigW returns at most 8 KiB, including the strings following the struct.
    let mut buffer = [0usize; 8192 / size_of::<usize>()];
    let config = buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
    let mut needed = 0;
    if unsafe { QueryServiceConfigW(service, Some(config), size_of_val(&buffer) as u32, &mut needed) }.is_ok() {
        info.automatic = Some(unsafe { (*config).dwStartType } == SERVICE_AUTO_START);
    }
    let _ = unsafe { CloseServiceHandle(service) };
    info
}

/// Whether the lampodesk Windows service is installed. Its agent is then the one that shares
/// this PC, and controllers talk to it at [`service_endpoint`]. Any user may ask. Always false
/// elsewhere.
pub fn service_installed() -> bool {
    #[cfg(windows)]
    {
        use windows::core::{HSTRING, PCWSTR};
        use windows::Win32::System::Services::{
            CloseServiceHandle, OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS,
        };
        let Ok(manager) = (unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }) else {
            return false;
        };
        let service = unsafe { OpenServiceW(manager, &HSTRING::from(SERVICE_NAME), SERVICE_QUERY_STATUS) };
        if let Ok(service) = service {
            let _ = unsafe { CloseServiceHandle(service) };
        }
        let _ = unsafe { CloseServiceHandle(manager) };
        service.is_ok()
    }
    #[cfg(not(windows))]
    false
}

/// The name the Windows service is registered under.
pub const SERVICE_NAME: &str = "lampodesk";

/// The name of the service's pipe, which is also its endpoint.
#[cfg_attr(not(windows), allow(dead_code))]
const SERVICE_PIPE: &str = r"\\.\pipe\lampodesk-agent";

#[cfg(unix)]
mod imp {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    use anyhow::{bail, Context};
    use tokio::net::{UnixListener, UnixStream};

    use super::*;

    /// The user this process runs as.
    fn me() -> u32 {
        // SAFETY: takes nothing and cannot fail.
        unsafe { libc::geteuid() }
    }

    /// Refuses a socket directory that somebody else owns or may write to. Whoever can put a
    /// socket of their own at the agent's path is taken for the agent by the controller, which
    /// then hands them the next access password. The usual place is inside the user's home and
    /// passes; this is for the places it can fall back to and the ones named on a command line.
    fn private_dir(endpoint: &Path) -> Result<()> {
        let dir = match endpoint.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let meta = std::fs::metadata(dir).with_context(|| format!("looking at {}", dir.display()))?;
        if meta.uid() != me() || meta.mode() & 0o022 != 0 {
            bail!("{} is not this user's alone (it must be owned by this user and writable by nobody else)", dir.display());
        }
        Ok(())
    }

    /// Binds the socket, replacing one a dead agent left behind and refusing to replace a live
    /// one: there is one agent per user.
    pub(super) async fn bind(endpoint: &Path) -> Result<UnixListener> {
        if let Some(dir) = endpoint.parent() {
            if !dir.exists() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
            }
        }
        private_dir(endpoint)?;
        if endpoint.exists() {
            if UnixStream::connect(endpoint).await.is_ok() {
                bail!("an agent is already running on {}", endpoint.display());
            }
            std::fs::remove_file(endpoint).with_context(|| format!("removing stale {}", endpoint.display()))?;
        }
        let listener = UnixListener::bind(endpoint).with_context(|| format!("binding {}", endpoint.display()))?;
        std::fs::set_permissions(endpoint, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restricting {}", endpoint.display()))?;
        Ok(listener)
    }

    /// Only Windows tells clients with administrator rights apart.
    pub(super) fn elevated() -> bool {
        false
    }

    /// Only Windows keeps sign-ins in sessions of their own.
    pub(super) fn session_id() -> Option<u32> {
        None
    }

    pub(super) struct Listener {
        listener: UnixListener,
    }

    pub(super) async fn listen(endpoint: &Path) -> Result<Listener> {
        let listener = bind(endpoint).await?;
        log::info!("control channel on {}", endpoint.display());
        Ok(Listener { listener })
    }

    impl Listener {
        pub(super) async fn serve(self, handler: Arc<dyn Handler>) -> Result<()> {
            let Listener { listener } = self;
            let owner = me();
            loop {
                // A failed accept is the system being short of something. That passes; ending
                // here would end the agent, and with it the sharing it runs.
                let stream = match listener.accept().await {
                    Ok((stream, _)) => stream,
                    Err(e) => {
                        log::warn!("could not accept a control connection: {e}");
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        continue;
                    }
                };
                // The file mode already keeps other users out; this also covers a socket that
                // was somehow made reachable to them.
                match stream.peer_cred() {
                    Ok(peer) if peer.uid() == owner => {}
                    Ok(peer) => {
                        log::warn!("refused a control connection from uid {}", peer.uid());
                        continue;
                    }
                    // Usually a client that hung up straight away, such as a second agent
                    // checking whether this one is alive.
                    Err(e) => {
                        log::debug!("dropped a control connection whose peer could not be identified: {e}");
                        continue;
                    }
                }
                tokio::spawn(crate::serve_connection(stream, handler.clone(), crate::Peer::default()));
            }
        }
    }

    pub(super) async fn connect(endpoint: &Path) -> Result<Client> {
        private_dir(endpoint)?;
        let stream = UnixStream::connect(endpoint)
            .await
            .with_context(|| format!("no agent is listening on {}", endpoint.display()))?;
        // Before anything is sent: a password may be the first thing this connection carries.
        let server = stream.peer_cred().with_context(|| format!("identifying the agent on {}", endpoint.display()))?;
        if server.uid() != me() {
            bail!("what listens on {} belongs to another user", endpoint.display());
        }
        Client::over(stream).await
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::time::Duration;

    use anyhow::{anyhow, bail, Context};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};
    use windows::core::{HSTRING, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, LocalFree, ERROR_PIPE_BUSY, ERROR_SUCCESS, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
        SDDL_REVISION_1, SE_KERNEL_OBJECT,
    };
    use windows::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, RevertToSelf, TokenIntegrityLevel, TokenSessionId,
        TokenUser,
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_INFORMATION_CLASS,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::System::Pipes::{GetNamedPipeClientSessionId, GetNamedPipeServerProcessId, ImpersonateNamedPipeClient};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken};

    use super::*;

    /// How long a client waits for a free pipe instance. The agent opens the next instance as
    /// soon as one is taken, so "busy" only lasts for the moment in between.
    const BUSY_RETRIES: u32 = 100;
    const BUSY_DELAY: Duration = Duration::from_millis(20);

    /// The name of the pipe behind `endpoint`:
    ///
    /// ```text
    /// \\.\pipe\lampodesk-agent-<user SID>-<16 hex digits>
    /// ```
    ///
    /// * The SID is that of the user running this process, so two users on one machine never
    ///   meet on the same pipe, even when both use the default endpoint.
    /// * The hex digits are the FNV-1a 64-bit hash of the endpoint path, made absolute, with `/`
    ///   turned into `\` and ASCII letters lower-cased. They tell apart agents started with
    ///   different `--endpoint` values (tests, mostly). The hash is spelled out here rather than
    ///   taken from the standard library because the agent and its controller may be built with
    ///   different compilers and must still agree on the name.
    ///
    /// The path is compared as text and nothing is created there, so both ends must spell it the
    /// same way: a short (8.3) and a long form of one directory give two different pipes.
    pub(super) fn pipe_name(endpoint: &Path) -> Result<String> {
        if is_service(endpoint) {
            return Ok(SERVICE_PIPE.to_string());
        }
        let absolute = std::path::absolute(endpoint).with_context(|| format!("resolving {}", endpoint.display()))?;
        let text = absolute.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for byte in text.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Ok(format!(r"\\.\pipe\lampodesk-agent-{}-{hash:016x}", current_user_sid()?))
    }

    /// Whether `endpoint` is the service's: the fixed pipe of [`service_endpoint`].
    fn is_service(endpoint: &Path) -> bool {
        endpoint.as_os_str().eq_ignore_ascii_case(SERVICE_PIPE)
    }

    /// SYSTEM, the account the service and its agent run as.
    const SYSTEM: &str = "S-1-5-18";

    /// Frees memory Windows allocated with `LocalAlloc` when dropped.
    struct Local(*mut c_void);

    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0)));
                }
            }
        }
    }

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn sid_to_string(sid: PSID) -> Result<String> {
        let mut text = PWSTR::null();
        unsafe { ConvertSidToStringSidW(sid, &mut text) }.context("ConvertSidToStringSidW")?;
        let _free = Local(text.0.cast());
        unsafe { text.to_string() }.context("the SID is not valid UTF-16")
    }

    /// One piece of what a token says about itself, in a buffer aligned for any of its structures.
    fn token_information(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Result<Vec<u64>> {
        let mut needed = 0u32;
        unsafe {
            // The first call only reports the size.
            let _ = GetTokenInformation(token, class, None, 0, &mut needed);
        }
        if needed == 0 {
            bail!("GetTokenInformation did not report a size");
        }
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        unsafe { GetTokenInformation(token, class, Some(buffer.as_mut_ptr().cast()), needed, &mut needed) }
            .context("GetTokenInformation")?;
        Ok(buffer)
    }

    /// The SID of the user a token belongs to.
    fn token_user_sid(token: HANDLE) -> Result<String> {
        let buffer = token_information(token, TokenUser)?;
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        sid_to_string(user.User.Sid)
    }

    /// The integrity level at which elevated programs run. User Interface Privilege Isolation
    /// keeps a program below it from sending input to their windows.
    const HIGH_INTEGRITY: u32 = 0x3000;

    /// Whether a token runs at high integrity or above: an elevated administrator, or a service.
    fn token_is_elevated(token: HANDLE) -> Result<bool> {
        let buffer = token_information(token, TokenIntegrityLevel)?;
        let label = unsafe { &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() };
        let sid = label.Label.Sid;
        // The level is the last sub-authority of the label's SID.
        let level = unsafe {
            let count = *GetSidSubAuthorityCount(sid);
            if count == 0 {
                bail!("the integrity label has no level");
            }
            *GetSidSubAuthority(sid, u32::from(count) - 1)
        };
        Ok(level >= HIGH_INTEGRITY)
    }

    fn process_token() -> Result<Handle> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.context("OpenProcessToken")?;
        Ok(Handle(token))
    }

    fn current_user_sid() -> Result<String> {
        token_user_sid(process_token()?.0)
    }

    /// Whether this process runs with administrator rights.
    pub(super) fn elevated() -> bool {
        match process_token().and_then(|token| token_is_elevated(token.0)) {
            Ok(elevated) => elevated,
            Err(e) => {
                log::warn!("could not tell whether this process is elevated; taking it as not: {e:#}");
                false
            }
        }
    }

    /// The Windows session this process runs in.
    pub(super) fn session_id() -> Option<u32> {
        let read = process_token().and_then(|token| token_information(token.0, TokenSessionId));
        match read {
            // A DWORD at the start of the buffer.
            Ok(buffer) => Some(unsafe { *buffer.as_ptr().cast::<u32>() }),
            Err(e) => {
                log::warn!("could not tell which Windows session this process runs in: {e:#}");
                None
            }
        }
    }

    /// The Windows session of the client on a connected pipe instance, as the kernel recorded
    /// it when the client opened the pipe.
    fn client_session(pipe: &NamedPipeServer) -> Option<u32> {
        let mut session = 0u32;
        match unsafe { GetNamedPipeClientSessionId(HANDLE(pipe.as_raw_handle()), &mut session) } {
            Ok(()) => Some(session),
            Err(e) => {
                log::warn!("could not tell which Windows session a control client runs in: {e}");
                None
            }
        }
    }

    /// The security descriptor of the agent's pipe: owned by this user, and nobody else may open
    /// it. `P` stops any access-control entry from being inherited on top of that.
    struct Security(Local);

    // The descriptor is immutable once built.
    unsafe impl Send for Security {}
    unsafe impl Sync for Security {}

    impl Security {
        fn for_user(sid: &str) -> Result<Self> {
            let sddl = HSTRING::from(format!("O:{sid}G:{sid}D:P(A;;GA;;;{sid})"));
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut descriptor, None)
            }
            .context("building the pipe's security descriptor")?;
            Ok(Self(Local(descriptor.0)))
        }

        /// The service's pipe: owned by SYSTEM, which with administrators has full control.
        /// Users signed in at this machine (interactive logons, `IU`) may read and write, and
        /// nothing more: not create an instance of their own (`FILE_CREATE_PIPE_INSTANCE`, part
        /// of `GENERIC_WRITE`), which would let them answer other users' controllers. That is
        /// why they open it with [`open_service_pipe`]. What each of them may ask is the agent's
        /// to decide, from who they are.
        fn for_service() -> Result<Self> {
            // 0x12018b: SYNCHRONIZE, READ_CONTROL, FILE_WRITE_ATTRIBUTES, FILE_READ_ATTRIBUTES,
            // FILE_READ_EA, FILE_WRITE_DATA, FILE_READ_DATA.
            let sddl = HSTRING::from("O:SYG:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x12018b;;;IU)");
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut descriptor, None)
            }
            .context("building the service pipe's security descriptor")?;
            Ok(Self(Local(descriptor.0)))
        }

        fn create(&self, name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
            let mut attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0 .0,
                bInheritHandle: false.into(),
            };
            let mut options = ServerOptions::new();
            // `first` makes the call fail if the name is already taken, by a running agent or by
            // anyone else. Remote clients are refused by the pipe itself.
            options.first_pipe_instance(first).reject_remote_clients(true);
            unsafe { options.create_with_security_attributes_raw(name, (&mut attributes as *mut SECURITY_ATTRIBUTES).cast()) }
        }
    }

    /// Who is on the other end of a connected pipe instance.
    ///
    /// The pipe's access control already admits this user only; like the peer-credential check
    /// on Unix, this covers a pipe that was somehow made reachable to someone else.
    ///
    /// A client has to connect with at least identification-level impersonation for this to
    /// work, which is what `open` below does. One that connects anonymously (the default in
    /// some libraries) cannot be identified and is dropped.
    ///
    /// Also says whether the client runs elevated, which an elevated agent needs to know: a
    /// program without administrator rights must not decide what it does with them.
    fn client_identity(pipe: &NamedPipeServer) -> Result<(String, bool)> {
        let handle = HANDLE(pipe.as_raw_handle());
        unsafe { ImpersonateNamedPipeClient(handle) }.context("ImpersonateNamedPipeClient")?;
        let identity = (|| {
            let mut token = HANDLE::default();
            unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token) }.context("OpenThreadToken")?;
            let token = Handle(token);
            Ok((token_user_sid(token.0)?, token_is_elevated(token.0)?))
        })();
        if unsafe { RevertToSelf() }.is_err() {
            // This thread would keep acting as the client. Nothing sensible can run after that.
            std::process::abort();
        }
        identity
    }

    /// Checks that the pipe a client just opened belongs to this user. Any local process can
    /// create a pipe with the agent's name before the agent starts; only this user (or an
    /// administrator) can create one that this user owns.
    fn check_server_is_ours(pipe: &NamedPipeClient, me: &str) -> Result<()> {
        let mut owner = PSID::default();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let status = unsafe {
            GetSecurityInfo(
                HANDLE(pipe.as_raw_handle()),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                None,
                None,
                Some(&mut descriptor),
            )
        };
        let _free = Local(descriptor.0);
        if status != ERROR_SUCCESS {
            bail!("reading the owner of the control pipe failed (error {})", status.0);
        }
        let owner = sid_to_string(owner)?;
        if owner != me {
            bail!("the control pipe belongs to {owner}, not to {me}; refusing to talk to it");
        }
        Ok(())
    }

    /// Opens the service's pipe asking only for what a user is granted on it: reading and
    /// writing data, not the creation of instances that `GENERIC_WRITE` would include. The
    /// agent identifies the caller from it, as with every other pipe.
    fn open_service_pipe() -> std::io::Result<NamedPipeClient> {
        use std::os::windows::io::RawHandle;
        use windows::Win32::Foundation::GENERIC_READ;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, FILE_WRITE_ATTRIBUTES,
            FILE_WRITE_DATA, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        };

        let name = HSTRING::from(SERVICE_PIPE);
        let handle = unsafe {
            CreateFileW(
                &name,
                GENERIC_READ.0 | FILE_WRITE_DATA.0 | FILE_WRITE_ATTRIBUTES.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(FILE_FLAG_OVERLAPPED.0 | SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0),
                None,
            )
        }
        .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xffff))?;
        // SAFETY: a pipe handle just opened for overlapped I/O, owned by nobody else.
        unsafe { NamedPipeClient::from_raw_handle(handle.0 as RawHandle) }
    }

    /// Opens the agent's pipe as a client and makes sure it really is this user's agent.
    pub(super) async fn open(endpoint: &Path) -> Result<NamedPipeClient> {
        let name = pipe_name(endpoint)?;
        let mut attempts = 0;
        let service = is_service(endpoint);
        let pipe = loop {
            let opened = if service { open_service_pipe() } else { ClientOptions::new().open(&name) };
            match opened {
                Ok(pipe) => break pipe,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) && attempts < BUSY_RETRIES => {
                    attempts += 1;
                    tokio::time::sleep(BUSY_DELAY).await;
                }
                Err(e) => {
                    return Err(anyhow!(e).context(format!("no agent is listening on {}", endpoint.display())));
                }
            }
        };
        // The service's pipe is SYSTEM's; any other agent's is this user's.
        let owner = if service { SYSTEM.to_string() } else { current_user_sid()? };
        check_server_is_ours(&pipe, &owner)?;
        Ok(pipe)
    }

    pub(super) struct Listener {
        name: String,
        /// Who may connect: this user only, or anyone the pipe lets in (the service's).
        me: Option<String>,
        security: Security,
        listening: NamedPipeServer,
    }

    pub(super) async fn listen(endpoint: &Path) -> Result<Listener> {
        let name = pipe_name(endpoint)?;
        let (me, security) = if is_service(endpoint) {
            (None, Security::for_service()?)
        } else {
            let me = current_user_sid()?;
            let security = Security::for_user(&me)?;
            (Some(me), security)
        };
        let listening = match security.create(&name, true) {
            Ok(pipe) => pipe,
            Err(e) => {
                // The name is taken. By an agent of ours, if its pipe passes the owner check.
                if open(endpoint).await.is_ok() {
                    bail!("an agent is already running on {}", endpoint.display());
                }
                return Err(anyhow!(e).context(format!("creating the control pipe for {}", endpoint.display())));
            }
        };
        log::info!("control channel on {name} (for {})", endpoint.display());
        Ok(Listener { name, me, security, listening })
    }

    impl Listener {
        pub(super) async fn serve(self, handler: Arc<dyn Handler>) -> Result<()> {
            let Listener { name, me, security, mut listening } = self;
            loop {
                listening.connect().await.context("accepting a control connection")?;
                // Open the next instance before serving this one, so the name never disappears.
                let next = security.create(&name, false).context("opening the next control pipe instance")?;
                let connected = std::mem::replace(&mut listening, next);
                let elevated = match client_identity(&connected) {
                    Ok((peer, elevated)) if me.as_ref().is_none_or(|me| *me == peer) => elevated,
                    Ok((peer, _)) => {
                        log::warn!("refused a control connection from {peer}");
                        continue;
                    }
                    // Usually a client that hung up straight away, such as a second agent
                    // checking whether this one is alive.
                    Err(e) => {
                        log::debug!("dropped a control connection whose peer could not be identified: {e:#}");
                        continue;
                    }
                };
                let session = client_session(&connected);
                tokio::spawn(crate::serve_connection(connected, handler.clone(), crate::Peer { elevated, session }));
            }
        }
    }

    pub(super) async fn connect(endpoint: &Path) -> Result<Client> {
        Client::over(open(endpoint).await?).await
    }

    pub(super) async fn agent_process_id(endpoint: &Path) -> Result<u32> {
        let pipe = open(endpoint).await?;
        let mut id = 0u32;
        unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut id) }
            .context("GetNamedPipeServerProcessId")?;
        Ok(id)
    }

    /// The pipe's access control as SDDL text, for the tests.
    #[cfg(test)]
    pub(super) fn describe_access(pipe: &NamedPipeClient) -> Result<(String, String)> {
        use windows::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;
        use windows::Win32::Security::DACL_SECURITY_INFORMATION;

        let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let status = unsafe {
            GetSecurityInfo(HANDLE(pipe.as_raw_handle()), SE_KERNEL_OBJECT, info, None, None, None, None, Some(&mut descriptor))
        };
        let _free = Local(descriptor.0);
        if status != ERROR_SUCCESS {
            bail!("GetSecurityInfo failed (error {})", status.0);
        }
        let mut text = PWSTR::null();
        unsafe { ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor, SDDL_REVISION_1, info, &mut text, None) }
            .context("ConvertSecurityDescriptorToStringSecurityDescriptorW")?;
        let _free_text = Local(text.0.cast());
        Ok((unsafe { text.to_string() }?, current_user_sid()?))
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use anyhow::bail;

    use super::*;

    pub(super) fn elevated() -> bool {
        false
    }

    pub(super) fn session_id() -> Option<u32> {
        None
    }

    pub(super) struct Listener;

    pub(super) async fn listen(_endpoint: &Path) -> Result<Listener> {
        bail!("the control channel is not implemented on this platform")
    }

    impl Listener {
        pub(super) async fn serve(self, _handler: Arc<dyn Handler>) -> Result<()> {
            bail!("the control channel is not implemented on this platform")
        }
    }

    pub(super) async fn connect(_endpoint: &Path) -> Result<Client> {
        bail!("the control channel is not implemented on this platform")
    }
}

/// Whether this process runs with administrator rights: on Windows, elevated (high integrity
/// or above). Always false elsewhere.
pub fn elevated() -> bool {
    imp::elevated()
}

/// The Windows session this process runs in. `None` on other systems.
pub fn session_id() -> Option<u32> {
    imp::session_id()
}

/// The agent's end of the control channel, taken but not yet served.
pub struct Listener(imp::Listener);

/// Takes `endpoint` for this agent. Fails straight away if another agent already owns it, so
/// that a second agent finds out before it does anything else, such as registering this
/// machine with the signaling server under the first one's ID.
pub async fn listen(endpoint: &Path) -> Result<Listener> {
    imp::listen(endpoint).await.map(Listener)
}

impl Listener {
    /// Serves controllers until it fails.
    pub async fn serve(self, handler: Arc<dyn Handler>) -> Result<()> {
        self.0.serve(handler).await
    }
}

/// Listens on `endpoint` and serves controllers until it fails. Returns an error straight away
/// if another agent already owns the endpoint.
pub async fn serve(endpoint: &Path, handler: Arc<dyn Handler>) -> Result<()> {
    listen(endpoint).await?.serve(handler).await
}

/// Connects to the agent listening on `endpoint`.
pub async fn connect(endpoint: &Path) -> Result<Client> {
    imp::connect(endpoint).await
}

/// Open only the verified, SYSTEM-owned pipe. Keep any bytes following the reply.
#[cfg(windows)]
pub async fn open_viewer() -> Result<(serde_json::Value, tokio::io::BufReader<tokio::net::windows::named_pipe::NamedPipeClient>)> {
    let stream = imp::open(&service_endpoint()).await?;
    viewer_handshake(stream).await
}

#[cfg(any(windows, test))]
async fn viewer_handshake<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    stream: S,
) -> Result<(serde_json::Value, tokio::io::BufReader<S>)> {
    use crate::{Request, ServerLine, PROTOCOL};
    use tokio::io::AsyncWriteExt;
    let mut pipe = tokio::io::BufReader::new(stream);
    for (id, req) in [(1, Request::Hello { protocol: PROTOCOL }), (2, Request::OpenViewer)] {
        let mut line = crate::encode_request(id, &req);
        line.push('\n');
        pipe.write_all(line.as_bytes()).await?;
        let reply = crate::server::read_line(&mut pipe).await?
            .ok_or_else(|| anyhow::anyhow!("the service closed the viewer connection"))?;
        let ServerLine::Response { id: received, result } = crate::decode_server_line(&reply) else {
            anyhow::bail!("invalid service response");
        };
        anyhow::ensure!(received == id, "unexpected service reply");
        let value = result?;
        if id == 2 {
            return Ok((value, pipe));
        }
        let hello: crate::HelloReply = serde_json::from_value(value)?;
        anyhow::ensure!(hello.mode == crate::Mode::Service && hello.protocol == PROTOCOL, "expected the Windows service");
    }
    unreachable!()
}

/// The process ID of this user's agent listening on `endpoint`. Windows only: it is how an
/// agent takes over from one too old to be asked to stop.
pub async fn agent_process_id(endpoint: &Path) -> Result<u32> {
    #[cfg(windows)]
    return imp::agent_process_id(endpoint).await;
    #[cfg(not(windows))]
    {
        let _ = endpoint;
        anyhow::bail!("only Windows tells which process serves the control channel")
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use std::time::Duration;

    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::broadcast;

    use super::*;
    use crate::wire::*;

    struct Echo {
        events: broadcast::Sender<Event>,
    }

    #[async_trait::async_trait]
    impl Handler for Echo {
        fn hello(&self) -> HelloReply {
            HelloReply { protocol: PROTOCOL, agent_version: "test".into(), mode: Mode::User }
        }

        async fn handle(&self, request: Request) -> Result<Value, ControlError> {
            match request {
                Request::SetSharing { on } => {
                    let state = if on { AgentState::Waiting } else { AgentState::Off };
                    let _ = self.events.send(Event::State { state, device_id: "123456789".into(), detail: None });
                    Ok(json!({}))
                }
                Request::GetSettings => Err(ControlError::new(ControlError::NOT_IMPLEMENTED, "later")),
                _ => Ok(json!({})),
            }
        }

        fn events(&self) -> broadcast::Receiver<Event> {
            self.events.subscribe()
        }
    }

    fn echo() -> Arc<dyn Handler> {
        Arc::new(Echo { events: broadcast::channel(16).0 })
    }

    #[tokio::test]
    async fn dedicated_viewer_pipe_preserves_the_first_message_and_closes() {
        struct Broker;
        #[async_trait::async_trait]
        impl Handler for Broker {
            fn hello(&self) -> HelloReply {
                HelloReply {protocol: PROTOCOL, agent_version: "test".into(), mode: Mode::Service}
            }
            fn events(&self) -> broadcast::Receiver<Event> { unreachable!() }
            async fn handle(&self, _: Request) -> Result<Value,ControlError> { unreachable!() }
            async fn open_viewer(&self) -> Result<crate::ViewerChannel,ControlError> {
                let (to_agent,mut input) = tokio::sync::mpsc::channel::<String>(2);
                let (output,from_agent) = tokio::sync::mpsc::channel(2);
                output.send("first".into()).await.unwrap();
                tokio::spawn(async move {
                    while let Some(line)=input.recv().await {
                        if output.send(line.trim().to_string()).await.is_err(){break;}
                    }
                });
                Ok(crate::ViewerChannel {setup:json!({"route":1}),to_agent,from_agent})
            }
        }
        let (client,server)=tokio::io::duplex(4096);
        let task=tokio::spawn(crate::serve_connection(server,Arc::new(Broker),crate::Peer::default()));
        let (setup,mut pipe)=viewer_handshake(client).await.unwrap();
        assert_eq!(setup["route"],1);
        let mut line=String::new();
        pipe.read_line(&mut line).await.unwrap();
        assert_eq!(line,"first\n");
        pipe.write_all(b"test\n").await.unwrap();
        line.clear();
        pipe.read_line(&mut line).await.unwrap();
        assert_eq!(line,"test\n");
        drop(pipe);
        tokio::time::timeout(Duration::from_secs(2),task).await.unwrap().unwrap();
    }

    fn endpoint(tag: &str) -> PathBuf {
        // Socket paths are limited to about a hundred bytes; keep this one short.
        std::env::temp_dir().join(format!("ldk-{tag}-{}", std::process::id())).join("a.sock")
    }

    /// Removes what a test left on disk. A pipe leaves nothing.
    fn clean(path: &Path) {
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// True once an agent can be reached on `path`.
    async fn listening(path: &Path) -> bool {
        #[cfg(unix)]
        return path.exists();
        #[cfg(windows)]
        return imp::open(path).await.is_ok();
    }

    async fn start(tag: &str) -> (PathBuf, tokio::task::JoinHandle<Result<()>>) {
        let path = endpoint(tag);
        clean(&path);
        let serving = path.clone();
        let agent = tokio::spawn(async move { serve(&serving, echo()).await });
        for _ in 0..200 {
            if listening(&path).await {
                return (path, agent);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the agent did not start listening");
    }

    #[tokio::test]
    async fn requests_replies_and_events_flow_over_the_channel() {
        let (path, _agent) = start("flow").await;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }

        let client = connect(&path).await.unwrap();
        assert_eq!(client.agent.agent_version, "test");
        let mut events = client.subscribe().await.unwrap().expect("the first subscription gets the stream");
        client.set_sharing(true).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap();
        assert_eq!(event, Event::State { state: AgentState::Waiting, device_id: "123456789".into(), detail: None });

        // An error from the agent arrives as an error, not as a broken connection.
        assert_eq!(client.settings().await.unwrap_err().code, ControlError::NOT_IMPLEMENTED);
        assert!(client.status().await.is_err(), "an empty reply is not a status");
        client.set_sharing(false).await.unwrap();
        clean(&path);
    }

    /// The Windows counterpart of the socket's file mode: the pipe is owned by this user and its
    /// access list names this user and nobody else.
    #[cfg(windows)]
    #[tokio::test]
    async fn the_pipe_admits_only_this_user() {
        let (path, _agent) = start("acl").await;
        let pipe = imp::open(&path).await.unwrap();
        let (sddl, me) = imp::describe_access(&pipe).unwrap();
        assert!(sddl.starts_with(&format!("O:{me}")), "{sddl}");
        let dacl = sddl.split("D:").nth(1).expect("the descriptor has an access list");
        assert!(dacl.starts_with('P'), "inheritance must be blocked: {sddl}");
        assert_eq!(dacl.matches("(A;").count(), 1, "exactly one allow entry: {sddl}");
        assert_eq!(dacl.matches("(D;").count(), 0, "{sddl}");
        assert!(dacl.contains(&format!(";;;{me})")), "the entry must be for this user: {sddl}");

        // Two endpoints never share a pipe, and the name is tied to this user.
        let name = imp::pipe_name(&path).unwrap();
        assert!(name.starts_with(&format!(r"\\.\pipe\lampodesk-agent-{me}-")), "{name}");
        assert_ne!(name, imp::pipe_name(&endpoint("other")).unwrap());
        assert_eq!(name, imp::pipe_name(Path::new(&path.to_string_lossy().to_uppercase().replace('\\', "/"))).unwrap());
    }

    /// The service's endpoint is its pipe, whoever asks: every user's controller finds it there.
    #[cfg(windows)]
    #[test]
    fn the_service_endpoint_is_one_pipe_for_everyone() {
        let name = imp::pipe_name(&service_endpoint()).unwrap();
        assert_eq!(name, r"\\.\pipe\lampodesk-agent");
        assert_eq!(imp::pipe_name(Path::new(r"\\.\PIPE\Lampodesk-Agent")).unwrap(), name);
    }

    /// A user cannot stand in for the service: its pipe has SYSTEM as the owner, which a
    /// process of a user without administrator rights cannot set.
    #[cfg(windows)]
    #[tokio::test]
    async fn only_system_can_listen_on_the_service_pipe() {
        if elevated() {
            return;
        }
        assert!(listen(&service_endpoint()).await.is_err());
    }

    /// Remembers who the last client it was asked about was, and refuses
    /// `set_sharing` from one that is not.
    struct Gatekeeper {
        events: broadcast::Sender<Event>,
        seen: std::sync::Mutex<Option<crate::Peer>>,
    }

    #[async_trait::async_trait]
    impl Handler for Gatekeeper {
        fn hello(&self) -> HelloReply {
            HelloReply { protocol: PROTOCOL, agent_version: "test".into(), mode: Mode::User }
        }

        fn admit(&self, request: &Request, peer: crate::Peer) -> Result<(), ControlError> {
            *self.seen.lock().unwrap() = Some(peer);
            match request {
                Request::SetSharing { .. } if !peer.elevated => Err(ControlError::new(ControlError::NEEDS_ELEVATION, "no")),
                _ => Ok(()),
            }
        }

        async fn handle(&self, _request: Request) -> Result<Value, ControlError> {
            Ok(json!({}))
        }

        fn events(&self) -> broadcast::Receiver<Event> {
            self.events.subscribe()
        }
    }

    #[tokio::test]
    async fn the_agent_is_told_whether_a_client_runs_elevated_and_where_and_may_refuse_it() {
        let path = endpoint("peer");
        clean(&path);
        let gate = Arc::new(Gatekeeper { events: broadcast::channel(4).0, seen: Default::default() });
        // Taken before it is served: a second agent is refused from that moment on.
        let listener = listen(&path).await.unwrap();
        let refused = listen(&path).await.err().expect("the endpoint is taken");
        assert!(refused.to_string().contains("already running"), "{refused:#}");
        let handler: Arc<dyn Handler> = gate.clone();
        let _agent = tokio::spawn(listener.serve(handler));

        let client = connect(&path).await.unwrap();
        client.request(Request::Status).await.unwrap();
        // This test runs as whatever it was started as, in the session it was started in; the
        // agent must see the same.
        let seen = gate.seen.lock().unwrap().expect("the agent was asked");
        assert_eq!(seen.elevated, elevated());
        assert_eq!(seen.session, session_id());
        assert_eq!(session_id().is_some(), cfg!(windows));
        let asked = client.set_sharing(true).await;
        if elevated() {
            asked.unwrap();
        } else {
            assert_eq!(asked.unwrap_err().code, ControlError::NEEDS_ELEVATION);
        }
        clean(&path);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_directory_others_can_write_to_is_refused_by_both_ends() {
        use std::os::unix::fs::PermissionsExt;
        let path = endpoint("open");
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        // Anybody could put a socket of their own at the agent's path here.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let refused = serve(&path, echo()).await.unwrap_err();
        assert!(format!("{refused:#}").contains("not this user's alone"), "{refused:#}");
        assert!(connect(&path).await.is_err(), "and the controller does not look for an agent there");

        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let server = tokio::spawn({
            let path = path.clone();
            async move { serve(&path, echo()).await }
        });
        for _ in 0..100 {
            if connect(&path).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(connect(&path).await.is_ok(), "the same place, once it is private, is fine");
        server.abort();
        clean(&path);
    }

    #[tokio::test]
    async fn a_second_agent_is_refused_and_a_dead_one_is_replaced() {
        let (path, agent) = start("single").await;
        let error = serve(&path, echo()).await.unwrap_err();
        assert!(error.to_string().contains("already running"), "{error}");

        // What a dead agent leaves behind: on Unix a socket file nobody listens on, on Windows
        // nothing at all, because a pipe goes away with the process that served it.
        #[cfg(unix)]
        let stale = {
            let stale = endpoint("stale");
            clean(&stale);
            std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
            drop(std::os::unix::net::UnixListener::bind(&stale).unwrap());
            assert!(stale.exists());
            stale
        };
        #[cfg(windows)]
        let stale = {
            agent.abort();
            let _ = agent.await;
            path.clone()
        };
        #[cfg(unix)]
        let _ = &agent;

        let serving = stale.clone();
        tokio::spawn(async move { serve(&serving, echo()).await });
        let mut connected = None;
        for _ in 0..200 {
            if let Ok(client) = connect(&stale).await {
                connected = Some(client);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(connected.is_some(), "the dead agent's endpoint was not taken over");
        clean(&path);
        clean(&stale);
    }

    /// Talks to the agent in raw lines, the way a broken or hostile local client would.
    async fn raw(path: &Path, lines: &[&str]) -> Vec<Value> {
        #[cfg(unix)]
        let stream = tokio::net::UnixStream::connect(path).await.unwrap();
        #[cfg(windows)]
        let stream = imp::open(path).await.unwrap();
        let (read, mut write) = tokio::io::split(stream);
        for line in lines {
            write.write_all(line.as_bytes()).await.unwrap();
            write.write_all(b"\n").await.unwrap();
        }
        // A socket can be closed for writing while it is still read; the agent then sees the end
        // of the requests and hangs up. A pipe has no such half-close, so there the replies are
        // collected until the agent has been quiet for a moment.
        write.shutdown().await.unwrap();
        let quiet = if cfg!(unix) { Duration::from_secs(2) } else { Duration::from_millis(500) };
        let mut replies = Vec::new();
        let mut reader = BufReader::new(read).lines();
        while let Ok(Ok(Some(line))) = tokio::time::timeout(quiet, reader.next_line()).await {
            replies.push(serde_json::from_str(&line).unwrap());
        }
        replies
    }

    #[tokio::test]
    async fn protocol_violations_are_answered_not_obeyed() {
        let (path, _agent) = start("raw").await;

        // Nothing works before hello.
        let replies = raw(&path, &[r#"{"id":1,"req":"set_sharing","on":true}"#]).await;
        assert_eq!(replies[0]["err"]["code"], ControlError::BAD_REQUEST);

        // A different protocol version ends the connection; the request after it is not served.
        let replies = raw(&path, &[r#"{"id":1,"req":"hello","protocol":99}"#, r#"{"id":2,"req":"status"}"#]).await;
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["err"]["code"], ControlError::UNSUPPORTED_PROTOCOL);

        // Junk and unknown requests get an error each and the connection carries on.
        let replies = raw(
            &path,
            &[r#"{"id":1,"req":"hello","protocol":1}"#, "junk", r#"{"id":3,"req":"teleport"}"#, r#"{"id":4,"req":"status"}"#],
        )
        .await;
        assert_eq!(replies.len(), 4);
        assert_eq!(replies[0]["ok"]["protocol"], 1);
        assert_eq!(replies[1]["err"]["code"], ControlError::BAD_REQUEST);
        assert_eq!(replies[2]["err"]["code"], ControlError::UNKNOWN_REQUEST);
        assert!(replies[3].get("ok").is_some());

        // An over-long line is refused and the connection closed, instead of being buffered.
        let long = format!(r#"{{"id":5,"req":"status","pad":"{}"}}"#, "x".repeat(MAX_LINE_BYTES));
        let replies = raw(&path, &[r#"{"id":1,"req":"hello","protocol":1}"#, &long, r#"{"id":6,"req":"status"}"#]).await;
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[1]["err"]["code"], ControlError::BAD_REQUEST);
        clean(&path);
    }
}
