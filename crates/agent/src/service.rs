//! The agent as a Windows service, so that the lock screen, sign-in and UAC prompts can be shown
//! and typed on (docs/windows-service-design.md).
//!
//! `lampodesk-agent service install` (as administrator) puts this program where only
//! administrators can change it, makes the service's folders, moves this PC's identity there
//! and registers the service to start with Windows. `service uninstall` undoes that and hands
//! the identity back.
//!
//! The service itself (`service run`, started by the service control manager) runs in session 0,
//! which has no screen. It starts `lampodesk-agent run --service` as SYSTEM in the session at the
//! physical console and keeps one there: again when it ends, and anew when the console passes to
//! another session. As SYSTEM, that agent's capture and input follow the input desktop wherever
//! it goes (the host's `desktop` module). It listens on the service's control pipe, which every
//! user signed in at this machine may talk to.
//!
//! Not yet the design's split: the whole agent, network and all, runs as SYSTEM.

use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE, ERROR_SUCCESS, HANDLE, HLOCAL,
    NO_ERROR, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    DuplicateTokenEx, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, SecurityImpersonation,
    SetTokenInformation, TokenPrimary, TokenSessionId, ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_ALL_ACCESS,
};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceW,
    StartServiceCtrlDispatcherW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
    SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL,
    SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, ENUM_SERVICE_TYPE,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, SetEvent, TerminateProcess,
    WaitForMultipleObjects, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION,
    STARTUPINFOW,
};

/// The name the service is registered under.
pub const NAME: &str = lampodesk_control::SERVICE_NAME;
const DISPLAY_NAME: &str = "lampodesk";
const DESCRIPTION: &str = "Shares this PC's screen with lampodesk viewers, the lock screen and sign-in included.";

/// The program's name in the folder it is installed to.
const PROGRAM: &str = "lampodesk-agent.exe";

/// The machine's folder for lampodesk: `%ProgramData%\lampodesk`. Administrators and SYSTEM may
/// change it; users may read it, which is what its `logs` are for.
fn machine_dir() -> PathBuf {
    std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\ProgramData")).join("lampodesk")
}

/// Where the service keeps this PC's identity, password and connection log. Only SYSTEM and
/// administrators may read it.
pub fn data_dir() -> PathBuf {
    machine_dir().join("service")
}

/// The service agent's configuration.
pub fn config_path() -> PathBuf {
    data_dir().join("config.toml")
}

/// Where the service and its agent keep their logs and records. They hold no secrets, and every
/// user may read them.
pub fn log_dir() -> PathBuf {
    machine_dir().join("logs")
}

/// Where this program is put to run as the service: a folder only administrators may change.
/// A program SYSTEM runs from anywhere else could be swapped by whoever may write there.
fn program_dir() -> PathBuf {
    std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files")).join("lampodesk")
}

/// The machine's folder: SYSTEM and administrators own and change it, users read it.
const MACHINE_DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";
/// The service's own folder: SYSTEM and administrators only.
const DATA_DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

// ---------------------------------------------------------------------------------------------
// Whether it is there

/// What the service control manager says about the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    NotInstalled,
    Running,
    /// Installed and not running: stopped, starting or stopping.
    Stopped,
}

/// Asks the service control manager, which any user may.
pub fn state() -> State {
    let Ok(manager) = Scm::open(SC_MANAGER_CONNECT) else { return State::NotInstalled };
    let Ok(service) = manager.service(SERVICE_QUERY_STATUS) else { return State::NotInstalled };
    match service.status() {
        Ok(status) if status.dwCurrentState == SERVICE_RUNNING => State::Running,
        _ => State::Stopped,
    }
}

pub fn installed() -> bool {
    state() != State::NotInstalled
}

// ---------------------------------------------------------------------------------------------
// Install and uninstall

