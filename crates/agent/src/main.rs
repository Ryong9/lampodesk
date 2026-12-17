//! lampodesk-agent: the background half of lampodesk.
//!
//! It owns the configuration and the host session and stays up whether or not this machine is
//! being shared. The controller app, and the `ctl` commands below, drive it over the local
//! control channel.

mod agent;
mod backend;
mod history;
#[cfg(windows)]
mod service;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use lampodesk_control::{AgentState, Client, Handler, LogKind, SettingsPatch, Status};
use lampodesk_core::config::{format_device_id, Config};

#[derive(Parser)]
#[command(name = "lampodesk-agent", version = lampodesk_buildinfo::VERSION, about = "lampodesk background agent")]
struct Cli {
    /// Configuration file. Defaults to the per-user config directory.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Where the control channel lives. Defaults to a per-user location.
    #[arg(long, global = true)]
    endpoint: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Print the public signing key of this profile, creating its identity on first use.
    DevicePublicKey {
        /// Read the public half only. Useful for the service's --config from an administrator account.
        #[arg(long)]
        existing: bool,
    },
    /// Run the agent (the default when no command is given).
    Run(RunArgs),
    /// The Windows service, which shares this PC from Windows' start on, the lock screen and
    /// sign-in included. Installing and removing it takes administrator rights.
    #[cfg(windows)]
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Talk to the running agent.
    Ctl {
        #[command(subcommand)]
        action: Ctl,
    },
}

#[derive(Subcommand)]
enum Ctl {
    /// Show whether this machine is shared and who is connected.
    Status,
    #[command(hide = true)]
    ChangeTrust { change: String },
    /// Start accepting viewers.
    On,
    /// Stop accepting viewers and end every session.
    Off,
    /// Show the settings. Secrets are never shown.
    Settings,
    /// Show who connected to this machine and who tried and failed, newest first.
    Log,
    /// Ask at this machine before letting a viewer in (on), or let in whoever has the password (off).
    RequireConsent {
        #[arg(value_parser = ["on", "off"])]
        mode: String,
    },
    /// Let in a viewer that is waiting. The session may be left out when only one is waiting.
    Allow { session: Option<String> },
    /// Turn away a viewer that is waiting.
    Deny { session: Option<String> },
    /// Point the agent at a signaling server.
    SetSignalUrl { url: String },
    /// Send at most this many pictures a second: 30, 60 or 120. A display that shows fewer
    /// limits it. Whoever is connected is disconnected by the change.
    SetFps { fps: u32 },
    /// Enter a connection code handed over by a signaling server's administrator. The code is
    /// typed at a prompt, or read from standard input, and is never an argument: arguments are
    /// there for every user of the machine to see.
    Enroll,
    /// Replace the access password with one typed at a prompt.
    SetPassword,
    /// Replace the access password with a generated one, shown once.
    NewPassword,
    /// End the agent. Viewers are disconnected and nobody can connect until it starts again.
    Stop,
}

#[cfg(windows)]
#[derive(Subcommand)]
enum ServiceAction {
    /// Lifecycle operations used by the Windows installer and uninstaller.
    #[command(hide = true)]
    Package {
        #[arg(value_enum)]
        action: service::installer::Action,
    },
    /// Start, stop or restart the installed service, or change its startup type.
    Manage {
        #[arg(value_enum)]
        action: service::Action,
        #[arg(long, hide = true)]
        attempt: Option<String>,
    },
    /// Install the service, or bring the installed one up to this program. This PC's ID and
    /// password move to it from the configuration of the agent that shared it until now.
    Install {
        /// The configuration to take this PC's ID and password from. Defaults to this user's.
        #[arg(long)]
        from_config: Option<PathBuf>,
        /// What the controller that started this calls this attempt, written with its outcome
        /// to install.log so that it finds this attempt's and no earlier one's.
        #[arg(long, hide = true)]
        attempt: Option<String>,
    },
    /// Remove the service. This PC's ID and password go back to a user's configuration.
    Uninstall {
        /// The configuration to hand this PC's ID and password back to. Defaults to this user's.
        #[arg(long)]
        to_config: Option<PathBuf>,
        /// As for `install`.
        #[arg(long, hide = true)]
        attempt: Option<String>,
    },
    /// Say whether the service is installed and running.
    Status,
    /// Run as the service. Only the service control manager does this.
    #[command(hide = true)]
    Run,
}

