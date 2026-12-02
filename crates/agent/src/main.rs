//! lampodesk-agent: the background half of lampodesk.
//!
//! It owns the configuration and the host session and stays up whether or not this machine is
//! being shared. The controller app, and the `ctl` commands below, drive it over the local
//! control channel.

mod agent;
mod backend;
mod history;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use lampodesk_control::{AgentState, Client, Handler, LogKind, SettingsPatch, Status};
use lampodesk_core::config::{format_device_id, Config};

#[derive(Parser)]
#[command(name = "lampodesk-agent", version, about = "lampodesk background agent")]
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
    /// Run the agent (the default when no command is given).
    Run,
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    lampodesk_core::logging::init(None);
    let endpoint = cli.endpoint.unwrap_or_else(lampodesk_control::default_endpoint);
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().context("starting the runtime")?;
    match cli.command.unwrap_or(Command::Run) {
        Command::Run => {
            // With the host inside it, it holds what capturing and encoding a screen takes.
            lampodesk_guard::watch("lampodesk-agent", 3072);
            let config_path = cli.config.unwrap_or_else(Config::default_path);
            runtime.block_on(run(config_path, endpoint))
        }
        Command::Ctl { action } => {
            let config_path = cli.config.unwrap_or_else(Config::default_path);
            runtime.block_on(ctl(endpoint, config_path, action))
        }
    }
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

async fn run(config_path: PathBuf, endpoint: PathBuf) -> Result<()> {
    let agent = agent::Agent::open(&config_path, host_backend())?;
    let status = agent.status();
    log::info!("agent for {} ({})", format_device_id(&status.device_id), config_path.display());
    if !status.host_supported {
        log::warn!("this build cannot share this machine's screen; the agent only answers controllers");
    }
    let ended = agent.clone();
    let handler: Arc<dyn Handler> = agent;
    tokio::select! {
        result = lampodesk_control::serve(&endpoint, handler) => result,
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
    println!("ID:       {}", format_device_id(&status.device_id));
    match &status.detail {
        Some(detail) => println!("State:    {} ({detail})", state_text(status.state)),
        None => println!("State:    {}", state_text(status.state)),
    }
    println!("Server:   {}", status.signal_url);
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
