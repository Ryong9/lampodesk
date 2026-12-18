//! Starting the programs the controller drives: the viewer for a connection, and the agent when
//! none is running.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;

use anyhow::{Context, Result};
use lampodesk_control::viewer_progress::{ViewerProgress, REPORT_ENV};

/// A program installed next to this one.
pub fn sibling(name: &str) -> PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    match std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) {
        Some(dir) => dir.join(file),
        None => PathBuf::from(file),
    }
}

/// Windows' `CREATE_NO_WINDOW`: a console program started with it gets no console window.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A console program this window starts, set to run out of sight. On Windows the agent and the
/// viewer are console programs (the agent's `ctl` commands print to one), and this window has no
/// console to share with them, so each would open a console window of its own. Closing that
/// window would end the program, and the agent with it.
fn in_background(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// The arguments for a connection. The password is deliberately not among them: arguments show
/// up in the process list.
pub fn viewer_args(device_id: &str, view_only: bool) -> Vec<String> {
    let mut args = vec!["connect".to_string(), device_id.to_string()];
    if view_only {
        args.push("--view-only".to_string());
    }
    args
}

/// Child progress, followed by the exit result after all progress has been delivered.
pub enum ViewerEvent {
    Progress(ViewerProgress),
    Ended(Option<String>),
}

/// Starts the viewer for one connection and hands it the password on its standard input.
/// The channel reports progress and ends after both output pipes have drained.
pub fn start_viewer(device_id: &str, password: &str, view_only: bool, trust_pc: bool) -> Result<mpsc::Receiver<ViewerEvent>> {
    let program = sibling("lampodesk-viewer");
    let mut command = Command::new(&program);
    // Only an explicit profile opts out of the installed service's enrollment.
    if user_mode() || AGENT_PLACE.get().is_some_and(|p| p.config.is_some() || p.endpoint.is_some()) {
        command.arg("--config").arg(viewer_profile());
    }
    let mut child = in_background(&mut command)
        .args(viewer_args(device_id, view_only))
        .args(trust_pc.then_some("--trust-pc"))
        // The viewer prefers this variable over its input; it must not pick up a stale one.
        .env_remove("LAMPODESK_PASSWORD")
        .env(REPORT_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", program.display()))?;

    if let Some(mut stdin) = child.stdin.take() {
        // A viewer that has already gone will say why on its way out; nothing to do here.
        let _ = writeln!(stdin, "{password}");
    }
    let stderr = child.stderr.take();
    let (done, ended) = mpsc::channel();
    let stdout = child.stdout.take().expect("piped viewer stdout");
    let progress = done.clone();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(event) = ViewerProgress::parse(&line) {
                let _ = progress.send(ViewerEvent::Progress(event));
            }
        }
    });
    std::thread::Builder::new()
        .name("viewer-watch".into())
        .spawn(move || {
            let mut problem = None;
            if let Some(stderr) = stderr {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if let Some(message) = error_line(&line) {
                        problem = Some(message.to_string());
                    }
                }
            }
            let failed = child.wait().map(|status| !status.success()).unwrap_or(true);
            let _ = reader.join();
            let _ = done.send(ViewerEvent::Ended(if failed || problem.is_some() {
                Some(problem.unwrap_or_else(|| "the viewer stopped unexpectedly".to_string()))
            } else {
                None
            }));
        })
        .context("watching the viewer")?;
    Ok(ended)
}

/// The message of a line the viewer printed to report why it gave up.
fn error_line(line: &str) -> Option<&str> {
    line.trim().strip_prefix("Error: ").map(str::trim).filter(|message| !message.is_empty())
}

/// Where the agents this controller starts keep their control channel and configuration, when
/// it was told other than the defaults.
#[derive(Debug, Clone, Default)]
pub struct AgentPlace {
    pub endpoint: Option<PathBuf>,
    pub config: Option<PathBuf>,
}

static AGENT_PLACE: std::sync::OnceLock<AgentPlace> = std::sync::OnceLock::new();

