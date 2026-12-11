//! The seam between the agent and the code that actually shares the screen.
//!
//! The agent decides *whether* this machine is shared and tells controllers what is going on.
//! The backend does the sharing: it registers with the signaling server, accepts viewers,
//! captures and injects. Keeping them apart lets the agent be built and tested on a system
//! that has no host (Linux today) and lets the host be plugged in as a library where there is one.

use anyhow::Result;
use lampodesk_core::config::Config;
use tokio::sync::mpsc;

/// What a backend reports while sharing is on.
// Only host backends construct these, and not every build has one.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEvent {
    /// Registered with the signaling server; viewers can connect.
    Registered,
    /// The signaling connection dropped and is being retried.
    Reconnecting,
    /// The signaling server refused this host. Retrying will not help.
    Refused(String),
    /// The signaling server gave this machine another id, and the backend has stopped for it
    /// to be written down and started again.
    IdAssigned(String),
    UpdateRequired { address: String },
    SessionStarted { session: String, address: String, device: Option<lampodesk_trust::Device> },
    SessionEnded { session: String, reason: String },
    AuthFailed { address: String, recent_failures: u32 },
    /// A viewer proved the password and waits for `answer_consent`.
    ConsentRequested { session: String, address: String, timeout_secs: u32, previously_connected: bool, device: Option<lampodesk_trust::Device> },
    /// That wait is over. `SessionStarted` follows if the viewer was let in.
    ConsentClosed { session: String, outcome: ConsentEnd },
    /// The viewer of a session sent a file, or tried to.
    FileReceived { session: String, file: lampodesk_core::transfer::Received },
    /// The viewer of a session took a file of this machine, or the sending failed.
    FileGiven { session: String, file: lampodesk_core::transfer::Received },
}

/// How a request for consent ended.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentEnd {
    Allowed,
    Declined,
    /// Nobody answered in time, or the viewer went away first.
    Unanswered,
}

pub trait HostBackend: Send + Sync + 'static {
    /// False where this build cannot share a screen at all.
    fn supported(&self) -> bool;

    /// Starts sharing with `config`. Progress arrives on `events`; the call itself only fails if
    /// sharing could not even be started.
    fn start(&self, config: &Config, events: mpsc::UnboundedSender<BackendEvent>) -> Result<()>;

    /// Stops sharing and ends every session. No further events are sent for this start.
    fn stop(&self);

    /// Ends one session, or all of them with `None`.
    fn disconnect(&self, session: Option<&str>);

    /// Lets a waiting viewer in, or turns it away. False when it is no longer waiting.
    fn answer_consent(&self, session: &str, allow: bool, trust_key: Option<&str>) -> bool;

    /// How many times a second the display that is shared is refreshed, where that can be told.
    fn display_refresh_hz(&self) -> Option<u32> {
        None
    }
}

/// The backend of a build that has no host implementation wired in.
// Where there is a host only the tests use it.
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
pub struct Unsupported;

impl HostBackend for Unsupported {
    fn supported(&self) -> bool {
        false
    }

    fn start(&self, _config: &Config, _events: mpsc::UnboundedSender<BackendEvent>) -> Result<()> {
        anyhow::bail!("sharing this machine's screen is not available in this build")
    }

    fn stop(&self) {}

    fn disconnect(&self, _session: Option<&str>) {}

    fn answer_consent(&self, _session: &str, _allow: bool, _trust_key: Option<&str>) -> bool {
        false
    }
}

/// The host of this machine, driven as a library inside the agent: the user-mode way of
/// sharing, in the session of whoever started the agent. It is named for where it runs, not for
/// a system: Windows and macOS have the same one, while a Windows service that shares from
/// outside the user's session will be another backend beside it.
#[cfg(any(windows, target_os = "macos"))]
pub struct LocalHost {
    /// Failed authentication attempts, kept across restarts: applying a setting or changing the
    /// password restarts the host, and that must not clear a guesser's record.
    guard: std::sync::Arc<lampodesk_host::AuthGuard>,
    running: std::sync::Mutex<Option<lampodesk_host::Host>>,
}

