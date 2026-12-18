//! Code shared by the host and the viewer: configuration, the signaling client, peer connection
//! setup, end-to-end authentication and H.264 bitstream helpers.

pub mod auth;
pub mod clipboard;
pub mod clock;
pub mod config;
pub mod device;
/// The connection code and the handshake headers, as the signaling server reads them too.
pub use lampodesk_enroll as enroll;
pub use lampodesk_proto::h264;
pub mod logging;
pub mod peer;
pub mod shutdown;
pub mod signal;
pub mod transfer;

pub use lampodesk_proto as proto;
pub mod video_log;