/// Sets, once, where the agents this controller starts are to live.
pub fn set_agent_place(place: AgentPlace) {
    let _ = AGENT_PLACE.set(place);
}

/// The arguments that put an agent in the place this controller looks for it, followed by
/// `command`.
fn agent_args(command: &[&str]) -> Vec<std::ffi::OsString> {
    let place = AGENT_PLACE.get().cloned().unwrap_or_default();
    let mut args = Vec::new();
    for (flag, path) in [("--config", place.config), ("--endpoint", place.endpoint)] {
        if let Some(path) = path {
            args.push(flag.into());
            args.push(path.into_os_string());
        }
    }
    args.extend(command.iter().map(Into::into));
    args
}

/// Starts the agent in the background, with the rights given. It keeps running after the
/// controller closes. Like [`restart_agent`], `Ok(false)` means the user said no to Windows'
/// prompt for administrator rights and nothing was started; call it off the window's thread.
pub fn start_agent(rights: Rights) -> Result<bool> {
    anyhow::ensure!(user_mode(), "Windows hosting requires the lampodesk service");
    match rights {
        Rights::Normal => spawn_agent(&agent_args(&run_args(false))).map(|()| true),
        // Taking over is the same as starting when no agent runs, and settles the one that may
        // have come up meanwhile.
        Rights::Administrator => restart_agent(rights),
    }
}

/// Whether the user wants the agent run as administrator: the switch on the settings page. Its
/// file sits with the agent's control channel, so a controller pointed at another agent has a
/// switch of its own. It is this controller's preference, not the agent's configuration: an
/// elevated agent does not take changes to its configuration from this window.
///
/// Any program running as this user can write it. All that gets anyone is Windows asking the
/// user for administrator rights the next time the agent starts.
fn preference_path() -> PathBuf {
    let endpoint = AGENT_PLACE.get().and_then(|place| place.endpoint.clone()).unwrap_or_else(lampodesk_control::default_endpoint);
    let dir = endpoint.parent().map(Path::to_path_buf).unwrap_or_default();
    dir.join("agent-as-administrator")
}

pub fn wants_administrator() -> bool {
    cfg!(windows) && preference_path().exists()
}

pub fn set_wants_administrator(on: bool) -> Result<()> {
    let path = preference_path();
    if on {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        std::fs::write(&path, "The controller starts the agent as administrator while this file exists.\n")
            .with_context(|| format!("writing {}", path.display()))
    } else {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("removing {}", path.display())),
            _ => Ok(()),
        }
    }
}

fn spawn_agent(args: &[std::ffi::OsString]) -> Result<()> {
    let mut command = agent_command(args);
    command.spawn().with_context(|| format!("starting {}", Path::new(command.get_program()).display()))?;
    Ok(())
}

