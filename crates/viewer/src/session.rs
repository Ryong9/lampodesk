//! The viewer's side of a session: find the host through the signaling server, connect peer to
//! peer, authenticate, then shuttle video in and input out.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::mpsc::{SyncSender as StdSender, TrySendError};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use lampodesk_control::viewer_progress::{server_authority, ViewerProgress};
use lampodesk_core::auth::{Role, SessionBinding, Transcript, ViewerAuth};
use lampodesk_core::clipboard::ClipboardSync;
use lampodesk_core::clock::now_us;
use lampodesk_core::transfer::{self, receive_or_refuse, FileReader, FileReceiver};
use lampodesk_core::config::Config;
use lampodesk_core::peer::{self, Bitrates, Peer};
use lampodesk_core::signal::{self, SignalConn};
use lampodesk_proto::{self as proto, channel, Body, Envelope, SdpKind, SignalMsg};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::transport::RTCIceCandidateInit;
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use rtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};
use tokio::sync::mpsc;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    PeerConnectionEventHandler, RTCPeerConnectionIceEvent, RTCPeerConnectionState,
};
use winit::event_loop::EventLoopProxy;

use lampodesk_icon::Link;

use crate::app::{Outgoing, UiEvent};
use crate::overlay::{Again, TransferUpdate};
use crate::pipeline::{AccessUnit, Shared};
use crate::rtp::FrameAssembler;
use crate::words::Notice;

const SETUP_TIMEOUT: Duration = Duration::from_secs(25);
/// Longest a host may ask this viewer to wait for the person at the host to accept.
const MAX_CONSENT_WAIT: Duration = Duration::from_secs(120);
/// Added to that wait, so that the host's own refusal arrives before this viewer gives up.
const CONSENT_GRACE: Duration = Duration::from_secs(5);
const HOUSEKEEPING_INTERVAL: Duration = Duration::from_millis(100);
/// Minimum spacing between keyframe requests; a keyframe needs a round trip to arrive.
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(400);
const PING_INTERVAL: Duration = Duration::from_secs(1);
/// The first pings go out quickly so the latency figure is available right away.
const FAST_PINGS: u32 = 6;
const FAST_PING_INTERVAL: Duration = Duration::from_millis(150);
const CLOCK_SAMPLES: usize = 20;

pub struct Params {
    pub config: Config,
    pub use_service: bool,
    pub device_id: String,
    pub password: String,
    /// Do not push this machine's clipboard to the host.
    pub view_only: bool,
    pub trust_pc: bool,
}

enum Event {
    LocalCandidate(RTCIceCandidateInit),
    State(RTCPeerConnectionState),
    Channel(Arc<dyn DataChannel>),
    Track(Arc<dyn TrackRemote>),
    /// The task that reads the video stopped by panicking.
    VideoFailed,
    Opened(String),
    /// A message from the host, with its place in [`peer::message_room`].
    Message(String, Envelope, tokio::sync::OwnedSemaphorePermit),
    ChannelClosed(String),
}

#[derive(Default)]
struct ReceiveCounts {
    input: AtomicU64,
    delivered: AtomicU64,
    dropped: AtomicU64,
}

impl ReceiveCounts {
    fn report(&self, text: &mut String) {
        use std::fmt::Write;
        let (replay, other) = lampodesk_core::logging::take_srtp_errors();
        write!(text, "\nkind=rx srtp_window={} rtp_input={} srtp_old_or_duplicate={} srtp_other={} track_sent={} track_drop={}",
            peer::SRTP_WINDOW, self.input.swap(0, Ordering::Relaxed), replay, other,
            self.delivered.swap(0, Ordering::Relaxed), self.dropped.swap(0, Ordering::Relaxed)).unwrap();
    }
}

struct Handler {
    events: mpsc::UnboundedSender<Event>,
    rx: Arc<ReceiveCounts>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    fn on_rtp_input(&self) {
        self.rx.input.fetch_add(1, Ordering::Relaxed);
    }

    fn on_rtp_delivery(&self, delivered: bool) {
        let count = if delivered { &self.rx.delivered } else { &self.rx.dropped };
        count.fetch_add(1, Ordering::Relaxed);
    }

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

    async fn on_data_channel(&self, data_channel: Arc<dyn DataChannel>) {
        let _ = self.events.send(Event::Channel(data_channel));
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let _ = self.events.send(Event::Track(track));
    }
}