#[derive(clap::Args, Default)]
struct RunArgs {
    /// Take the place of an agent that is already running for this user: ask it to end, wait
    /// for it to go, then start. This is how the controller switches between running with and
    /// without administrator rights.
    #[arg(long)]
    replace: bool,
    /// Wait for the outgoing agent to release its control socket. Never stop a different agent.
    #[cfg(target_os = "macos")]
    #[arg(long, hide = true, conflicts_with = "replace")]
    resume_after: Option<u32>,
    /// Run as the service's agent: SYSTEM's, in the console session, with the service's
    /// configuration and control pipe. The service starts it so.
    #[cfg(windows)]
    #[arg(long, hide = true)]
    service: bool,
    /// Run an isolated per-user agent for development.
    #[cfg(all(windows, debug_assertions))]
    #[arg(long)]
    user_mode: bool,
}

/// Only this process should stay out of the Dock. The enclosing app's Info.plist
/// also belongs to the controller, which needs a normal window and Dock icon.
#[cfg(target_os = "macos")]
fn run_in_background() -> Result<()> {
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

    let main = objc2::MainThreadMarker::new().context("starting the agent on the main thread")?;
    objc2::rc::autoreleasepool(|_| {
        let app = NSApplication::sharedApplication(main);
        let policy = NSApplicationActivationPolicy::Prohibited;
        if app.activationPolicy() != policy && !app.setActivationPolicy(policy) {
            anyhow::bail!("macOS refused to run the agent in the background");
        }
        Ok(())
    })
}

fn main() -> Result<()> {
    #[cfg(target_os = "macos")]
    if std::env::args_os().nth(1).is_some_and(|arg| arg == agent::lan_recovery::PROBE) {
        // No registration, credentials or permission requests in this short-lived check.
        std::process::exit(i32::from(!agent::lan_recovery::probe()));
    }
    #[cfg(target_os = "macos")]
    if std::env::args_os().nth(1).is_some_and(|arg| arg == agent::screen_recording::PROBE) {
        // No prompts, profile, logging or control socket in the short-lived probe.
        std::process::exit(i32::from(!lampodesk_host::permissions::screen_recording()));
    }
    lampodesk_buildinfo::mark_executable();
    // The host's file dialog, in a process of its own: before anything else, logging included.
    #[cfg(any(windows, target_os = "macos"))]
    if std::env::args_os().nth(1).is_some_and(|first| first == lampodesk_host::pick::HELPER) {
        std::process::exit(lampodesk_host::pick::helper_main());
    }
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Command::Run(RunArgs::default()));
    // Set the policy on the main thread before host services can initialise AppKit.
    #[cfg(target_os = "macos")]
    if matches!(command, Command::Run(_)) {
        run_in_background()?;
    }
    #[cfg(windows)]
    if let Command::Service { action } = command {
        return service_command(action);
    }
    #[cfg(windows)]
    if let Command::Run(RunArgs { service: true, .. }) = &command {
        anyhow::ensure!(lampodesk_host::is_system()?, "only the Windows service can start its agent");
        // SYSTEM's own folders are no place for what an administrator looks into.
        let logs = service::log_dir();
        lampodesk_core::logging::init_with_records("lampodesk-agent", Some(&logs.join("agent-output.log")), &logs);
    } else {
        lampodesk_core::logging::init("lampodesk-agent", None);
    }
    #[cfg(not(windows))]
    lampodesk_core::logging::init("lampodesk-agent", None);
    let explicit = cli.config.is_some() || cli.endpoint.is_some();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().context("starting the runtime")?;
    match command {
        Command::DevicePublicKey { existing } => {
            #[cfg(windows)]
            if cli.config.is_none() && service_installed() {
                // The service signs as SYSTEM. Its public key can be read by an administrator
                // without opening the private key or provisioning it as the wrong account.
                println!("{}", lampodesk_core::device::existing_public_key(&service::config_path())?);
                return Ok(());
            }
            let path = cli.config.unwrap_or_else(Config::default_path);
            let key = if existing { lampodesk_core::device::existing_public_key(&path) } else { lampodesk_core::device::public_key(&path) };
            println!("{}", key?);
            Ok(())
        }
        Command::Run(args) => {
            // With the host inside it, it holds what capturing and encoding a screen takes.
            lampodesk_guard::watch("lampodesk-agent", 3072);
            #[cfg(windows)]
            if args.service {
                return lampodesk_core::logging::ended(runtime.block_on(run(
                    service::config_path(),
                    lampodesk_control::service_endpoint(),
                    args,
                )));
            }
            #[cfg(all(windows, not(debug_assertions)))]
            anyhow::bail!("open lampodesk and install the Windows service to share this PC");
            #[cfg(any(not(windows), debug_assertions))]
            {
                #[cfg(windows)]
                if !explicit && service::installed() {
                    anyhow::bail!("this PC is shared by the lampodesk service");
                }
                #[cfg(windows)]
                if !explicit && !args.user_mode {
                    anyhow::bail!("pass --user-mode to run a Windows development agent");
                }
                let endpoint = cli.endpoint.unwrap_or_else(lampodesk_control::default_endpoint);
                let config_path = cli.config.unwrap_or_else(Config::default_path);
                lampodesk_core::logging::ended(runtime.block_on(run(config_path, endpoint, args)))
            }
        }
        #[cfg(windows)]
        Command::Service { .. } => unreachable!("handled above"),
        Command::Ctl { action } => {
            // Where the service shares this PC, its agent is the one to talk to.
            let service = !explicit && cfg!(windows) && service_installed();
            let (endpoint, config_path) = if service {
                (lampodesk_control::service_endpoint(), service_config_path())
            } else {
                (cli.endpoint.unwrap_or_else(lampodesk_control::default_endpoint), cli.config.unwrap_or_else(Config::default_path))
            };
            runtime.block_on(ctl(endpoint, config_path, action))
        }
    }
}

