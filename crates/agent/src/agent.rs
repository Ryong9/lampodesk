//! The agent's state: whether this machine is shared, how far that has got, and who is connected.
//!
//! The agent is the only thing that reads or writes the configuration. Controllers ask it over
//! the control channel and never see a secret, apart from a password the agent has just
//! generated for them.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use lampodesk_control::{
    AgentState, ConsentInfo, ControlError, Event, Handler, HelloReply, LogKind, Mode, PasswordReply, Peer, Request,
    SessionInfo, Settings, SettingsPatch, Status, PROTOCOL,
};
use lampodesk_core::config::{random_password, Config, MIN_PASSWORD_LEN};
use lampodesk_core::logging;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};

use crate::backend::{BackendEvent, ConsentEnd, HostBackend};
use crate::history::History;

#[cfg(target_os = "macos")]
pub(crate) mod screen_recording;
#[cfg(target_os = "macos")]
pub(crate) mod lan_recovery;

pub struct Agent {
    me: Weak<Agent>,
    config_path: PathBuf,
    backend: Box<dyn HostBackend>,
    events: broadcast::Sender<Event>,
    inner: Mutex<Inner>,
    /// Told when a controller has asked the agent to end.
    shutdown: tokio::sync::Notify,
    #[cfg(target_os = "macos")]
    check_lan: tokio::sync::Notify,
    /// This agent runs with administrator rights. See [`Agent::admit`] for what that changes.
    elevated: bool,
    /// Whether this is the agent of the Windows service, which runs as SYSTEM.
    mode: Mode,
}

struct Inner {
    config: Config,
    state: AgentState,
    detail: Option<String>,
    sessions: Vec<SessionInfo>,
    /// Whether the signaling server knows this machine right now. A session goes on without
    /// that, but nobody new can connect, and the state must not say "waiting" then.
    registered: bool,
    /// Viewers that proved the password and wait for this machine's user.
    consents: Vec<ConsentInfo>,
    /// Counts starts and stops of the backend. An event from an earlier start is stale.
    generation: u64,
    #[cfg(target_os = "macos")]
    lan: lan_recovery::Recovery,
    history: History,
}

/// How long the agent waits after answering a request to end, for the answer to get out.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(200);

/// How often the connection log is looked through for entries past their time.
const LOG_EXPIRY_CHECK: Duration = Duration::from_secs(60 * 60);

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

/// The settings in a change that decide who may connect to this machine or what they may do,
/// by name, for the record: that they were changed, not to what.
fn access_settings(patch: &SettingsPatch) -> Vec<&'static str> {
    [
        (patch.signal_url.is_some(), "the signaling server"),
        (patch.signal_lan_ip.is_some(), "the signaling server LAN address"),
        (patch.allow_input.is_some(), "keyboard and mouse control"),
        (patch.allow_clipboard.is_some(), "clipboard sharing"),
        (patch.allow_file_transfer.is_some(), "file transfer"),
        (patch.require_consent.is_some(), "asking before a viewer is let in"),
    ]
    .into_iter()
    .filter_map(|(changed, name)| changed.then_some(name))
    .collect()
}

fn reply<T: serde::Serialize>(value: T) -> Result<Value, ControlError> {
    serde_json::to_value(value).map_err(|e| internal(e.into()))
}

impl Agent {
    /// Loads the configuration, creating this host's identity on first use, and starts sharing
    /// if it was on when the agent last ran.
    #[cfg(test)]
    pub fn open(config_path: &Path, backend: Box<dyn HostBackend>) -> Result<Arc<Self>> {
        Self::open_in(config_path, backend, false, Mode::User)
    }

    /// [`Agent::open`] for an agent that runs with administrator rights, or not.
    #[cfg(test)]
    pub fn open_as(config_path: &Path, backend: Box<dyn HostBackend>, elevated: bool) -> Result<Arc<Self>> {
        Self::open_in(config_path, backend, elevated, Mode::User)
    }

