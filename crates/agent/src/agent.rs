//! The agent's state: whether this machine is shared, how far that has got, and who is connected.
//!
//! The agent is the only thing that reads or writes the configuration. Controllers ask it over
//! the control channel and never see a secret, apart from a password the agent has just
//! generated for them.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use lampodesk_control::{
    AgentState, ControlError, Event, Handler, HelloReply, Mode, PasswordReply, Request, SessionInfo, Settings,
    SettingsPatch, Status, PROTOCOL,
};
use lampodesk_core::config::{random_password, Config, MIN_PASSWORD_LEN};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};

use crate::backend::{BackendEvent, HostBackend};
use crate::history::History;

pub struct Agent {
    me: Weak<Agent>,
    config_path: PathBuf,
    backend: Box<dyn HostBackend>,
    events: broadcast::Sender<Event>,
    inner: Mutex<Inner>,
}

struct Inner {
    config: Config,
    state: AgentState,
    detail: Option<String>,
    sessions: Vec<SessionInfo>,
    /// Counts starts and stops of the backend. An event from an earlier start is stale.
    generation: u64,
    history: History,
}

/// The connection log lives beside the configuration.
fn history_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("connections.jsonl")
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn internal(e: anyhow::Error) -> ControlError {
    ControlError::new(ControlError::INTERNAL, format!("{e:#}"))
}

fn invalid(message: impl Into<String>) -> ControlError {
    ControlError::new(ControlError::INVALID, message)
}

fn reply<T: serde::Serialize>(value: T) -> Result<Value, ControlError> {
    serde_json::to_value(value).map_err(|e| internal(e.into()))
}

