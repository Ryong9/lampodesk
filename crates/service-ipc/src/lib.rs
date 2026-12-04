//! Private Windows service/helper lifecycle channel. One pipe serves one helper generation.
//! The caller supplies independently trusted, live process handles on both sides. The random
//! rendezvous ID locates the pipe; it never grants authority. This channel is separate from
//! the local controller protocol and carries no desktop input, images or credentials.
//!
//! Choose a fresh `instance_id`, launch the helper, then call `ServiceChannel::accept`
//! with its process handle. The helper calls `HelperChannel::connect` with the expected
//! service process handle. A completed handshake means the channel is ready, not the desktop.
//! A service must use its own child handle. A helper must identify the installed service
//! independently before obtaining its handle; a PID supplied by a pipe client is insufficient.
//!
//! On shutdown the service consumes its channel with `revoke`. A helper waiting in
//! `until_revoked` runs its cleanup on revoke, peer exit, or a framing error. Only a
//! successful cleanup of the matching generation is acknowledged. If the helper itself is
//! killed, the service sees a lost channel and cannot infer that cleanup happened.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod wire;
#[cfg(windows)]
pub use windows::{instance_id, HelperChannel, ServiceChannel};

#[cfg(windows)]
const DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);
