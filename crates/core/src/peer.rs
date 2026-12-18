//! Peer connection construction shared by both ends.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use lampodesk_proto::Envelope;
use rtc::interceptor::{BandwidthEstimator, Gcc, PacketReport, Registry};
use rtc::peer_connection::configuration::interceptor_registry::{
    configure_congestion_control, register_default_interceptors, CongestionFeedback,
};
use rtc::peer_connection::configuration::media_engine::{MediaEngine, MIME_TYPE_H264};
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::peer_connection::configuration::{RTCConfigurationBuilder, RTCIceTransportPolicy};
use rtc::peer_connection::transport::RTCIceCandidateType;
use rtc::peer_connection::transport::RTCIceServer;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind};
use webrtc::data_channel::DataChannel;
use webrtc::peer_connection::{PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler};
use webrtc::runtime::Runtime;

use crate::config::IceServer;

pub const VIDEO_CLOCK_RATE: u32 = 90_000;
pub const VIDEO_PAYLOAD_TYPE: u8 = 102;
/// The sender repairs the original SSRC/sequence, not an independent RTX stream.
/// Match the receive log while retaining authentication and duplicate rejection.
pub const SRTP_WINDOW: usize = 512;
const DATA_CHANNEL_BUFFER: usize = 4 * 1024 * 1024;
/// How often a candidate pair is checked while connecting, and how many times before it is
/// given up: 15 seconds in all, inside the 20 seconds a host waits for a viewer to authenticate.
const ICE_CHECK_INTERVAL: Duration = Duration::from_millis(200);
const ICE_MAX_CHECKS: u16 = 75;
/// A peer that has been silent this long counts as disconnected. A host pauses capture then.
const ICE_DISCONNECTED_AFTER: Duration = Duration::from_secs(5);
/// A disconnected peer that stays silent this much longer is given up on, which ends the
/// session. The library's own 25 seconds leaves a host tied to a viewer that is long gone.
const ICE_FAILED_AFTER: Duration = Duration::from_secs(10);

/// The one video codec both ends register: H.264 High, non-interleaved packetisation.
pub fn video_codec() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: VIDEO_CLOCK_RATE,
            channels: 0,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640033".to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: VIDEO_PAYLOAD_TYPE,
        ..Default::default()
    }
}

/// The process-wide async runtime handle handed to every peer connection.
pub fn runtime() -> Arc<dyn Runtime> {
    static RUNTIME: OnceLock<Arc<dyn Runtime>> = OnceLock::new();
    Arc::clone(
        RUNTIME.get_or_init(|| webrtc::runtime::default_runtime().expect("webrtc is built with runtime-tokio")),
    )
}

/// Bitrate bounds for the congestion controller, in bits per second.
#[derive(Debug, Clone, Copy)]
pub struct Bitrates {
    pub start: u64,
    pub min: u64,
    pub max: u64,
}

impl Default for Bitrates {
    fn default() -> Self {
        Self { start: 6_000_000, min: 500_000, max: 30_000_000 }
    }
}

/// Wraps the congestion controller so the encoder thread can read its current target without
/// touching the peer connection.
struct PublishingEstimator {
    inner: Gcc,
    target: Arc<AtomicU64>,
}

impl PublishingEstimator {
    fn publish(&self) {
        self.target.store(self.inner.target_bitrate().max(0.0) as u64, Ordering::Relaxed);
    }
}

impl BandwidthEstimator for PublishingEstimator {
    fn on_reports(&mut self, now: Instant, reports: &[PacketReport]) {
        self.inner.on_reports(now, reports);
        self.publish();
    }

    fn target_bitrate(&self) -> f64 {
        self.inner.target_bitrate()
    }

    fn handle_timeout(&mut self, now: Instant) {
        self.inner.handle_timeout(now);
        self.publish();
    }

    fn poll_timeout(&self) -> Option<Instant> {
        self.inner.poll_timeout()
    }
}

pub struct Peer {
    pub pc: Arc<dyn PeerConnection>,
    /// The congestion controller's current estimate in bits per second. Only meaningful on the
    /// sending side.
    pub target_bitrate: Arc<AtomicU64>,
}

/// Builds a peer connection with H.264 video, NACK/RTCP reports and send-side congestion
/// control (transport-wide feedback + Google Congestion Control). Both ends must register the
/// same extensions for the feedback loop to work, so both use this function.
/// How the two ends reached each other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Path {
    /// What kind of address each end is using: its own, the one a NAT gave it, or a relay's.
    pub local: &'static str,
    pub remote: &'static str,
}