fn service_installed() -> bool {
    #[cfg(windows)]
    return service::installed();
    #[cfg(not(windows))]
    false
}

fn service_config_path() -> PathBuf {
    #[cfg(windows)]
    return service::config_path();
    #[cfg(not(windows))]
    Config::default_path()
}

/// `lampodesk-agent service ...`.
#[cfg(windows)]
fn service_command(action: ServiceAction) -> Result<()> {
    match action {
        ServiceAction::Package { action } => service::installer::run(action),
        ServiceAction::Manage { action, attempt } => {
            record_install("managing the service", attempt.as_deref(), service::manage(action))
        }
        ServiceAction::Run => {
            let logs = service::log_dir();
            lampodesk_core::logging::init_with_records("lampodesk-service", Some(&logs.join("service-output.log")), &logs);
            lampodesk_core::logging::ended(service::run())
        }
        ServiceAction::Install { from_config, attempt } => {
            lampodesk_core::logging::init("lampodesk-agent", None);
            // The agent that shared this PC until now goes first: it holds the same ID.
            stop_user_agent();
            let from = from_config.unwrap_or_else(Config::default_path);
            record_install("installing", attempt.as_deref(), service::install(Some(&from)))
        }
        ServiceAction::Uninstall { to_config, attempt } => {
            lampodesk_core::logging::init("lampodesk-agent", None);
            let to = to_config.unwrap_or_else(Config::default_path);
            record_install("removing", attempt.as_deref(), service::uninstall(Some(&to)))
        }
        ServiceAction::Status => {
            match service::state() {
                service::State::NotInstalled => println!("The lampodesk service is not installed."),
                service::State::Running => println!("The lampodesk service is installed and running."),
                service::State::Stopped => println!("The lampodesk service is installed and not running."),
            }
            Ok(())
        }
    }
}

