//! The local control channel between the lampodesk agent and whatever controls it: the
//! controller app, or a command-line tool.
//!
//! The agent runs in the background and owns the configuration and the host session. Everything
//! else talks to it here, over a channel that only reaches this machine and this user: a Unix
//! socket on macOS and Linux, a named pipe on Windows.
//!
//! The wire format is one JSON object per line.
//!
//! ```text
//! → {"id":1,"req":"hello","protocol":1}
//! ← {"id":1,"ok":{"protocol":1,"agent_version":"0.1.0","mode":"user"}}
//! → {"id":2,"req":"set_sharing","on":true}
//! ← {"id":2,"ok":{}}
//! ← {"event":"state","state":"waiting","device_id":"123456789"}
//! ```
//!
//! Requests carry an `id` and get exactly one reply with the same `id`. Events carry none and
//! are only sent after `subscribe`. Unknown fields are ignored and unknown requests answered with
//! an error, so the two ends can be updated separately.

mod client;
mod local;
mod server;
mod wire;
pub mod viewer_progress;

pub use client::Client;
pub use local::{service_info, ServiceInfo};
pub use local::{agent_process_id, connect, default_endpoint, elevated, listen, serve, service_endpoint, service_installed, session_id, Listener, SERVICE_NAME};
pub use server::{serve_connection, Handler, Peer};
pub use server::ViewerChannel;
#[cfg(windows)]
pub use local::open_viewer;
pub use wire::*;

/// Prefix of the agent's diagnostic when its backend failed before it could use signaling.
pub const HOST_START_ERROR: &str = "could not start the local host: ";

/// A local startup failure that the macOS agent can recover from after a grant.
pub const SCREEN_RECORDING_REQUIRED: &str = "Allow lampodesk in System Settings > Privacy & Security > Screen & System Audio Recording. The agent will restart automatically.";
pub const SCREEN_RECORDING_RESTART: &str = "Check Screen & System Audio Recording in System Settings, then restart the agent.";
/// The controller can still see this after macOS quits and reopens it during a permission change.
pub const SCREEN_RECORDING_READY: &str = "Screen recording allowed. Open lampodesk to restart the agent automatically.";
#[cfg(target_os = "macos")]
pub const SCREEN_RECORDING_RELAUNCH_ENV: &str = "LAMPODESK_RESTARTED_FOR_SCREEN_RECORDING";

pub fn screen_recording_ready(status: &Status) -> bool {
    status.state == AgentState::Error && status.sharing && status.mode == Mode::User
        && status.sessions.is_empty() && status.consent_requests.is_empty()
        && status.detail.as_deref().and_then(|s| s.strip_prefix(HOST_START_ERROR)) == Some(SCREEN_RECORDING_READY)
}

pub fn screen_recording_blocked(status: &Status) -> bool {
    status.state == AgentState::Error && matches!(
        status.detail.as_deref().and_then(|s| s.strip_prefix(HOST_START_ERROR)),
        Some(SCREEN_RECORDING_REQUIRED | SCREEN_RECORDING_RESTART)
    )
}
