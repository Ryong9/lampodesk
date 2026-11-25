//! The seam between the agent and the code that actually shares the screen.
//!
//! The agent decides *whether* this machine is shared and tells controllers what is going on.
//! The backend does the sharing: it registers with the signaling server, accepts viewers,
//! captures and injects. Keeping them apart lets the agent be built and tested on a machine
//! that cannot share (macOS today) and lets the Windows host be plugged in as a library.

use anyhow::Result;
use lampodesk_core::config::Config;
use tokio::sync::mpsc;

/// What a backend reports while sharing is on.
// Only host backends construct these, and only the Windows build has one.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEvent {
    /// Registered with the signaling server; viewers can connect.
    Registered,
    /// The signaling connection dropped and is being retried.
    Reconnecting,
    /// The signaling server refused this host. Retrying will not help.
    Refused(String),
    SessionStarted { session: String, address: String },
    SessionEnded { session: String, reason: String },
    AuthFailed { address: String, recent_failures: u32 },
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
}

/// The backend of a build that has no host implementation wired in.
// On Windows only the tests use it.
#[cfg_attr(windows, allow(dead_code))]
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
}

/// The Windows host, driven as a library.
#[cfg(windows)]
pub struct WindowsHost {
    /// Failed authentication attempts, kept across restarts: applying a setting or changing the
    /// password restarts the host, and that must not clear a guesser's record.
    guard: std::sync::Arc<lampodesk_host::AuthGuard>,
    running: std::sync::Mutex<Option<lampodesk_host::Host>>,
}

#[cfg(windows)]
impl WindowsHost {
    pub fn new() -> Self {
        Self { guard: lampodesk_host::AuthGuard::new(), running: std::sync::Mutex::new(None) }
    }
}

#[cfg(windows)]
impl HostBackend for WindowsHost {
    fn supported(&self) -> bool {
        true
    }

    fn start(&self, config: &Config, events: mpsc::UnboundedSender<BackendEvent>) -> Result<()> {
        use lampodesk_host::{Host, HostEvent, HostOptions};

        let mut running = self.running.lock().unwrap();
        // A start without a stop in between would leave two hosts registered under one ID.
        if let Some(previous) = running.take() {
            previous.stop();
        }
        let options = HostOptions { display: 0, guard: Some(self.guard.clone()) };
        *running = Some(Host::start(config.clone(), options, move |event| {
            let _ = events.send(match event {
                HostEvent::Registered => BackendEvent::Registered,
                HostEvent::Reconnecting => BackendEvent::Reconnecting,
                HostEvent::Refused(reason) => BackendEvent::Refused(reason),
                HostEvent::SessionStarted { session, address } => BackendEvent::SessionStarted { session, address },
                HostEvent::SessionEnded { session, reason } => BackendEvent::SessionEnded { session, reason },
                HostEvent::AuthFailed { address, recent_failures } => {
                    BackendEvent::AuthFailed { address, recent_failures }
                }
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
}
