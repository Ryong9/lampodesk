//! The controller's connection to the agent, kept alive on a background thread.
//!
//! The window never waits on the agent. It reads the latest [`Snapshot`] every frame and posts
//! [`Command`]s; this thread does the talking and asks the window to repaint when something
//! changed.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lampodesk_control::{Client, ControlError, HelloReply, LogReply, Settings, SettingsPatch, Status};
use tokio::sync::mpsc;

#[cfg(target_os = "macos")]
mod relaunch;

/// What the window asks the agent to do.
#[derive(Debug)]
pub enum Command {
    SetSharing(bool),
    Disconnect(String),
    SaveSettings(SettingsPatch),
    ChangeTrust(lampodesk_control::TrustChange),
    /// Replace the access password: with this one, or with a generated one when `None`.
    SetPassword(Option<String>),
    /// Let a waiting viewer in, or turn it away.
    AnswerConsent { session: String, allow: bool },
    /// Enter a connection code handed over by a signaling server's administrator.
    Enroll(String),
    /// End the agent.
    StopAgent,
}

/// What happened to the last thing the user asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done(Done),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Done {
    Sharing,
    Disconnected,
    SettingsSaved,
    TrustChanged,
    ConsentAnswered,
    PasswordChanged,
    /// A connection code was taken; the agent now uses the server it names.
    Enrolled,
    /// The agent generated this password; it can be shown once.
    PasswordGenerated(String),
    /// The agent agreed to end; it is going.
    AgentStopped,
}

/// Everything the window shows about the agent.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// `None` while there is no connection to an agent.
    pub agent: Option<HelloReply>,
    /// Why there is no connection, when there is none.
    pub problem: Option<String>,
    pub status: Option<Status>,
    pub settings: Option<Settings>,
    pub devices: Option<(String, Vec<lampodesk_trust::Seen>)>,
    pub update_required: bool,
    pub devices_error: Option<String>,
    /// The connection log. `None` from an agent too old to keep one.
    pub log: Option<LogReply>,
    /// Result of the latest command, until the window takes it.
    pub outcome: Option<Outcome>,
    /// Machine-wide installation state. A fixed endpoint can still use a different agent.
    pub service: lampodesk_control::ServiceInfo,
}

/// Where the agent is looked for.
#[derive(Debug, Clone)]
pub enum Endpoint {
    /// Here, whatever else there is: named on the command line.
    Fixed(PathBuf),
    /// The service's agent while the Windows service is installed, this user's at `user`
    /// otherwise. Looked at again on every attempt to connect, so that the window follows an
    /// install or a removal of the service.
    Auto { user: PathBuf },
}

impl Endpoint {
    /// Where to connect now, and whether Windows has the service installed.
    fn now(&self) -> (PathBuf, lampodesk_control::ServiceInfo) {
        let service = lampodesk_control::service_info();
        (self.resolve(service.installed), service)
    }

    fn resolve(&self, installed: bool) -> PathBuf {
        if self.follows_service() && (installed || crate::launch::SERVICE_ONLY) {
            lampodesk_control::service_endpoint()
        } else {
            self.user_path().to_owned()
        }
    }

    pub fn follows_service(&self) -> bool {
        matches!(self, Self::Auto { .. })
    }

    /// The place of an agent of this user's.
    pub fn user_path(&self) -> &std::path::Path {
        match self {
            Endpoint::Fixed(path) | Endpoint::Auto { user: path } => path,
        }
    }
}

#[derive(Clone)]
pub struct Link {
    pub follows_service: bool,
    snapshot: Arc<Mutex<Snapshot>>,
    commands: mpsc::UnboundedSender<Command>,
}