/// Installs the service, or brings an installed one up to this program. `from` is the
/// configuration this PC's identity is taken from when the service has none yet: that of the
/// user whose agent shared this PC until now.
pub fn install(from: Option<&Path>) -> Result<()> {
    if !lampodesk_control::elevated() {
        bail!("installing the service takes administrator rights; run this from a prompt opened as administrator");
    }
    let manager = Scm::open(SC_MANAGER_ALL_ACCESS).context("opening the service control manager")?;
    let existing = manager.service(SERVICE_ALL_ACCESS).ok();

    // Its program is replaced while it does not run.
    if let Some(service) = &existing {
        service.stop().context("stopping the installed service")?;
    } else {
        // Left by somebody else, or by an install that did not finish: only what is made here
        // is trusted. Any user may make folders in ProgramData.
        let machine = machine_dir();
        if machine.exists() {
            std::fs::remove_dir_all(&machine).with_context(|| format!("removing {} left from before", machine.display()))?;
        }
    }
    secure_dir(&machine_dir(), MACHINE_DIR_SDDL)?;
    secure_dir(&log_dir(), MACHINE_DIR_SDDL)?;
    secure_dir(&data_dir(), DATA_DIR_SDDL)?;

    let program = program_dir().join(PROGRAM);
    let me = std::env::current_exe().context("finding this program")?;
    if !same_file(&me, &program) {
        std::fs::create_dir_all(program_dir()).with_context(|| format!("creating {}", program_dir().display()))?;
        std::fs::copy(&me, &program).with_context(|| format!("copying this program to {}", program.display()))?;
    }

    // This PC's identity moves to the service. With none to move, the service's agent makes or
    // receives one on its first start, as any agent does.
    let config = config_path();
    if !config.exists() {
        match from {
            Some(from) if from.exists() => {
                std::fs::copy(from, &config).with_context(|| format!("copying {} to the service", from.display()))?;
                println!("This PC's ID and password now belong to the service (from {}).", from.display());
            }
            _ => println!("There was no configuration to take over; the service starts with a new one."),
        }
    }

    let command = format!("\"{}\" service run", program.display());
    let service = match existing {
        Some(service) => {
            service.reconfigure(&command)?;
            service
        }
        None => manager.create(&command)?,
    };
    service.describe()?;
    service.start_and_wait().context("starting the service")?;
    println!("The lampodesk service is installed and running ({}).", program.display());
    Ok(())
}

/// Removes the service. Its configuration is handed back to `to`, the configuration of the user
/// whose agent shares this PC from now on, so that the PC keeps its ID.
pub fn uninstall(to: Option<&Path>) -> Result<()> {
    if !lampodesk_control::elevated() {
        bail!("removing the service takes administrator rights; run this from a prompt opened as administrator");
    }
    let manager = Scm::open(SC_MANAGER_ALL_ACCESS).context("opening the service control manager")?;
    match manager.service(SERVICE_ALL_ACCESS) {
        Ok(service) => {
            service.stop().context("stopping the service")?;
            service.delete().context("removing the service")?;
        }
        Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => println!("The service was not installed."),
        Err(e) => return Err(e).context("opening the service"),
    }

    let config = config_path();
    if let (Some(to), true) = (to, config.exists()) {
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        std::fs::copy(&config, to).with_context(|| format!("handing the configuration back to {}", to.display()))?;
        println!("This PC's ID and password are back in {}.", to.display());
    }
    // It holds the password and the key of this PC's ID.
    let data = data_dir();
    if data.exists() {
        std::fs::remove_dir_all(&data).with_context(|| format!("removing {}", data.display()))?;
    }
    let program = program_dir().join(PROGRAM);
    if program.exists() && !same_file(&std::env::current_exe().unwrap_or_default(), &program) {
        std::fs::remove_file(&program).with_context(|| format!("removing {}", program.display()))?;
        let _ = std::fs::remove_dir(program_dir());
    }
    println!("The lampodesk service is removed. Its logs stay in {}.", log_dir().display());
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Makes `dir` if needed and gives it `sddl`, owner included: a folder a user made beforehand
/// would otherwise stay theirs to change.
fn secure_dir(dir: &Path, sddl: &str) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from(sddl), SDDL_REVISION_1, &mut descriptor, None) }
        .context("building a folder's access control")?;
    let _free = LocalDescriptor(descriptor);
    let mut owner = PSID::default();
    let mut owner_defaulted = false.into();
    unsafe { GetSecurityDescriptorOwner(descriptor, &mut owner, &mut owner_defaulted) }.context("reading the owner")?;
    let mut present = false.into();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut dacl_defaulted = false.into();
    unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut dacl_defaulted) }.context("reading the access list")?;
    let status = unsafe {
        SetNamedSecurityInfoW(
            &HSTRING::from(dir.as_os_str()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            Some(owner),
            None,
            Some(dacl),
            None,
        )
    };
    if status != ERROR_SUCCESS {
        bail!("setting who may use {} failed (error {})", dir.display(), status.0);
    }
    Ok(())
}

struct LocalDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for LocalDescriptor {
    fn drop(&mut self) {
        let _ = unsafe { LocalFree(Some(HLOCAL(self.0 .0))) };
    }
}

/// The service control manager.
struct Scm(SC_HANDLE);

impl Scm {
    fn open(access: u32) -> windows::core::Result<Self> {
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }.map(Self)
    }

    fn service(&self, access: u32) -> windows::core::Result<Service> {
        unsafe { OpenServiceW(self.0, &HSTRING::from(NAME), access) }.map(Service)
    }

    fn create(&self, command: &str) -> Result<Service> {
        unsafe {
            CreateServiceW(
                self.0,
                &HSTRING::from(NAME),
                &HSTRING::from(DISPLAY_NAME),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                &HSTRING::from(command),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                // LocalSystem.
                PCWSTR::null(),
                PCWSTR::null(),
            )
        }
        .map(Service)
        .context("registering the service")
    }
}

