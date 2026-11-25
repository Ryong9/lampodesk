//! One viewer's connection to this host, from the signaling introduction to hang-up.
//!
//! Nothing is captured, encoded or injected until the viewer has proven it knows the access
//! password over the encrypted channel; an unauthenticated peer can only exchange the handful of
//! authentication messages.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use bytes::Bytes;
use lampodesk_core::auth::{HostAuth, Transcript};
use lampodesk_core::clipboard::ClipboardSync;
use lampodesk_core::transfer::FileReceiver;
use lampodesk_core::config::Config;
use lampodesk_core::peer::{self, Bitrates, Peer};
use lampodesk_proto::{self as proto, channel, Body, Envelope, SdpKind, SignalMsg};
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::transport::RTCIceCandidateInit;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind};
use tokio::sync::{mpsc, Notify};
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit};
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::peer_connection::{
    PeerConnectionEventHandler, RTCPeerConnectionIceEvent, RTCPeerConnectionState,
};

use crate::input::{self, Injector};
use crate::video::{self, VideoControl, VideoEvent, VideoSettings};

/// How long a peer may take to connect and authenticate before it is dropped.
const AUTH_TIMEOUT: Duration = Duration::from_secs(20);
/// Encoded frames waiting for the network. If this fills up the link cannot keep pace; dropping
/// and asking for a keyframe beats building a backlog of stale frames.
const FRAME_QUEUE: usize = 4;
/// Share of the congestion controller's estimate given to the encoder. The rest covers RTP
/// overhead and retransmissions.
const ENCODER_SHARE: f64 = 0.9;

/// Throttles password guessing across all sessions.
pub struct AuthGuard {
    failures: Mutex<VecDeque<Instant>>,
}

impl AuthGuard {
    const WINDOW: Duration = Duration::from_secs(300);
    const MAX_FAILURES: usize = 5;

    pub fn new() -> Arc<Self> {
        Arc::new(Self { failures: Mutex::new(VecDeque::new()) })
    }

    /// False while too many recent attempts have failed.
    pub fn allowed(&self) -> bool {
        self.allowed_at(Instant::now())
    }

    fn allowed_at(&self, now: Instant) -> bool {
        let mut failures = self.failures.lock().unwrap();
        while failures.front().is_some_and(|t| now.duration_since(*t) > Self::WINDOW) {
            failures.pop_front();
        }
        failures.len() < Self::MAX_FAILURES
    }

    pub fn record_failure(&self) {
        self.failures.lock().unwrap().push_back(Instant::now());
    }
}

/// At most one viewer controls the machine. A newly authenticated viewer takes over from the
/// previous one, the way a second remote login would.
#[derive(Default)]
pub struct ActiveSession {
    current: Mutex<Option<Arc<Notify>>>,
}

impl ActiveSession {
    fn take_over(&self) -> Arc<Notify> {
        let mine = Arc::new(Notify::new());
        if let Some(previous) = self.current.lock().unwrap().replace(mine.clone()) {
            previous.notify_one();
        }
        mine
    }

    fn release(&self, mine: &Arc<Notify>) {
        let mut current = self.current.lock().unwrap();
        if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, mine)) {
            *current = None;
        }
    }
}

pub struct Shared {
    pub config: Config,
    pub guard: Arc<AuthGuard>,
    pub active: ActiveSession,
    pub display: usize,
}

