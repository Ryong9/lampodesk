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
pub use wire::*;

/// Prefix of the agent's diagnostic when its backend failed before it could use signaling.
pub const HOST_START_ERROR: &str = "could not start the local host: ";