fn agent_command(args: &[std::ffi::OsString]) -> Command {
    let program = sibling("lampodesk-agent");
    let mut command = Command::new(program);
    in_background(&mut command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[cfg(target_os = "macos")]
pub fn open_data_folder() -> Result<()> {
    let profile = viewer_profile();
    let dir = profile.parent().context("missing data folder")?;
    anyhow::ensure!(dir.is_dir(), "the data folder does not exist yet");
    Command::new("/usr/bin/open").arg(dir).spawn().context("opening the data folder in Finder")?;
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn start_after_screen_recording() -> Result<()> {
    // The previous agent already acknowledged shutdown. Never replace a different
    // agent that may have started on the same socket in the meantime.
    agent_command(&agent_args(&run_args(false)))
        .env(lampodesk_control::SCREEN_RECORDING_RELAUNCH_ENV, "1")
        .spawn()
        .context("starting the agent after screen recording was allowed")?;
    Ok(())
}

/// The arguments that run this user's agent, one that takes over from the running one if
/// `replace`. On Windows the service shares the PC, and the agent runs as this user's only when
/// told so.
fn run_args(replace: bool) -> Vec<&'static str> {
    let mut args = vec!["run"];
    if replace {
        args.push("--replace");
    }
    if cfg!(windows) {
        args.push(USER_MODE);
    }
    args
}

/// The controller's argument, and the agent's, for running this user's agent on Windows
/// instead of the service. macOS has nothing else.
pub const USER_MODE: &str = "--user-mode";

/// Windows production builds always use the machine service for incoming connections.
pub const SERVICE_ONLY: bool = cfg!(all(windows, not(debug_assertions)));

static USER_MODE_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Sets, once, whether this controller starts and keeps this user's agent.
pub fn set_user_mode(on: bool) {
    let _ = USER_MODE_ON.set(on);
}

/// Whether this controller starts and keeps this user's agent: always on macOS, on Windows only
/// when started with [`USER_MODE`]. Otherwise it only installs, removes and talks to the service.
pub fn user_mode() -> bool {
    !cfg!(windows) || (!SERVICE_ONLY && USER_MODE_ON.get().copied().unwrap_or(false))
}

/// How an agent that takes over from the running one is started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rights {
    /// As this user, like the agent started any other way.
    Normal,
    /// As administrator, after Windows has asked the user (UAC).
    Administrator,
}

/// Starts an agent that asks the running one to stop and takes its place, with the rights
/// given. With administrator rights this waits until the user has answered Windows' prompt, so
/// call it off the window's thread. `Ok(false)` means the user said no there; nothing was
/// started and the running agent goes on as it was.
pub fn restart_agent(rights: Rights) -> Result<bool> {
    anyhow::ensure!(user_mode(), "Windows hosting requires the lampodesk service");
    let args = agent_args(&run_args(true));
    match rights {
        Rights::Normal => spawn_agent(&args).map(|()| true),
        Rights::Administrator => start_elevated(&sibling("lampodesk-agent"), &command_line(&args)),
    }
}

/// Quote arguments for CommandLineToArgvW, including JSON names, quotes and trailing slashes.
fn command_line(args: &[std::ffi::OsString]) -> String {
    args.iter().map(|arg| {
        let mut quoted = String::from("\"");
        let mut slashes = 0;
        for c in arg.to_string_lossy().chars() {
            if c == '\\' { slashes += 1; continue; }
            if c == '"' {
                quoted.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
            } else {
                quoted.extend(std::iter::repeat_n('\\', slashes));
            }
            slashes = 0;
            quoted.push(c);
        }
        quoted.extend(std::iter::repeat_n('\\', slashes * 2));
        quoted.push('"');
        quoted
    }).collect::<Vec<_>>().join(" ")
}

#[cfg(windows)]
fn start_elevated(program: &Path, args: &str) -> Result<bool> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let (verb, file, parameters) = (HSTRING::from("runas"), HSTRING::from(program.as_os_str()), HSTRING::from(args));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        // The agent has no window of its own; this keeps its console from showing.
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    match unsafe { ShellExecuteExW(&mut info) } {
        Ok(()) => {
            if !info.hProcess.is_invalid() {
                unsafe {
                    let _ = CloseHandle(info.hProcess);
                }
            }
            Ok(true)
        }
        Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Ok(false),
        Err(e) => Err(anyhow::anyhow!(e)).with_context(|| format!("starting {} as administrator", program.display())),
    }
}

/// Called by the viewer after checking the signature, or by the controller to edit a name.
pub fn edit_pc(change: lampodesk_trust::pc::Change) -> Result<()> {
    #[cfg(windows)]
    if !lampodesk_control::elevated() {
        let args = ["--apply-pc-trust".into(), serde_json::to_string(&change)?.into()];
        anyhow::ensure!(run_elevated(&std::env::current_exe()?, &command_line(&args))? == Some(0), "Windows did not apply the trusted PC change");
        return Ok(());
    }
    lampodesk_trust::pc::apply(&viewer_profile(), change)
}

pub fn viewer_profile() -> PathBuf {
    AGENT_PLACE.get().and_then(|p| p.config.clone()).unwrap_or_else(lampodesk_trust::pc::default_profile)
}