/// Asks this user's agent, if one runs, to end. An agent of another user is theirs to end: the
/// installer is started from the controller of the user whose agent shares this PC, which has
/// already asked its own to end.
#[cfg(windows)]
fn stop_user_agent() {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
    runtime.block_on(async {
        let endpoint = lampodesk_control::default_endpoint();
        if let Ok(client) = lampodesk_control::connect(&endpoint).await {
            if client.shutdown().await.is_ok() {
                println!("Stopped this user's agent; the service shares this PC from now on.");
            }
        }
    });
}

/// Keeps the outcome where the controller, which started this without a window, can read it:
/// a line of `install.log` in the service's log folder, marked with the controller's name for
/// this attempt. An install that fails before the folder is there writes nothing, and the
/// controller then finds no line of its attempt rather than an earlier one's.
#[cfg(windows)]
fn record_install(what: &str, attempt: Option<&str>, result: Result<()>) -> Result<()> {
    use std::io::Write;
    let line = install_line(unix_now(), attempt, what, result.as_ref().err());
    let path = service::log_dir().join("install.log");
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(line.as_bytes());
    }
    result
}

/// One line of `install.log`:
///
/// ```text
/// 1765000000 [4242-1765000000123456789] failed: installing the service: <why>
/// 1765000000 ok: removing the service
/// ```
///
/// The bracketed attempt is there when a controller gave one, and the controller reads the line
/// of its attempt (`install_failure` in the app). Only letters, digits and `-` of it are kept, so
/// that it cannot break the line; the reason is kept on one line too.
#[cfg(any(windows, test))]
fn install_line(time: u64, attempt: Option<&str>, what: &str, error: Option<&anyhow::Error>) -> String {
    let attempt: String =
        attempt.unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(64).collect();
    let marked = if attempt.is_empty() { String::new() } else { format!(" [{attempt}]") };
    match error {
        None => format!("{time}{marked} ok: {what} the service\n"),
        Some(e) => format!("{time}{marked} failed: {what} the service: {}\n", format!("{e:#}").replace(['\r', '\n'], " ")),
    }
}

#[cfg(windows)]
fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// What shares the screen in this build: the host of this system, or nothing where there is none.
fn host_backend() -> Box<dyn backend::HostBackend> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        lampodesk_host::init_process();
        Box::new(backend::LocalHost::new())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Box::new(backend::Unsupported)
    }
}

async fn run(config_path: PathBuf, endpoint: PathBuf, args: RunArgs) -> Result<()> {
    #[cfg(target_os = "macos")]
    if let Some(pid) = args.resume_after {
        agent::lan_recovery::wait_for_parent(pid).await?;
    }
    let elevated = lampodesk_control::elevated();
    if elevated {
        log::info!("running with administrator rights: windows of elevated apps take viewers' input too");
        elevation::harden();
    }
    let mut resume_sharing = false;
    if args.replace {
        // A configuration this agent cannot use is found before the agent that works is
        // stopped, not after, which would leave none running.
        Config::load(&config_path)?.check_host_password()?;
        resume_sharing = hand_over(&endpoint).await?;
    }
    // The control channel is taken before anything else: a second agent stops here, before it
    // registers this machine under the first one's ID.
    let listener = lampodesk_control::listen(&endpoint).await?;
    // Provision this profile even when sharing is off, so its public key can be registered
    // before the first connection. A keystore failure must not hide the local controller.
    let profile = config_path.clone();
    match tokio::task::spawn_blocking(move || lampodesk_core::device::public_key(&profile)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => log::warn!("device identity is unavailable: {e}"),
        Err(e) => log::warn!("device identity initialization stopped: {e}"),
    }
    #[cfg(windows)]
    let mode = if args.service { lampodesk_control::Mode::Service } else { lampodesk_control::Mode::User };
    #[cfg(not(windows))]
    let mode = lampodesk_control::Mode::User;
    let agent = agent::Agent::open_in(&config_path, host_backend(), elevated, mode)?;
    if resume_sharing {
        if let Err(e) = agent.handle(lampodesk_control::Request::SetSharing { on: true }).await {
            log::warn!("could not switch sharing back on: {e}");
        }
    }
    let status = agent.status();
    match status.device_id.as_str() {
        "" => log::info!("agent with an id the signaling server has yet to take ({})", config_path.display()),
        id => log::info!("agent for {} ({})", format_device_id(id), config_path.display()),
    }
    if !status.host_supported {
        log::warn!("this build cannot share this machine's screen; the agent only answers controllers");
    }
    let ended = agent.clone();
    #[cfg(target_os = "macos")]
    let recovery = agent.recover_lan(&endpoint);
    #[cfg(not(target_os = "macos"))]
    let recovery = std::future::pending::<()>();
    let handler: Arc<dyn Handler> = agent.clone();
    tokio::select! {
        result = listener.serve(handler) => result,
        _ = recovery => Ok(()),
        _ = ended.ended() => {
            log::info!("stopping at a controller's request");
            Ok(())
        }
        // Returning drops the agent and the host inside it, which lets go of what a viewer was
        // holding down on this machine.
        _ = lampodesk_core::shutdown::requested() => {
            log::info!("stopping");
            Ok(())
        }
    }
}