impl Agent {
    /// Loads the configuration, creating this host's identity on first use, and starts sharing
    /// if it was on when the agent last ran.
    pub fn open(config_path: &Path, backend: Box<dyn HostBackend>) -> Result<Arc<Self>> {
        let mut config = Config::load(config_path)?;
        config.check_host_password()?;
        if config.ensure_host_identity() {
            config.save(config_path)?;
            log::info!("created a new host identity in {}", config_path.display());
        }
        let resume = config.host.sharing && backend.supported();
        let history = History::load(history_path(config_path), unix_now());
        let agent = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            config_path: config_path.to_path_buf(),
            backend,
            events: broadcast::channel(64).0,
            inner: Mutex::new(Inner {
                config,
                state: AgentState::Off,
                detail: None,
                sessions: Vec::new(),
                generation: 0,
                history,
            }),
        });
        if resume {
            agent.begin();
        }
        Ok(agent)
    }

    pub fn status(&self) -> Status {
        let inner = self.inner.lock().unwrap();
        Status {
            state: inner.state,
            detail: inner.detail.clone(),
            device_id: inner.config.host.device_id.clone(),
            signal_url: inner.config.signal_url.clone(),
            sharing: inner.state != AgentState::Off,
            host_supported: self.backend.supported(),
            sessions: inner.sessions.clone(),
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            mode: Mode::User,
        }
    }

    fn emit_state(&self, inner: &Inner) {
        let _ = self.events.send(Event::State {
            state: inner.state,
            device_id: inner.config.host.device_id.clone(),
            detail: inner.detail.clone(),
        });
    }

    /// Starts the backend with the current configuration.
    fn begin(&self) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let generation = {
            let mut inner = self.inner.lock().unwrap();
            inner.generation += 1;
            inner.sessions.clear();
            match self.backend.start(&inner.config, tx) {
                Ok(()) => {
                    inner.state = AgentState::Connecting;
                    inner.detail = None;
                }
                Err(e) => {
                    inner.state = AgentState::Error;
                    inner.detail = Some(format!("{e:#}"));
                }
            }
            self.emit_state(&inner);
            inner.generation
        };
        let me = self.me.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                let Some(agent) = me.upgrade() else { break };
                agent.on_backend_event(generation, event);
            }
        });
    }

    /// Stops the backend and forgets its sessions.
    fn halt(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.generation += 1;
        self.backend.stop();
        inner.sessions.clear();
        // A stopped host reports no endings of its own.
        inner.history.close_all("sharing was stopped on this machine", unix_now());
        inner.state = AgentState::Off;
        inner.detail = None;
        self.emit_state(&inner);
    }

    fn restart_if_sharing(&self) {
        let sharing = self.inner.lock().unwrap().state != AgentState::Off;
        if sharing {
            self.halt();
            self.begin();
        }
    }

    fn on_backend_event(&self, generation: u64, event: BackendEvent) {
        let mut inner = self.inner.lock().unwrap();
        if generation != inner.generation {
            return;
        }
        match event {
            BackendEvent::Registered => {
                inner.state = if inner.sessions.is_empty() { AgentState::Waiting } else { AgentState::InSession };
                inner.detail = None;
            }
            // A session is peer to peer and outlives the signaling connection.
            BackendEvent::Reconnecting => {
                if inner.sessions.is_empty() {
                    inner.state = AgentState::Connecting;
                }
            }
            BackendEvent::Refused(reason) => {
                inner.state = AgentState::Error;
                inner.detail = Some(reason);
            }
            BackendEvent::SessionStarted { session, address } => {
                let started_unix = unix_now();
                inner.history.session_started(&session, &address, started_unix);
                let info = SessionInfo { session, address, started_unix };
                inner.sessions.push(info.clone());
                inner.state = AgentState::InSession;
                let _ = self.events.send(Event::SessionStarted(info));
            }
            BackendEvent::SessionEnded { session, reason } => {
                inner.history.session_ended(&session, &reason, unix_now());
                inner.sessions.retain(|s| s.session != session);
                if inner.sessions.is_empty() && inner.state == AgentState::InSession {
                    inner.state = AgentState::Waiting;
                }
                let _ = self.events.send(Event::SessionEnded { session, reason });
            }
            BackendEvent::AuthFailed { address, recent_failures } => {
                inner.history.auth_failed(&address, recent_failures, unix_now());
                let _ = self.events.send(Event::AuthFailed { address, recent_failures });
                return;
            }
        }
        self.emit_state(&inner);
    }

    /// Changes the configuration and writes it to disk; nothing is kept if the write fails.
    fn update_config(&self, change: impl FnOnce(&mut Config)) -> Result<(), ControlError> {
        let mut inner = self.inner.lock().unwrap();
        let mut config = inner.config.clone();
        change(&mut config);
        config.save(&self.config_path).map_err(internal)?;
        inner.config = config;
        Ok(())
    }

    fn set_sharing(&self, on: bool) -> Result<(), ControlError> {
        if on && !self.backend.supported() {
            return Err(ControlError::new(
                ControlError::UNSUPPORTED,
                "sharing this machine's screen is not available in this build",
            ));
        }
        self.update_config(|config| config.host.sharing = on)?;
        let state = self.inner.lock().unwrap().state;
        match (on, state) {
            (true, AgentState::Off) => self.begin(),
            // Sharing is on but not working. Asking again is how the user retries.
            (true, AgentState::Error) => {
                self.halt();
                self.begin();
            }
            (false, state) if state != AgentState::Off => self.halt(),
            _ => {}
        }
        Ok(())
    }

    fn settings(&self) -> Settings {
        let inner = self.inner.lock().unwrap();
        Settings {
            signal_url: inner.config.signal_url.clone(),
            allow_input: inner.config.host.allow_input,
            allow_clipboard: inner.config.host.allow_clipboard,
            allow_file_transfer: inner.config.host.allow_file_transfer,
        }
    }

    fn set_settings(&self, patch: SettingsPatch) -> Result<Settings, ControlError> {
        if let Some(url) = &patch.signal_url {
            let host = url.strip_prefix("wss://").or_else(|| url.strip_prefix("ws://")).unwrap_or("");
            if host.is_empty() || host.starts_with('/') || url.chars().any(char::is_whitespace) {
                return Err(invalid("the signaling server address must look like wss://host or ws://host:port"));
            }
        }
        let before = self.settings();
        self.update_config(|config| {
            if let Some(url) = patch.signal_url {
                config.signal_url = url;
            }
            if let Some(allow) = patch.allow_input {
                config.host.allow_input = allow;
            }
            if let Some(allow) = patch.allow_clipboard {
                config.host.allow_clipboard = allow;
            }
            if let Some(allow) = patch.allow_file_transfer {
                config.host.allow_file_transfer = allow;
            }
        })?;
        // The backend works from the configuration it was started with, so a change means a
        // restart, which disconnects whoever is connected. Saving the same values must not.
        let after = self.settings();
        if after != before {
            self.restart_if_sharing();
        }
        Ok(after)
    }

    fn set_password(&self, password: Option<String>) -> Result<PasswordReply, ControlError> {
        let (password, generated) = match password {
            Some(given) => {
                let given = given.trim().to_string();
                if given.chars().count() < MIN_PASSWORD_LEN {
                    return Err(invalid(format!("the password must be at least {MIN_PASSWORD_LEN} characters")));
                }
                (given, None)
            }
            None => {
                let generated = random_password();
                (generated.clone(), Some(generated))
            }
        };
        self.update_config(|config| config.host.password = password)?;
        // Whoever is connected got in with the old password.
        self.backend.disconnect(None);
        self.restart_if_sharing();
        Ok(PasswordReply { generated })
    }
}