    /// [`Agent::open_as`] for an agent that is the Windows service's ([`Mode::Service`]), or not.
    pub fn open_in(config_path: &Path, backend: Box<dyn HostBackend>, elevated: bool, mode: Mode) -> Result<Arc<Self>> {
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
            shutdown: tokio::sync::Notify::new(),
            #[cfg(target_os = "macos")]
            check_lan: tokio::sync::Notify::new(),
            inner: Mutex::new(Inner {
                config,
                state: AgentState::Off,
                detail: None,
                sessions: Vec::new(),
                registered: false,
                consents: Vec::new(),
                generation: 0,
                #[cfg(target_os = "macos")]
                lan: Default::default(),
                history,
            }),
            elevated,
            mode,
        });
        if resume {
            agent.begin();
        }
        Self::expire_log_hourly(Arc::downgrade(&agent));
        Ok(agent)
    }

    /// Resolves once a controller has asked the agent to end.
    pub async fn ended(&self) {
        self.shutdown.notified().await;
    }

    /// Drops connection log entries past their time while the agent runs, which may be for
    /// weeks with nobody connecting and so nothing new recorded.
    fn expire_log_hourly(me: Weak<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        runtime.spawn(async move {
            let mut tick = tokio::time::interval(LOG_EXPIRY_CHECK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(agent) = me.upgrade() else { break };
                agent.inner.lock().unwrap().history.expire(unix_now());
            }
        });
    }

    pub fn status(&self) -> Status {
        let inner = self.inner.lock().unwrap();
        Status {
            state: inner.state,
            detail: inner.detail.clone(),
            device_id: inner.config.registered_device_id().unwrap_or_default().to_string(),
            signal_url: inner.config.signal_url.clone(),
            sharing: inner.state != AgentState::Off,
            host_supported: self.backend.supported(),
            sessions: inner.sessions.clone(),
            consent_requests: inner.consents.clone(),
            agent_version: lampodesk_buildinfo::VERSION.to_string(),
            mode: self.mode,
            elevated: self.elevated,
        }
    }

    /// The configuration the host is started with. An elevated agent of the user receives no
    /// files: it would write them with administrator rights into a folder that the
    /// configuration, and the user's own settings for where Downloads is, name. Programs
    /// without those rights can change both, and would choose where. The service's agent runs as
    /// SYSTEM, and its host writes them with the signed-in user's rights instead
    /// (lampodesk_host's `user` module). Its host also shares the clipboard only on the ordinary
    /// desktop, not on the lock or sign-in screen.
    fn host_config(&self, config: &Config) -> Config {
        let mut config = config.clone();
        if self.elevated && self.mode != Mode::Service && config.host.allow_file_transfer {
            log::info!("receiving files is off while the agent runs with administrator rights");
            config.host.allow_file_transfer = false;
        }
        config
    }

    fn emit_state(&self, inner: &Inner) {
        let _ = self.events.send(Event::State {
            state: inner.state,
            device_id: inner.config.registered_device_id().unwrap_or_default().to_string(),
            detail: inner.detail.clone(),
        });
    }

    /// Starts the backend with the current configuration.
    fn begin(&self) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let generation = {
            let mut inner = self.inner.lock().unwrap();
            inner.generation += 1;
            #[cfg(target_os = "macos")]
            inner.lan.reset();
            inner.sessions.clear();
            inner.registered = false;
            inner.consents.clear();
            match self.backend.start(&self.host_config(&inner.config), tx) {
                Ok(()) => {
                    inner.state = AgentState::Connecting;
                    inner.detail = None;
                }
                Err(e) => {
                    inner.state = AgentState::Error;
                    let reason = format!("{e:#}");
                    #[cfg(target_os = "macos")]
                    let reason = if reason == lampodesk_host::permissions::SCREEN_RECORDING_HELP {
                        screen_recording::watch(self.me.clone(), inner.generation).to_string()
                    } else {
                        reason
                    };
                    inner.detail = Some(format!("{}{reason}", lampodesk_control::HOST_START_ERROR));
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
        inner.registered = false;
        inner.consents.clear();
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

    /// Takes the id the signaling server gave this machine in place of its own, which is
    /// another machine's there: written down, and the backend started again under it.
    fn take_assigned_id(&self, generation: u64, device_id: String) {
        if generation != self.inner.lock().unwrap().generation {
            return;
        }
        let mut known = None;
        let written = self.update_config(|config| known = config.take_assigned_id(&device_id));
        match (written, known) {
            (Ok(()), Some(known)) => {
                if known {
                    log::warn!("this machine's id changed to {device_id}: whoever connects to it needs the new one");
                } else {
                    log::info!("the id this machine drew was another's; it is {device_id}");
                }
                self.restart_if_sharing();
            }
            // Not an id, or one that could not be written down: starting again would only be
            // given another. The backend has stopped, and that is said.
            (written, _) => {
                let mut inner = self.inner.lock().unwrap();
                inner.state = AgentState::Error;
                inner.detail = Some(match written {
                    Err(e) => format!("the id the signaling server gave could not be saved: {}", e.message),
                    Ok(()) => "the signaling server gave this machine an id it cannot use".into(),
                });
                self.emit_state(&inner);
            }
        }
    }

    fn on_backend_event(&self, generation: u64, event: BackendEvent) {
        let event = match event {
            BackendEvent::IdAssigned(device_id) => return self.take_assigned_id(generation, device_id),
            event => event,
        };
        let mut inner = self.inner.lock().unwrap();
        if generation != inner.generation {
            return;
        }
        #[cfg(target_os = "macos")]
        if inner.lan.observe(&event, std::time::Instant::now()) {
            self.check_lan.notify_one();
        }
        match event {
            BackendEvent::IdAssigned(_) => unreachable!("taken above"),
            BackendEvent::UpdateRequired { address } => {
                inner.history.update_required(&address, unix_now());
                let _ = self.events.send(Event::UpdateRequired);
                return;
            }
            BackendEvent::Registered => {
                inner.registered = true;
                inner.state = if inner.sessions.is_empty() { AgentState::Waiting } else { AgentState::InSession };
                inner.detail = None;
                // The server took this id as this machine's: from now on it is shown.
                if inner.config.note_registered() {
                    if let Err(e) = inner.config.save(&self.config_path) {
                        log::warn!("could not note that the id is registered: {e:#}");
                    }
                }
            }
            // A session is peer to peer and outlives the signaling connection.
            BackendEvent::Reconnecting => {
                inner.registered = false;
                inner.detail = Some("signaling connection unavailable; retrying".into());
                if inner.sessions.is_empty() {
                    inner.state = AgentState::Connecting;
                }
            }
            BackendEvent::Refused(reason) => {
                inner.state = AgentState::Error;
                inner.detail = Some(reason);
            }
            BackendEvent::SessionStarted { session, address, device } => {
                let started_unix = unix_now();
                inner.history.session_started(&session, &address, started_unix, device);
                let info = SessionInfo { session, address, started_unix };
                inner.sessions.push(info.clone());
                inner.state = AgentState::InSession;
                let _ = self.events.send(Event::SessionStarted(info));
            }
            BackendEvent::SessionEnded { session, reason } => {
                inner.history.session_ended(&session, &reason, unix_now());
                inner.sessions.retain(|s| s.session != session);
                if inner.sessions.is_empty() && inner.state == AgentState::InSession {
                    // "Waiting" only if a viewer could in fact connect now.
                    inner.state = if inner.registered { AgentState::Waiting } else { AgentState::Connecting };
                }
                let _ = self.events.send(Event::SessionEnded { session, reason });
            }
            BackendEvent::AuthFailed { address, recent_failures } => {
                inner.history.auth_failed(&address, recent_failures, unix_now());
                let _ = self.events.send(Event::AuthFailed { address, recent_failures });
                return;
            }
            // Nothing about the state changed, but controllers look at the log again.
            BackendEvent::FileReceived { session, file } => inner.history.file(LogKind::FileReceived, &session, &file, unix_now()),
            BackendEvent::FileGiven { session, file } => inner.history.file(LogKind::FileGiven, &session, &file, unix_now()),
            BackendEvent::ConsentRequested { session, address, timeout_secs, previously_connected, device } => {
                let expires_unix = unix_now() + u64::from(timeout_secs);
                inner.consents.push(ConsentInfo { session: session.clone(), address: address.clone(), expires_unix, device, previously_connected });
                let _ = self.events.send(Event::ConsentRequest { session, address, timeout_secs });
                return;
            }
            BackendEvent::ConsentClosed { session, outcome } => {
                let Some(at) = inner.consents.iter().position(|c| c.session == session) else { return };
                let closed = inner.consents.remove(at);
                let refused = match outcome {
                    // The session that follows is what gets logged.
                    ConsentEnd::Allowed => None,
                    ConsentEnd::Declined => Some(LogKind::ConsentDeclined),
                    ConsentEnd::Unanswered => Some(LogKind::ConsentUnanswered),
                };
                if let Some(kind) = refused {
                    inner.history.consent_refused(kind, &closed.address, unix_now());
                }
                // Nothing about the state changed, but controllers must look again: the request
                // they may be showing is gone.
            }
        }
        self.emit_state(&inner);
    }

    /// Changes the configuration and writes it to disk; nothing is kept if the write fails.
    fn update_config(&self, change: impl FnOnce(&mut Config)) -> Result<(), ControlError> {
        self.try_update_config(|config| {
            change(config);
            Ok(())
        })
    }

    /// Changes the configuration and writes it down, or does neither. What `change` decides, it
    /// decides on the configuration as it is under the lock: two requests at once do not each
    /// start from a copy the other has already replaced.
    fn try_update_config(&self, change: impl FnOnce(&mut Config) -> Result<(), ControlError>) -> Result<(), ControlError> {
        let mut inner = self.inner.lock().unwrap();
        let mut config = inner.config.clone();
        change(&mut config)?;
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
        if !on {
            // Off takes effect first and is written down second. Were it the other way round, a
            // configuration that could not be written (a full disk, a locked file) would leave
            // the machine shared after its user had switched sharing off.
            if self.inner.lock().unwrap().state != AgentState::Off {
                self.halt();
            }
            return self.update_config(|config| config.host.sharing = false);
        }
        self.update_config(|config| config.host.sharing = true)?;
        let state = self.inner.lock().unwrap().state;
        match state {
            AgentState::Off => self.begin(),
            // Sharing is on but not working. Asking again is how the user retries.
            AgentState::Error => {
                self.halt();
                self.begin();
            }
            _ => {}
        }
        Ok(())
    }

    fn settings(&self) -> Settings {
        Settings { display_hz: self.backend.display_refresh_hz(), ..self.saved_settings() }
    }

    /// The settings as the configuration holds them, without what is read from the machine:
    /// a display that changed its mode is not a setting that changed.
    fn saved_settings(&self) -> Settings {
        let inner = self.inner.lock().unwrap();
        Settings {
            signal_url: inner.config.signal_url.clone(),
            signal_lan_ip: (inner.config.enrolled() && inner.config.signal_url.starts_with("wss://"))
                .then(|| inner.config.signal_lan_ip.map(|ip| ip.to_string()).unwrap_or_default()),
            allow_input: inner.config.host.allow_input,
            allow_clipboard: inner.config.host.allow_clipboard,
            allow_file_transfer: inner.config.host.allow_file_transfer,
            require_consent: inner.config.host.require_consent,
            enrolled: inner.config.enrolled(),
            fps: inner.config.host.fps,
            display_hz: None,
        }
    }

    /// Takes a connection code. The server and the key change together, and whoever is
    /// connected through the old server is disconnected by the restart.
    fn enroll(&self, code: String) -> Result<Settings, ControlError> {
        let mut changed = false;
        // A code that is not one fails here and leaves everything as it was.
        self.try_update_config(|config| {
            let before = (config.signal_url.clone(), config.signal_key.clone(), config.ice_servers.clone());
            config.enroll(&code).map_err(|e| invalid(format!("{e:#}")))?;
            changed = before != (config.signal_url.clone(), config.signal_key.clone(), config.ice_servers.clone());
            Ok(())
        })?;
        // The same code entered again changes nothing and disconnects nobody. Unless the server
        // had been refusing this app: then entering the code is asking it to try again.
        let refused = self.inner.lock().unwrap().state == AgentState::Error;
        if changed || refused {
            self.restart_if_sharing();
        }
        Ok(self.settings())
    }

    fn set_settings(&self, patch: SettingsPatch) -> Result<Settings, ControlError> {
        if let Some(url) = &patch.signal_url {
            let host = url.strip_prefix("wss://").or_else(|| url.strip_prefix("ws://")).unwrap_or("");
            if host.is_empty() || host.starts_with('/') || url.chars().any(char::is_whitespace) {
                return Err(invalid("the signaling server address must look like wss://host or ws://host:port"));
            }
        }
        if patch.fps.is_some_and(|fps| !lampodesk_control::FPS_CHOICES.contains(&fps)) {
            return Err(invalid("the frame rate must be 30, 60 or 120"));
        }
        let before = self.saved_settings();
        self.try_update_config(|config| {
            if let Some(url) = patch.signal_url {
                // A key from a connection code stays tied to the address it came with: at another
                // address it is kept and not sent, and back at that address it is used again.
                config.signal_url = url;
            }
            if let Some((url, value)) = patch.signal_lan_ip {
                if !config.enrolled() || url != config.signal_url || !url.starts_with("wss://") {
                    return Err(invalid("reload the enrolled server before editing its LAN address"));
                }
                config.signal_lan_ip = if value.is_empty() {
                    None
                } else {
                    let ip = value.parse::<std::net::Ipv4Addr>().ok().filter(|ip| ip.is_private())
                        .ok_or_else(|| invalid("enter a private IPv4 address or leave it empty"))?;
                    Some(ip)
                };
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
            if let Some(require) = patch.require_consent {
                config.host.require_consent = require;
            }
            if let Some(fps) = patch.fps {
                config.host.fps = fps;
            }
            Ok(())
        })?;
        // The backend works from the configuration it was started with, so a change means a
        // restart, which disconnects whoever is connected. Saving the same values must not.
        if self.saved_settings() != before {
            self.restart_if_sharing();
        }
        Ok(self.settings())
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
        HelloReply { protocol: PROTOCOL, agent_version: lampodesk_buildinfo::VERSION.to_string(), mode: self.mode }
    }

    /// Who may ask for what. The controller of this PC's user changes everything, whatever the
    /// rights of the agent or of the controller: a user's agent listens on that user's own
    /// channel, so every client there is the user. The Windows service's agent is one for every
    /// user of the PC, and asks where a client runs: see [`service_admits`].
    fn admit(&self, request: &Request, peer: Peer) -> Result<(), ControlError> {
        if self.mode == Mode::Service {
            service_admits(request, peer, lampodesk_control::session_id())?;
        }
        Ok(())
    }

    async fn handle(&self, request: Request) -> Result<Value, ControlError> {
        match request {
            Request::Status => reply(self.status()),
            // What decides who may connect, and what they may do, is kept in the record when it
            // is changed: that it was, never to what.
            Request::SetSharing { on } => {
                self.set_sharing(on)?;
                logging::note(if on { "sharing was switched on" } else { "sharing was switched off" });
                Ok(json!({}))
            }
            Request::GetDevices { offset } => {
                let own_key = lampodesk_core::device::public_key(&self.config_path).map_err(internal)?;
                let own_code = lampodesk_trust::device_code(&own_key).map_err(internal)?;
                let list: lampodesk_trust::HostDevices = lampodesk_trust::read(&self.config_path).map_err(internal)?;
                let total = list.entries.len();
                let entries: Vec<_> = list.entries.into_iter().skip(offset).take(64).collect();
                let end = offset.saturating_add(entries.len());
                reply(lampodesk_control::DevicePage { own_code, entries, next: (end < total).then_some(end) })
            }
            Request::ChangeTrust { change } => {
                use lampodesk_control::TrustChange;
                use lampodesk_trust::{update, HostDevices};
                // Who may connect without being asked changed: kept in the record like every
                // other change to who gets in. A device is named by its code, never by the name
                // it gave itself.
                let codes = |keys: &[String]| {
                    keys.iter().map(|k| lampodesk_trust::device_code(k).unwrap_or_else(|_| "?".into())).collect::<Vec<_>>().join(", ")
                };
                const ASKING: &str = "settings were changed: asking before a viewer is let in";
                let (policy, note) = match change {
                    TrustChange::Select { keys, enable_consent } => {
                        if keys.is_empty() {
                            (enable_consent.then_some(true), None)
                        } else {
                            // Validate all candidates before changing policy. If the config cannot
                            // be saved, the store closure fails and no device is promoted.
                            update(&self.config_path, |l: &mut HostDevices| {
                                l.trust_selected(&keys)?;
                                if enable_consent {
                                    self.set_settings(SettingsPatch { require_consent: Some(true), ..Default::default() })?;
                                }
                                Ok(())
                            }).map_err(internal)?;
                            if enable_consent {
                                logging::note(ASKING);
                            }
                            (None, Some(format!("devices were trusted: {}", codes(&keys))))
                        }
                    }
                    TrustChange::Edit { key, name } => {
                        update(&self.config_path, |l: &mut HostDevices| l.edit(&key, name.as_deref())).map_err(internal)?;
                        let what = if name.is_some() { "a trusted device was renamed" } else { "trust was taken from a device" };
                        (None, Some(format!("{what}: {}", codes(std::slice::from_ref(&key)))))
                    }
                    TrustChange::TrustAndAllow { session, key } => {
                        let inner = self.inner.lock().unwrap();
                        if !inner.consents.iter().any(|r| r.session == session && r.device.as_ref().is_some_and(|d| d.key == key))
                            || !self.backend.answer_consent(&session, true, Some(&key)) {
                            return Err(invalid("this verified device is no longer waiting"));
                        }
                        (None, Some(format!("a waiting device was let in and trusted: {}", codes(std::slice::from_ref(&key)))))
                    }
                    TrustChange::SetConsent { required } => (Some(required), None),
                };
                if let Some(required) = policy {
                    let before = self.settings().require_consent;
                    self.set_settings(SettingsPatch { require_consent: Some(required), ..Default::default() })?;
                    if before != required {
                        logging::note(ASKING);
                    }
                }
                if let Some(note) = note {
                    logging::note(&note);
                }
                let _ = self.events.send(Event::TrustChanged);
                Ok(json!({}))
            }
            Request::GetSettings => reply(self.settings()),
            Request::SetSettings { settings } => {
                let changed = access_settings(&settings);
                let applied = self.set_settings(settings)?;
                if !changed.is_empty() {
                    logging::note(&format!("settings were changed: {}", changed.join(", ")));
                }
                reply(applied)
            }
            Request::Enroll { code } => {
                let enrolled = self.enroll(code)?;
                logging::note("this machine was enrolled with a signaling server");
                reply(enrolled)
            }
            Request::SetPassword { password } => {
                let set = self.set_password(password)?;
                logging::note("the access password was changed");
                reply(set)
            }
            Request::DisconnectSession { session } => {
                self.backend.disconnect(Some(&session));
                Ok(json!({}))
            }
            Request::RecentLog => {
                let mut inner = self.inner.lock().unwrap();
                inner.history.expire(unix_now());
                reply(inner.history.recent())
            }
            Request::Shutdown => {
                log::info!("a controller asked the agent to end");
                // Sessions end here, while their ending can still be written down. The setting
                // that says whether to share is left alone: the next start goes on with it.
                if self.inner.lock().unwrap().state != AgentState::Off {
                    self.halt();
                }
                // The answer goes out first; the process ends a moment after.
                let me = self.me.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(SHUTDOWN_GRACE).await;
                    if let Some(agent) = me.upgrade() {
                        agent.shutdown.notify_one();
                    }
                });
                Ok(json!({}))
            }
            Request::AnswerConsent { session, allow } => {
                // The host says how it ended, which is what takes the request off the list.
                if self.backend.answer_consent(&session, allow, None) {
                    Ok(json!({}))
                } else {
                    Err(invalid("that viewer is no longer waiting for an answer"))
                }
            }
            // The connection answers these itself.
            Request::Hello { .. } | Request::Subscribe | Request::OpenViewer => {
                Err(ControlError::new(ControlError::BAD_REQUEST, "not valid here"))
            }
        }
    }

    #[cfg(windows)]
    async fn open_viewer(&self) -> Result<lampodesk_control::ViewerChannel, ControlError> {
        use lampodesk_core::signal::{self, viewer};
        if self.mode != Mode::Service {
            return Err(invalid("viewer signaling requires the Windows service"));
        }
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
        let slot = SLOTS.try_acquire().map_err(|_| invalid("too many outgoing viewers"))?;
        let config = self.inner.lock().unwrap().config.clone();
        if config.signal_access().is_none() {
            return Err(invalid("enter a connection code for this signaling server"));
        }
        let setup = reply(viewer::ViewerRoute::from_config(&config))?;
        let server = signal::connect(&config).await.map_err(|e| {
            let message = e.downcast_ref::<signal::Refused>().map(|r| r.0.as_str())
                .unwrap_or("could not connect to the signaling server through the Windows service");
            ControlError::new(ControlError::INTERNAL, message)
        })?;
        let (to_agent, input) = mpsc::channel(32);
        let (output, from_agent) = mpsc::channel(32);
        tokio::spawn(async move {
            let _slot = slot;
            viewer::relay(server, input, output).await;
        });
        Ok(lampodesk_control::ViewerChannel { setup, to_agent, from_agent })
    }

    fn events(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }
}

/// What the Windows service's agent lets a client ask. Its pipe lets in every user signed in at
/// this machine, so a user in
/// another session (fast user switching, Remote Desktop) reaches it too. `console` is the
/// session this agent serves: the one at the screen, where the service started it.
///
/// * Letting a viewer in, or turning them away, is for the user at the screen: it is their
///   screen the viewer would see. An administrator in another session is not at the screen
///   either.
/// * Switching sharing on or off and disconnecting a viewer are for the user at the screen, as
///   the controller's switch and buttons do, or for an elevated client.
/// * Who may connect, and what they may do, is for the same two: the password, the server, the
///   connection code and what viewers may do. The controller
///   at the screen changes them without administrator rights. A user in another session would
///   otherwise choose who reaches the screen of the user at it. The frame rate is anyone's.
/// * Trust lists and the unknown-device policy require elevation. Trusting a waiting viewer
///   also requires the current console session.
/// * Ending the agent is for elevated clients, the service among them. The service starts it
///   again, so for anyone else it would only cut viewers off.
fn service_admits(request: &Request, peer: Peer, console: Option<u32>) -> Result<(), ControlError> {
    let at_console = console.is_some() && peer.session == console;
    if !peer.elevated && (matches!(request, Request::ChangeTrust { .. })
        || matches!(request, Request::SetSettings { settings } if settings.require_consent.is_some())) {
        return Err(ControlError::new(ControlError::NEEDS_ELEVATION, "changing trusted devices or their access policy requires administrator rights"));
    }
    match request {
        Request::AnswerConsent { .. } | Request::ChangeTrust { change: lampodesk_control::TrustChange::TrustAndAllow { .. } } if !at_console => Err(ControlError::new(
            ControlError::INVALID,
            "only the user signed in at this PC's screen can let a viewer in or turn them away",
        )),
        Request::SetSharing { .. } | Request::DisconnectSession { .. } if !at_console && !peer.elevated => {
            Err(ControlError::new(
                ControlError::NEEDS_ELEVATION,
                "only the user signed in at this PC's screen, or a program run as administrator, can switch sharing \
                 on or off or disconnect a viewer",
            ))
        }
        Request::OpenViewer if !at_console => Err(invalid("only the current console session can use this device's enrollment")),
        Request::SetPassword { .. } | Request::Enroll { .. } if !at_console && !peer.elevated => {
            Err(who_may_connect())
        }
        Request::SetSettings { settings } if settings.decides_access() && !at_console && !peer.elevated => {
            Err(who_may_connect())
        }
        Request::Shutdown if !peer.elevated => Err(ControlError::new(
            ControlError::NEEDS_ELEVATION,
            "the service's agent can only be ended with administrator rights; the service starts it again anyway",
        )),
        _ => Ok(()),
    }
}

fn who_may_connect() -> ControlError {
    ControlError::new(
        ControlError::NEEDS_ELEVATION,
        "only the user signed in at this PC's screen, or a program run as administrator, can change the password,          the server and what viewers may do",
    )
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
        fail_start: Option<&'static str>,
        /// Sessions the host would accept an answer for, and the answers it was given.
        asking: Vec<String>,
        answers: Vec<(String, bool)>,
        /// Whether each start was allowed to receive files.
        receives_files: Vec<bool>,
        /// What the display says it is refreshed at.
        display_hz: Option<u32>,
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

        fn display_refresh_hz(&self) -> Option<u32> {
            self.0.lock().unwrap().display_hz
        }

        fn start(&self, config: &Config, events: mpsc::UnboundedSender<BackendEvent>) -> Result<()> {
            let mut calls = self.0.lock().unwrap();
            if let Some(reason) = calls.fail_start {
                anyhow::bail!(reason);
            }
            calls.starts.push((config.host.password.clone(), events));
            calls.receives_files.push(config.host.allow_file_transfer);
            Ok(())
        }

        fn stop(&self) {
            self.0.lock().unwrap().stops += 1;
        }

        fn disconnect(&self, session: Option<&str>) {
            self.0.lock().unwrap().disconnects.push(session.map(str::to_string));
        }

        fn answer_consent(&self, session: &str, allow: bool, _trust_key: Option<&str>) -> bool {
            let mut calls = self.0.lock().unwrap();
            let Some(at) = calls.asking.iter().position(|s| s == session) else { return false };
            calls.asking.remove(at);
            calls.answers.push((session.to_string(), allow));
            true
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

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn lan_recovery_waits_for_an_idle_host_and_rechecks_the_generation() {
        use std::time::Instant;
        let path = seeded("lan", true);
        let agent = Agent::open(&path, Box::new(Fake::default())).unwrap();
        let generation = agent.inner.lock().unwrap().generation;
        let event = |event| agent.on_backend_event(generation, event);
        let ready = || lan_recovery::eligible(&agent.inner.lock().unwrap(), Instant::now());
        event(BackendEvent::Registered);
        agent.inner.lock().unwrap().lan.age_registration();
        event(BackendEvent::SessionStarted { session: "s".into(), address: "test".into(), device: None });
        for _ in 0..4 {
            event(BackendEvent::Reconnecting);
        }
        assert!(!ready());
        event(BackendEvent::SessionEnded { session: "s".into(), reason: "done".into() });
        assert!(ready());
        event(BackendEvent::ConsentRequested {
            session: "next".into(), address: "test".into(), timeout_secs: 30,
            previously_connected: false, device: None,
        });
        assert!(!ready());
        event(BackendEvent::ConsentClosed { session: "next".into(), outcome: ConsentEnd::Declined });
        assert!(ready());
        event(BackendEvent::AuthFailed { address: "test".into(), recent_failures: 1 });
        assert!(!ready());
        agent.handle(Request::SetSharing { on: false }).await.unwrap();
        assert!(!ready());
        agent.handle(Request::SetSharing { on: true }).await.unwrap();
        for _ in 0..8 {
            event(BackendEvent::Reconnecting);
        }
        assert!(!lan_recovery::eligible(&agent.inner.lock().unwrap(), Instant::now() + Duration::from_secs(600)));
        cleanup(&path);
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

        fake.send(BackendEvent::SessionStarted { session: "s1".into(), address: "203.0.113.24".into(), device: None });
        let status = settle(&agent, AgentState::InSession).await;
        assert_eq!(status.sessions.len(), 1);
        assert_eq!(status.sessions[0].address, "203.0.113.24");

        // Losing the signaling server does not end a session that is already peer to peer.
        fake.send(BackendEvent::Reconnecting);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(agent.status().state, AgentState::InSession);
        assert!(agent.status().detail.is_some());
        // When that session ends the machine is not waiting for viewers, though: none can
        // reach it until the server knows it again.
        fake.send(BackendEvent::SessionEnded { session: "s1".into(), reason: "viewer disconnected".into() });
        let status = settle(&agent, AgentState::Connecting).await;
        assert!(status.sessions.is_empty());
        fake.send(BackendEvent::Registered);
        settle(&agent, AgentState::Waiting).await;

        agent.handle(Request::SetSharing { on: false }).await.unwrap();
        let status = agent.status();
        assert_eq!((status.state, status.sharing), (AgentState::Off, false));
        assert_eq!(fake.0.lock().unwrap().stops, 1);
        cleanup(&path);
    }

    #[tokio::test]
    async fn an_elevated_agent_takes_every_change_from_its_user() {
        let path = seeded("elevated", true);
        let fake = Fake::default();
        let agent = Agent::open_as(&path, Box::new(fake.clone()), true).unwrap();
        assert!(agent.status().elevated);
        // Files would be written with its rights into a folder others choose.
        assert_eq!(fake.0.lock().unwrap().receives_files, [false]);
        let saved = Config::load(&path).unwrap();
        assert!(saved.host.allow_file_transfer, "the setting itself is left alone for the next agent");

        let normal = Peer { elevated: false, session: None };
        let admin = Peer { elevated: true, session: None };
        let deciding = [
            Request::SetSettings { settings: SettingsPatch { allow_input: Some(false), ..Default::default() } },
            // The frame rate does not carry the rest along.
            Request::SetSettings {
                settings: SettingsPatch { fps: Some(120), require_consent: Some(false), ..Default::default() },
            },
            Request::SetPassword { password: Some("a new password".into()) },
            Request::Enroll { code: "LD1.abc".into() },
        ];
        // The controller of this user runs without administrator rights, and changes them all.
        for request in &deciding {
            agent.admit(request, normal).unwrap();
            agent.admit(request, admin).unwrap();
        }
        for request in [
            Request::SetSettings { settings: SettingsPatch { fps: Some(120), ..Default::default() } },
            Request::Status,
            Request::GetSettings,
            Request::RecentLog,
            Request::SetSharing { on: false },
            Request::DisconnectSession { session: "s".into() },
            Request::AnswerConsent { session: "s".into(), allow: false },
            Request::Shutdown,
        ] {
            agent.admit(&request, normal).unwrap();
        }

        // An agent without rights has nothing of the kind to protect.
        let plain_path = seeded("not-elevated", true);
        let plain_fake = Fake::default();
        let plain = Agent::open(&plain_path, Box::new(plain_fake.clone())).unwrap();
        assert!(!plain.status().elevated);
        assert_eq!(plain_fake.0.lock().unwrap().receives_files, [true]);
        for request in &deciding {
            plain.admit(request, normal).unwrap();
        }
        cleanup(&path);
        cleanup(&plain_path);
    }

    #[test]
    fn the_service_agent_listens_to_the_user_at_the_screen() {
        const CONSOLE: u32 = 1;
        let at_screen = Peer { elevated: false, session: Some(CONSOLE) };
        let admin_at_screen = Peer { elevated: true, session: Some(CONSOLE) };
        let elsewhere = Peer { elevated: false, session: Some(2) };
        let admin_elsewhere = Peer { elevated: true, session: Some(2) };
        // The service, in session 0, as SYSTEM.
        let service = Peer { elevated: true, session: Some(0) };
        let unknown = Peer { elevated: false, session: None };
        let admits = |request: &Request, peer: Peer| service_admits(request, peer, Some(CONSOLE));

        admits(&Request::OpenViewer, at_screen).unwrap();
        for peer in [elsewhere, admin_elsewhere, service, unknown] {
            assert!(admits(&Request::OpenViewer, peer).is_err());
        }
        assert!(service_admits(&Request::OpenViewer, unknown, None).is_err());

        let consent = Request::AnswerConsent { session: "s".into(), allow: true };
        admits(&consent, at_screen).unwrap();
        admits(&consent, admin_at_screen).unwrap();
        for peer in [elsewhere, admin_elsewhere, service, unknown] {
            assert_eq!(admits(&consent, peer).unwrap_err().code, ControlError::INVALID, "{peer:?}");
        }
        // Nobody is at the screen as far as this agent can tell.
        assert!(service_admits(&consent, unknown, None).is_err());

        for request in [
            Request::SetSharing { on: true },
            Request::SetSharing { on: false },
            Request::DisconnectSession { session: "s".into() },
        ] {
            for peer in [at_screen, admin_at_screen, admin_elsewhere, service] {
                admits(&request, peer).unwrap();
            }
            for peer in [elsewhere, unknown] {
                assert_eq!(admits(&request, peer).unwrap_err().code, ControlError::NEEDS_ELEVATION, "{request:?} {peer:?}");
            }
        }

        // Who may connect, and what they may do: the user at the screen, without administrator
        // rights, or an administrator. The frame rate is anyone's.
        for request in [
            Request::SetPassword { password: None },
            Request::Enroll { code: "LD1.abc".into() },
            Request::SetSettings { settings: SettingsPatch { signal_url: Some("wss://x".into()), ..Default::default() } },
        ] {
            for peer in [at_screen, admin_at_screen, admin_elsewhere, service] {
                admits(&request, peer).unwrap();
            }
            for peer in [elsewhere, unknown] {
                assert_eq!(admits(&request, peer).unwrap_err().code, ControlError::NEEDS_ELEVATION, "{request:?} {peer:?}");
            }
        }
        for request in [
            Request::SetSettings { settings: SettingsPatch { require_consent: Some(false), ..Default::default() } },
            Request::ChangeTrust { change: lampodesk_control::TrustChange::Select { keys: vec![], enable_consent: true } },
            Request::ChangeTrust { change: lampodesk_control::TrustChange::Edit { key: "k".into(), name: None } },
        ] {
            for peer in [at_screen, elsewhere, unknown] {
                assert_eq!(admits(&request, peer).unwrap_err().code, ControlError::NEEDS_ELEVATION);
            }
            admits(&request, admin_at_screen).unwrap();
        }
        let fps = Request::SetSettings { settings: SettingsPatch { fps: Some(60), ..Default::default() } };
        for peer in [at_screen, elsewhere, unknown] {
            admits(&fps, peer).unwrap();
        }

        for peer in [admin_at_screen, admin_elsewhere, service] {
            admits(&Request::Shutdown, peer).unwrap();
        }
        for peer in [at_screen, elsewhere, unknown] {
            assert_eq!(admits(&Request::Shutdown, peer).unwrap_err().code, ControlError::NEEDS_ELEVATION, "{peer:?}");
        }

        // Looking stays open to every signed-in user, as it is for the controller of each.
        for request in [Request::Status, Request::GetSettings, Request::RecentLog] {
            for peer in [at_screen, elsewhere, unknown] {
                admits(&request, peer).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn trust_management_only_promotes_admitted_devices_and_survives_restart() {
        use lampodesk_control::{DevicePage, TrustChange};
        use lampodesk_trust::{Device, HostDevices};
        let path = seeded("device-list", false);
        let a = Agent::open(&path, Box::new(Fake::default())).unwrap();
        let peer = Device { key: "A".repeat(43), name: "office".into(), os: "test".into() };
        let select = Request::ChangeTrust { change: TrustChange::Select { keys: vec![peer.key.clone()], enable_consent: true } };
        assert!(a.handle(select.clone()).await.is_err());
        assert!(!a.settings().require_consent);
        lampodesk_trust::update(&path, |l: &mut HostDevices| l.connected(peer.clone(), 42, false)).unwrap();
        a.handle(select).await.unwrap();
        assert!(a.settings().require_consent);
        a.handle(Request::ChangeTrust { change: TrustChange::Edit { key: peer.key.clone(), name: Some("Desk".into()) } }).await.unwrap();
        drop(a);
        let a = Agent::open(&path, Box::new(Fake::default())).unwrap();
        let page: DevicePage = serde_json::from_value(a.handle(Request::GetDevices { offset: 0 }).await.unwrap()).unwrap();
        assert_eq!(page.entries[0].name(), "Desk");
        assert_eq!(page.entries[0].connections, 1);
        assert!(page.entries[0].trusted);
        assert_eq!(page.own_code, lampodesk_trust::device_code(&lampodesk_core::device::existing_public_key(&path).unwrap()).unwrap());
        a.handle(Request::ChangeTrust { change: TrustChange::Edit { key: peer.key.clone(), name: None } }).await.unwrap();
        assert!(!lampodesk_trust::read::<HostDevices>(&path).unwrap().trusts(&peer.key));
        let allow = Request::ChangeTrust { change: TrustChange::TrustAndAllow { session: "s".into(), key: peer.key } };
        for (admin, session, permitted) in [(false, Some(1), false), (true, Some(2), false), (true, Some(1), true)] {
            assert_eq!(service_admits(&allow, Peer { elevated: admin, session }, Some(1)).is_ok(), permitted);
        }
        assert!(a.handle(allow).await.is_err());
        cleanup(&path);
    }

    #[tokio::test]
    async fn only_the_service_agent_asks_where_a_client_runs() {
        let consent = Request::AnswerConsent { session: "s".into(), allow: false };
        let elsewhere = Peer { elevated: false, session: lampodesk_control::session_id().map(|here| here + 1) };
        let here = Peer { elevated: false, session: lampodesk_control::session_id() };

        let path = seeded("service-admits", false);
        let agent = Agent::open_in(&path, Box::new(Fake::default()), true, Mode::Service).unwrap();
        assert!(agent.admit(&consent, elsewhere).is_err());
        assert!(agent.admit(&Request::Shutdown, here).is_err());
        // The test runs where the service's agent would be the one at the screen. Only Windows
        // has sessions to be in.
        assert_eq!(agent.admit(&consent, here).is_ok(), cfg!(windows));
        assert_eq!(agent.admit(&Request::SetSharing { on: true }, here).is_ok(), cfg!(windows));

        // The pipe of a user's agent lets in that user only, wherever they are.
        let user_path = seeded("user-admits", false);
        let user = Agent::open(&user_path, Box::new(Fake::default())).unwrap();
        user.admit(&consent, elsewhere).unwrap();
        user.admit(&Request::Shutdown, elsewhere).unwrap();
        cleanup(&path);
        cleanup(&user_path);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sharing_stops_even_when_switching_it_off_cannot_be_saved() {
        use std::os::unix::fs::PermissionsExt;
        let path = seeded("offwrite", false);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        agent.handle(Request::SetSharing { on: true }).await.unwrap();
        fake.send(BackendEvent::Registered);
        settle(&agent, AgentState::Waiting).await;

        // A directory that takes no new files: the configuration cannot be rewritten.
        let dir = path.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let outcome = agent.handle(Request::SetSharing { on: false }).await;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(outcome.is_err(), "the caller is told that it could not be saved");
        assert_eq!(agent.status().state, AgentState::Off, "and the machine is not shared all the same");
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
        let _ = old.send(BackendEvent::SessionStarted { session: "ghost".into(), address: "198.51.100.7".into(), device: None });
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
        fake.0.lock().unwrap().fail_start = Some("no usable encoder");
        agent.handle(Request::SetSharing { on: true }).await.unwrap();
        let status = agent.status();
        assert_eq!(status.state, AgentState::Error);
        assert!(status.detail.unwrap().contains("no usable encoder"));
        cleanup(&path);
    }

    #[tokio::test]
    #[cfg(target_os = "macos")]
    async fn screen_recording_recovery_follows_enrollment_and_respects_sharing_off() {
        use lampodesk_core::enroll::{new_secret, ConnectionCode};

        let path = seeded("screen-recording", true);
        let fake = Fake::default();
        fake.0.lock().unwrap().fail_start = Some(lampodesk_host::permissions::SCREEN_RECORDING_HELP);
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        assert!(lampodesk_control::screen_recording_blocked(&agent.status()));
        let first = agent.inner.lock().unwrap().generation;
        let code = ConnectionCode { signal_url: "wss://company.example".into(), key: new_secret(), relay: None };
        agent.handle(Request::Enroll { code: code.encode() }).await.unwrap();
        assert_eq!(agent.status().signal_url, code.signal_url);
        let current = {
            let inner = agent.inner.lock().unwrap();
            assert!(!screen_recording::pending(&inner, first));
            assert!(screen_recording::pending(&inner, inner.generation));
            inner.generation
        };
        agent.handle(Request::SetSharing { on: false }).await.unwrap();
        assert!(!screen_recording::pending(&agent.inner.lock().unwrap(), current));
        assert_eq!(agent.status().state, AgentState::Off);
        assert!(fake.0.lock().unwrap().starts.is_empty());

        // A fresh process after permission was granted uses the saved enrollment.
        agent.handle(Request::SetSharing { on: true }).await.unwrap();
        drop(agent);
        fake.0.lock().unwrap().fail_start = None;
        let recovered = Agent::open(&path, Box::new(fake.clone())).unwrap();
        assert_eq!(recovered.status().signal_url, code.signal_url);
        assert!(recovered.settings().enrolled);
        assert_eq!(recovered.status().state, AgentState::Connecting);
        fake.send(BackendEvent::Registered);
        assert!(settle(&recovered, AgentState::Waiting).await.detail.is_none());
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
    async fn enrolling_while_off_waits_for_explicit_sharing_before_registering() {
        use lampodesk_core::enroll::{new_secret, ConnectionCode};

        let path = seeded("enroll-off", false);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        let code = ConnectionCode { signal_url: "wss://company.example".into(), key: new_secret(), relay: None }.encode();
        agent.handle(Request::Enroll { code }).await.unwrap();
        assert!(agent.settings().enrolled);
        assert_eq!(agent.status().state, AgentState::Off);
        assert!(!Config::load(&path).unwrap().host.sharing);
        assert!(fake.0.lock().unwrap().starts.is_empty());

        agent.handle(Request::SetSharing { on: true }).await.unwrap();
        assert_eq!(agent.status().state, AgentState::Connecting);
        assert_eq!(fake.0.lock().unwrap().starts.len(), 1);
        fake.send(BackendEvent::Registered);
        settle(&agent, AgentState::Waiting).await;
        agent.handle(Request::SetSharing { on: false }).await.unwrap();
        assert_eq!(agent.status().state, AgentState::Off);
        assert!(agent.settings().enrolled);
        cleanup(&path);
    }

    #[tokio::test]
    async fn a_connection_code_changes_the_server_and_restarts_sharing() {
        use lampodesk_core::enroll::{new_secret, ConnectionCode};

        let path = seeded("enroll", true);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        let before = Config::load(&path).unwrap();
        assert!(!before.enrolled());

        // What is not a code changes nothing.
        let error = agent.handle(Request::Enroll { code: "not a code".into() }).await.unwrap_err();
        assert_eq!(error.code, ControlError::INVALID);
        assert_eq!(Config::load(&path).unwrap().signal_url, before.signal_url);
        assert_eq!(fake.0.lock().unwrap().starts.len(), 1);

        let key = new_secret();
        let code = ConnectionCode { signal_url: "wss://company.example".into(), key: key.clone(), relay: None }.encode();
        let reply = agent.handle(Request::Enroll { code }).await.unwrap();
        assert_eq!(reply["signal_url"], "wss://company.example");
        assert_eq!(reply["enrolled"], true);
        assert!(!reply.to_string().contains(&key), "the key is not told back");
        let saved = Config::load(&path).unwrap();
        assert_eq!((saved.signal_url.as_str(), saved.signal_key.as_str()), ("wss://company.example", key.as_str()));
        assert!(lampodesk_core::enroll::valid_secret(&saved.device_secret));
        assert_eq!(fake.0.lock().unwrap().starts.len(), 2, "sharing goes on with the new server");

        // Nothing a controller can ask for afterwards carries the key or the device's secret.
        for request in [Request::Status, Request::GetSettings] {
            let text = agent.handle(request).await.unwrap().to_string();
            assert!(!text.contains(&key) && !text.contains(&saved.device_secret), "{text}");
        }

        // Another address may be set by hand. The key is kept, and not sent there.
        let elsewhere = SettingsPatch { signal_url: Some("wss://elsewhere.example".into()), ..Default::default() };
        let reply = agent.handle(Request::SetSettings { settings: elsewhere }).await.unwrap();
        assert_eq!((reply["signal_url"].as_str(), reply["enrolled"].as_bool()), (Some("wss://elsewhere.example"), Some(false)));
        let moved = Config::load(&path).unwrap();
        assert_eq!((moved.signal_url.as_str(), moved.signal_key.as_str()), ("wss://elsewhere.example", key.as_str()));
        assert!(moved.signal_access().is_none(), "the key is not shown to another server");
        assert_eq!(fake.0.lock().unwrap().starts.len(), 3, "sharing goes on with the server it was pointed at");
        // Back at the address the code named, the key is used again, with the same device.
        let back = SettingsPatch { signal_url: Some("wss://company.example".into()), allow_clipboard: Some(false), ..Default::default() };
        let reply = agent.handle(Request::SetSettings { settings: back }).await.unwrap();
        assert_eq!(reply["enrolled"], true);
        let restored = Config::load(&path).unwrap();
        assert!(restored.signal_access().is_some());
        assert_eq!(restored.device_secret, saved.device_secret);

        // A new code for the same server keeps the device what it was.
        let second = ConnectionCode { signal_url: "wss://company.example".into(), key: new_secret(), relay: None }.encode();
        agent.handle(Request::Enroll { code: second }).await.unwrap();
        assert_eq!(Config::load(&path).unwrap().device_secret, saved.device_secret);
        cleanup(&path);
    }

    #[tokio::test]
    async fn a_controller_can_end_the_agent_and_sharing_resumes_with_the_next() {
        let path = seeded("shutdown", true);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        fake.send(BackendEvent::Registered);
        fake.send(BackendEvent::SessionStarted { session: "s1".into(), address: "203.0.113.24".into(), device: None });
        tokio::time::timeout(Duration::from_secs(5), async {
            while agent.status().sessions.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the session is seen");

        // Answered, and only then ended.
        assert_eq!(agent.handle(Request::Shutdown).await.unwrap(), json!({}));
        assert_eq!(fake.0.lock().unwrap().stops, 1, "the host is stopped");
        let log = History::load(history_path(&path), unix_now()).recent();
        assert!(!log.entries[0].ongoing, "the session's end is written down");
        tokio::time::timeout(Duration::from_secs(5), agent.ended()).await.expect("the agent is told to end");

        // Sharing was not switched off: an agent started again shares again.
        assert!(Config::load(&path).unwrap().host.sharing);
        let fake = Fake::default();
        let _again = Agent::open(&path, Box::new(fake.clone())).unwrap();
        assert_eq!(fake.0.lock().unwrap().starts.len(), 1);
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
        assert_eq!(generated.chars().count(), 8);
        assert_eq!(Config::load(&path).unwrap().host.password, generated);

        // Nothing else a controller can ask for contains it.
        for request in [Request::Status, Request::GetSettings] {
            let text = agent.handle(request).await.unwrap().to_string();
            assert!(!text.contains(&generated) && !text.contains("password") && !text.contains("token"), "{text}");
        }
        cleanup(&path);
    }

    #[tokio::test]
    async fn lan_settings_are_scoped_validated_and_saved() {
        use lampodesk_core::enroll::{new_secret, ConnectionCode};
        let path = seeded("lan-setting", false);
        let agent = Agent::open(&path, Box::new(Fake::default())).unwrap();
        let url = "wss://company.example";
        agent.enroll(ConnectionCode { signal_url: url.into(), key: new_secret(), relay: None }.encode()).unwrap();
        let set = |server: &str, ip: &str| agent.set_settings(SettingsPatch {
            signal_lan_ip: Some((server.into(), ip.into())), ..Default::default()
        });
        set(url, "10.0.0.4").unwrap();
        for bad in ["127.0.0.1", "203.0.113.5", "10.0.0.4:443", "localhost"] {
            assert!(set(url, bad).is_err());
        }
        assert!(set("wss://other.example", "10.0.0.5").is_err());
        let saved = Config::load(&path).unwrap();
        assert_eq!(saved.signal_lan_ip.unwrap().to_string(), "10.0.0.4");
        assert!(saved.enrolled());
        set(url, "").unwrap();
        assert!(Config::load(&path).unwrap().signal_lan_ip.is_none());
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
    async fn an_id_is_shown_once_the_server_has_taken_it_and_one_it_gives_is_written_down() {
        let path = seeded("assigned", true);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        let drawn = Config::load(&path).unwrap().host.device_id;
        // Only drawn: the server may give another, so a controller is shown none.
        assert_eq!(agent.status().device_id, "");

        // It is another machine's at the server, which gives this one in its place: written
        // down, and the host started again under it. It is this machine's from here on.
        fake.send(BackendEvent::IdAssigned("222333444".into()));
        settled(&agent, |status| status.device_id == "222333444").await;
        assert_ne!(drawn, "222333444");
        assert_eq!(Config::load(&path).unwrap().host.device_id, "222333444");
        assert_eq!(fake.0.lock().unwrap().starts.len(), 2, "started again under the new id");
        fake.send(BackendEvent::Registered);
        settled(&agent, |status| status.state == AgentState::Waiting).await;
        assert_eq!(agent.status().device_id, "222333444");

        // The server gives it away all the same (its record was lost, or the id lay unused
        // too long and went to another machine): the new one is taken and shown.
        fake.send(BackendEvent::IdAssigned("555666777".into()));
        settled(&agent, |status| status.device_id == "555666777").await;
        assert_eq!(fake.0.lock().unwrap().starts.len(), 3);

        // Something that is no id stops the host with the reason, and the id stays.
        fake.send(BackendEvent::IdAssigned("no".into()));
        settled(&agent, |status| status.state == AgentState::Error).await;
        assert_eq!(agent.status().device_id, "555666777");
        assert_eq!(fake.0.lock().unwrap().starts.len(), 3);
        cleanup(&path);
    }

    #[tokio::test]
    async fn an_id_the_server_takes_as_it_is_shows_from_then_on() {
        let path = seeded("taken", true);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        let drawn = Config::load(&path).unwrap().host.device_id;
        assert_eq!(agent.status().device_id, "", "not before the server has taken it");
        fake.send(BackendEvent::Registered);
        settled(&agent, |status| status.device_id == drawn).await;
        // Losing the server does not hide it again: it is this machine's.
        fake.send(BackendEvent::Reconnecting);
        settled(&agent, |status| status.state == AgentState::Connecting).await;
        assert_eq!(agent.status().device_id, drawn);
        // An agent started later knows it without asking the server first.
        drop(agent);
        let again = Agent::open(&path, Box::new(Fake::default())).unwrap();
        assert_eq!(again.status().device_id, drawn);
        // At another server it is only drawn again.
        let elsewhere = SettingsPatch { signal_url: Some("wss://elsewhere.example".into()), ..Default::default() };
        again.handle(Request::SetSettings { settings: elsewhere }).await.unwrap();
        assert_eq!(again.status().device_id, "");
        cleanup(&path);
    }

    /// Waits until the agent's status is as `wanted`.
    async fn settled(agent: &Agent, wanted: impl Fn(&Status) -> bool) {
        for _ in 0..200 {
            if wanted(&agent.status()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the agent never got there; it shows {:?}", agent.status());
    }

    #[tokio::test]
    async fn the_frame_rate_is_one_of_those_offered_and_restarts_only_when_it_changes() {
        let path = seeded("fps", true);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        let set = |fps| Request::SetSettings { settings: SettingsPatch { fps: Some(fps), ..Default::default() } };

        let reply = agent.handle(Request::GetSettings).await.unwrap();
        assert_eq!(reply["fps"], 60, "what a configuration without one means");
        assert!(reply.get("display_hz").is_none(), "a display that does not tell is not mentioned");

        for bad in [0, 45, 144, 1000] {
            let error = agent.handle(set(bad)).await.unwrap_err();
            assert_eq!(error.code, ControlError::INVALID, "{bad}");
        }
        assert_eq!(fake.0.lock().unwrap().starts.len(), 1, "a refused change restarts nothing");

        let reply = agent.handle(set(120)).await.unwrap();
        assert_eq!(reply["fps"], 120);
        assert_eq!(Config::load(&path).unwrap().host.fps, 120);
        assert_eq!(fake.0.lock().unwrap().starts.len(), 2, "the next session is captured at the new rate");

        // The display is read from the machine each time. It shows in the reply, and a display
        // that changed is not a setting that changed: saving the same rate disconnects nobody.
        fake.0.lock().unwrap().display_hz = Some(60);
        let reply = agent.handle(set(120)).await.unwrap();
        assert_eq!((reply["fps"].as_u64(), reply["display_hz"].as_u64()), (Some(120), Some(60)));
        let calls = fake.0.lock().unwrap();
        assert_eq!((calls.starts.len(), calls.stops), (2, 1));
        drop(calls);
        cleanup(&path);
    }

    /// Waits until the agent shows `count` viewers waiting for an answer.
    async fn waiting(agent: &Agent, count: usize) -> Status {
        for _ in 0..200 {
            let status = agent.status();
            if status.consent_requests.len() == count {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the agent never showed {count} waiting; it shows {:?}", agent.status().consent_requests);
    }

    #[tokio::test]
    async fn a_waiting_viewer_is_shown_answered_and_logged() {
        let path = seeded("consent", true);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        let mut events = agent.events();
        fake.send(BackendEvent::Registered);
        settle(&agent, AgentState::Waiting).await;

        // Nobody is waiting, so there is nothing to answer.
        let nobody = Request::AnswerConsent { session: "s1".into(), allow: true };
        assert_eq!(agent.handle(nobody).await.unwrap_err().code, ControlError::INVALID);

        // A viewer is let in.
        let ask = |session: &str| {
            fake.0.lock().unwrap().asking.push(session.to_string());
            fake.send(BackendEvent::ConsentRequested {
                session: session.to_string(),
                address: "203.0.113.24".into(),
                timeout_secs: 30,
                device: None,
                previously_connected: false,
            });
        };
        ask("s1");
        let status = waiting(&agent, 1).await;
        assert_eq!(status.consent_requests[0].address, "203.0.113.24");
        assert!(status.consent_requests[0].expires_unix > unix_now());
        assert_eq!(status.state, AgentState::Waiting, "a viewer that is only asking is not a session");
        let mut asked = false;
        while let Ok(event) = events.try_recv() {
            asked |= matches!(event, Event::ConsentRequest { ref session, timeout_secs: 30, .. } if session == "s1");
        }
        assert!(asked, "controllers are told that someone is asking");

        agent.handle(Request::AnswerConsent { session: "s1".into(), allow: true }).await.unwrap();
        assert_eq!(fake.0.lock().unwrap().answers, vec![("s1".to_string(), true)]);
        fake.send(BackendEvent::ConsentClosed { session: "s1".into(), outcome: ConsentEnd::Allowed });
        fake.send(BackendEvent::SessionStarted { session: "s1".into(), address: "203.0.113.24".into(), device: None });
        let status = settle(&agent, AgentState::InSession).await;
        assert!(status.consent_requests.is_empty());
        let again = Request::AnswerConsent { session: "s1".into(), allow: false };
        assert_eq!(agent.handle(again).await.unwrap_err().code, ControlError::INVALID, "one answer per request");

        // One is turned away, one is never answered.
        ask("s2");
        waiting(&agent, 1).await;
        agent.handle(Request::AnswerConsent { session: "s2".into(), allow: false }).await.unwrap();
        fake.send(BackendEvent::ConsentClosed { session: "s2".into(), outcome: ConsentEnd::Declined });
        waiting(&agent, 0).await;
        ask("s3");
        waiting(&agent, 1).await;
        fake.send(BackendEvent::ConsentClosed { session: "s3".into(), outcome: ConsentEnd::Unanswered });
        waiting(&agent, 0).await;

        let kinds: Vec<LogKind> = log_of(&agent).await.entries.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![LogKind::ConsentUnanswered, LogKind::ConsentDeclined, LogKind::Session]);

        // Stopping the host forgets whoever was still asking.
        ask("s4");
        waiting(&agent, 1).await;
        agent.handle(Request::SetSharing { on: false }).await.unwrap();
        assert!(agent.status().consent_requests.is_empty());
        cleanup(&path);
    }

    #[tokio::test]
    async fn asking_for_consent_is_a_setting() {
        let path = seeded("consent-setting", true);
        let fake = Fake::default();
        let agent = Agent::open(&path, Box::new(fake.clone())).unwrap();
        let settings = agent.handle(Request::GetSettings).await.unwrap();
        assert_eq!(settings["require_consent"], false, "off unless switched on");

        let patch = SettingsPatch { require_consent: Some(true), ..Default::default() };
        let reply = agent.handle(Request::SetSettings { settings: patch }).await.unwrap();
        assert_eq!(reply["require_consent"], true);
        assert!(Config::load(&path).unwrap().host.require_consent);
        assert_eq!(fake.0.lock().unwrap().starts.len(), 2, "the host is restarted to apply it");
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
        fake.send(BackendEvent::SessionStarted { session: "s1".into(), address: "203.0.113.24".into(), device: None });
        let log = log_settles(&agent, |e| e.kind == LogKind::Session && e.ongoing).await;
        assert_eq!(log.entries.len(), 2);
        assert_eq!(log.entries[0].address, "203.0.113.24");
        assert_eq!((log.entries[1].kind, log.entries[1].recent_failures), (LogKind::AuthFailed, Some(1)));

        fake.send(BackendEvent::SessionEnded { session: "s1".into(), reason: "viewer disconnected".into() });
        let log = log_settles(&agent, |e| !e.ongoing).await;
        assert_eq!(log.entries[0].reason.as_deref(), Some("viewer disconnected"));
        assert!(log.entries[0].ended_unix.is_some());

        // Switching sharing off stops the host, which reports no endings of its own.
        fake.send(BackendEvent::SessionStarted { session: "s2".into(), address: "203.0.113.24".into(), device: None });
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