/// How long an agent that was asked to stop has to go.
const HAND_OVER_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// Asks the agent running on `endpoint`, if there is one, to stop, and waits until it has.
/// True when this agent has to switch sharing back on: the one before was too old to be asked
/// to stop and had sharing switched off on its way out.
async fn hand_over(endpoint: &std::path::Path) -> Result<bool> {
    use lampodesk_control::{ControlError, Request};

    let client: Client = match lampodesk_control::connect(endpoint).await {
        Ok(client) => client,
        Err(e) if nobody_listening(&e) => return Ok(false),
        Err(e) => return Err(e).context("an agent seems to be running and did not answer"),
    };
    let mut resume_sharing = false;
    match client.request(Request::Shutdown).await {
        Ok(_) => {}
        // It may go before its answer does.
        Err(e) if e.code == ControlError::DISCONNECTED => {}
        // An agent from before `shutdown`. It is stopped from outside, after it has ended its
        // sessions itself: what a viewer was holding down on this machine is let go of then,
        // and would not be if it were only killed.
        Err(e) if e.code == ControlError::UNKNOWN_REQUEST && cfg!(windows) => {
            let process = lampodesk_control::agent_process_id(endpoint).await?;
            resume_sharing = client.status().await?.sharing;
            client.set_sharing(false).await.context("asking the older agent to stop sharing")?;
            elevation::end_older_agent(process)?;
            log::info!("stopped an older agent that did not know how to step aside");
        }
        Err(e) if e.code == ControlError::UNKNOWN_REQUEST => anyhow::bail!(
            "the agent that is running is older than this program and cannot be asked to stop; quit it and try again"
        ),
        Err(e) => return Err(e).context("asking the running agent to stop"),
    }
    drop(client);
    log::info!("asked the running agent to stop; waiting for it to go");
    let deadline = std::time::Instant::now() + HAND_OVER_WAIT;
    loop {
        match lampodesk_control::connect(endpoint).await {
            Err(e) if nobody_listening(&e) => return Ok(resume_sharing),
            _ if std::time::Instant::now() > deadline => anyhow::bail!("the agent that was running did not stop"),
            _ => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
        }
    }
}

/// What running with administrator rights asks of the agent beyond what it does anyway.
mod elevation {
    /// Makes this process refuse to follow directory junctions that a user without
    /// administrator rights made. The configuration and the connection log are written in this
    /// user's folders; a program of this user could otherwise turn one of those folders into a
    /// junction to a system folder and have this process write there with its rights. Windows
    /// 11 22H2 and later know this setting; older systems go on without it.
    #[cfg(windows)]
    pub fn harden() {
        use windows::Win32::System::SystemServices::PROCESS_MITIGATION_REDIRECTION_TRUST_POLICY;
        use windows::Win32::System::Threading::{ProcessRedirectionTrustPolicy, SetProcessMitigationPolicy};

        let mut policy = PROCESS_MITIGATION_REDIRECTION_TRUST_POLICY::default();
        // EnforceRedirectionTrust, the first bit.
        policy.Anonymous.Flags = 1;
        let set = unsafe {
            SetProcessMitigationPolicy(
                ProcessRedirectionTrustPolicy,
                (&policy as *const PROCESS_MITIGATION_REDIRECTION_TRUST_POLICY).cast(),
                std::mem::size_of_val(&policy),
            )
        };
        match set {
            Ok(()) => log::info!("junctions made without administrator rights are not followed"),
            Err(e) => log::warn!("this Windows cannot refuse junctions made without administrator rights: {e}"),
        }
    }