#[async_trait::async_trait]
impl Handler for Agent {
    fn hello(&self) -> HelloReply {
        HelloReply { protocol: PROTOCOL, agent_version: env!("CARGO_PKG_VERSION").to_string(), mode: Mode::User }
    }

    async fn handle(&self, request: Request) -> Result<Value, ControlError> {
        match request {
            Request::Status => reply(self.status()),
            Request::SetSharing { on } => self.set_sharing(on).map(|()| json!({})),
            Request::GetSettings => reply(self.settings()),
            Request::SetSettings { settings } => reply(self.set_settings(settings)?),
            Request::SetPassword { password } => reply(self.set_password(password)?),
            Request::DisconnectSession { session } => {
                self.backend.disconnect(Some(&session));
                Ok(json!({}))
            }
            Request::RecentLog => reply(self.inner.lock().unwrap().history.recent()),
            Request::AnswerConsent { .. } => {
                Err(ControlError::new(ControlError::NOT_IMPLEMENTED, "this agent does not do that yet"))
            }
            // The connection answers these itself.
            Request::Hello { .. } | Request::Subscribe => {
                Err(ControlError::new(ControlError::BAD_REQUEST, "not valid here"))
            }
        }
    }

    fn events(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use lampodesk_control::{LogEntry, LogKind, LogReply};

    use super::*;
    use crate::backend::Unsupported;

    #[derive(Default)]
    struct Calls {
        /// The password each start was given, and where that start reports to.
        starts: Vec<(String, mpsc::UnboundedSender<BackendEvent>)>,
        stops: usize,
        disconnects: Vec<Option<String>>,
        fail_start: bool,
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<Calls>>);

    impl Fake {
        fn send(&self, event: BackendEvent) {
            let calls = self.0.lock().unwrap();
            calls.starts.last().expect("the backend was started").1.send(event).unwrap();
        }
    }

    impl HostBackend for Fake {
        fn supported(&self) -> bool {
            true
        }

        fn start(&self, config: &Config, events: mpsc::UnboundedSender<BackendEvent>) -> Result<()> {
            let mut calls = self.0.lock().unwrap();
            if calls.fail_start {
                anyhow::bail!("no usable encoder");
            }
            calls.starts.push((config.host.password.clone(), events));
            Ok(())
        }

        fn stop(&self) {
            self.0.lock().unwrap().stops += 1;
        }

        fn disconnect(&self, session: Option<&str>) {
            self.0.lock().unwrap().disconnects.push(session.map(str::to_string));
        }
    }

    fn config_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ldk-agent-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("config.toml")
    }

    /// A configuration with an identity and sharing switched as given.
    fn seeded(tag: &str, sharing: bool) -> PathBuf {
        let path = config_path(tag);
        let mut config = Config::default();
        config.ensure_host_identity();
        config.host.sharing = sharing;
        config.save(&path).unwrap();
        path
    }