impl Drop for Scm {
    fn drop(&mut self) {
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

struct Service(SC_HANDLE);

impl Service {
    fn status(&self) -> windows::core::Result<SERVICE_STATUS> {
        let mut status = SERVICE_STATUS::default();
        unsafe { QueryServiceStatus(self.0, &mut status) }.map(|()| status)
    }

    fn reconfigure(&self, command: &str) -> Result<()> {
        unsafe {
            ChangeServiceConfigW(
                self.0,
                ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                SERVICE_AUTO_START,
                windows::Win32::System::Services::SERVICE_ERROR(SERVICE_NO_CHANGE),
                &HSTRING::from(command),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
                &HSTRING::from(DISPLAY_NAME),
            )
        }
        .context("updating the service")
    }

    /// Its description, and what the service control manager does when it ends unasked: start
    /// it again after 5 s, 10 s, then a minute, counting afresh after a day.
    fn describe(&self) -> Result<()> {
        let mut description = wide(DESCRIPTION);
        let info = SERVICE_DESCRIPTIONW { lpDescription: PWSTR(description.as_mut_ptr()) };
        unsafe { ChangeServiceConfig2W(self.0, SERVICE_CONFIG_DESCRIPTION, Some((&info as *const SERVICE_DESCRIPTIONW).cast())) }
            .context("describing the service")?;
        let mut actions = [
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5_000 },
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 10_000 },
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 60_000 },
        ];
        let failure = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 24 * 60 * 60,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        unsafe {
            ChangeServiceConfig2W(self.0, SERVICE_CONFIG_FAILURE_ACTIONS, Some((&failure as *const SERVICE_FAILURE_ACTIONSW).cast()))
        }
        .context("setting how the service recovers")
    }

    fn start_and_wait(&self) -> Result<()> {
        unsafe { StartServiceW(self.0, None) }?;
        self.wait_for(SERVICE_RUNNING, Duration::from_secs(20))
    }

    /// Stops it if it runs and waits until it has.
    fn stop(&self) -> Result<()> {
        let mut status = SERVICE_STATUS::default();
        match unsafe { ControlService(self.0, SERVICE_CONTROL_STOP, &mut status) } {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        self.wait_for(SERVICE_STOPPED, Duration::from_secs(40))
    }

    fn delete(&self) -> Result<()> {
        unsafe { DeleteService(self.0) }.map_err(Into::into)
    }

    fn wait_for(&self, wanted: SERVICE_STATUS_CURRENT_STATE, limit: Duration) -> Result<()> {
        let started = Instant::now();
        loop {
            let state = self.status()?.dwCurrentState;
            if state == wanted {
                return Ok(());
            }
            if started.elapsed() > limit {
                bail!("the service did not get there within {} s (state {})", limit.as_secs(), state.0);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

// ---------------------------------------------------------------------------------------------
// Running as the service

static STATUS: OnceLock<StatusHandle> = OnceLock::new();
static STOP: OnceLock<EventHandle> = OnceLock::new();

struct StatusHandle(SERVICE_STATUS_HANDLE);
// SAFETY: a service status handle is a plain value Windows lets any thread use.
unsafe impl Send for StatusHandle {}
unsafe impl Sync for StatusHandle {}

struct EventHandle(HANDLE);
// SAFETY: an event handle may be waited on and set from any thread.
unsafe impl Send for EventHandle {}
unsafe impl Sync for EventHandle {}

/// Runs as the service. Only the service control manager starts it this way; started otherwise
/// it fails at once.
pub fn run() -> Result<()> {
    let mut name = wide(NAME);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // Returns once the service has stopped.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }.context("this is run by the service control manager only")
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let name = wide(NAME);
    let Ok(handle) = (unsafe { RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(control), None) }) else {
        log::error!("could not register with the service control manager");
        return;
    };
    let _ = STATUS.set(StatusHandle(handle));
    let stop = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
        Ok(event) => event,
        Err(e) => {
            log::error!("could not make the stop event: {e}");
            report(SERVICE_STOPPED, 1);
            return;
        }
    };
    let _ = STOP.set(EventHandle(stop));
    report(SERVICE_RUNNING, 0);
    let result = keep_an_agent(stop);
    if let Err(e) = &result {
        log::error!("the service stops: {e:#}");
    }
    report(SERVICE_STOPPED, if result.is_ok() { 0 } else { 1 });
}

unsafe extern "system" fn control(code: u32, _kind: u32, _data: *mut core::ffi::c_void, _context: *mut core::ffi::c_void) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report(SERVICE_STOP_PENDING, 0);
            if let Some(stop) = STOP.get() {
                let _ = unsafe { SetEvent(stop.0) };
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        // ERROR_CALL_NOT_IMPLEMENTED
        _ => 120,
    }
}

fn report(state: SERVICE_STATUS_CURRENT_STATE, exit_code: u32) {
    let Some(handle) = STATUS.get() else { return };
    let accepted = if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if state == SERVICE_STOP_PENDING || state == SERVICE_START_PENDING { 30_000 } else { 0 },
    };
    let _ = unsafe { SetServiceStatus(handle.0, &status) };
}