/// Repeat only the requested trust change on the service pipe after Windows grants elevation.
pub fn change_trust(change: &lampodesk_control::TrustChange) -> Result<()> {
    let args = ["--endpoint".into(), lampodesk_control::service_endpoint().into_os_string(), "ctl".into(), "change-trust".into(), serde_json::to_string(change)?.into()];
    match run_elevated(&sibling("lampodesk-agent"), &command_line(&args))? {
        Some(0) => Ok(()),
        None => anyhow::bail!("Windows administrator approval was cancelled"),
        Some(_) => anyhow::bail!("the service could not apply the trusted device change"),
    }
}

/// Installing and managing the Windows service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceChange {
    Install,
    Start,
    Stop,
    Restart,
    AutoStart(bool),
}

pub fn open_default_controller() -> Result<()> {
    Command::new(std::env::current_exe()?).spawn().context("opening the main window")?;
    Ok(())
}

/// Has the agent beside this program manage the Windows service as administrator,
/// and waits until it is done. Windows asks the user first; `Ok(false)` means they said no and
/// nothing changed. Call it off the window's thread.
pub fn change_service(change: ServiceChange) -> Result<bool> {
    if AGENT_PLACE.get().is_some_and(|place| place.config.is_some() || place.endpoint.is_some()) {
        anyhow::bail!("manage the Windows service in the main window");
    }
    let action: &[&str] = match change {
        ServiceChange::Install => &["install"],
        ServiceChange::Start => &["manage", "start"],
        ServiceChange::Stop => &["manage", "stop"],
        ServiceChange::Restart => &["manage", "restart"],
        ServiceChange::AutoStart(true) => &["manage", "automatic"],
        ServiceChange::AutoStart(false) => &["manage", "manual"],
    };
    let mut args: Vec<std::ffi::OsString> = vec!["service".into()];
    args.extend(action.iter().map(std::ffi::OsString::from));
    let attempt = attempt_name();
    args.push("--attempt".into());
    args.push(attempt.clone().into());
    match run_elevated(&sibling("lampodesk-agent"), &command_line(&args))? {
        None => Ok(false),
        Some(0) => Ok(true),
        Some(code) => {
            Err(anyhow::anyhow!(install_failure(&attempt).unwrap_or_else(|| format!("the agent ended with code {code}"))))
        }
    }
}

/// A name for one install or removal, unlike any other this machine has seen: this process
/// and the time to the nanosecond. The agent marks its line in `install.log` with it.
fn attempt_name() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

/// Why the install or removal called `attempt` failed, as the agent wrote it to its
/// `install.log`. Nothing when it wrote no line for it, as when it failed before the log folder
/// was there: a line of an earlier attempt says nothing about this one.
fn install_failure(attempt: &str) -> Option<String> {
    let dir = std::env::var_os("ProgramData").map(PathBuf::from)?;
    let text = std::fs::read_to_string(dir.join("lampodesk").join("logs").join("install.log")).ok()?;
    failure_of(&text, attempt)
}

/// The reason on the last line of `log` marked `attempt`, if that line says it failed. The
/// agent writes `<time> [<attempt>] failed: <why>` or `<time> [<attempt>] ok: ...`.
fn failure_of(log: &str, attempt: &str) -> Option<String> {
    let mark = format!(" [{attempt}] ");
    let outcome = log.lines().rev().find_map(|line| line.split_once(&mark).map(|(_, outcome)| outcome))?;
    outcome.strip_prefix("failed: ").map(str::to_string)
}

/// Runs `program` as administrator and waits for it: its exit code, or `None` when the user said
/// no to Windows' prompt.
#[cfg(windows)]
fn run_elevated(program: &Path, args: &str) -> Result<Option<u32>> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let (verb, file, parameters) = (HSTRING::from("runas"), HSTRING::from(program.as_os_str()), HSTRING::from(args));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    match unsafe { ShellExecuteExW(&mut info) } {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
        Err(e) => return Err(anyhow::anyhow!(e)).with_context(|| format!("starting {} as administrator", program.display())),
    }
    if info.hProcess.is_invalid() {
        anyhow::bail!("Windows did not say how {} went", program.display());
    }
    let mut code = 0u32;
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        let read = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        read.context("reading how the agent ended")?;
    }
    Ok(Some(code))
}