fn pump_channel(
    label: String,
    dc: Arc<dyn DataChannel>,
    events: mpsc::UnboundedSender<Event>,
    room: Arc<tokio::sync::Semaphore>,
) {
    tokio::spawn(async move {
        while let Some(event) = dc.poll().await {
            let forwarded = match event {
                DataChannelEvent::OnOpen => events.send(Event::Opened(label.clone())),
                DataChannelEvent::OnMessage(message) => match Envelope::decode_bytes(&message.data) {
                    Ok(envelope) => {
                        // Waits here while the session is behind, and the channel is not read
                        // meanwhile, so the sender is slowed down instead of this side filling up.
                        let Ok(held) = room.clone().acquire_owned().await else { break };
                        events.send(Event::Message(label.clone(), envelope, held))
                    }
                    Err(e) => {
                        log::debug!("undecodable message on '{label}': {e}");
                        Ok(())
                    }
                },
                DataChannelEvent::OnClose => {
                    let _ = events.send(Event::ChannelClosed(label.clone()));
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

/// What the other side says about itself or about a failure, made fit to show: one line, no
/// control characters, not too long. It goes into the window's title, the toolbar and the line
/// the controller shows, and it is the other side's to choose, before it has proven anything.
fn shown(text: &str) -> String {
    let clean: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(120).collect();
    clean.trim().to_string()
}

/// False once the decoder has gone away.
fn dispatch_video(
    assembler: &mut FrameAssembler,
    ready: &mut Vec<crate::rtp::Picture>,
    shared: &Shared,
    units: &StdSender<AccessUnit>,
) -> bool {
    // The normal in-order packet path takes no telemetry lock until a picture completes.
    let delta = &mut assembler.stats;
    if delta.missing | delta.filled | delta.discarded | delta.late_or_duplicate | delta.suppressed != 0 {
        shared.video_stats.lock().unwrap().packets(std::mem::take(delta));
    }
    for picture in ready.drain(..) {
        let received = Instant::now();
        let timing = crate::video_stats::Timing {
            capture_us: lampodesk_core::h264::parse_timing_sei(&picture.data).unwrap_or(0),
            first: picture.first,
            last: picture.last,
            complete: received,
            key: picture.key,
        };
        let mut stats = shared.video_stats.lock().unwrap();
        // A single drain may emit a keyframe and then encounter a newer gap.
        stats.complete(timing, picture.loss_count == assembler.losses);
        match units.try_send(AccessUnit { data: picture.data, received, timing: Some(timing) }) {
            Ok(()) => stats.enqueued(),
            Err(TrySendError::Full(_)) => {
                stats.queue_drops += 1;
                drop(stats);
                shared.note_gap(received);
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
    true
}

/// Reads RTP from the video track and hands complete access units to the decoder.
fn pump_video(
    track: Arc<dyn TrackRemote>,
    units: StdSender<AccessUnit>,
    shared: Arc<Shared>,
    events: mpsc::UnboundedSender<Event>,
) {
    let pump = tokio::spawn(async move {
        let mut assembler = FrameAssembler::new();
        let mut recovery = shared.track_recovery();
        let mut ready = Vec::new();
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                event = track.poll() => match event {
                    Some(TrackRemoteEvent::OnRtpPacket(packet)) => assembler.push(
                        packet.header.sequence_number,
                        packet.header.timestamp,
                        packet.header.marker,
                        packet.payload,
                        Instant::now(),
                        &mut ready,
                    ),
                    Some(TrackRemoteEvent::OnEnded) | None => break,
                    Some(_) => {}
                },
                _ = tick.tick() => assembler.poll(Instant::now(), &mut ready),
            }
            if !dispatch_video(&mut assembler, &mut ready, &shared, &units) {
                return;
            }
            recovery.set_waiting(assembler.awaiting_keyframe());
        }
    });
    // A panic in that task would otherwise go unnoticed: the picture would stand still while the
    // session, and what is typed into it, carried on.
    tokio::spawn(async move {
        if pump.await.is_err_and(|ended| ended.is_panic()) {
            let _ = events.send(Event::VideoFailed);
        }
    });
}

/// Estimates the host's clock relative to ours from ping/pong round trips, NTP style. The sample
/// with the shortest round trip is the least distorted by queueing, so that one wins.
#[derive(Default)]
struct ClockSync {
    samples: VecDeque<(u64, i64)>,
}

impl ClockSync {
    /// Records a pong and returns the current best offset (host clock minus ours), in µs.
    fn observe(&mut self, sent_us: u64, peer_us: u64, now_us: u64) -> Option<i64> {
        let rtt = now_us.checked_sub(sent_us)?;
        let offset = peer_us as i64 - (sent_us + rtt / 2) as i64;
        if self.samples.len() == CLOCK_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((rtt, offset));
        self.samples.iter().min_by_key(|(rtt, _)| *rtt).map(|(_, offset)| *offset)
    }

    fn best_rtt_ms(&self) -> Option<f32> {
        self.samples.iter().map(|(rtt, _)| *rtt).min().map(|rtt| rtt as f32 / 1000.0)
    }
}

#[derive(Default)]
struct Channels {
    control: Option<Arc<dyn DataChannel>>,
    pointer: Option<Arc<dyn DataChannel>>,
    file: Option<Arc<dyn DataChannel>>,
}

enum AuthState {
    /// Waiting for the control channel to open.
    Idle,
    AwaitChallenge(ViewerAuth),
    AwaitResult { binding: SessionBinding, pending: Option<lampodesk_trust::Device> },
    /// The remote accepted the password and signed its identity. Local approval is still outstanding.
    AwaitLocalReview(lampodesk_trust::Device),
    Authenticated,
}

async fn open_signal(params: &mut Params) -> Result<SignalConn> {
    if params.use_service {
        #[cfg(windows)]
        return crate::service_signal::connect(&mut params.config).await;
        #[cfg(not(windows))]
        bail!("service signaling requires Windows");
    }
    ViewerProgress::Contacting(server_authority(&params.config.signal_url).to_owned()).report();
    signal::connect(&params.config).await
}

/// Runs the session to completion and returns why it ended.
pub async fn run(
    mut params: Params,
    shared: Arc<Shared>,
    ui: EventLoopProxy<UiEvent>,
    units: StdSender<AccessUnit>,
    mut input: mpsc::UnboundedReceiver<Outgoing>,
) -> Result<String> {
    let status = |text: String, link: Link| {
        let _ = ui.send_event(UiEvent::Status(text, link));
    };
    let pretty_id = lampodesk_core::config::format_device_id(&params.device_id);

    status(format!("{pretty_id}: contacting server…"), Link::Connecting);
    let SignalConn { tx: signal, rx: mut from_host } = open_signal(&mut params)
        .await.inspect_err(|_| ViewerProgress::ServerFailed.report())?;
    ViewerProgress::ServerConnected.report();
    let _ = signal.send(SignalMsg::Connect { device_id: params.device_id.clone() });
    let session = match tokio::time::timeout(SETUP_TIMEOUT, from_host.recv()).await {
        Err(_) => {
            ViewerProgress::ServerFailed.report();
            bail!("the signaling server did not answer")
        }
        Ok(None) => {
            ViewerProgress::ServerLost.report();
            bail!("the signaling server closed the connection")
        }
        Ok(Some(SignalMsg::Accepted { session })) => session,
        Ok(Some(SignalMsg::Error { reason })) => bail!("{}", shown(&reason)),
        Ok(Some(other)) => bail!("unexpected reply from the signaling server: {other:?}"),
    };
    status(format!("{pretty_id}: connecting…"), Link::Connecting);

    let (events_tx, mut events) = mpsc::unbounded_channel::<Event>();
    let room = peer::message_room();
    let nack = crate::nack::Policy::from_env();
    let rx = Arc::new(ReceiveCounts::default());
    let Peer { pc, .. } =
        peer::build_peer_with_interceptors(
            &params.config.ice_servers,
            params.config.ice_relay_only,
            Arc::new(Handler { events: events_tx.clone(), rx: rx.clone() }),
            Bitrates::default(),
            |registry| nack.install(registry),
        )
        .await?;
    pc.add_transceiver_from_kind(
        RtpCodecKind::Video,
        Some(RTCRtpTransceiverInit { direction: RTCRtpTransceiverDirection::Recvonly, ..Default::default() }),
    )
    .await
    .map_err(|e| anyhow!("preparing to receive video: {e}"))?;

    let mut offer_sdp: Option<String> = None;
    let mut answer_sdp: Option<String> = None;
    let mut early_candidates: Vec<RTCIceCandidateInit> = Vec::new();
    // Video tracks that arrived before the host had proven the password. Nothing is read from
    // them until it has: whoever is on the other end could otherwise feed the decoders, and
    // the screen, anything at all for as long as the proof is allowed to take.
    let mut unproven_tracks: Vec<Arc<dyn TrackRemote>> = Vec::new();
    let mut remote_candidates = 0usize;
    let mut channels = Channels::default();
    let mut auth = AuthState::Idle;
    // The host starts sending as soon as it lets this viewer in, which may be well before the
    // person here has answered a warning. Its newest pointer shape and clipboard text are kept
    // until then, one of each, and used only if the connection goes ahead.
    let mut held_cursor = None;
    let mut held_clipboard = None;
    let mut review_task = tokio::task::JoinSet::new();
    let mut reviewed = None;
    let mut commit_task = tokio::task::JoinSet::new();
    let profile = params.config.profile_path.clone().unwrap_or_else(Config::default_path);
    let mut signaling_open = true;
    let mut clock = ClockSync::default();
    let mut pings_sent = 0u32;
    let mut last_ping = Instant::now();
    let mut last_keyframe_request = Instant::now() - KEYFRAME_REQUEST_INTERVAL;
    let mut host_name = pretty_id.clone();
    let mut clipboard: Option<ClipboardSync> = None;
    let (clipboard_tx, mut local_clipboard) = mpsc::unbounded_channel::<String>();
    let mut uploads: HashMap<u64, mpsc::UnboundedSender<Body>> = HashMap::new();
    let mut next_upload = 0u64;
    // Files from the host are only taken if this viewer's configuration says so.
    // One flag per file being sent, raised to stop it.
    let mut cancels: HashMap<u64, Arc<AtomicBool>> = HashMap::new();
    let mut downloads = params
        .config
        .viewer
        .accept_files
        .then(|| FileReceiver::new(Config::download_dir(&params.config.viewer.download_dir)));
    // Files the user asked of the host, by transfer id, and what writes them. These come
    // whatever `accept_files` says: the user asked for each, chose it at the host's screen, and
    // nothing else is taken this way.
    let mut fetches: HashMap<u64, Fetch> = HashMap::new();
    // Files asked of the host and then given up, by transfer id. What the host still sends of one,
    // having chosen it as it was given up, is turned away and never lands with `downloads`.
    let mut given_up: HashSet<u64> = HashSet::new();
    let mut fetched = FileReceiver::new(Config::download_dir(&params.config.viewer.download_dir));
    let mut housekeeping = tokio::time::interval(HOUSEKEEPING_INTERVAL);
    housekeeping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let deadline = tokio::time::sleep(SETUP_TIMEOUT);
    tokio::pin!(deadline);

    let mut _video_report = None;
    let outcome: Result<String> = async {
        loop {
            if matches!(auth, AuthState::AwaitLocalReview(_)) {
                if let Some(choice) = reviewed.take() {
                    let (profile, id) = (profile.clone(), params.device_id.clone());
                    commit_task.spawn(async move { crate::trust::admitted(&profile, &id, choice).await });
                }
            }
            tokio::select! {
                Some(result) = commit_task.join_next(), if !commit_task.is_empty() => {
                    let moved = result??;
                    let AuthState::AwaitLocalReview(host) = &auth else { bail!("unexpected local trust decision"); };
                    if let Some(old) = moved {
                        log::info!("trusted host ID changed from {old} to {}", params.device_id);
                        if std::env::var_os(lampodesk_control::viewer_progress::REPORT_ENV).is_some() {
                            ViewerProgress::HostIdChanged { previous: old, current: params.device_id.clone() }.report();
                        } else {
                            let _ = ui.send_event(UiEvent::Notice(Notice::HostIdChanged(old, params.device_id.clone())));
                        }
                    }
                    while input.try_recv().is_ok() {}
                    shared.set_host_os(&host.os);
                    let observed = shared.clone();
                    let requests = nack.clone();
                    let receiver = rx.clone();
                    _video_report = Some(lampodesk_core::video_log::Reporter::start(&session, "viewer", move || {
                        let mut snapshot = observed.video_stats.lock().unwrap().snapshot();
                        requests.report(&mut snapshot);
                        receiver.report(&mut snapshot);
                        snapshot
                    }));
                    for track in unproven_tracks.drain(..) {
                        pump_video(track, units.clone(), shared.clone(), events_tx.clone());
                    }
                    let named = shown(&host.name);
                    if !named.is_empty() {
                        host_name = format!("{named} ({pretty_id})");
                    }
                    log::info!("authenticated with {host_name} [{}]", shown(&host.os));
                    if let Some(path) = peer::path(&pc).await {
                        log::info!("the connection is {path}");
                        // Said in the title for as long as the session lasts: a
                        // relayed session is slower, and that is why.
                        if path.relayed() {
                            host_name.push_str(" · relayed");
                        }
                    }
                    status(host_name.clone(), Link::Connected);
                    let to_session = clipboard_tx.clone();
                    match ClipboardSync::start(move |text| {
                        let _ = to_session.send(text);
                    }) {
                        Ok(sync) => clipboard = Some(sync),
                        Err(e) => log::warn!("clipboard sharing unavailable: {e:#}"),
                    }
                    if let Some(shape) = held_cursor.take() {
                        log::debug!("using the pointer shape that arrived during the local check");
                        let _ = ui.send_event(UiEvent::Cursor(shape));
                    }
                    if let (Some(text), Some(sync)) = (held_clipboard.take(), &clipboard) {
                        sync.set_remote(text);
                    }
                    auth = AuthState::Authenticated;
                    // A legacy host skips the unknown field. Only a reply enables the picker.
                    if let Some(control) = &channels.control {
                        peer::send(control, Body::DisplayRequest(proto::DisplayRequest { number: 0, all: false })).await?;
                    }
                }
                Some(result) = review_task.join_next(), if !review_task.is_empty() => {
                    reviewed = Some(result??);
                }
                _ = &mut deadline, if !matches!(auth, AuthState::Authenticated | AuthState::AwaitLocalReview(_)) => {
                    bail!("could not reach the host (the connection timed out)");
                }
                msg = from_host.recv(), if signaling_open => match msg {
                    None => {
                        signaling_open = false;
                        ViewerProgress::ServerLost.report();
                    }
                    Some(SignalMsg::Sdp { kind: SdpKind::Offer, sdp, .. }) => {
                        // One offer. A second one would replace the SDP the password proof is
                        // made over, after the connection was made with the first.
                        if offer_sdp.is_some() {
                            bail!("the host made a second offer");
                        }
                        let offer = RTCSessionDescription::offer(sdp.clone()).map_err(|e| anyhow!("malformed offer: {e}"))?;
                        pc.set_remote_description(offer).await.map_err(|e| anyhow!("applying the offer: {e}"))?;
                        offer_sdp = Some(sdp);
                        let answer = pc.create_answer(None).await.map_err(|e| anyhow!("creating the answer: {e}"))?;
                        pc.set_local_description(answer).await.map_err(|e| anyhow!("applying the answer: {e}"))?;
                        let local = pc.local_description().await.ok_or_else(|| anyhow!("no local description"))?;
                        let _ = signal.send(SignalMsg::Sdp { session: session.clone(), kind: SdpKind::Answer, sdp: local.sdp.clone() });
                        answer_sdp = Some(local.sdp);
                        for candidate in early_candidates.drain(..) {
                            if let Err(e) = pc.add_ice_candidate(candidate).await {
                                log::debug!("remote candidate rejected: {e}");
                            }
                        }
                    }
                    Some(SignalMsg::Ice { candidate, sdp_mid, sdp_mline_index, .. }) => {
                        let init = RTCIceCandidateInit { candidate, sdp_mid, sdp_mline_index, ..Default::default() };
                        remote_candidates += 1;
                        if remote_candidates > peer::MAX_REMOTE_CANDIDATES {
                            // More than any machine has. The rest are not taken.
                            if remote_candidates == peer::MAX_REMOTE_CANDIDATES + 1 {
                                log::warn!("ignoring further candidates: over {} were sent", peer::MAX_REMOTE_CANDIDATES);
                            }
                        } else if offer_sdp.is_none() {
                            early_candidates.push(init);
                        } else if let Err(e) = pc.add_ice_candidate(init).await {
                            log::debug!("remote candidate rejected: {e}");
                        }
                    }
                    Some(SignalMsg::Bye { .. }) if matches!(auth, AuthState::Authenticated) => {
                        return Ok("the host ended the session".to_string());
                    }
                    // Before the session exists this is a failure, and has to read as one.
                    Some(SignalMsg::Bye { .. }) => bail!("the host ended the connection before it was set up"),
                    Some(SignalMsg::Error { reason }) => log::debug!("signaling error: {reason}"),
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
                        log::info!("connection {state}");
                        match state {
                            RTCPeerConnectionState::Failed => bail!("the connection to the host was lost"),
                            RTCPeerConnectionState::Closed if matches!(auth, AuthState::Authenticated) => {
                                return Ok("connection closed".to_string());
                            }
                            RTCPeerConnectionState::Closed => bail!("the connection closed before it was set up"),
                            // The picture on screen is stale from here on; say so instead of
                            // leaving a frozen desktop that looks live.
                            RTCPeerConnectionState::Disconnected if matches!(auth, AuthState::Authenticated) => {
                                ViewerProgress::Interrupted.report();
                                status(format!("{host_name}: connection interrupted, waiting…"), Link::Trouble);
                            }
                            RTCPeerConnectionState::Connected if matches!(auth, AuthState::Authenticated) => {
                                ViewerProgress::Restored.report();
                                status(host_name.clone(), Link::Connected);
                            }
                            _ => {}
                        }
                    }
                    Event::Track(track) if matches!(auth, AuthState::Authenticated) => {
                        pump_video(track, units.clone(), shared.clone(), events_tx.clone());
                    }
                    Event::Track(track) => unproven_tracks.push(track),
                    Event::VideoFailed => bail!("the video from the host could not be read"),
                    Event::Channel(dc) => {
                        let label = dc.label().await.unwrap_or_default();
                        match label.as_str() {
                            channel::CONTROL => channels.control = Some(dc.clone()),
                            channel::POINTER => channels.pointer = Some(dc.clone()),
                            channel::FILE => channels.file = Some(dc.clone()),
                            _ => {}
                        }
                        pump_channel(label, dc, events_tx.clone(), room.clone());
                    }
                    Event::Opened(label) => {
                        if label == channel::CONTROL && matches!(auth, AuthState::Idle) {
                            let control = channels.control.as_ref().ok_or_else(|| anyhow!("control channel missing"))?;
                            status(format!("{pretty_id}: authenticating…"), Link::Connecting);
                            let (state, spake) = ViewerAuth::start(&params.password);
                            peer::send(control, Body::AuthHello(proto::AuthHello { protocol: proto::PROTOCOL_VERSION, spake })).await?;
                            auth = AuthState::AwaitChallenge(state);
                        }
                    }
                    Event::ChannelClosed(label) => {
                        if label == channel::CONTROL {
                            if !matches!(auth, AuthState::Authenticated) {
                                bail!("the host closed the connection before it was set up");
                            }
                            return Ok("the host ended the session".to_string());
                        }
                    }
                    // `_held` is the message's place in the queue, given back when this arm is done.
                    Event::Message(label, envelope, _held) => {
                        let Some(body) = envelope.body else { continue };
                        if label == channel::FILE && matches!(auth, AuthState::Authenticated) {
                            match body {
                                // The host put up its dialog: the user now chooses at its screen.
                                Body::FilePick(proto::FilePick { id }) => {
                                    if let Some(fetch) = fetches.get_mut(&id).filter(|fetch| fetch.stage == Stage::Asked) {
                                        log::info!("the host shows a dialog to choose a file");
                                        fetch.stage = Stage::Picking;
                                        fetch.since = Instant::now();
                                    }
                                }
                                // The host turned down a file asked of it.
                                Body::FileResult(refusal) if fetches.contains_key(&refusal.id) => {
                                    if let Some(fetch) = fetches.remove(&refusal.id) {
                                        fetch.finish(&ui, refusal.id, Err(refusal.detail));
                                    }
                                }
                                // A file asked of the host, on its way.
                                body if transfer_id(&body).is_some_and(|id| fetches.contains_key(&id)) => {
                                    let id = transfer_id(&body).unwrap_or_default();
                                    let (chunk, stopped) = match &body {
                                        Body::FileChunk(chunk) => (chunk.data.len() as u64, None),
                                        Body::FileCancel(cancel) => (0, Some(cancel.reason.clone())),
                                        _ => (0, None),
                                    };
                                    if let Body::FileOffer(offer) = &body {
                                        if let Some(fetch) = fetches.get_mut(&id).filter(|fetch| fetch.stage != Stage::Offered) {
                                            let (name, total) = (offer.name.clone(), offer.size);
                                            let _ = ui.send_event(UiEvent::Transfer(TransferUpdate::Offered { id, name: name.clone(), total }));
                                            let _ = ui.send_event(UiEvent::Notice(Notice::Receiving(name.clone())));
                                            fetch.name = name;
                                            fetch.progress = Progress::new(total);
                                            fetch.stage = Stage::Offered;
                                        }
                                    }
                                    let reply = fetched.handle(body);
                                    if let (Some(reply), Some(file)) = (&reply, &channels.file) {
                                        peer::send(file, reply.clone()).await?;
                                    }
                                    match reply {
                                        Some(Body::FileAccept(_)) => {}
                                        Some(Body::FileResult(result)) => {
                                            if let Some(fetch) = fetches.remove(&id) {
                                                fetch.finish(&ui, id, if result.ok { Ok(()) } else { Err(result.detail) });
                                            }
                                        }
                                        _ => {
                                            if let Some(reason) = stopped {
                                                if let Some(fetch) = fetches.remove(&id) {
                                                    fetch.finish(&ui, id, Err(format!("the host stopped sending ({reason})")));
                                                }
                                            } else if let Some(fetch) = fetches.get_mut(&id) {
                                                fetch.since = Instant::now();
                                                if let Some(sent) = fetch.progress.add(chunk) {
                                                    let _ = ui.send_event(UiEvent::Transfer(TransferUpdate::Progress { id, sent }));
                                                }
                                            }
                                        }
                                    }
                                }
                                // A file asked of the host and given up here. An offer of it crossed
                                // the cancel on the way and is refused; the rest is dropped.
                                body if transfer_id(&body).is_some_and(|id| given_up.contains(&id)) => {
                                    if let (Body::FileOffer(offer), Some(file)) = (&body, &channels.file) {
                                        let stop = proto::FileResult { id: offer.id, ok: false, detail: "cancelled".into() };
                                        peer::send(file, Body::FileResult(stop)).await?;
                                    }
                                }
                                // Replies to a transfer this side started.
                                Body::FileAccept(proto::FileAccept { id }) | Body::FileResult(proto::FileResult { id, .. }) => {
                                    if let Some(to_sender) = uploads.get(&id) {
                                        let _ = to_sender.send(body);
                                    }
                                }
                                // A transfer the host started.
                                other => {
                                    let reply = receive_or_refuse(
                                        downloads.as_mut(),
                                        other,
                                        "this viewer does not accept files from the host",
                                    );
                                    if let (Some(reply), Some(file)) = (reply, &channels.file) {
                                        peer::send(file, reply).await?;
                                    }
                                }
                            }
                            continue;
                        }
                        if label != channel::CONTROL {
                            continue;
                        }
                        let control = channels.control.clone().ok_or_else(|| anyhow!("control channel missing"))?;
                        match body {
                            Body::AuthChallenge(challenge) => {
                                let AuthState::AwaitChallenge(state) = std::mem::replace(&mut auth, AuthState::Idle) else {
                                    bail!("unexpected authentication message from the host");
                                };
                                let (offer, answer) = offer_sdp.as_deref().zip(answer_sdp.as_deref())
                                    .ok_or_else(|| anyhow!("authentication before the connection was negotiated"))?;
                                let transcript = Transcript::from_sdp(offer, answer)?;
                                let binding = state.finish(&challenge.spake, &challenge.confirm, &transcript)
                                    .inspect_err(|_| ViewerProgress::AuthFailed.report())?;
                                let key = lampodesk_core::device::load_key(&profile)?;
                                let device = binding.sign(Role::Viewer, &key, lampodesk_core::device::computer_name(), std::env::consts::OS.into())?;
                                let confirm = binding.confirmation().to_vec();
                                peer::send(&control, Body::AuthFinish(proto::AuthFinish { confirm, device: Some(device) })).await?;
                                auth = AuthState::AwaitResult { binding, pending: None };
                            }
                            Body::AuthFail(fail) => {
                                if fail.reason == "incompatible viewer version" || fail.reason == proto::UPDATE_REQUIRED {
                                    bail!("{}", proto::UPDATE_REQUIRED);
                                }
                                if fail.reason == "wrong password" {
                                    ViewerProgress::AuthFailed.report();
                                }
                                bail!("the host refused the connection: {}", shown(&fail.reason));
                            }
                            // The password was right and the person at the host is being asked.
                            // Only a host that has proven the password itself is believed, and
                            // only up to a limit, so that it cannot keep this viewer waiting
                            // for ever.
                            Body::AuthPending(pending) => {
                                let AuthState::AwaitResult { binding, pending: first } = &mut auth else { bail!("unexpected pending message"); };
                                anyhow::ensure!(first.is_none(), "duplicate pending message");
                                let host = binding.verify(Role::Host, pending.device.as_ref())?;
                                *first = Some(host.clone());
                                let (profile, id, remember) = (profile.clone(), params.device_id.clone(), params.trust_pc);
                                review_task.spawn(async move { crate::trust::review(&profile, &id, &host, remember).await });
                                ViewerProgress::WaitingForConsent.report();
                                let wait = Duration::from_secs(u64::from(pending.timeout_secs)).min(MAX_CONSENT_WAIT);
                                log::info!("the host is asking its user; waiting up to {} s", wait.as_secs());
                                status(format!("{pretty_id}: waiting for the host to accept…"), Link::Connecting);
                                deadline.as_mut().reset(tokio::time::Instant::now() + wait + CONSENT_GRACE);
                            }
                            Body::AuthOk(ok) => {
                                let AuthState::AwaitResult { binding, pending } = &auth else { bail!("unexpected admission message"); };
                                let host = binding.verify(Role::Host, ok.device.as_ref())?;
                                anyhow::ensure!(pending.as_ref().is_none_or(|first| first == &host), "host identity changed during admission");
                                anyhow::ensure!(ok.host_name == host.name && ok.os == host.os, "host metadata differs from its signature");
                                if pending.is_none() {
                                    let (profile, id, remember, host) = (profile.clone(), params.device_id.clone(), params.trust_pc, host.clone());
                                    review_task.spawn(async move { crate::trust::review(&profile, &id, &host, remember).await });
                                }
                                auth = AuthState::AwaitLocalReview(host);
                            }
                            Body::CursorShape(shape) if matches!(auth, AuthState::AwaitLocalReview(_)) => held_cursor = Some(shape),
                            Body::Clipboard(clip) if matches!(auth, AuthState::AwaitLocalReview(_)) => held_clipboard = Some(clip.text),
                            // Nothing below is trusted until the host has proven itself.
                            _ if !matches!(auth, AuthState::Authenticated) => {}
                            Body::DisplayState(state) => {
                                let _ = ui.send_event(UiEvent::Displays(state));
                            }
                            Body::VideoConfig(config) => {
                                log::info!(
                                    "stream: {}x{} @ {} fps, {}",
                                    config.width,
                                    config.height,
                                    config.fps,
                                    shown(&config.encoder)
                                );
                            }
                            Body::CursorShape(shape) => {
                                let _ = ui.send_event(UiEvent::Cursor(shape));
                            }
                            Body::Pong(pong) => {
                                if let Some(offset) = clock.observe(pong.t_us, pong.peer_us, now_us()) {
                                    shared.set_clock_offset(offset);
                                }
                            }
                            Body::Clipboard(clip) => {
                                if let Some(sync) = &clipboard {
                                    sync.set_remote(clip.text);
                                }
                            }
                            _ => {}
                        }
                    }
                },
                outgoing = input.recv() => match outgoing {
                    // The window is gone.
                    None => return Ok("closed".to_string()),
                    Some(_) if !matches!(auth, AuthState::Authenticated) => {}
                    Some(Outgoing::Pointer(body)) => {
                        // Lossy by design: if it cannot go out right now, the next one will.
                        if let Some(pointer) = channels.pointer.as_ref().or(channels.control.as_ref()) {
                            let _ = pointer.try_send(Envelope::new(body).encode_bytes()).await;
                        }
                    }
                    Some(Outgoing::Control(body)) => {
                        if let Some(control) = &channels.control {
                            peer::send(control, body).await?;
                        }
                    }
                    Some(Outgoing::File(path)) => {
                        let Some(file) = channels.file.clone() else { continue };
                        uploads.retain(|_, to_sender| !to_sender.is_closed());
                        next_upload += 1;
                        let (to_sender, replies) = mpsc::unbounded_channel();
                        uploads.insert(next_upload, to_sender);
                        // Flags of transfers that are over are only held here.
                        cancels.retain(|_, flag| Arc::strong_count(flag) > 1);
                        let cancel = Arc::new(AtomicBool::new(false));
                        cancels.insert(next_upload, cancel.clone());
                        let (id, ui) = (next_upload, ui.clone());
                        tokio::spawn(async move {
                            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            let _ = ui.send_event(UiEvent::Notice(Notice::Sending(name.clone())));
                            let report = |update: TransferUpdate| {
                                let _ = ui.send_event(UiEvent::Transfer(update));
                            };
                            let outcome = send_file(file, &path, id, replies, &cancel, &report).await;
                            let notice = match &outcome {
                                Ok(stored) => {
                                    log::info!("sent {} → {stored}", path.display());
                                    Notice::Sent(name)
                                }
                                Err(e) => {
                                    log::warn!("sending {} failed: {e:#}", path.display());
                                    Notice::Failed(name, e.to_string())
                                }
                            };
                            report(TransferUpdate::Finished { id, result: outcome.map(|_| ()).map_err(|e| e.to_string()) });
                            let _ = ui.send_event(UiEvent::Notice(notice));
                        });
                    }
                    Some(Outgoing::CancelFile(id)) => {
                        if let Some(fetch) = fetches.remove(&id) {
                            // The part written so far goes; the host is told to stop.
                            given_up.insert(id);
                            fetched.handle(Body::FileCancel(proto::FileCancel { id, reason: "cancelled".into() }));
                            if let Some(file) = &channels.file {
                                let stop = proto::FileResult { id, ok: false, detail: "cancelled".into() };
                                peer::send(file, Body::FileResult(stop)).await?;
                            }
                            fetch.finish(&ui, id, Err("cancelled".into()));
                        } else if let Some(flag) = cancels.get(&id) {
                            flag.store(true, Ordering::Relaxed);
                        }
                    }
                    Some(Outgoing::Pick) => {
                        // One count for the transfers either way, so that the panel can tell them apart.
                        next_upload += 1;
                        let id = next_upload;
                        let started = TransferUpdate::Started { id, name: String::new(), total: 0, again: Again::Pick };
                        let _ = ui.send_event(UiEvent::Transfer(started));
                        let fetch = Fetch { name: String::new(), progress: Progress::new(0), stage: Stage::Asked, since: Instant::now() };
                        let Some(file) = &channels.file else {
                            fetch.finish(&ui, id, Err("there is no file channel".into()));
                            continue;
                        };
                        fetches.insert(id, fetch);
                        peer::send(file, Body::FilePick(proto::FilePick { id })).await?;
                    }
                },
                local = local_clipboard.recv() => {
                    if let (Some(text), Some(control), true, false) =
                        (local, &channels.control, matches!(auth, AuthState::Authenticated), params.view_only)
                    {
                        peer::send(control, Body::Clipboard(proto::Clipboard { text })).await?;
                    }
                }
                _ = housekeeping.tick(), if matches!(auth, AuthState::Authenticated) => {
                    // A host from before file picking says nothing at all; one that has its dialog
                    // up closes it by itself, before this. One that stops in the middle of a file
                    // without a word leaves it waiting here.
                    let overdue: Vec<(u64, &'static str)> = fetches
                        .iter()
                        .filter_map(|(id, fetch)| match fetch.stage {
                            Stage::Asked if fetch.since.elapsed() >= PICK_ANSWER_TIMEOUT => Some((*id, "the host did not answer")),
                            Stage::Picking if fetch.since.elapsed() >= PICK_TIMEOUT => Some((*id, "no file was chosen in time")),
                            Stage::Offered if fetch.since.elapsed() >= FETCH_IDLE_TIMEOUT => {
                                Some((*id, "nothing came from the host for a while"))
                            }
                            _ => None,
                        })
                        .collect();
                    for (id, reason) in overdue {
                        if let Some(fetch) = fetches.remove(&id) {
                            given_up.insert(id);
                            // The part written so far, if any, goes.
                            fetched.handle(Body::FileCancel(proto::FileCancel { id, reason: "cancelled".into() }));
                            if let Some(file) = &channels.file {
                                let stop = proto::FileResult { id, ok: false, detail: "cancelled".into() };
                                peer::send(file, Body::FileResult(stop)).await?;
                            }
                            fetch.finish(&ui, id, Err(reason.into()));
                        }
                    }
                    let Some(control) = &channels.control else { continue };
                    if keyframe_due(&shared, last_keyframe_request.elapsed()) {
                        last_keyframe_request = Instant::now();
                        peer::send(control, Body::RequestKeyframe(proto::RequestKeyframe {})).await?;
                        shared.video_stats.lock().unwrap().request(last_keyframe_request);
                    }
                    let interval = if pings_sent < FAST_PINGS { FAST_PING_INTERVAL } else { PING_INTERVAL };
                    if last_ping.elapsed() >= interval {
                        last_ping = Instant::now();
                        pings_sent += 1;
                        peer::send(control, Body::Ping(proto::Ping { t_us: now_us() })).await?;
                    }
                }
            }
        }
    }
    .await;

    if let Some(rtt) = clock.best_rtt_ms() {
        log::info!("best round trip to the host: {rtt:.1} ms");
    }
    let _ = signal.send(SignalMsg::Bye { session });
    let _ = pc.close().await;
    outcome
}

/// Retry at the existing rate limit while recovery is pending. Recheck at send time
/// so a picture assembled during the cooldown cancels the next request.
fn keyframe_due(shared: &Shared, elapsed: Duration) -> bool {
    elapsed >= KEYFRAME_REQUEST_INTERVAL && shared.keyframe_needed()
}

/// How long the host has to put up its dialog for a file asked of it.
const PICK_ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the dialog may stay up. The host closes it after five minutes; this is for a host
/// that does not.
const PICK_TIMEOUT: Duration = Duration::from_secs(6 * 60);
/// How long a file on its way from the host may go without a message before it is given up. The
/// host waits half a minute for the accept and two for the last word, and sends without pause
/// in between; a connection that stalls longer than this is lost anyway.
const FETCH_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// A file asked of the host. Its name is known once the host offers it.
struct Fetch {
    name: String,
    progress: Progress,
    stage: Stage,
    /// Since when it has been at this stage.
    since: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Asked for; the host has not put up its dialog yet.
    Asked,
    /// The dialog is up at the host's screen.
    Picking,
    /// The host offered the file chosen, and the transfer is on.
    Offered,
}

impl Fetch {
    fn finish(self, ui: &EventLoopProxy<UiEvent>, id: u64, result: Result<(), String>) {
        let notice = match &result {
            Ok(()) => {
                log::info!("received a file from the host");
                Notice::Received(self.name)
            }
            Err(e) => {
                log::warn!("a file from the host did not arrive: {e}");
                Notice::Failed(self.name, e.clone())
            }
        };
        let _ = ui.send_event(UiEvent::Transfer(TransferUpdate::Finished { id, result }));
        let _ = ui.send_event(UiEvent::Notice(notice));
    }
}

/// The transfer a message of the file channel is about.
fn transfer_id(body: &Body) -> Option<u64> {
    match body {
        Body::FileOffer(m) => Some(m.id),
        Body::FileAccept(m) => Some(m.id),
        Body::FileChunk(m) => Some(m.id),
        Body::FileEnd(m) => Some(m.id),
        Body::FileResult(m) => Some(m.id),
        Body::FileCancel(m) => Some(m.id),
        _ => None,
    }
}

/// Sends one file to the host and returns the name the host stored it under.
async fn send_file(
    channel: Arc<dyn DataChannel>,
    path: &Path,
    id: u64,
    mut replies: mpsc::UnboundedReceiver<Body>,
    cancel: &AtomicBool,
    report: &(dyn Fn(TransferUpdate) + Send + Sync),
) -> Result<String> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // Announced before the file is even opened, so that a file that cannot be read still shows
    // up in the list, with the reason.
    let total = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    report(TransferUpdate::Started { id, name, total, again: Again::Send(path.to_path_buf()) });

    let (reader, offer) = FileReader::open(path, id)?;
    let mut progress = Progress::new(total);
    let mut sent = |total: u64| {
        if let Some(sent) = progress.add_up_to(total) {
            report(TransferUpdate::Progress { id, sent });
        }
    };
    transfer::send(&channel, reader, offer, &mut replies, cancel, &mut sent).await.map(|delivered| delivered.stored)
}

/// Decides when a transfer's progress is worth telling the window about: often enough to look
/// alive, rarely enough not to flood its event queue with one message per 16 KB chunk.
struct Progress {
    sent: u64,
    reported: u64,
    step: u64,
}

impl Progress {
    fn new(total: u64) -> Self {
        // About two hundred updates for a file, and never more than one per megabyte.
        Self { sent: 0, reported: 0, step: (total / 200).max(1024 * 1024) }
    }

    /// Counts `bytes` more as sent. Returns the running total when it should be reported.
    fn add(&mut self, bytes: u64) -> Option<u64> {
        self.add_up_to(self.sent + bytes)
    }

    /// Counts `total` bytes as sent in all. Returns it when it should be reported.
    fn add_up_to(&mut self, total: u64) -> Option<u64> {
        self.sent = total;
        if self.sent - self.reported >= self.step {
            self.reported = self.sent;
            Some(self.sent)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_and_track_handoff_are_separate_window_deltas() {
        let (events, _) = mpsc::unbounded_channel();
        let handler = Handler { events, rx: Arc::default() };
        handler.on_rtp_input();
        handler.on_rtp_input();
        handler.on_rtp_input();
        handler.on_rtp_delivery(true);
        handler.on_rtp_delivery(false);
        let mut text = String::new();
        handler.rx.report(&mut text);
        assert!(text.contains("kind=rx srtp_window=512 rtp_input=3"));
        assert!(text.contains("track_sent=1 track_drop=1"));
        text.clear();
        handler.rx.report(&mut text);
        assert!(text.contains("rtp_input=0"));
        assert!(text.contains("track_sent=0 track_drop=0"));
    }

    #[test]
    fn a_full_decoder_queue_records_drops_and_still_requests_recovery() {
        let shared = Shared::new();
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        let mut assembler = FrameAssembler::new();
        let mut ready = Vec::new();
        for n in 0..2 {
            assembler.push(n, u32::from(n), true, bytes::Bytes::from_static(&[0x41, 0x9a, 0x02, 0x05]), Instant::now(), &mut ready);
        }
        assert_eq!(ready.len(), 2);
        assert!(dispatch_video(&mut assembler, &mut ready, &shared, &tx));
        assert!(shared.keyframe_needed());
        let text = shared.video_stats.lock().unwrap().snapshot();
        assert!(text.contains("queue_depth=1 queue_peak=1"));
        assert!(text.contains("queue_drops=1"));
    }

    #[cfg(feature = "software-decoder")]
    #[test]
    fn timing_survives_packet_assembly_decode_and_latest_frame_replacement() {
        use lampodesk_core::h264::{insert_timing_sei, nal_units};
        use openh264::{encoder::Encoder, formats::YUVBuffer};
        let raw = Encoder::new().unwrap().encode(&YUVBuffer::new(64, 64)).unwrap().to_vec();
        let shared = Shared::new();
        let (tx, rx) = crate::pipeline::unit_queue();
        let mut assembler = FrameAssembler::new();
        let mut ready = Vec::new();
        let mut sequence = 1;
        for ts in [1000, 2000] {
            let au = insert_timing_sei(&raw, ts);
            let mut nals = nal_units(&au).peekable();
            while let Some(nal) = nals.next() {
                assembler.push(sequence, ts as u32, nals.peek().is_none(),
                    bytes::Bytes::copy_from_slice(nal.data), Instant::now(), &mut ready);
                sequence += 1;
                assert!(dispatch_video(&mut assembler, &mut ready, &shared, &tx));
            }
        }
        drop(tx);
        crate::pipeline::run_decoder(rx, shared.clone(), true, || {}).unwrap();
        let d = shared.take_frame().unwrap();
        assert_eq!(d.frame.timestamp_us, 2000);
        assert_eq!(d.timing.unwrap().capture_us, 2000);
        let mut stats = shared.video_stats.lock().unwrap();
        stats.present(d.frame.timestamp_us, d.timing, d.started, d.finished, Instant::now(), Instant::now());
        let text = stats.snapshot();
        for field in ["received=2 ", "decoded=2 ", "presented=1 ", "replaced=1 ", "unmatched=0",
                      "queue_depth=0 queue_peak=2", "kind=present capture_us=2000 key=1"] {
            assert!(text.contains(field), "{text}");
        }
    }

    #[test]
    fn keyframe_retries_stop_when_the_picture_is_repaired() {
        let shared = Shared::new();
        let mut recovery = shared.track_recovery();
        assert!(!keyframe_due(&shared, KEYFRAME_REQUEST_INTERVAL));
        recovery.set_waiting(true);
        assert!(keyframe_due(&shared, KEYFRAME_REQUEST_INTERVAL));
        assert!(!keyframe_due(&shared, HOUSEKEEPING_INTERVAL));
        assert!(keyframe_due(&shared, KEYFRAME_REQUEST_INTERVAL), "retry without another loss");
        recovery.set_waiting(false);
        assert!(!keyframe_due(&shared, KEYFRAME_REQUEST_INTERVAL));
    }

    #[test]
    fn progress_is_reported_in_steps_not_per_chunk() {
        const CHUNK: u64 = 16 * 1024;
        // A 10 MB file: one report per megabyte.
        let mut progress = Progress::new(10 * 1024 * 1024);
        let reports: Vec<u64> = (0..640).filter_map(|_| progress.add(CHUNK)).collect();
        assert_eq!(reports.len(), 10);
        assert_eq!(reports.last(), Some(&(10 * 1024 * 1024)));
        // A 4 GB file: about two hundred reports, not a quarter of a million.
        let mut progress = Progress::new(4 * 1024 * 1024 * 1024);
        let reports = (0..262_144).filter_map(|_| progress.add(CHUNK)).count();
        assert!((190..=210).contains(&reports), "{reports}");
        // A small file finishes without any; its end is reported separately.
        let mut progress = Progress::new(100);
        assert_eq!(progress.add(100), None);
    }

    #[test]
    fn clock_offset_is_recovered_from_a_symmetric_round_trip() {
        // The host clock runs 5 s ahead; each direction takes 10 ms.
        let mut sync = ClockSync::default();
        let offset = sync.observe(1_000_000, 6_010_000, 1_020_000).unwrap();
        assert_eq!(offset, 5_000_000);
        assert_eq!(sync.best_rtt_ms(), Some(20.0));
    }

    #[test]
    fn the_fastest_round_trip_wins() {
        let mut sync = ClockSync::default();
        // A delayed reply (100 ms back, 10 ms out) skews the estimate by 45 ms...
        let skewed = sync.observe(0, 5_010_000, 110_000).unwrap();
        assert_eq!(skewed, 4_955_000);
        // ...until a cleaner sample arrives.
        let clean = sync.observe(200_000, 5_210_000, 220_000).unwrap();
        assert_eq!(clean, 5_000_000);
        // A later noisy sample does not displace it.
        assert_eq!(sync.observe(400_000, 5_480_000, 500_000).unwrap(), 5_000_000);
    }

    #[test]
    fn a_host_clock_behind_ours_gives_a_negative_offset() {
        let mut sync = ClockSync::default();
        assert_eq!(sync.observe(10_000_000, 3_005_000, 10_010_000).unwrap(), -7_000_000);
        // A reply that claims to predate its request is ignored.
        assert_eq!(ClockSync::default().observe(10, 0, 5), None);
    }
}