    async fn settle(agent: &Agent, want: AgentState) -> Status {
        for _ in 0..200 {
            let status = agent.status();
            if status.state == want {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the agent never reached {want:?}; it is {:?}", agent.status().state);
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn sharing_follows_the_switch_through_a_whole_session() {
        let path = seeded("switch", false);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        let status = agent.status();
        assert_eq!((status.state, status.sharing, status.host_supported), (AgentState::Off, false, true));
        assert!(fake.0.lock().unwrap().starts.is_empty(), "nothing is shared until asked");

        agent.handle(Request::SetSharing { on: true }).await.unwrap();
        assert_eq!(agent.status().state, AgentState::Connecting);
        fake.send(BackendEvent::Registered);
        settle(&agent, AgentState::Waiting).await;

        fake.send(BackendEvent::SessionStarted { session: "s1".into(), address: "203.0.113.24".into() });
        let status = settle(&agent, AgentState::InSession).await;
        assert_eq!(status.sessions.len(), 1);
        assert_eq!(status.sessions[0].address, "203.0.113.24");

        // Losing the signaling server does not end a session that is already peer to peer.
        fake.send(BackendEvent::Reconnecting);
        fake.send(BackendEvent::SessionEnded { session: "s1".into(), reason: "viewer disconnected".into() });
        let status = settle(&agent, AgentState::Waiting).await;
        assert!(status.sessions.is_empty());

        agent.handle(Request::SetSharing { on: false }).await.unwrap();
        let status = agent.status();
        assert_eq!((status.state, status.sharing), (AgentState::Off, false));
        assert_eq!(fake.0.lock().unwrap().stops, 1);
        cleanup(&path);
    }

    #[tokio::test]
    async fn the_switch_survives_a_restart() {
        let path = seeded("restart", false);
        let agent = Agent::open(&path, Box::new(Fake::default())).unwrap();
        agent.handle(Request::SetSharing { on: true }).await.unwrap();
        drop(agent);

        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        assert_eq!(agent.status().state, AgentState::Connecting, "sharing resumes on its own");
        assert_eq!(fake.0.lock().unwrap().starts.len(), 1);
        agent.handle(Request::SetSharing { on: false }).await.unwrap();
        drop(agent);

        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        assert_eq!(agent.status().state, AgentState::Off);
        assert!(fake.0.lock().unwrap().starts.is_empty());
        cleanup(&path);
    }

    #[tokio::test]
    async fn events_from_a_stopped_start_are_ignored() {
        let path = seeded("stale", true);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        let old = fake.0.lock().unwrap().starts[0].1.clone();
        agent.handle(Request::SetSharing { on: false }).await.unwrap();

        let _ = old.send(BackendEvent::Registered);
        let _ = old.send(BackendEvent::SessionStarted { session: "ghost".into(), address: "198.51.100.7".into() });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let status = agent.status();
        assert_eq!(status.state, AgentState::Off);
        assert!(status.sessions.is_empty());
        cleanup(&path);
    }

    #[tokio::test]
    async fn failures_to_share_are_reported_as_an_error_state() {
        let path = seeded("errors", true);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        fake.send(BackendEvent::Refused("device id is owned by another host".into()));
        let status = settle(&agent, AgentState::Error).await;
        assert_eq!(status.detail.as_deref(), Some("device id is owned by another host"));
        assert!(status.sharing, "the switch is still on; it just does not work");

        // Switching on again is how the user retries.
        agent.handle(Request::SetSharing { on: true }).await.unwrap();
        assert_eq!(agent.status().state, AgentState::Connecting);
        assert_eq!(fake.0.lock().unwrap().starts.len(), 2);

        agent.handle(Request::SetSharing { on: false }).await.unwrap();
        fake.0.lock().unwrap().fail_start = true;
        agent.handle(Request::SetSharing { on: true }).await.unwrap();
        let status = agent.status();
        assert_eq!(status.state, AgentState::Error);
        assert!(status.detail.unwrap().contains("no usable encoder"));
        cleanup(&path);
    }

    #[tokio::test]
    async fn a_build_without_a_host_says_so() {
        // Sharing is on in the file, as it is by default.
        let path = seeded("nohost", true);
        let agent = Agent::open(&path, Box::new(Unsupported)).unwrap();
        let status = agent.status();
        assert_eq!((status.state, status.sharing, status.host_supported), (AgentState::Off, false, false));
        let error = agent.handle(Request::SetSharing { on: true }).await.unwrap_err();
        assert_eq!(error.code, ControlError::UNSUPPORTED);
        // Switching off is always allowed.
        agent.handle(Request::SetSharing { on: false }).await.unwrap();
        cleanup(&path);
    }

    #[tokio::test]
    async fn passwords_are_checked_stored_and_never_echoed() {
        let path = seeded("password", true);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        let original = Config::load(&path).unwrap().host.password;

        let error = agent.handle(Request::SetPassword { password: Some(" short ".into()) }).await.unwrap_err();
        assert_eq!(error.code, ControlError::INVALID);
        assert_eq!(Config::load(&path).unwrap().host.password, original);

        let chosen = "correct horse battery";
        let reply = agent.handle(Request::SetPassword { password: Some(chosen.into()) }).await.unwrap();
        assert_eq!(reply, json!({}), "a password the caller chose is not sent back");
        assert_eq!(Config::load(&path).unwrap().host.password, chosen);
        {
            let calls = fake.0.lock().unwrap();
            assert_eq!(calls.disconnects, vec![None], "everyone connected is dropped");
            assert_eq!(calls.starts.len(), 2, "the backend is restarted");
            assert_eq!(calls.starts[1].0, chosen, "with the new password");
        }

        let reply = agent.handle(Request::SetPassword { password: None }).await.unwrap();
        let generated = reply["generated"].as_str().expect("a generated password is shown once").to_string();
        assert!(generated.chars().count() >= MIN_PASSWORD_LEN);
        assert_eq!(Config::load(&path).unwrap().host.password, generated);

        // Nothing else a controller can ask for contains it.
        for request in [Request::Status, Request::GetSettings] {
            let text = agent.handle(request).await.unwrap().to_string();
            assert!(!text.contains(&generated) && !text.contains("password") && !text.contains("token"), "{text}");
        }
        cleanup(&path);
    }

    #[tokio::test]
    async fn settings_are_validated_saved_and_applied() {
        let path = seeded("settings", true);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();

        for bad in ["http://signal.example.com", "wss://", "signal.example.com", "wss://a b"] {
            let patch = SettingsPatch { signal_url: Some(bad.into()), ..Default::default() };
            let error = agent.handle(Request::SetSettings { settings: patch }).await.unwrap_err();
            assert_eq!(error.code, ControlError::INVALID, "{bad}");
        }
        assert_eq!(fake.0.lock().unwrap().starts.len(), 1, "a refused change restarts nothing");

        let patch = SettingsPatch {
            signal_url: Some("wss://signal.example.com".into()),
            allow_input: Some(false),
            ..Default::default()
        };
        let reply = agent.handle(Request::SetSettings { settings: patch }).await.unwrap();
        assert_eq!(reply["signal_url"], "wss://signal.example.com");
        assert_eq!(reply["allow_input"], false);
        assert_eq!(reply["allow_clipboard"], true, "untouched settings keep their value");

        let saved = Config::load(&path).unwrap();
        assert_eq!(saved.signal_url, "wss://signal.example.com");
        assert!(!saved.host.allow_input);
        assert_eq!(fake.0.lock().unwrap().starts.len(), 2, "the backend picks up the change");
        assert_eq!(agent.status().signal_url, "wss://signal.example.com");

        // Saving what is already set, or nothing at all, must not disconnect anyone.
        let same = SettingsPatch { signal_url: Some("wss://signal.example.com".into()), allow_input: Some(false), ..Default::default() };
        agent.handle(Request::SetSettings { settings: same }).await.unwrap();
        agent.handle(Request::SetSettings { settings: SettingsPatch::default() }).await.unwrap();
        let calls = fake.0.lock().unwrap();
        assert_eq!((calls.starts.len(), calls.stops), (2, 1), "an unchanged configuration restarts nothing");
        cleanup(&path);
    }

    #[tokio::test]
    async fn requests_this_agent_does_not_do_yet_say_so() {
        let path = seeded("later", false);
        let agent = Agent::open(&path, Box::new(Fake::default())).unwrap();
        let request = Request::AnswerConsent { session: "s".into(), allow: true };
        assert_eq!(agent.handle(request).await.unwrap_err().code, ControlError::NOT_IMPLEMENTED);
        cleanup(&path);
    }

    async fn log_of(agent: &Agent) -> LogReply {
        serde_json::from_value(agent.handle(Request::RecentLog).await.unwrap()).unwrap()
    }

    /// Waits until the newest log entry satisfies `want`.
    async fn log_settles(agent: &Agent, want: impl Fn(&LogEntry) -> bool) -> LogReply {
        for _ in 0..200 {
            let log = log_of(agent).await;
            if log.entries.first().is_some_and(&want) {
                return log;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the log never got there: {:?}", log_of(agent).await);
    }

    #[tokio::test]
    async fn connections_and_failed_attempts_are_logged() {
        let path = seeded("log", true);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        assert!(log_of(&agent).await.entries.is_empty());

        fake.send(BackendEvent::Registered);
        fake.send(BackendEvent::AuthFailed { address: "198.51.100.7".into(), recent_failures: 1 });
        fake.send(BackendEvent::SessionStarted { session: "s1".into(), address: "203.0.113.24".into() });
        let log = log_settles(&agent, |e| e.kind == LogKind::Session && e.ongoing).await;
        assert_eq!(log.entries.len(), 2);
        assert_eq!(log.entries[0].address, "203.0.113.24");
        assert_eq!((log.entries[1].kind, log.entries[1].recent_failures), (LogKind::AuthFailed, Some(1)));

        fake.send(BackendEvent::SessionEnded { session: "s1".into(), reason: "viewer disconnected".into() });
        let log = log_settles(&agent, |e| !e.ongoing).await;
        assert_eq!(log.entries[0].reason.as_deref(), Some("viewer disconnected"));
        assert!(log.entries[0].ended_unix.is_some());

        // Switching sharing off stops the host, which reports no endings of its own.
        fake.send(BackendEvent::SessionStarted { session: "s2".into(), address: "203.0.113.24".into() });
        log_settles(&agent, |e| e.ongoing).await;
        agent.handle(Request::SetSharing { on: false }).await.unwrap();
        let log = log_of(&agent).await;
        assert_eq!(log.entries.len(), 3);
        assert!(!log.entries[0].ongoing && log.entries[0].ended_unix.is_some());
        drop(agent);

        // The log outlives the agent, and holds no secret.
        let agent = Agent::open(&path, Box::new(Fake::default())).unwrap();
        assert_eq!(log_of(&agent).await.entries.len(), 3);
        let stored = std::fs::read_to_string(history_path(&path)).unwrap();
        let password = Config::load(&path).unwrap().host.password;
        assert!(!stored.contains(&password) && !stored.contains("password") && !stored.contains("token"), "{stored}");
        cleanup(&path);
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn a_controller_drives_the_agent_over_the_control_channel() {
        let path = seeded("socket", false);
        let endpoint = path.with_file_name("a.sock");
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        let handler: Arc<dyn Handler> = agent.clone();
        let serving = endpoint.clone();
        tokio::spawn(async move { lampodesk_control::serve(&serving, handler).await });

        let mut client = None;
        for _ in 0..200 {
            if let Ok(connected) = lampodesk_control::connect(&endpoint).await {
                client = Some(connected);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let client = client.expect("the agent is listening");
        assert_eq!(client.agent.mode, Mode::User);
        let mut events = client.subscribe().await.unwrap().unwrap();

        client.set_sharing(true).await.unwrap();
        fake.send(BackendEvent::Registered);
        let mut seen = Vec::new();
        while seen.last() != Some(&AgentState::Waiting) {
            match tokio::time::timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap() {
                Event::State { state, .. } => seen.push(state),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(seen, vec![AgentState::Connecting, AgentState::Waiting]);
        let status = client.status().await.unwrap();
        assert_eq!((status.state, status.sharing), (AgentState::Waiting, true));
        assert_eq!(status.device_id.len(), 9);
        cleanup(&path);
    }
}