    #[cfg(not(windows))]
    pub fn harden() {}

    /// Ends the process of an agent too old to be asked to stop. `process` is what serves this
    /// user's control pipe; it is only ended if it is a lampodesk agent.
    #[cfg(windows)]
    pub fn end_older_agent(process: u32) -> anyhow::Result<()> {
        use anyhow::Context;
        use windows::core::PWSTR;
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        };

        struct Owned(HANDLE);
        impl Drop for Owned {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }

        let access = PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        let handle = Owned(
            unsafe { OpenProcess(access, false, process) }.context("the older agent cannot be stopped from here")?,
        );
        let mut name = [0u16; 1024];
        let mut length = name.len() as u32;
        unsafe { QueryFullProcessImageNameW(handle.0, PROCESS_NAME_WIN32, PWSTR(name.as_mut_ptr()), &mut length) }
            .context("finding out what serves the control channel")?;
        let path = std::path::PathBuf::from(String::from_utf16_lossy(&name[..length as usize]));
        let is_agent =
            path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("lampodesk-agent.exe"));
        anyhow::ensure!(is_agent, "{} serves the control channel, and it is not a lampodesk agent", path.display());
        unsafe { TerminateProcess(handle.0, 1) }.context("stopping the older agent")?;
        unsafe {
            let _ = WaitForSingleObject(handle.0, 10_000);
        }
        Ok(())
    }

    #[cfg(not(windows))]
    pub fn end_older_agent(_process: u32) -> anyhow::Result<()> {
        anyhow::bail!("only Windows stops an older agent from outside")
    }
}

fn state_text(state: AgentState) -> &'static str {
    match state {
        AgentState::Off => "off",
        AgentState::Connecting => "connecting to the signaling server",
        AgentState::Waiting => "waiting for a viewer",
        AgentState::InSession => "in a session",
        AgentState::Error => "cannot share",
    }
}

fn print_status(status: &Status) {
    if status.device_id.is_empty() {
        // An id the server has not taken may still be changed by it, and is not shown.
        println!("ID:       (shown once the signaling server has taken it)");
    } else {
        println!("ID:       {}", format_device_id(&status.device_id));
    }
    match &status.detail {
        Some(detail) => println!("State:    {} ({detail})", state_text(status.state)),
        None => println!("State:    {}", state_text(status.state)),
    }
    println!("Server:   {}", status.signal_url);
    if status.elevated {
        println!("Rights:   administrator (elevated apps take viewers' input too)");
    }
    if !status.host_supported {
        println!("Sharing:  not available in this build");
    }
    for session in &status.sessions {
        println!("Viewer:   {} (session {})", session.address, session.session);
    }
    for request in &status.consent_requests {
        println!("Asking:   {} (session {}) waits to be let in", request.address, request.session);
    }
}

/// Reads a connection code without leaving it on the screen or in the shell's history.
fn read_connection_code() -> Result<String> {
    use std::io::IsTerminal;
    let code = if std::io::stdin().is_terminal() {
        rpassword::prompt_password("Connection code: ").context("reading the connection code")?
    } else {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).context("reading the connection code")?;
        line
    };
    Ok(code.trim().to_string())
}

/// Reads a new password without echoing it, or from piped input.
fn read_new_password() -> Result<String> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        let first = rpassword::prompt_password("New password: ").context("reading the password")?;
        let second = rpassword::prompt_password("Again: ").context("reading the password")?;
        anyhow::ensure!(first == second, "the two entries differ");
        Ok(first)
    } else {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).context("reading the password")?;
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }
}