impl Link {
    /// Starts the background thread. `repaint` is called whenever the snapshot changed.
    pub fn start(endpoint: Endpoint, repaint: impl Fn() + Send + Sync + 'static) -> Self {
        let follows_service = endpoint.follows_service();
        let snapshot = Arc::new(Mutex::new(Snapshot {
            service: lampodesk_control::service_info(),
            ..Snapshot::default()
        }));
        let (commands, inbox) = mpsc::unbounded_channel();
        let shared = snapshot.clone();
        std::thread::Builder::new()
            .name("agent-link".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime,
                    Err(e) => {
                        shared.lock().unwrap().problem = Some(format!("could not start: {e}"));
                        return;
                    }
                };
                runtime.block_on(run(endpoint, shared, inbox, Arc::new(repaint)));
            })
            .expect("spawning the agent link thread");
        Self { snapshot, commands, follows_service }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.lock().unwrap().clone()
    }

    /// Show a protocol mismatch once even when native notifications are unavailable.
    pub fn take_update_required(&self) -> bool {
        std::mem::take(&mut self.snapshot.lock().unwrap().update_required)
    }

    /// Takes the result of the latest command, if one has arrived.
    pub fn take_outcome(&self) -> Option<Outcome> {
        self.snapshot.lock().unwrap().outcome.take()
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

type Repaint = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
mod endpoint_tests {
    use super::*;

    #[test]
    fn only_the_default_window_switches_to_the_installed_service() {
        let user = PathBuf::from("agent.sock");
        let automatic = Endpoint::Auto { user: user.clone() };
        let without_service = if crate::launch::SERVICE_ONLY {
            lampodesk_control::service_endpoint()
        } else {
            user.clone()
        };
        assert_eq!(automatic.resolve(false), without_service);
        assert_eq!(automatic.resolve(true), lampodesk_control::service_endpoint());
        assert_eq!(automatic.resolve(false), without_service);

        let preview = Endpoint::Fixed(PathBuf::from("preview.sock"));
        assert!(!preview.follows_service());
        assert_eq!(preview.resolve(false), preview.resolve(true));
        assert_eq!(preview.resolve(true), preview.user_path());
    }
}

fn update(shared: &Mutex<Snapshot>, repaint: &Repaint, change: impl FnOnce(&mut Snapshot)) {
    change(&mut shared.lock().unwrap());
    repaint();
}

async fn run(
    endpoint: Endpoint,
    shared: Arc<Mutex<Snapshot>>,
    mut inbox: mpsc::UnboundedReceiver<Command>,
    repaint: Repaint,
) {
    const RETRY: Duration = Duration::from_secs(1);
    /// Also notices an agent that died without closing the channel.
    const REFRESH: Duration = Duration::from_secs(2);

    loop {
        let (path, service) = endpoint.now();
        match lampodesk_control::connect(&path).await {
            Ok(client) => {
                update(&shared, &repaint, |s| {
                    s.agent = Some(client.agent.clone());
                    s.problem = None;
                    s.service = service;
                });
                serve(&client, &shared, &mut inbox, &repaint, REFRESH, &endpoint, service.installed).await;
                update(&shared, &repaint, |s| {
                    *s = Snapshot {
                        problem: Some("the agent went away".into()),
                        outcome: s.outcome.take(),
                        service,
                        ..Snapshot::default()
                    };
                });
            }
            Err(e) => update(&shared, &repaint, |s| {
                s.problem = Some(format!("{e:#}"));
                s.service = service;
            }),
        }
        // Commands given while there is no agent cannot be carried out; say so instead of
        // letting them fire later, when the user no longer expects it.
        let wait = tokio::time::sleep(RETRY);
        tokio::pin!(wait);
        loop {
            tokio::select! {
                _ = &mut wait => break,
                command = inbox.recv() => match command {
                    Some(_) => update(&shared, &repaint, |s| {
                        s.outcome = Some(Outcome::Failed("no agent is running".into()));
                    }),
                    None => return,
                },
            }
        }
    }
}

/// Whether a refresh also fetches the connection log. It only changes when the agent says
/// something happened, so the periodic refresh leaves it alone.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Log {
    Fetch,
    Keep,
}

async fn refresh(client: &Client, shared: &Mutex<Snapshot>, repaint: &Repaint, log: Log) -> Result<(), ControlError> {
    let status = client.status().await?;
    let settings = client.settings().await?;
    let devices = if log == Log::Fetch {
        Some(client.devices().await)
    } else { None };
    let log = match log {
        Log::Keep => None,
        Log::Fetch => match client.recent_log().await {
            Ok(log) => Some(Some(log)),
            Err(e) if e.code == ControlError::DISCONNECTED => return Err(e),
            // An older agent does not keep one. The rest of the window still works.
            Err(_) => Some(None),
        },
    };
    update(shared, repaint, |s| {
        if let Some(devices) = devices {
            match devices {
                Ok(d) => { s.devices = Some(d); s.devices_error = None; }
                Err(e) => { s.devices = None; s.devices_error = Some(e.message); }
            }
        }
        s.status = Some(status);
        s.settings = Some(settings);
        if let Some(log) = log {
            s.log = log;
        }
    });
    Ok(())
}