/// The display the agent shares: the main one.
#[cfg(any(windows, target_os = "macos"))]
const SHARED_DISPLAY: usize = 0;

#[cfg(any(windows, target_os = "macos"))]
impl LocalHost {
    pub fn new() -> Self {
        Self { guard: lampodesk_host::AuthGuard::new(), running: std::sync::Mutex::new(None) }
    }
}

#[cfg(any(windows, target_os = "macos"))]
impl HostBackend for LocalHost {
    fn supported(&self) -> bool {
        true
    }

    fn display_refresh_hz(&self) -> Option<u32> {
        lampodesk_host::video::refresh_hz(SHARED_DISPLAY)
    }

    fn start(&self, config: &Config, events: mpsc::UnboundedSender<BackendEvent>) -> Result<()> {
        use lampodesk_host::{ConsentOutcome, Host, HostEvent, HostOptions};

        // On macOS the person at the machine has to have allowed it. Without that there is
        // nothing to share, and saying so now is better than registering and failing every viewer.
        lampodesk_host::permissions::require_screen_recording()?;
        // Being allowed to see and not to control is still worth sharing: viewers watch.
        if config.host.allow_input {
            if let Err(help) = lampodesk_host::permissions::check_accessibility() {
                log::warn!("viewers will see the screen and not be able to use it: {help}");
            }
        }

        let mut running = self.running.lock().unwrap();
        // A start without a stop in between would leave two hosts registered under one ID.
        if let Some(previous) = running.take() {
            previous.stop();
        }
        let options = HostOptions { display: SHARED_DISPLAY, guard: Some(self.guard.clone()) };
        *running = Some(Host::start(config.clone(), options, move |event| {
            let _ = events.send(match event {
                HostEvent::Registered => BackendEvent::Registered,
                HostEvent::Reconnecting => BackendEvent::Reconnecting,
                HostEvent::Refused(reason) => BackendEvent::Refused(reason),
                HostEvent::UpdateRequired { address } => BackendEvent::UpdateRequired { address },
                HostEvent::IdAssigned(device_id) => BackendEvent::IdAssigned(device_id),
                HostEvent::SessionStarted { session, address, device } => BackendEvent::SessionStarted { session, address, device },
                HostEvent::SessionEnded { session, reason } => BackendEvent::SessionEnded { session, reason },
                HostEvent::AuthFailed { address, recent_failures } => {
                    BackendEvent::AuthFailed { address, recent_failures }
                }
                HostEvent::FileReceived { session, file } => BackendEvent::FileReceived { session, file },
                HostEvent::FileGiven { session, file } => BackendEvent::FileGiven { session, file },
                HostEvent::ConsentRequested { session, address, timeout_secs, previously_connected, device } => {
                    BackendEvent::ConsentRequested { session, address, timeout_secs, previously_connected, device }
                }
                HostEvent::ConsentClosed { session, outcome } => BackendEvent::ConsentClosed {
                    session,
                    outcome: match outcome {
                        ConsentOutcome::Allowed => ConsentEnd::Allowed,
                        ConsentOutcome::Declined => ConsentEnd::Declined,
                        ConsentOutcome::Unanswered => ConsentEnd::Unanswered,
                    },
                },
            });
        }));
        Ok(())
    }

    fn stop(&self) {
        if let Some(host) = self.running.lock().unwrap().take() {
            host.stop();
        }
    }

    fn disconnect(&self, session: Option<&str>) {
        if let Some(host) = &*self.running.lock().unwrap() {
            host.disconnect(session);
        }
    }

    fn answer_consent(&self, session: &str, allow: bool, trust_key: Option<&str>) -> bool {
        match &*self.running.lock().unwrap() {
            Some(host) => host.answer_consent(session, allow, trust_key),
            None => false,
        }
    }
}