/// Answers a waiting viewer: the named one, or the only one.
async fn answer(client: &Client, session: Option<String>, allow: bool) -> Result<()> {
    let session = match session {
        Some(session) => session,
        None => {
            let mut waiting = client.status().await?.consent_requests;
            anyhow::ensure!(!waiting.is_empty(), "no viewer is waiting");
            anyhow::ensure!(waiting.len() == 1, "several viewers are waiting; name the session (see `ctl status`)");
            waiting.remove(0).session
        }
    };
    client.request(lampodesk_control::Request::AnswerConsent { session, allow }).await?;
    println!("{}", if allow { "The viewer was let in." } else { "The viewer was turned away." });
    Ok(())
}

/// Enters a connection code: through the agent when one is running, so that it takes the new
/// server at once, and straight into the configuration when none is.
async fn enroll(endpoint: &std::path::Path, config_path: &std::path::Path) -> Result<()> {
    let code = read_connection_code()?;
    let server = match lampodesk_control::connect(endpoint).await {
        Ok(client) => {
            let client: Client = client;
            let settings = client.enroll(code).await.map_err(|e| {
                if e.code == lampodesk_control::ControlError::UNKNOWN_REQUEST {
                    anyhow::anyhow!("the agent that is running is older than this program and knows no connection codes; restart it")
                } else {
                    e.into()
                }
            })?;
            println!("If a viewer was connected, it was disconnected.");
            settings.signal_url
        }
        // Nothing is listening there: no agent runs, and the configuration is the place.
        Err(e) if nobody_listening(&e) => {
            let mut config = Config::load(config_path)?;
            config.enroll(&code)?;
            config.save(config_path)?;
            config.signal_url
        }
        // Something is there and did not answer. Writing the file behind a running agent's back
        // would be undone by the agent's next save, with the code seeming to have been taken.
        Err(e) => return Err(e).context("an agent seems to be running and did not answer; nothing was changed"),
    };
    println!("This app now uses {server}.");
    Ok(())
}

/// Whether connecting failed because there is no agent to connect to, and not for anything else.
fn nobody_listening(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(|io| matches!(io.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused))
}