#[cfg(not(windows))]
fn run_elevated(_program: &Path, _args: &str) -> Result<Option<u32>> {
    anyhow::bail!("the service is only on Windows")
}

/// Only Windows has a prompt to run a program as administrator.
#[cfg(not(windows))]
fn start_elevated(_program: &Path, _args: &str) -> Result<bool> {
    anyhow::bail!("running the agent as administrator is only possible on Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_is_never_an_argument() {
        assert_eq!(viewer_args("123456789", false), ["connect", "123456789"]);
        assert_eq!(viewer_args("123456789", true), ["connect", "123456789", "--view-only"]);
    }

    #[test]
    fn the_viewers_last_words_are_picked_out_of_its_log() {
        assert_eq!(
            error_line("Error: wrong password, or the connection is being intercepted"),
            Some("wrong password, or the connection is being intercepted")
        );
        assert_eq!(error_line("14:17:46.920Z INFO  lampodesk_viewer::session: connection connected"), None);
        assert_eq!(error_line("Error: "), None);
    }

    #[test]
    fn an_agent_started_as_administrator_gets_its_arguments_quoted() {
        let args: Vec<std::ffi::OsString> =
            ["--config", r"C:\Users\A B\config.toml", "run", "--replace"].iter().map(Into::into).collect();
        assert_eq!(command_line(&args), r#""--config" "C:\Users\A B\config.toml" "run" "--replace""#);
    }

    #[test]
    fn the_switch_is_kept_next_to_the_agents_control_channel() {
        let dir = std::env::temp_dir().join(format!("lampodesk-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        set_agent_place(AgentPlace { endpoint: Some(dir.join("agent.sock")), config: None });
        assert_eq!(preference_path(), dir.join("agent-as-administrator"));
        assert!(!wants_administrator());
        set_wants_administrator(true).unwrap();
        // Only Windows has administrator rights to ask for.
        assert_eq!(wants_administrator(), cfg!(windows));
        set_wants_administrator(false).unwrap();
        set_wants_administrator(false).unwrap();
        assert!(!wants_administrator());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_this_attempts_failure_is_shown() {
        let log = "\
1765000000 failed: installing the service: from the command line\n\
1765000100 [11-1] failed: installing the service: creating C:\\ProgramData\\lampodesk: access is denied\n\
1765000200 [22-2] ok: removing the service\n\
1765000300 [33-3] failed: installing the service: starting the service: timed out\n";
        assert_eq!(failure_of(log, "11-1").as_deref(), Some("installing the service: creating C:\\ProgramData\\lampodesk: access is denied"));
        assert_eq!(failure_of(log, "33-3").as_deref(), Some("installing the service: starting the service: timed out"));
        // It went well.
        assert_eq!(failure_of(log, "22-2"), None);
        // The agent wrote nothing for it, as when the log folder was not there yet: the failure
        // of the attempt before it is not this one's.
        assert_eq!(failure_of(log, "44-4"), None);
        assert_eq!(failure_of("", "44-4"), None);
        // One attempt's name does not match another's that starts the same.
        assert_eq!(failure_of(log, "3"), None);

        // Kept whole by the agent, which drops anything but letters, digits and `-`.
        let name = attempt_name();
        assert!(name.chars().all(|c| c.is_ascii_digit() || c == '-'), "{name}");
    }

    #[test]
    fn siblings_sit_next_to_this_program() {
        let viewer = sibling("lampodesk-viewer");
        assert_eq!(viewer.parent(), std::env::current_exe().unwrap().parent());
        assert!(viewer.file_name().unwrap().to_string_lossy().starts_with("lampodesk-viewer"));
    }
}