async fn carry_out(client: &Client, command: Command) -> Result<Done, ControlError> {
    match command {
        Command::SetSharing(on) => client.set_sharing(on).await.map(|()| Done::Sharing),
        Command::Disconnect(session) => client
            .request(lampodesk_control::Request::DisconnectSession { session })
            .await
            .map(|_| Done::Disconnected),
        Command::ChangeTrust(change) => {
            let result = client.request(lampodesk_control::Request::ChangeTrust { change: change.clone() }).await;
            if result.as_ref().is_err_and(|e| e.code == ControlError::NEEDS_ELEVATION) {
                tokio::task::spawn_blocking(move || crate::launch::change_trust(&change)).await
                    .map_err(|e| ControlError::new(ControlError::INTERNAL, e.to_string()))?
                    .map_err(|e| ControlError::new(ControlError::NEEDS_ELEVATION, e.to_string()))?;
            } else { result?; }
            Ok(Done::TrustChanged)
        }
        Command::SaveSettings(patch) => client.set_settings(patch).await.map(|_| Done::SettingsSaved),
        Command::AnswerConsent { session, allow } => client
            .request(lampodesk_control::Request::AnswerConsent { session, allow })
            .await
            .map(|_| Done::ConsentAnswered),
        Command::Enroll(code) => client.enroll(code).await.map(|_| Done::Enrolled).map_err(|mut e| {
            // An agent from before connection codes says only that it does not know the request.
            if e.code == ControlError::UNKNOWN_REQUEST {
                e.message = "the agent that is running is older than this window and knows no connection codes; restart it".into();
            }
            e
        }),
        Command::StopAgent => client.shutdown().await.map(|()| Done::AgentStopped).map_err(|mut e| {
            if e.code == ControlError::UNKNOWN_REQUEST {
                e.message = "the agent that is running is older than this window and cannot be ended from it; quit it, or restart this machine".into();
            }
            e
        }),
        Command::SetPassword(password) => client.set_password(password).await.map(|reply| match reply.generated {
            Some(generated) => Done::PasswordGenerated(generated),
            None => Done::PasswordChanged,
        }),
    }
}

/// Talks to one agent until the connection is lost.
async fn serve(
    client: &Client,
    shared: &Mutex<Snapshot>,
    inbox: &mut mpsc::UnboundedReceiver<Command>,
    repaint: &Repaint,
    every: Duration,
    endpoint: &Endpoint,
    service: bool,
) {
    let Ok(Some(mut events)) = client.subscribe().await else { return };
    if refresh(client, shared, repaint, Log::Fetch).await.is_err() {
        return;
    }
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    #[cfg(target_os = "macos")]
    let mut server_requested = false;
    loop {
        // Keep this on the same connection as the permission notification. A stale
        // snapshot must never cause a shutdown of an agent that took its place.
        #[cfg(target_os = "macos")]
        if !inbox.is_closed() && inbox.is_empty() {
            let requested = std::mem::take(&mut server_requested);
            let candidate = shared.lock().unwrap().status.as_ref().and_then(|s| relaunch::reason(s, requested));
            if let Some(reason) = candidate {
                let Ok(current) = client.status().await else { return };
                if relaunch::reason(&current, requested) == Some(reason) && inbox.is_empty() && !inbox.is_closed() {
                    if let Err(e) = relaunch::restart(client, &mut events, reason).await {
                        log::warn!("agent restart failed: {e:#}");
                        update(shared, repaint, |s| s.outcome = Some(Outcome::Failed(format!("{e:#}"))));
                    }
                    return;
                }
            }
        }
        tokio::select! {
            event = events.recv() => {
                // Events say that something changed; the status says what is true now.
                if matches!(event, Some(lampodesk_control::Event::UpdateRequired)) {
                    update(shared, repaint, |s| s.update_required = true);
                    crate::notify::show("lampodesk", "접속 버전이 다릅니다. 양쪽 앱을 업데이트하세요. / Update both apps.");
                }
                if event.is_none() || refresh(client, shared, repaint, Log::Fetch).await.is_err() {
                    return;
                }
            }
            _ = tick.tick() => {
                // A fixed profile keeps its agent across machine-wide service changes.
                let current = lampodesk_control::service_info();
                if endpoint.follows_service() && current.installed != service {
                    return;
                }
                shared.lock().unwrap().service = current;
                if refresh(client, shared, repaint, Log::Keep).await.is_err() {
                    return;
                }
            }
            command = inbox.recv() => {
                let Some(command) = command else { return };
                #[cfg(target_os = "macos")]
                let connects = relaunch::connects(&command);
                let outcome = match carry_out(client, command).await {
                    Ok(done) => Outcome::Done(done),
                    Err(e) if e.code == ControlError::DISCONNECTED => return,
                    Err(e) => Outcome::Failed(e.message),
                };
                #[cfg(target_os = "macos")]
                if connects && matches!(outcome, Outcome::Done(_)) {
                    server_requested = true;
                }
                update(shared, repaint, |s| s.outcome = Some(outcome));
                if refresh(client, shared, repaint, Log::Fetch).await.is_err() {
                    return;
                }
            }
        }
    }
}