async fn ctl(endpoint: PathBuf, config_path: PathBuf, action: Ctl) -> Result<()> {
    if matches!(action, Ctl::Enroll) {
        return enroll(&endpoint, &config_path).await;
    }
    let client: Client = lampodesk_control::connect(&endpoint).await.context("is the agent running?")?;
    match action {
        Ctl::ChangeTrust { change } => {
            anyhow::ensure!(client.agent.mode == lampodesk_control::Mode::Service, "expected the service agent");
            client.request(lampodesk_control::Request::ChangeTrust { change: serde_json::from_str(&change)? }).await?;
        }
        Ctl::Status => print_status(&client.status().await?),
        Ctl::On => {
            client.set_sharing(true).await?;
            print_status(&client.status().await?);
        }
        Ctl::Off => {
            client.set_sharing(false).await?;
            print_status(&client.status().await?);
        }
        Ctl::Stop => {
            client.shutdown().await?;
            println!("The agent is ending.");
        }
        Ctl::Settings => {
            let settings = client.settings().await?;
            let how = if settings.enrolled { " (from a connection code)" } else { "" };
            println!("Server:          {}{how}", settings.signal_url);
            println!("Input:           {}", if settings.allow_input { "allowed" } else { "not allowed" });
            println!("Clipboard:       {}", if settings.allow_clipboard { "allowed" } else { "not allowed" });
            println!("Receiving files: {}", if settings.allow_file_transfer { "allowed" } else { "not allowed" });
            println!("Consent:         {}", if settings.require_consent { "asked at this machine" } else { "not asked" });
            match settings.display_hz {
                Some(hz) if !lampodesk_control::display_shows(settings.fps, Some(hz)) => {
                    println!("Frame rate:      {} (the display shows {hz}, so no more than that is sent)", settings.fps)
                }
                Some(hz) => println!("Frame rate:      {} (the display shows {hz})", settings.fps),
                None => println!("Frame rate:      {}", settings.fps),
            }
        }
        Ctl::SetFps { fps } => {
            let settings = client.set_settings(SettingsPatch { fps: Some(fps), ..Default::default() }).await?;
            println!("Frame rate: {}. Viewers that connect from now on get it.", settings.fps);
        }
        Ctl::RequireConsent { mode } => {
            let patch = SettingsPatch { require_consent: Some(mode == "on"), ..Default::default() };
            let settings = client.set_settings(patch).await?;
            println!("Consent:  {}", if settings.require_consent { "asked at this machine" } else { "not asked" });
        }
        Ctl::Allow { session } => answer(&client, session, true).await?,
        Ctl::Deny { session } => answer(&client, session, false).await?,
        Ctl::Log => {
            let log = client.recent_log().await?;
            if log.entries.is_empty() {
                println!("Nothing has been logged yet.");
            }
            for entry in &log.entries {
                let what = match entry.kind {
                    LogKind::Session if entry.ongoing => "connected, still on".to_string(),
                    LogKind::Session => match entry.ended_unix {
                        Some(ended) => format!("connected for {} s", ended.saturating_sub(entry.at_unix)),
                        None => "connected".to_string(),
                    },
                    LogKind::AuthFailed => match entry.recent_failures {
                        Some(count) => format!("wrong password ({count} recently)"),
                        None => "wrong password".to_string(),
                    },
                    LogKind::ConsentDeclined => "right password, turned away at this machine".to_string(),
                    LogKind::ConsentUnanswered => "right password, nobody answered".to_string(),
                    LogKind::FileReceived | LogKind::FileGiven => {
                        let kind = entry.file_kind.as_deref().filter(|kind| !kind.is_empty()).unwrap_or("no extension");
                        let outcome = match (entry.kind == LogKind::FileGiven, entry.reason.is_some()) {
                            (false, false) => "file received",
                            (false, true) => "file not received",
                            (true, false) => "file given",
                            (true, true) => "file not given",
                        };
                        let sha256 = entry.sha256.as_deref().map(|hash| format!(", sha256 {hash}")).unwrap_or_default();
                        format!("{outcome}: {} bytes, {kind}{sha256}", entry.bytes.unwrap_or(0))
                    }
                    LogKind::UpdateRequired => "incompatible remote protocol; update both apps".into(),
                    LogKind::Other => "other".to_string(),
                };
                let reason = entry.reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default();
                println!("{}  {:<40} {what}{reason}", entry.at_unix, entry.address);
            }
            if log.older > 0 {
                println!("... and {} older entries", log.older);
            }
        }
        Ctl::SetSignalUrl { url } => {
            let settings = client.set_settings(SettingsPatch { signal_url: Some(url), ..Default::default() }).await?;
            println!("Server:   {}", settings.signal_url);
        }
        Ctl::Enroll => unreachable!("handled before the agent is asked"),
        Ctl::SetPassword => {
            client.set_password(Some(read_new_password()?)).await?;
            println!("The access password was changed. Connected viewers were disconnected.");
        }
        Ctl::NewPassword => {
            let reply = client.set_password(None).await?;
            println!("Password: {}", reply.generated.unwrap_or_default());
            println!("This is the only time it is shown. Connected viewers were disconnected.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_install_line_names_its_attempt_and_stays_one_line() {
        assert_eq!(install_line(7, Some("4242-99"), "installing", None), "7 [4242-99] ok: installing the service\n");
        let why = anyhow::anyhow!("access is denied").context(r"creating C:\ProgramData\lampodesk");
        assert_eq!(
            install_line(7, Some("4242-99"), "installing", Some(&why)),
            "7 [4242-99] failed: installing the service: creating C:\\ProgramData\\lampodesk: access is denied\n"
        );
        // From the command line, without a controller.
        assert_eq!(install_line(7, None, "removing", None), "7 ok: removing the service\n");
        // Nothing given can end the line or fake another attempt's mark.
        assert_eq!(install_line(7, Some("] failed: x\n9 [y"), "removing", None), "7 [failedx9y] ok: removing the service\n");
        assert_eq!(install_line(7, Some(" \n"), "removing", None), "7 ok: removing the service\n");
        let broken = anyhow::anyhow!("one\r\ntwo");
        assert_eq!(install_line(7, None, "removing", Some(&broken)), "7 failed: removing the service: one  two\n");
    }
}