/// No session is at the console, as for a moment while it passes from one to another.
const NO_SESSION: u32 = 0xFFFF_FFFF;

/// How long an agent that ended is left before another is started, so that one that cannot run
/// does not take the machine with it.
const RESTART_DELAY: Duration = Duration::from_secs(5);

fn keep_an_agent(stop: HANDLE) -> Result<()> {
    log::info!("the service runs; its agent uses {}", config_path().display());
    loop {
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if session == NO_SESSION {
            if wait_for_stop(stop, Duration::from_secs(1)) {
                return Ok(());
            }
            continue;
        }
        let started = Instant::now();
        let agent = match Agent::start(session) {
            Ok(agent) => agent,
            Err(e) => {
                log::error!("could not start an agent in session {session}: {e:#}");
                if wait_for_stop(stop, RESTART_DELAY) {
                    return Ok(());
                }
                continue;
            }
        };
        log::info!("started an agent as SYSTEM in console session {session} (process {})", agent.id);
        loop {
            let handles = [stop, agent.process];
            match unsafe { WaitForMultipleObjects(&handles, false, 1000) } {
                WAIT_OBJECT_0 => {
                    agent.stop();
                    return Ok(());
                }
                w if w.0 == WAIT_OBJECT_0.0 + 1 => {
                    log::warn!("the agent in session {session} ended after {} s", started.elapsed().as_secs());
                    if wait_for_stop(stop, RESTART_DELAY) {
                        return Ok(());
                    }
                    break;
                }
                WAIT_TIMEOUT => {
                    let now = unsafe { WTSGetActiveConsoleSessionId() };
                    if now != session && now != NO_SESSION {
                        log::info!("the console passed from session {session} to {now}");
                        agent.stop();
                        break;
                    }
                }
                other => bail!("waiting for the agent failed ({:#x})", other.0),
            }
        }
    }
}

fn wait_for_stop(stop: HANDLE, timeout: Duration) -> bool {
    let waited = unsafe { WaitForSingleObject(stop, timeout.as_millis() as u32) };
    waited == WAIT_OBJECT_0
}

/// An agent this service started.
struct Agent {
    process: HANDLE,
    id: u32,
}

impl Agent {
    /// Starts `lampodesk-agent run --service` as SYSTEM in `session`, on its ordinary desktop.
    fn start(session: u32) -> Result<Self> {
        let exe = std::env::current_exe().context("finding this program")?;
        let command = format!("\"{}\" run --service", exe.display());
        unsafe {
            let mut own = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own).context("opening the service's token")?;
            let mut token = HANDLE::default();
            let duplicated = DuplicateTokenEx(own, TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenPrimary, &mut token);
            let _ = CloseHandle(own);
            duplicated.context("copying the service's token")?;
            let token = Owned(token);
            SetTokenInformation(token.0, TokenSessionId, (&session as *const u32).cast(), size_of::<u32>() as u32)
                .context("moving the token to the console session")?;

            let mut desktop = wide("winsta0\\default");
            let startup = STARTUPINFOW {
                cb: size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop.as_mut_ptr()),
                ..Default::default()
            };
            let mut command = wide(&command);
            let mut info = PROCESS_INFORMATION::default();
            CreateProcessAsUserW(
                Some(token.0),
                PCWSTR::null(),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                None,
                PCWSTR::null(),
                &startup,
                &mut info,
            )
            .context("starting the agent")?;
            let _ = CloseHandle(info.hThread);
            Ok(Self { process: info.hProcess, id: info.dwProcessId })
        }
    }

    /// Asks the agent to end, which lets go of whatever a viewer holds down, and ends it if it
    /// does not.
    fn stop(self) {
        let asked = tokio::runtime::Builder::new_current_thread().enable_all().build().map(|runtime| {
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    let client = lampodesk_control::connect(&lampodesk_control::service_endpoint()).await.ok()?;
                    client.shutdown().await.ok()
                })
                .await
            })
        });
        if !matches!(asked, Ok(Ok(Some(())))) {
            log::warn!("the agent did not answer a request to stop");
        }
        if unsafe { WaitForSingleObject(self.process, 15_000) } != WAIT_OBJECT_0 {
            log::warn!("ending the agent, which did not stop");
            let _ = unsafe { TerminateProcess(self.process, 1) };
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.process) };
    }
}

struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    OsString::from(text.as_ref()).encode_wide().chain(Some(0)).collect()
}