enum Event {
    LocalCandidate(RTCIceCandidateInit),
    State(RTCPeerConnectionState),
    Opened(&'static str),
    Message(&'static str, Envelope),
    ChannelClosed(&'static str),
    Video(VideoEvent),
    VideoEnded(Option<String>),
    /// The user of this machine copied new text.
    LocalClipboard(String),
}

struct Handler {
    events: mpsc::UnboundedSender<Event>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        match event.candidate.to_json() {
            Ok(init) => {
                let _ = self.events.send(Event::LocalCandidate(init));
            }
            Err(e) => log::debug!("unusable local candidate: {e}"),
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let _ = self.events.send(Event::State(state));
    }
}

/// Forwards one data channel's events into the session's event queue.
fn pump_channel(label: &'static str, dc: Arc<dyn DataChannel>, events: mpsc::UnboundedSender<Event>) {
    tokio::spawn(async move {
        while let Some(event) = dc.poll().await {
            let forwarded = match event {
                DataChannelEvent::OnOpen => events.send(Event::Opened(label)),
                DataChannelEvent::OnMessage(message) => match Envelope::decode_bytes(&message.data) {
                    Ok(envelope) => events.send(Event::Message(label, envelope)),
                    Err(e) => {
                        log::debug!("undecodable message on '{label}': {e}");
                        Ok(())
                    }
                },
                DataChannelEvent::OnClose => {
                    let _ = events.send(Event::ChannelClosed(label));
                    break;
                }
                _ => Ok(()),
            };
            if forwarded.is_err() {
                break;
            }
        }
    });
}

enum AuthState {
    AwaitHello,
    AwaitFinish(HostAuth),
    Authenticated,
}

struct Video {
    control: Arc<VideoControl>,
    track: Arc<TrackLocalStaticSample>,
    ssrc: u32,
    payload_type: u8,
    last_frame: Option<Instant>,
    stats: SendStats,
}

/// Where a frame's time goes on the sending side, averaged and logged every few seconds.
#[derive(Default)]
struct SendStats {
    since: Option<Instant>,
    frames: u32,
    bytes: u64,
    /// Capture → out of the encoder and into this task.
    encoded_us: u64,
    /// Capture → handed to the network stack.
    sent_us: u64,
}

impl SendStats {
    const INTERVAL: Duration = Duration::from_secs(5);

    fn record(&mut self, session: &str, capture_us: u64, encoded_at_us: u64, bytes: usize, target_bitrate: u64) {
        let now_us = lampodesk_core::clock::now_us();
        self.frames += 1;
        self.bytes += bytes as u64;
        self.encoded_us += encoded_at_us.saturating_sub(capture_us);
        self.sent_us += now_us.saturating_sub(capture_us);
        let since = *self.since.get_or_insert_with(Instant::now);
        let elapsed = since.elapsed();
        if elapsed >= Self::INTERVAL {
            let n = self.frames as f64;
            log::info!(
                "[{session}] {:.0} fps, {:.0} kbit/s (target {} kbit/s), capture→encoded {:.1} ms, capture→sent {:.1} ms",
                n / elapsed.as_secs_f64(),
                self.bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1000.0,
                target_bitrate / 1000,
                self.encoded_us as f64 / n / 1000.0,
                self.sent_us as f64 / n / 1000.0,
            );
            *self = Self::default();
        }
    }
}

pub async fn run(
    session: String,
    shared: Arc<Shared>,
    signal: mpsc::UnboundedSender<SignalMsg>,
    mut from_viewer: mpsc::UnboundedReceiver<SignalMsg>,
) -> Result<()> {
    let config = &shared.config;
    let (events_tx, mut events) = mpsc::unbounded_channel::<Event>();

    let bitrates = Bitrates {
        start: config.host.start_bitrate_kbps as u64 * 1000,
        min: config.host.min_bitrate_kbps as u64 * 1000,
        max: config.host.max_bitrate_kbps as u64 * 1000,
    };
    let Peer { pc, target_bitrate } =
        peer::build_peer(&config.ice_servers, Arc::new(Handler { events: events_tx.clone() }), bitrates).await?;

    // Video track.
    let ssrc = rand::random::<u32>();
    let codec = peer::video_codec();
    let track = Arc::new(
        TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new(
                "lampodesk".to_string(),
                "screen".to_string(),
                "screen".to_string(),
                RtpCodecKind::Video,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(ssrc), ..Default::default() },
                    codec: codec.rtp_codec.clone(),
                    ..Default::default()
                }],
            ),
        )
        .map_err(|e| anyhow!("creating the video track: {e}"))?,
    );
    let sender = pc
        .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
        .await
        .map_err(|e| anyhow!("adding the video track: {e}"))?;

    // Data channels.
    let control = pc
        .create_data_channel(channel::CONTROL, None)
        .await
        .map_err(|e| anyhow!("creating the control channel: {e}"))?;
    let pointer = pc
        .create_data_channel(
            channel::POINTER,
            Some(RTCDataChannelInit { ordered: false, max_retransmits: Some(0), ..Default::default() }),
        )
        .await
        .map_err(|e| anyhow!("creating the pointer channel: {e}"))?;
    let file = pc
        .create_data_channel(channel::FILE, None)
        .await
        .map_err(|e| anyhow!("creating the file channel: {e}"))?;
    pump_channel(channel::CONTROL, control.clone(), events_tx.clone());
    pump_channel(channel::POINTER, pointer.clone(), events_tx.clone());
    pump_channel(channel::FILE, file.clone(), events_tx.clone());

    // Offer.
    let offer = pc.create_offer(None).await.map_err(|e| anyhow!("creating the offer: {e}"))?;
    pc.set_local_description(offer).await.map_err(|e| anyhow!("applying the offer: {e}"))?;
    let local = pc.local_description().await.ok_or_else(|| anyhow!("no local description"))?;
    let _ = signal.send(SignalMsg::Sdp { session: session.clone(), kind: SdpKind::Offer, sdp: local.sdp.clone() });

    let mut remote_sdp: Option<String> = None;
    let mut early_candidates: Vec<RTCIceCandidateInit> = Vec::new();
    let mut auth = AuthState::AwaitHello;
    let mut video: Option<Video> = None;
    let mut injector: Option<Box<dyn Injector>> = None;
    let mut clipboard: Option<ClipboardSync> = None;
    let mut files: Option<FileReceiver> = None;
    let mut takeover: Option<Arc<Notify>> = None;
    let mut signaling_open = true;
    let deadline = tokio::time::sleep(AUTH_TIMEOUT);
    tokio::pin!(deadline);
    let idle = Arc::new(Notify::new());

    let outcome: Result<&'static str> = async {
        loop {
            let kicked = takeover.clone().unwrap_or_else(|| idle.clone());
            tokio::select! {
                _ = &mut deadline, if !matches!(auth, AuthState::Authenticated) => {
                    bail!("viewer did not authenticate in time");
                }
                _ = kicked.notified() => return Ok("another viewer took over"),
                msg = from_viewer.recv(), if signaling_open => match msg {
                    // The rendezvous server is only needed to get connected. If it goes away
                    // afterwards the peer-to-peer session carries on; if it goes away before,
                    // the authentication deadline ends the attempt.
                    None => signaling_open = false,
                    Some(SignalMsg::Sdp { kind: SdpKind::Answer, sdp, .. }) => {
                        let answer = RTCSessionDescription::answer(sdp.clone())
                            .map_err(|e| anyhow!("malformed answer: {e}"))?;
                        pc.set_remote_description(answer).await.map_err(|e| anyhow!("applying the answer: {e}"))?;
                        remote_sdp = Some(sdp);
                        for candidate in early_candidates.drain(..) {
                            if let Err(e) = pc.add_ice_candidate(candidate).await {
                                log::debug!("remote candidate rejected: {e}");
                            }
                        }
                    }
                    Some(SignalMsg::Ice { candidate, sdp_mid, sdp_mline_index, .. }) => {
                        let init = RTCIceCandidateInit { candidate, sdp_mid, sdp_mline_index, ..Default::default() };
                        if remote_sdp.is_none() {
                            early_candidates.push(init);
                        } else if let Err(e) = pc.add_ice_candidate(init).await {
                            log::debug!("remote candidate rejected: {e}");
                        }
                    }
                    Some(SignalMsg::Bye { .. }) => return Ok("viewer disconnected"),
                    Some(_) => {}
                },
                event = events.recv() => match event.ok_or_else(|| anyhow!("event queue closed"))? {
                    Event::LocalCandidate(init) => {
                        let _ = signal.send(SignalMsg::Ice {
                            session: session.clone(),
                            candidate: init.candidate,
                            sdp_mid: init.sdp_mid,
                            sdp_mline_index: init.sdp_mline_index,
                        });
                    }
                    Event::State(state) => {
                        log::info!("[{session}] connection {state}");
                        match state {
                            RTCPeerConnectionState::Failed => bail!("the connection could not be established or was lost"),
                            RTCPeerConnectionState::Closed => return Ok("connection closed"),
                            _ => {}
                        }
                    }
                    Event::Opened(label) => log::debug!("[{session}] channel '{label}' open"),
                    Event::ChannelClosed(label) => {
                        if label == channel::CONTROL {
                            return Ok("viewer closed the control channel");
                        }
                    }
                    Event::Message(label, envelope) => {
                        let Some(body) = envelope.body else { continue };
                        match (&auth, body) {
                            (AuthState::AwaitHello, Body::AuthHello(hello)) if label == channel::CONTROL => {
                                if hello.protocol != proto::PROTOCOL_VERSION {
                                    fail_auth(&control, "incompatible viewer version").await;
                                    bail!("viewer speaks protocol {} (this host: {})", hello.protocol, proto::PROTOCOL_VERSION);
                                }
                                if !shared.guard.allowed() {
                                    fail_auth(&control, "too many failed attempts; try again later").await;
                                    bail!("authentication is locked out after repeated failures");
                                }
                                let answer = remote_sdp.as_deref().ok_or_else(|| anyhow!("auth before the answer"))?;
                                let transcript = Transcript::from_sdp(&local.sdp, answer)?;
                                let (state, spake, confirm) =
                                    HostAuth::respond(&config.host.password, &hello.spake, transcript)?;
                                peer::send(&control, Body::AuthChallenge(proto::AuthChallenge { spake, confirm })).await?;
                                auth = AuthState::AwaitFinish(state);
                            }
                            (AuthState::AwaitFinish(state), Body::AuthFinish(finish)) if label == channel::CONTROL => {
                                if !state.verify_viewer(&finish.confirm) {
                                    shared.guard.record_failure();
                                    fail_auth(&control, "wrong password").await;
                                    bail!("viewer failed authentication");
                                }
                                auth = AuthState::Authenticated;
                                takeover = Some(shared.active.take_over());
                                log::info!("[{session}] viewer authenticated");
                                peer::send(&control, Body::AuthOk(proto::AuthOk {
                                    host_name: host_name(),
                                    os: std::env::consts::OS.to_string(),
                                })).await?;

                                if config.host.allow_input {
                                    match input::create() {
                                        Ok(i) => injector = Some(i),
                                        Err(e) => log::warn!("input injection unavailable: {e:#}"),
                                    }
                                }
                                if config.host.allow_clipboard {
                                    let to_session = events_tx.clone();
                                    match ClipboardSync::start(move |text| {
                                        let _ = to_session.send(Event::LocalClipboard(text));
                                    }) {
                                        Ok(sync) => clipboard = Some(sync),
                                        Err(e) => log::warn!("clipboard sharing unavailable: {e:#}"),
                                    }
                                }
                                if config.host.allow_file_transfer {
                                    files = Some(FileReceiver::new(Config::download_dir(&config.host.download_dir)));
                                }
                                let payload_type = sender
                                    .get_parameters()
                                    .await
                                    .map_err(|e| anyhow!("reading sender parameters: {e}"))?
                                    .rtp_parameters
                                    .codecs
                                    .first()
                                    .map(|c| c.payload_type)
                                    .ok_or_else(|| anyhow!("H.264 was not negotiated"))?;
                                let control_handle = start_video(
                                    VideoSettings { fps: config.host.fps, display: shared.display, constant_rate: false },
                                    target_bitrate.clone(),
                                    events_tx.clone(),
                                );
                                video = Some(Video { control: control_handle, track: track.clone(), ssrc, payload_type, last_frame: None, stats: SendStats::default() });
                            }
                            (AuthState::Authenticated, Body::Clipboard(clip)) if label == channel::CONTROL => {
                                if let Some(sync) = &clipboard {
                                    sync.set_remote(clip.text);
                                }
                            }
                            (
                                AuthState::Authenticated,
                                body @ (Body::FileOffer(_) | Body::FileChunk(_) | Body::FileEnd(_) | Body::FileCancel(_)),
                            ) if label == channel::FILE => {
                                let reply = match (files.as_mut(), &body) {
                                    (Some(receiver), _) => receiver.handle(body),
                                    (None, Body::FileOffer(offer)) => Some(Body::FileResult(proto::FileResult {
                                        id: offer.id,
                                        ok: false,
                                        detail: "file transfer is disabled on this host".to_string(),
                                    })),
                                    (None, _) => None,
                                };
                                if let Some(reply) = reply {
                                    peer::send(&file, reply).await?;
                                }
                            }
                            (AuthState::Authenticated, body) => {
                                handle_message(label, body, &control, video.as_ref(), injector.as_deref_mut()).await?;
                            }
                            // Anything else before authentication is ignored, not answered.
                            _ => {}
                        }
                    }
                    Event::Video(event) => {
                        let Some(video) = video.as_mut() else { continue };
                        match event {
                            VideoEvent::Config { width, height, fps, encoder } => {
                                log::info!("[{session}] streaming {width}x{height} @ {fps} fps with {encoder}");
                                peer::send(&control, Body::VideoConfig(proto::VideoConfig { width, height, fps, encoder })).await?;
                            }
                            VideoEvent::Cursor(cursor) => {
                                peer::send(&control, Body::CursorShape(proto::CursorShape {
                                    width: cursor.width,
                                    height: cursor.height,
                                    hot_x: cursor.hot_x,
                                    hot_y: cursor.hot_y,
                                    rgba: cursor.rgba,
                                })).await?;
                            }
                            VideoEvent::Frame(frame) => {
                                // RTP timestamps advance by real elapsed time, so they stay
                                // meaningful when the screen is static and no frames flow.
                                let now = Instant::now();
                                let duration = video
                                    .last_frame
                                    .map(|t| now.duration_since(t))
                                    .unwrap_or(Duration::from_millis(16))
                                    .clamp(Duration::from_millis(1), Duration::from_secs(1));
                                video.last_frame = Some(now);
                                let (capture_us, encoded_at_us, size) = (frame.capture_us, lampodesk_core::clock::now_us(), frame.data.len());
                                let sample = Sample { data: Bytes::from(frame.data), duration, ..Sample::new(now) };
                                if let Err(e) = video.track.sample_writer(video.ssrc, video.payload_type).write_sample(&sample).await {
                                    log::debug!("[{session}] frame not sent: {e}");
                                }
                                video.stats.record(&session, capture_us, encoded_at_us, size, target_bitrate.load(Ordering::Relaxed));
                            }
                        }
                    }
                    Event::LocalClipboard(text) => {
                        if matches!(auth, AuthState::Authenticated) {
                            peer::send(&control, Body::Clipboard(proto::Clipboard { text })).await?;
                        }
                    }
                    Event::VideoEnded(error) => {
                        if let Some(error) = error {
                            bail!("screen capture failed: {error}");
                        }
                        return Ok("screen capture stopped");
                    }
                },
            }
        }
    }
    .await;

    if let Some(video) = &video {
        video.control.stop();
    }
    if let Some(mut injector) = injector {
        injector.release_all();
    }
    if let Some(mine) = &takeover {
        shared.active.release(mine);
    }
    let _ = signal.send(SignalMsg::Bye { session: session.clone() });
    let _ = pc.close().await;

    match outcome {
        Ok(reason) => {
            log::info!("[{session}] ended: {reason}");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

async fn fail_auth(control: &Arc<dyn DataChannel>, reason: &str) {
    let _ = peer::send(control, Body::AuthFail(proto::AuthFail { reason: reason.to_string() })).await;
    // Give the message a moment to leave before the connection is torn down.
    tokio::time::sleep(Duration::from_millis(300)).await;
}

async fn handle_message(
    label: &'static str,
    body: Body,
    control: &Arc<dyn DataChannel>,
    video: Option<&Video>,
    injector: Option<&mut (dyn Injector + 'static)>,
) -> Result<()> {
    let display = video.map(|v| v.control.display_rect()).unwrap_or_default();
    match body {
        Body::MouseMove(m) => {
            if let Some(injector) = injector {
                injector.mouse_move(display, m.x, m.y);
            }
        }
        Body::MouseButton(b) if label == channel::CONTROL => {
            if let (Some(injector), Ok(button)) = (injector, proto::Button::try_from(b.button)) {
                injector.mouse_button(display, button, b.down, b.x, b.y);
            }
        }
        Body::MouseWheel(w) if label == channel::CONTROL => {
            if let Some(injector) = injector {
                injector.mouse_wheel(w.dx, w.dy);
            }
        }
        Body::Key(k) if label == channel::CONTROL => {
            if let Some(injector) = injector {
                injector.key(k.usb, k.down);
            }
        }
        Body::RequestKeyframe(_) => {
            if let Some(video) = video {
                video.control.request_keyframe();
            }
        }
        Body::Ping(ping) => {
            peer::send(control, Body::Pong(proto::Pong { t_us: ping.t_us, peer_us: lampodesk_core::clock::now_us() }))
                .await?;
        }
        _ => {}
    }
    Ok(())
}

/// Starts the capture thread. Its events arrive on the session's queue; encoded frames go
/// through a short bounded queue so a slow network shows up as dropped frames, not as latency.
fn start_video(
    settings: VideoSettings,
    target_bitrate: Arc<AtomicU64>,
    events: mpsc::UnboundedSender<Event>,
) -> Arc<VideoControl> {
    // The encoder follows the congestion controller through this cell, scaled down for overhead.
    let encoder_bitrate = Arc::new(AtomicU64::new((target_bitrate.load(Ordering::Relaxed) as f64 * ENCODER_SHARE) as u64));
    let control = VideoControl::new(encoder_bitrate.clone());
    let (frames_tx, mut frames_rx) = mpsc::channel::<VideoEvent>(FRAME_QUEUE);

    let forward = events.clone();
    tokio::spawn(async move {
        while let Some(event) = frames_rx.recv().await {
            if forward.send(Event::Video(event)).is_err() {
                break;
            }
        }
    });

    let thread_control = control.clone();
    let spawned = std::thread::Builder::new().name("capture".into()).spawn(move || {
        let sink_control = thread_control.clone();
        let result = video::run(settings, thread_control, move |event| {
            encoder_bitrate
                .store((target_bitrate.load(Ordering::Relaxed) as f64 * ENCODER_SHARE) as u64, Ordering::Relaxed);
            let event = match event {
                VideoEvent::Frame(mut frame) => {
                    frame.data = lampodesk_core::h264::insert_timing_sei(&frame.data, frame.capture_us);
                    VideoEvent::Frame(frame)
                }
                other => other,
            };
            let is_frame = matches!(event, VideoEvent::Frame(_));
            match frames_tx.try_send(event) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) if is_frame => {
                    // The dropped frame may be one later frames depend on; start over cleanly.
                    sink_control.request_keyframe();
                }
                Err(mpsc::error::TrySendError::Full(event)) => {
                    // Configuration and cursor updates must not be lost.
                    let _ = frames_tx.blocking_send(event);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => sink_control.stop(),
            }
        });
        let _ = events.send(Event::VideoEnded(result.err().map(|e| format!("{e:#}"))));
    });
    if let Err(e) = spawned {
        log::error!("could not start the capture thread: {e}");
        control.stop();
    }
    control
}

fn host_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "lampodesk host".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_locks_out_after_repeated_failures_and_recovers() {
        let guard = AuthGuard::new();
        let start = Instant::now();
        for _ in 0..AuthGuard::MAX_FAILURES - 1 {
            guard.record_failure();
        }
        assert!(guard.allowed_at(start));
        guard.record_failure();
        assert!(!guard.allowed_at(start + Duration::from_secs(1)));
        assert!(!guard.allowed_at(start + AuthGuard::WINDOW - Duration::from_secs(5)));
        assert!(guard.allowed_at(start + AuthGuard::WINDOW + Duration::from_secs(5)));
    }

    #[tokio::test]
    async fn newer_session_takes_over() {
        let active = ActiveSession::default();
        let first = active.take_over();
        let second = active.take_over();
        // The first session is told to leave; the second is not.
        tokio::time::timeout(Duration::from_millis(100), first.notified()).await.expect("first was kicked");
        assert!(tokio::time::timeout(Duration::from_millis(50), second.notified()).await.is_err());
        // A stale session releasing must not clear the current owner.
        active.release(&first);
        assert!(active.current.lock().unwrap().is_some());
        active.release(&second);
        assert!(active.current.lock().unwrap().is_none());
    }
}