impl Path {
    /// Whether the picture and the input travel through a relay server.
    pub fn relayed(&self) -> bool {
        self.local == "relay" || self.remote == "relay"
    }
}

impl std::fmt::Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let how = if self.relayed() { "relayed" } else { "direct" };
        write!(f, "{how} (this end: {}, the other: {})", self.local, self.remote)
    }
}

fn candidate_kind(kind: RTCIceCandidateType) -> &'static str {
    match kind {
        RTCIceCandidateType::Host => "own address",
        RTCIceCandidateType::Srflx | RTCIceCandidateType::Prflx => "address behind NAT",
        RTCIceCandidateType::Relay => "relay",
        _ => "unknown",
    }
}

/// The path a connected peer connection is using, once it has one.
pub async fn path(pc: &Arc<dyn webrtc::peer_connection::PeerConnection>) -> Option<Path> {
    let pair = pc.sctp().await?.transport().ice_transport().get_selected_candidate_pair().await.ok()??;
    Some(Path { local: candidate_kind(pair.local().typ), remote: candidate_kind(pair.remote().typ) })
}

pub async fn build_peer(
    ice_servers: &[IceServer],
    relay_only: bool,
    handler: Arc<dyn PeerConnectionEventHandler>,
    bitrates: Bitrates,
) -> Result<Peer> {
    build_peer_with_pacer(ice_servers, relay_only, handler, bitrates, |_| None::<rtc::interceptor::PacerInterceptor>).await
}

/// A sender may supply its pacing policy while retaining the standard GCC/TWCC chain.
pub async fn build_peer_with_pacer<P: rtc::interceptor::Interceptor + 'static>(
    ice_servers: &[IceServer],
    relay_only: bool,
    handler: Arc<dyn PeerConnectionEventHandler>,
    bitrates: Bitrates,
    make_pacer: impl FnOnce(f64) -> Option<P>,
) -> Result<Peer> {
    build_configured_peer(ice_servers, relay_only, handler, bitrates, make_pacer, std::convert::identity).await
}

/// Apply the viewer's feedback policy after the default slots have been registered.
pub async fn build_peer_with_interceptors(
    ice_servers: &[IceServer],
    relay_only: bool,
    handler: Arc<dyn PeerConnectionEventHandler>,
    bitrates: Bitrates,
    configure: impl FnOnce(Registry) -> Registry,
) -> Result<Peer> {
    build_configured_peer(
        ice_servers, relay_only, handler, bitrates,
        |_| None::<rtc::interceptor::PacerInterceptor>, configure,
    ).await
}

async fn build_configured_peer<P: rtc::interceptor::Interceptor + 'static>(
    ice_servers: &[IceServer],
    relay_only: bool,
    handler: Arc<dyn PeerConnectionEventHandler>,
    bitrates: Bitrates,
    make_pacer: impl FnOnce(f64) -> Option<P>,
    configure: impl FnOnce(Registry) -> Registry,
) -> Result<Peer> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_codec(video_codec(), RtpCodecKind::Video).context("registering H.264")?;

    let target_bitrate = Arc::new(AtomicU64::new(bitrates.start));
    let estimator = PublishingEstimator {
        inner: Gcc::new(bitrates.start as f64, bitrates.min as f64, bitrates.max as f64),
        target: target_bitrate.clone(),
    };
    // GCC only announces changes. Give the sender its actual initial rate before
    // the registry is built, even when feedback never changes the target.
    let registry = if let Some(pacer) = make_pacer(estimator.target_bitrate()) {
        use rtc::interceptor::{CongestionControlBuilder, Slot};
        use rtc::peer_connection::configuration::interceptor_registry::configure_twcc;
        let registry = Registry::new()
            .with(Slot::CongestionControl, CongestionControlBuilder::new(estimator).build())
            .with(Slot::Pacer, pacer);
        configure_twcc(registry, &mut media_engine)
    } else {
        configure_congestion_control(Registry::new(), estimator, CongestionFeedback::Twcc, &mut media_engine)
    }.context("configuring congestion control")?;
    let registry =
        register_default_interceptors(registry, &mut media_engine).context("registering interceptors")?;

    let config = RTCConfigurationBuilder::new()
        .with_ice_servers(
            ice_servers
                .iter()
                .map(|s| RTCIceServer {
                    urls: s.urls.clone(),
                    username: s.username.clone(),
                    credential: s.credential.clone(),
                })
                .collect(),
        )
        .with_ice_transport_policy(if relay_only { RTCIceTransportPolicy::Relay } else { RTCIceTransportPolicy::All })
        .build();

    // The library gives a candidate pair seven checks 200 ms apart and then writes it off for
    // good. Across two NATs the first packets of a new flow are routinely dropped for a second
    // or two, so that is not enough; keep checking for as long as a session waits to connect.
    let settings = SettingEngineBuilder::new()
        .with_srtp_replay_protection_window(SRTP_WINDOW)
        .with_ice_connection_attempts(Some(ICE_CHECK_INTERVAL), Some(ICE_MAX_CHECKS))
        .with_ice_timeouts(Some(ICE_DISCONNECTED_AFTER), Some(ICE_FAILED_AFTER), None)
        .build();

    let pc = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_setting_engine(settings)
        .with_media_engine(media_engine)
        .with_interceptor_registry(configure(registry))
        .with_handler(handler)
        .with_runtime(runtime())
        // A wildcard binds one socket per usable interface, which is what yields host candidates.
        .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
        // Bounds what a data channel may queue, so a file transfer is paced by the network
        // instead of being read into memory as fast as the disk allows.
        .with_data_channel_send_buffer_limit(DATA_CHANNEL_BUFFER)
        .build()
        .await
        .context("building peer connection")?;

    Ok(Peer { pc: Arc::new(pc), target_bitrate })
}

/// Closes a peer connection when dropped, unless [`CloseOnDrop::disarm`] was called.
///
/// A connection that is dropped without `close()` keeps its sockets and its background tasks for
/// the rest of the process. Holding one of these across the setup of a session makes every early
/// return close the connection too.
pub struct CloseOnDrop(Option<Arc<dyn PeerConnection>>);

impl CloseOnDrop {
    pub fn new(pc: Arc<dyn PeerConnection>) -> Self {
        Self(Some(pc))
    }

    /// The connection has been closed properly; do nothing on drop.
    pub fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let Some(pc) = self.0.take() else { return };
        // Closing is asynchronous; without a runtime there is nothing left to run it on.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = pc.close().await;
            });
        }
    }
}

/// How long one message may wait for room in a data channel's send buffer. The buffer holds
/// [`DATA_CHANNEL_BUFFER`]; it only stays full this long if the other side has stopped taking
/// anything.
pub const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How many candidates for a path are taken from the other side in one session. A machine has a
/// handful per network interface; every one taken costs memory and connectivity checks, and they
/// arrive before the other side has proven anything.
pub const MAX_REMOTE_CANDIDATES: usize = 128;

/// How many messages from the other side may be waiting to be handled. Past this the channel is
/// not read, which makes the sender wait: without a limit a session that handles messages
/// slower than they arrive (a file written to a slow disk) keeps the difference in memory.
pub const MESSAGE_ROOM: usize = 256;

/// The room for messages from the other side that have not been handled yet. Whoever reads a
/// channel takes a permit for each message and hands it on with the message; it is given back
/// when the message has been dealt with and dropped.
pub fn message_room() -> Arc<tokio::sync::Semaphore> {
    Arc::new(tokio::sync::Semaphore::new(MESSAGE_ROOM))
}

/// The largest message put on a data channel. The transport refuses anything over 64 KiB unless
/// the other side said it takes more, and it refuses by failing the send.
pub const MAX_MESSAGE_BYTES: usize = 60 * 1024;

/// Sends one protocol message on a data channel.
///
/// A message too large for the channel is not sent, and that is not an error: the only messages
/// that can be that large are a cursor image and clipboard text, and a session is not worth
/// ending over either. (It used to end: a large mouse pointer on the host, as accessibility
/// settings make it, ended every session as it began.)
///
/// A send waits while the channel's buffer is full, and a session waiting here does nothing
/// else: it cannot be stopped, taken over or disconnected. So the wait has an end, and a side
/// that takes nothing for [`SEND_TIMEOUT`] fails the send.
pub async fn send(dc: &Arc<dyn DataChannel>, msg: impl Into<Envelope>) -> Result<()> {
    let bytes = msg.into().encode_bytes();
    if bytes.len() > MAX_MESSAGE_BYTES {
        log::warn!("not sending a message of {} bytes: a data channel carries at most {MAX_MESSAGE_BYTES}", bytes.len());
        return Ok(());
    }
    match tokio::time::timeout(SEND_TIMEOUT, dc.send(bytes)).await {
        Ok(sent) => sent.map_err(|e| anyhow::anyhow!("data channel send: {e}")),
        Err(_) => anyhow::bail!("data channel send: the other side took nothing for {} s", SEND_TIMEOUT.as_secs()),
    }
}
