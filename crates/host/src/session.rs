//! One viewer's connection to this host, from the signaling introduction to hang-up.
//!
//! Nothing is captured, encoded or injected until the viewer has proven it knows the access
//! password over the encrypted channel; an unauthenticated peer can only exchange the handful of
//! authentication messages.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use bytes::Bytes;
use lampodesk_core::auth::{HostAuth, Role, Transcript};
use lampodesk_core::clipboard::ClipboardSync;
use lampodesk_core::config::Config;
use lampodesk_core::peer::{self, Bitrates, Peer};
use lampodesk_core::transfer;
use lampodesk_proto::{self as proto, channel, Body, Envelope, SdpKind, SignalMsg};
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::transport::RTCIceCandidateInit;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind};
use tokio::sync::{mpsc, watch, Notify};
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit};
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::peer_connection::{
    PeerConnectionEventHandler, RTCPeerConnectionIceEvent, RTCPeerConnectionState,
};

use crate::files::Files;
use crate::pick::NotPicked;
use crate::input::{self, Injector};
use crate::video::{self, VideoControl, VideoEvent, VideoSettings};
use crate::{ConsentOutcome, Events, HostEvent};

/// How long a peer may take to connect and authenticate before it is dropped.
const AUTH_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the person at this machine has to answer a viewer that proved the password.
const CONSENT_TIMEOUT: Duration = Duration::from_secs(30);
/// Encoded frames waiting for the network. If this fills up the link cannot keep pace; dropping
/// and asking for a keyframe beats building a backlog of stale frames.
const FRAME_QUEUE: usize = 4;
/// Share of the congestion controller's estimate given to the encoder. The rest covers RTP
/// overhead and retransmissions.
const ENCODER_SHARE: f64 = 0.9;

/// Throttles password guessing.
///
/// Every attempt is charged as a failure the moment it starts and refunded only when the viewer
/// proves the password. A viewer learns from `AuthChallenge` whether its guess was right, so
/// counting only explicit wrong answers would let a guesser walk away uncounted after every try.
///
/// Two limits apply:
///
/// * Per source: a source with [`Self::MAX_FAILURES`] recent failures is refused. Counting per
///   source keeps a stranger who knows the device ID from locking the owner out; their failures
///   only block their own address.
/// * Across all sources: once the recent failures of everyone together pass
///   [`Self::FREE_FAILURES`], every further attempt is answered late. That bounds a guesser who
///   has many addresses without ever refusing the owner.
pub struct AuthGuard {
    failures: Mutex<HashMap<String, VecDeque<Instant>>>,
}

/// One started attempt, to be refunded with [`AuthGuard::succeeded`] if it authenticates.
#[derive(Debug, Clone)]
pub struct Attempt {
    source: String,
    at: Instant,
    /// How long to wait before answering this attempt.
    pub delay: Duration,
}

impl AuthGuard {
    const WINDOW: Duration = Duration::from_secs(300);
    const MAX_FAILURES: usize = 5;
    /// Recent failures across all sources that cost nothing: a few people mistyping.
    const FREE_FAILURES: usize = 10;
    /// Added to the answer delay for each recent failure beyond [`Self::FREE_FAILURES`].
    const DELAY_STEP: Duration = Duration::from_millis(500);
    /// Kept well inside the authentication deadline so a correct password still gets through.
    const MAX_DELAY: Duration = Duration::from_secs(8);

    pub fn new() -> Arc<Self> {
        Arc::new(Self { failures: Mutex::new(HashMap::new()) })
    }

    /// Starts an attempt from `source`, or returns `None` while that source is locked out.
    pub fn begin(&self, source: &str) -> Option<Attempt> {
        self.begin_at(source, Instant::now())
    }

    fn begin_at(&self, source: &str, now: Instant) -> Option<Attempt> {
        let mut failures = self.failures.lock().unwrap();
        // Forget expired failures everywhere, so the map only holds recently active sources.
        failures.retain(|_, times| {
            while times.front().is_some_and(|t| now.saturating_duration_since(*t) > Self::WINDOW) {
                times.pop_front();
            }
            !times.is_empty()
        });
        let total: usize = failures.values().map(VecDeque::len).sum();
        let times = failures.entry(source.to_string()).or_default();
        if times.len() >= Self::MAX_FAILURES {
            return None;
        }
        times.push_back(now);
        let excess = total.saturating_sub(Self::FREE_FAILURES) as u32;
        let delay = Self::DELAY_STEP.saturating_mul(excess).min(Self::MAX_DELAY);
        Some(Attempt { source: source.to_string(), at: now, delay })
    }

    /// Refunds an attempt that authenticated.
    pub fn succeeded(&self, attempt: &Attempt) {
        let mut failures = self.failures.lock().unwrap();
        if let Some(times) = failures.get_mut(&attempt.source) {
            if let Some(i) = times.iter().position(|t| *t == attempt.at) {
                times.remove(i);
            }
            if times.is_empty() {
                failures.remove(&attempt.source);
            }
        }
    }

    /// How many attempts from `source` are counted against it right now.
    pub fn recent_failures(&self, source: &str) -> u32 {
        let now = Instant::now();
        let failures = self.failures.lock().unwrap();
        failures.get(source).map_or(0, |times| {
            times.iter().filter(|t| now.saturating_duration_since(**t) <= Self::WINDOW).count() as u32
        })
    }
}

/// The bucket for viewers whose address could not be determined. It is shared on purpose: an
/// address the viewer can make up must never buy a bucket of its own.
const UNKNOWN_SOURCE: &str = "unknown";

/// The key a viewer's failures are counted under: its IP address as the host's ICE agent sees it.
/// A viewer behind a NAT or a TURN relay is counted under that NAT's or relay's address.
async fn viewer_source(pc: &Arc<dyn webrtc::peer_connection::PeerConnection>) -> String {
    let address = match pc.sctp().await {
        Some(sctp) => match sctp.transport().ice_transport().get_selected_candidate_pair().await {
            Ok(Some(pair)) => Some(pair.remote().address.clone()),
            _ => None,
        },
        None => None,
    };
    match address.as_deref().map(source_key) {
        Some(Some(key)) => key,
        Some(None) => {
            log::warn!("viewer address '{}' is not an IP address; counting it with other unknown sources", address.unwrap_or_default());
            UNKNOWN_SOURCE.to_string()
        }
        None => {
            log::warn!("the viewer's address is not available; counting it with other unknown sources");
            UNKNOWN_SOURCE.to_string()
        }
    }
}

/// Reduces an address to the unit one party plausibly controls: a single IPv4 address, or an
/// IPv6 /48 (the size commonly delegated to one site). Returns `None` for anything that is not
/// an IP address — an mDNS candidate keeps the `.local` name its sender chose, and a name the
/// sender chooses is not an identity.
fn source_key(address: &str) -> Option<String> {
    match address.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok()? {
        std::net::IpAddr::V4(v4) => Some(v4.to_string()),
        std::net::IpAddr::V6(v6) => Some(match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}::/48", s[0], s[1], s[2])
            }
        }),
    }
}

/// Handles `AuthHello`: charges the attempt, then prepares the challenge. Returns `None` while
/// the source is locked out. The attempt is charged before anything can fail, so a malformed
/// hello costs the sender a try as well.
fn start_auth(
    guard: &AuthGuard,
    password: &str,
    source: &str,
    viewer_spake: &[u8],
    transcript: Result<Transcript>,
) -> Result<Option<(HostAuth, Attempt, proto::AuthChallenge)>> {
    let Some(attempt) = guard.begin(source) else { return Ok(None) };
    let (state, spake, confirm) = HostAuth::respond(password, viewer_spake, transcript?)?;
    Ok(Some((state, attempt, proto::AuthChallenge { spake, confirm })))
}

/// Refund the attempt only after both password confirmation and the peer signature succeed.
fn finish_auth(guard: &AuthGuard, state: &HostAuth, attempt: &Attempt, finish: &proto::AuthFinish)
    -> Result<(lampodesk_core::auth::SessionBinding, lampodesk_trust::Device), &'static str>
{
    let binding = state.binding(&finish.confirm).map_err(|_| "wrong password")?;
    let device = binding.verify(Role::Viewer, finish.device.as_ref()).map_err(|_| "invalid viewer device proof")?;
    guard.succeeded(attempt);
    Ok((binding, device))
}

/// What this host shows of itself to a viewer that proved the password.
fn host_proof(profile: &std::path::Path, binding: &lampodesk_core::auth::SessionBinding) -> Result<proto::DeviceProof> {
    let key = lampodesk_core::device::load_key(profile)?;
    binding.sign(Role::Host, &key, lampodesk_core::device::computer_name(), std::env::consts::OS.into())
}

/// Whether the device with this key is trusted, and whether it has connected before. A list that
/// could not be read trusts nobody: where unknown devices need a yes at this machine its user is
/// asked, and where the password is enough it still is. Refusing everybody instead would leave
/// an unattended host unreachable over one damaged file.
fn standing(list: Option<&lampodesk_trust::HostDevices>, key: &str) -> (bool, bool) {
    match list {
        Some(list) => (list.trusts(key), list.entries.iter().any(|e| e.device.key == key)),
        None => (false, false),
    }
}

/// How often at most a viewer of another protocol version is reported.
const UPDATE_NOTICE_EVERY: Duration = Duration::from_secs(10 * 60);

/// Lets a report through once per interval.
#[derive(Default)]
pub(crate) struct Sparse(Mutex<Option<Instant>>);

impl Sparse {
    fn due(&self, now: Instant) -> bool {
        let mut last = self.0.lock().unwrap();
        if last.is_some_and(|at| now.saturating_duration_since(at) < UPDATE_NOTICE_EVERY) {
            return false;
        }
        *last = Some(now);
        true
    }
}

/// At most one viewer controls the machine. A newly authenticated viewer takes over from the
/// previous one, the way a second remote login would.
#[derive(Default)]
pub(crate) struct ActiveSession {
    current: Mutex<Option<ActiveViewer>>,
}

struct ActiveViewer {
    kicked: Arc<Notify>,
    input: Option<Box<dyn Injector>>,
}

impl Drop for ActiveViewer {
    fn drop(&mut self) {
        if let Some(input) = &mut self.input {
            input.release_all();
        }
    }
}

struct InputOwner<'a> {
    active: &'a ActiveSession,
    kicked: Arc<Notify>,
}

impl InputOwner<'_> {
    fn with_input(&self, apply: impl FnOnce(&mut dyn Injector)) {
        let mut current = self.active.current.lock().unwrap();
        if let Some(viewer) = current.as_mut().filter(|v| Arc::ptr_eq(&v.kicked, &self.kicked)) {
            if let Some(input) = viewer.input.as_deref_mut() {
                apply(input);
            }
        }
    }
}

impl Drop for InputOwner<'_> {
    fn drop(&mut self) {
        let mut current = self.active.current.lock().unwrap();
        if current.as_ref().is_some_and(|v| Arc::ptr_eq(&v.kicked, &self.kicked)) {
            *current = None;
        }
    }
}

impl ActiveSession {
    fn take_over(&self, input: Option<Box<dyn Injector>>) -> InputOwner<'_> {
        let kicked = Arc::new(Notify::new());
        let mut current = self.current.lock().unwrap();
        if let Some(previous) = current.take() {
            previous.kicked.notify_one();
            // Drop the old injector under the same lock used to deliver input. Its releases
            // must finish before the next viewer can press a key or start a drag.
            drop(previous);
        }
        *current = Some(ActiveViewer { kicked: kicked.clone(), input });
        InputOwner { active: self, kicked }
    }
}

/// Every session that is still running, so that this machine's user can end one or all.
#[derive(Default)]
pub(crate) struct Sessions {
    live: Mutex<HashMap<String, Arc<Notify>>>,
}

impl Sessions {
    fn join(&self, session: &str) -> Arc<Notify> {
        let mine = Arc::new(Notify::new());
        self.live.lock().unwrap().insert(session.to_string(), mine.clone());
        mine
    }

    fn leave(&self, session: &str) {
        self.live.lock().unwrap().remove(session);
    }

    /// Asks one session to end, or all of them with `None`.
    pub(crate) fn end(&self, session: Option<&str>) {
        let live = self.live.lock().unwrap();
        match session {
            Some(id) => {
                if let Some(one) = live.get(id) {
                    one.notify_one();
                }
            }
            None => live.values().for_each(|each| each.notify_one()),
        }
    }
}

/// Viewers that proved the password and wait for this machine's user to let them in.
#[derive(Default)]
pub(crate) struct Consents {
    waiting: Mutex<HashMap<String, (String, mpsc::UnboundedSender<Event>)>>,
}

impl Consents {
    fn ask(&self, session: &str, key: &str, answer_to: mpsc::UnboundedSender<Event>) {
        self.waiting.lock().unwrap().insert(session.to_string(), (key.to_owned(), answer_to));
    }

    fn done(&self, session: &str) {
        self.waiting.lock().unwrap().remove(session);
    }

    /// Passes the answer to the waiting session. False when nobody is waiting under that name;
    /// each request can be answered once.
    pub(crate) fn answer(&self, session: &str, allow: bool, trust_key: Option<&str>) -> bool {
        let mut pending = self.waiting.lock().unwrap();
        if let Some(key) = trust_key {
            if !allow || pending.get(session).is_none_or(|(waiting_key, _)| waiting_key != key) { return false; }
        }
        match pending.remove(session) {
            Some((_, waiting)) => waiting.send(Event::Consent { allow, trust: trust_key.is_some() }).is_ok(),
            None => false,
        }
    }
}

/// Resolves once the host has been stopped (or dropped).
pub(crate) async fn stopped(stopping: &mut watch::Receiver<bool>) {
    // The value this hands back borrows a lock; do not let it out into a `select!`.
    let _ = stopping.wait_for(|stopped| *stopped).await;
}

pub(crate) struct Shared {
    #[cfg(test)]
    pub skip_capture: bool,
    pub config: Config,
    pub guard: Arc<AuthGuard>,
    pub active: ActiveSession,
    pub display: usize,
    /// Where progress is reported. Closed when the host is stopped.
    pub events: Events,
    /// Becomes true when the host is stopped.
    pub stopping: watch::Receiver<bool>,
    pub sessions: Sessions,
    pub consents: Consents,
    /// When a viewer of another protocol version was last reported.
    pub update_notices: Sparse,
}

pub(crate) enum Event {
    LocalCandidate(RTCIceCandidateInit),
    State(RTCPeerConnectionState),
    Opened(&'static str),
    /// A message from the viewer, with its place in [`peer::message_room`].
    Message(&'static str, Envelope, tokio::sync::OwnedSemaphorePermit),
    ChannelClosed(&'static str),
    /// The capture thread has finished, with an error if it failed.
    VideoEnded(Option<String>),
    /// The user of this machine copied new text.
    LocalClipboard(String),
    /// Whether the viewer that proved the password is let in.
    Consent { allow: bool, trust: bool },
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

/// The most pixel data sent for a mouse pointer: what one message holds, with room for the rest
/// of it. A pointer of 96x96 fits as it is.
const MAX_CURSOR_BYTES: usize = peer::MAX_MESSAGE_BYTES - 1024;

/// Makes a pointer image small enough to send by keeping every second (third, ...) pixel. The
/// viewer then shows a smaller pointer than the host has, which is better than none, and better
/// than what it was: a message too large for the channel, which ended the session.
fn fit_cursor(shape: proto::CursorShape, max_bytes: usize) -> proto::CursorShape {
    let (w, h) = (shape.width as usize, shape.height as usize);
    // Hidden, or not what it says it is: passed on as it came, for the viewer to judge.
    if shape.rgba.len() <= max_bytes || w == 0 || h == 0 || shape.rgba.len() != w * h * 4 {
        return shape;
    }
    let step = (2..).find(|step| w.div_ceil(*step) * h.div_ceil(*step) * 4 <= max_bytes).expect("a step this large exists");
    let (small_w, small_h) = (w.div_ceil(step), h.div_ceil(step));
    let mut rgba = Vec::with_capacity(small_w * small_h * 4);
    for y in (0..h).step_by(step) {
        for x in (0..w).step_by(step) {
            let at = (y * w + x) * 4;
            rgba.extend_from_slice(&shape.rgba[at..at + 4]);
        }
    }
    proto::CursorShape {
        width: small_w as u32,
        height: small_h as u32,
        hot_x: (shape.hot_x as usize / step).min(small_w - 1) as u32,
        hot_y: (shape.hot_y as usize / step).min(small_h - 1) as u32,
        rgba,
    }
}

/// Forwards one data channel's events into the session's event queue.
fn pump_channel(
    label: &'static str,
    dc: Arc<dyn DataChannel>,
    events: mpsc::UnboundedSender<Event>,
    room: Arc<tokio::sync::Semaphore>,
    #[cfg(windows)] diagnostics: Arc<std::sync::OnceLock<video::stats::Stats>>,
) {
    tokio::spawn(async move {
        while let Some(event) = dc.poll().await {
            let forwarded = match event {
                DataChannelEvent::OnOpen => events.send(Event::Opened(label)),
                DataChannelEvent::OnMessage(message) => match Envelope::decode_bytes(&message.data) {
                    Ok(envelope) => {
                        // Timestamp a viewer request where the channel delivers it. The session
                        // may spend seconds in write_sample before handling the queued message.
                        #[cfg(windows)]
                        if matches!(envelope.body, Some(Body::RequestKeyframe(_))) {
                            if let Some(stats) = diagnostics.get() {
                                stats.requested();
                            }
                        }
                        // Waits here while the session is behind, and the channel is not read
                        // meanwhile, so the sender is slowed down instead of this side filling up.
                        let Ok(held) = room.clone().acquire_owned().await else { break };
                        events.send(Event::Message(label, envelope, held))
                    }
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
    AwaitFinish(HostAuth, Attempt),
    /// The password was proven; whether the viewer gets in has not been decided yet.
    AwaitConsent { address: String, device: lampodesk_trust::Device, host_proof: proto::DeviceProof },
    Authenticated,
}

struct Video {
    #[cfg(target_os = "macos")]
    _report: lampodesk_core::video_log::Reporter,
    #[cfg(windows)]
    _reporter: std::sync::mpsc::Sender<()>,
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

fn host_bitrates(host: &lampodesk_core::config::HostConfig) -> Bitrates {
    // Preserve the existing upper-bound priority for inverted limits.
    let max = u64::from(host.max_bitrate_kbps).max(1) * 1000;
    let min = (u64::from(host.min_bitrate_kbps) * 1000).min(max);
    let start = (u64::from(host.start_bitrate_kbps) * 1000).clamp(min, max);
    Bitrates { start, min, max }
}

pub(crate) async fn run(
    session: String,
    shared: Arc<Shared>,
    signal: mpsc::UnboundedSender<SignalMsg>,
    mut from_viewer: mpsc::UnboundedReceiver<SignalMsg>,
) -> Result<()> {
    let config = &shared.config;
    let (events_tx, mut events) = mpsc::unbounded_channel::<Event>();

    let bitrates = host_bitrates(&config.host);
    let handler = Arc::new(Handler { events: events_tx.clone() });
    #[cfg(windows)]
    let diagnostics = Arc::new(std::sync::OnceLock::new());
    #[cfg(windows)]
    let mut initial = None;
    #[cfg(windows)]
    let Peer { pc, target_bitrate } = peer::build_peer_with_pacer(
        &config.ice_servers, config.ice_relay_only, handler, bitrates,
        |gcc| {
            let pacer = video::pacer::WindowsPacer::new(diagnostics.clone(), gcc);
            initial = Some((gcc, pacer.target_bps(), pacer.burst_bits()));
            Some(pacer)
        },
    ).await?;
    #[cfg(not(windows))]
    let Peer { pc, target_bitrate } =
        peer::build_peer(&config.ice_servers, config.ice_relay_only, handler, bitrates).await?;
    // Anything below that fails before the session proper must not leave the connection open.
    let close_on_error = peer::CloseOnDrop::new(pc.clone());

    // Video track.
    let ssrc = rand::random::<u32>();
    #[cfg(windows)]
    let mut diagnostic_path = None;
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
    let room = peer::message_room();
    for (label, channel) in [(channel::CONTROL, &control), (channel::POINTER, &pointer), (channel::FILE, &file)] {
        pump_channel(label, channel.clone(), events_tx.clone(), room.clone(),
            #[cfg(windows)]
            diagnostics.clone(),
        );
    }

    // Offer.
    let offer = pc.create_offer(None).await.map_err(|e| anyhow!("creating the offer: {e}"))?;
    pc.set_local_description(offer).await.map_err(|e| anyhow!("applying the offer: {e}"))?;
    let local = pc.local_description().await.ok_or_else(|| anyhow!("no local description"))?;
    let _ = signal.send(SignalMsg::Sdp { session: session.clone(), kind: SdpKind::Offer, sdp: local.sdp.clone() });

    let mut remote_sdp: Option<String> = None;
    let mut early_candidates: Vec<RTCIceCandidateInit> = Vec::new();
    let mut remote_candidates = 0usize;
    let mut auth = AuthState::AwaitHello;
    let mut video: Option<Video> = None;
    let mut displays = video::displays::Displays::new(shared.display);
    // Encoded frames and stream events of the running capture, straight from its bounded queue.
    let mut frames: Option<mpsc::Receiver<VideoEvent>> = None;
    let mut clipboard: Option<ClipboardSync> = None;
    let mut files: Option<Files> = None;
    // What an offered file is refused with while there is no receiver.
    let mut files_off = String::from("file transfer is disabled on this host");
    // The host's files on their way to the viewer: where the viewer's answers about each go.
    let mut giving: HashMap<u64, mpsc::UnboundedSender<Body>> = HashMap::new();
    // Their tasks, each from its dialog on. Stopped when the session ends, by being dropped, which
    // closes a dialog still open.
    let mut giving_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let mut takeover: Option<InputOwner<'_>> = None;
    let mut signaling_open = true;
    let deadline = tokio::time::sleep(AUTH_TIMEOUT);
    tokio::pin!(deadline);
    let idle = Arc::new(Notify::new());
    let mut stopping = shared.stopping.clone();
    let ended_here = shared.sessions.join(&session);
    // The address an authentication attempt is charged to, until the viewer proves the password.
    let mut charged: Option<String> = None;
    let mut started = false;
    // Whether this machine's user has been asked about this viewer and has not answered.
    let mut asking = false;

    let outcome: Result<&'static str> = async {
        #[cfg(target_os = "macos")]
        let mut _session_power;
        loop {
            let kicked = takeover.as_ref().map(|owner| &owner.kicked).unwrap_or(&idle).clone();
            tokio::select! {
                _ = &mut deadline, if !matches!(auth, AuthState::Authenticated) => {
                    if matches!(auth, AuthState::AwaitConsent { .. }) {
                        fail_auth(&control, "nobody at the host answered the request in time").await;
                        return Ok("the connection request was not answered in time");
                    }
                    bail!("viewer did not authenticate in time");
                }
                _ = kicked.notified() => return Ok("another viewer took over"),
                _ = stopped(&mut stopping) => return Ok("sharing was switched off"),
                _ = ended_here.notified() => return Ok("disconnected from this machine"),
                msg = from_viewer.recv(), if signaling_open => match msg {
                    // The rendezvous server is only needed to get connected. If it goes away
                    // afterwards the peer-to-peer session carries on; if it goes away before,
                    // the authentication deadline ends the attempt.
                    None => signaling_open = false,
                    Some(SignalMsg::Sdp { kind: SdpKind::Answer, sdp, .. }) => {
                        // One answer. A second one would replace the SDP the password proof is
                        // made over, after the connection was made with the first.
                        if remote_sdp.is_some() {
                            bail!("the viewer answered twice");
                        }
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
                        remote_candidates += 1;
                        if remote_candidates > peer::MAX_REMOTE_CANDIDATES {
                            // More than any machine has. The rest are not taken.
                            if remote_candidates == peer::MAX_REMOTE_CANDIDATES + 1 {
                                log::warn!("ignoring further candidates: over {} were sent", peer::MAX_REMOTE_CANDIDATES);
                            }
                        } else if remote_sdp.is_none() {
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
                            // Nobody is watching: stop looking at the screen, and let go of
                            // whatever the viewer was holding down. The capture keeps its device
                            // and encoder and only idles, so coming back is instant. The session
                            // itself waits for the viewer to come back or for the connection to
                            // be declared lost.
                            RTCPeerConnectionState::Disconnected => {
                                if let Some(video) = video.as_ref().filter(|v| !v.control.paused()) {
                                    log::info!("[{session}] the viewer went quiet; capture paused");
                                    video.control.pause();
                                }
                                if let Some(owner) = &takeover {
                                    owner.with_input(|i| i.release_all());
                                }
                            }
                            RTCPeerConnectionState::Connected => {
                                if let Some(video) = video.as_ref().filter(|v| v.control.paused()) {
                                    log::info!("[{session}] the viewer is back; capture resumed");
                                    video.control.resume();
                                }
                            }
                            _ => {}
                        }
                    }
                    Event::Opened(label) => log::debug!("[{session}] channel '{label}' open"),
                    Event::ChannelClosed(label) => {
                        if label == channel::CONTROL {
                            return Ok("viewer closed the control channel");
                        }
                    }
                    // `_held` is the message's place in the queue, given back when this arm is done.
                    Event::Message(label, envelope, _held) => {
                        let Some(body) = envelope.body else { continue };
                        match (&auth, body) {
                            (AuthState::AwaitHello, Body::AuthHello(hello)) if label == channel::CONTROL => {
                                if hello.protocol != proto::PROTOCOL_VERSION {
                                    // Reached before any password is checked, and not counted
                                    // by the guard: reported sparsely, so that whoever can reach
                                    // this host cannot fill its log and its screen with notices.
                                    if shared.update_notices.due(Instant::now()) {
                                        let address = viewer_source(&pc).await;
                                        shared.events.send(HostEvent::UpdateRequired { address });
                                    }
                                    fail_auth(&control, proto::UPDATE_REQUIRED).await;
                                    bail!("{} (viewer {}, host {})", proto::UPDATE_REQUIRED, hello.protocol, proto::PROTOCOL_VERSION);
                                }
                                let source = viewer_source(&pc).await;
                                log::debug!("[{session}] authentication attempt from {source}");
                                charged = Some(source.clone());
                                let transcript = remote_sdp
                                    .as_deref()
                                    .ok_or_else(|| anyhow!("auth before the answer"))
                                    .and_then(|answer| Transcript::from_sdp(&local.sdp, answer));
                                let Some((state, attempt, challenge)) =
                                    start_auth(&shared.guard, &config.host.password, &source, &hello.spake, transcript)?
                                else {
                                    fail_auth(&control, "too many failed attempts; try again later").await;
                                    bail!("authentication from {source} is locked out after repeated failures");
                                };
                                if !attempt.delay.is_zero() {
                                    log::warn!(
                                        "[{session}] many recent failed attempts; answering {source} after {:.1}s",
                                        attempt.delay.as_secs_f32()
                                    );
                                    tokio::time::sleep(attempt.delay).await;
                                }
                                peer::send(&control, Body::AuthChallenge(challenge)).await?;
                                auth = AuthState::AwaitFinish(state, attempt);
                            }
                            (AuthState::AwaitFinish(state, attempt), Body::AuthFinish(finish)) if label == channel::CONTROL => {
                                let (binding, device) = match finish_auth(&shared.guard, state, attempt, &finish) {
                                    Ok(pair) => pair,
                                    Err(reason) => { fail_auth(&control, reason).await; bail!("{reason}"); }
                                };
                                // The attempt was refunded; from here on it is not a failure.
                                let address = charged.take().unwrap_or_else(|| UNKNOWN_SOURCE.to_string());
                                let path = peer::path(&pc).await;
                                #[cfg(windows)]
                                { diagnostic_path = path.as_ref().map(|p| if p.relayed() { "relay" } else { "direct" }); }
                                match path {
                                    Some(path) => log::info!("[{session}] viewer authenticated; the connection is {path}"),
                                    None => log::info!("[{session}] viewer authenticated"),
                                }
                                let profile = config.profile_path.clone().unwrap_or_else(Config::default_path);
                                let host_proof = match host_proof(&profile, &binding) {
                                    Ok(proof) => proof,
                                    Err(e) => {
                                        fail_auth(&control, "the host could not prove its own device identity").await;
                                        return Err(e.context("signing this host's device identity"));
                                    }
                                };
                                let viewers = lampodesk_trust::read::<lampodesk_trust::HostDevices>(&profile);
                                if let Err(e) = &viewers {
                                    log::warn!("[{session}] the trusted device list cannot be read, so every device is unknown: {e:#}");
                                }
                                let (known, previously_connected) = standing(viewers.as_ref().ok(), &device.key);
                                if config.host.require_consent && !known {
                                    let timeout_secs = CONSENT_TIMEOUT.as_secs() as u32;
                                    shared.consents.ask(&session, &device.key, events_tx.clone());
                                    asking = true;
                                    deadline.as_mut().reset(tokio::time::Instant::now() + CONSENT_TIMEOUT);
                                    peer::send(&control, Body::AuthPending(proto::AuthPending { timeout_secs, device: Some(host_proof.clone()) })).await?;
                                    log::info!("[{session}] asking this machine's user whether to let {address} in");
                                    shared.events.send(HostEvent::ConsentRequested {
                                        session: session.clone(),
                                        address: address.clone(),
                                        timeout_secs,
                                        previously_connected,
                                        device: Some(device.clone()),
                                    });
                                } else {
                                    let _ = events_tx.send(Event::Consent { allow: true, trust: false });
                                }
                                auth = AuthState::AwaitConsent { address, device, host_proof };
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
                                        detail: files_off.clone(),
                                    })),
                                    (None, _) => None,
                                };
                                if let Some(reply) = reply {
                                    peer::send(&file, reply).await?;
                                }
                            }
                            (AuthState::Authenticated, Body::FilePick(pick)) if label == channel::FILE => {
                                while giving_tasks.try_join_next().is_some() {}
                                giving.retain(|_, to_task| !to_task.is_closed());
                                let id = pick.id;
                                let refuse = move |detail: String| Body::FileResult(proto::FileResult { id, ok: false, detail });
                                match files.as_ref().and_then(Files::shelf) {
                                    None => peer::send(&file, refuse(not_given(files.is_some(), &files_off))).await?,
                                    Some(_) if giving.contains_key(&id) => peer::send(&file, refuse("duplicate transfer id".into())).await?,
                                    Some(_) if giving.len() >= MAX_GIVING => peer::send(&file, refuse("too many transfers in progress".into())).await?,
                                    Some(shelf) => {
                                        let (to_task, mut replies) = mpsc::unbounded_channel();
                                        giving.insert(id, to_task);
                                        let (file, session, shared) = (file.clone(), session.clone(), shared.clone());
                                        giving_tasks.spawn(async move {
                                            let picker = shelf.clone();
                                            let picking = tokio::task::spawn_blocking(move || picker.pick())
                                                .await
                                                .unwrap_or_else(|_| Err("the host cannot show a file dialog now".into()));
                                            let picking = match picking {
                                                Ok(picking) => picking,
                                                Err(detail) => {
                                                    let _ = peer::send(&file, refuse(detail)).await;
                                                    return;
                                                }
                                            };
                                            log::info!("[{session}] the viewer asked for a file; a dialog is open at the host");
                                            // The dialog is up: the viewer waits for it, not for an answer.
                                            if peer::send(&file, Body::FilePick(proto::FilePick { id })).await.is_err() {
                                                return;
                                            }
                                            // While the dialog is open the viewer only says it gave up.
                                            let gave_up = async {
                                                while let Some(reply) = replies.recv().await {
                                                    if matches!(reply, Body::FileResult(_)) {
                                                        break;
                                                    }
                                                }
                                            };
                                            let path = match picking.chosen(gave_up).await {
                                                Ok(path) => path,
                                                Err(NotPicked::GaveUp) => {
                                                    log::info!("[{session}] the viewer stopped waiting for a file");
                                                    return;
                                                }
                                                Err(NotPicked::Because(detail)) => {
                                                    log::info!("[{session}] no file was given: {detail}");
                                                    let _ = peer::send(&file, refuse(detail)).await;
                                                    return;
                                                }
                                            };
                                            let opened = tokio::task::spawn_blocking(move || shelf.open(&path, id))
                                                .await
                                                .unwrap_or_else(|_| Err("the host could not open the file".into()));
                                            let (reader, offer) = match opened {
                                                Ok(opened) => opened,
                                                Err(detail) => {
                                                    let _ = peer::send(&file, refuse(detail)).await;
                                                    return;
                                                }
                                            };
                                            let (name, size) = match &offer {
                                                Body::FileOffer(offer) => (offer.name.clone(), offer.size),
                                                _ => (String::new(), 0),
                                            };
                                            // The viewer stops a transfer with its answer; nothing here does.
                                            let never = AtomicBool::new(false);
                                            let mut record = GivenRecord { shared, session: session.clone(), name, gone: 0, told: false };
                                            let outcome = transfer::send(&file, reader, offer, &mut replies, &never, &mut |total| record.gone = total).await;
                                            match &outcome {
                                                Ok(_) => log::info!("[{session}] gave the viewer a file of {size} bytes"),
                                                Err(e) => log::info!("[{session}] a file of {size} bytes was not given: {e:#}"),
                                            }
                                            record.tell(&outcome);
                                        });
                                    }
                                }
                            }
                            // The viewer's answers about a file this host is giving it.
                            (AuthState::Authenticated, body @ (Body::FileAccept(_) | Body::FileResult(_))) if label == channel::FILE => {
                                let id = match &body {
                                    Body::FileAccept(accept) => accept.id,
                                    Body::FileResult(result) => result.id,
                                    _ => continue,
                                };
                                if let Some(to_task) = giving.get(&id) {
                                    let _ = to_task.send(body);
                                }
                            }
                            (AuthState::Authenticated, Body::DisplayRequest(request)) if label == channel::CONTROL => {
                                let Some(video) = &video else { continue };
                                if let Some(state) = displays.request(request.number, request.all, &video.control) {
                                    peer::send(&control, Body::DisplayState(state)).await?;
                                } else if let Some(owner) = &takeover {
                                    owner.with_input(|i| i.release_all());
                                }
                            }
                            (AuthState::Authenticated, body) => {
                                let owner = takeover.as_ref().filter(|_| !displays.switching());
                                handle_message(label, body, &control, video.as_ref(), owner).await?;
                            }
                            // Anything else before authentication is ignored, not answered.
                            _ => {}
                        }
                    }
                    Event::Consent { allow, trust } => {
                        let AuthState::AwaitConsent { address, device, host_proof } = &auth else { continue };
                        let address = address.clone();
                        let device = device.clone();
                        let host_proof = host_proof.clone();
                        if asking {
                            asking = false;
                            let outcome = if allow { ConsentOutcome::Allowed } else { ConsentOutcome::Declined };
                            shared.events.send(HostEvent::ConsentClosed { session: session.clone(), outcome });
                        }
                        if !allow {
                            fail_auth(&control, "the person at the host declined the connection").await;
                            return Ok("declined at this machine");
                        }
                        #[cfg(windows)]
                        if let Some((gcc, pacer, burst)) = initial.take() {
                            diagnostics.get_or_init(Default::default).initial_rates(
                                &config.host, bitrates.start, gcc, pacer, burst,
                            );
                        }
                        peer::send(&control, Body::AuthOk(proto::AuthOk {
                            host_name: host_proof.name.clone(),
                            os: host_proof.os.clone(),
                            device: Some(host_proof),
                        })).await?;

                        // The viewer is in either way: who gets in was decided above. A list that
                        // cannot be written loses this connection's record, and a trust asked for
                        // with it; the next connection from this device is asked about again.
                        {
                            let profile = config.profile_path.clone().unwrap_or_else(Config::default_path);
                            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                            if let Err(e) = lampodesk_trust::update(&profile, |l: &mut lampodesk_trust::HostDevices| l.connected(device.clone(), now, trust)) {
                                let lost = if trust { "this connection and the trust asked for with it were not recorded" } else { "this connection was not recorded" };
                                log::warn!("[{session}] the trusted device list cannot be written; {lost}: {e:#}");
                            }
                        }
                        auth = AuthState::Authenticated;
                        let injector = if config.host.allow_input {
                            input::create().map_err(|e| log::warn!("input injection unavailable: {e:#}")).ok()
                        } else {
                            None
                        };
                        takeover = Some(shared.active.take_over(injector));
                        #[cfg(target_os = "macos")]
                        {
                            _session_power = crate::power::SessionPower::acquire();
                        }
                        started = true;
                        shared.events.send(HostEvent::SessionStarted { session: session.clone(), address, device: Some(device) });

                        #[cfg(test)]
                        if shared.skip_capture { continue; }
                        if config.host.allow_clipboard {
                            let to_session = events_tx.clone();
                            // Only on the ordinary desktop: not the lock or sign-in screen, which
                            // a host running as SYSTEM sees too, and not before anybody signs in.
                            #[cfg(windows)]
                            let open = crate::desktop::input_is_ordinary;
                            #[cfg(not(windows))]
                            let open = || true;
                            match ClipboardSync::start_while(move |text| {
                                let _ = to_session.send(Event::LocalClipboard(text));
                            }, open) {
                                Ok(sync) => clipboard = Some(sync),
                                Err(e) => log::warn!("clipboard sharing unavailable: {e:#}"),
                            }
                        }
                        if config.host.allow_file_transfer {
                            let (shared, session) = (shared.clone(), session.clone());
                            // Only a viewer that may use this machine may take its files: one that
                            // may only watch could otherwise carry them off unseen.
                            match Files::open(&config.host.download_dir, config.host.allow_input, move |file| {
                                shared.events.send(HostEvent::FileReceived { session: session.clone(), file });
                            }) {
                                Ok(receiver) => files = Some(receiver),
                                Err(reason) => files_off = reason,
                            }
                        }
                        let negotiated = sender
                            .get_parameters()
                            .await
                            .map_err(|e| anyhow!("reading sender parameters: {e}"))?
                            .rtp_parameters
                            .codecs
                            .first()
                            .map(|c| c.payload_type)
                            .ok_or_else(|| anyhow!("H.264 was not negotiated"))?;
                        // The capture thread limits the requested rate to each display's refresh rate.
                        let (started_video, queue) = begin_video(
                            &session,
                            #[cfg(windows)]
                            &diagnostics,
                            #[cfg(windows)]
                            diagnostic_path,
                            VideoSettings { fps: config.host.fps, display: shared.display, all: false, constant_rate: false },
                            target_bitrate.clone(),
                            events_tx.clone(),
                            track.clone(),
                            ssrc,
                            negotiated,
                        );
                        video = Some(started_video);
                        frames = Some(queue);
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
                // Straight from the capture's bounded queue: while this loop is busy sending, the
                // queue fills and the capture thread drops frames instead of piling them up.
                event = next_video(&mut frames) => {
                    let Some(video) = video.as_mut() else { continue };
                    match event {
                        VideoEvent::DisplayChanged { index, all, capture_us } => {
                            let state = displays.opened(index, all, capture_us);
                            peer::send(&control, Body::DisplayState(state)).await?;
                        }
                        VideoEvent::Config { width, height, fps, encoder } => {
                            log::info!("[{session}] streaming {width}x{height} @ {fps} fps with {encoder}");
                            peer::send(&control, Body::VideoConfig(proto::VideoConfig { width, height, fps, encoder })).await?;
                        }
                        VideoEvent::Cursor(cursor) => {
                            let shape = fit_cursor(
                                proto::CursorShape {
                                    width: cursor.width,
                                    height: cursor.height,
                                    hot_x: cursor.hot_x,
                                    hot_y: cursor.hot_y,
                                    rgba: cursor.rgba,
                                },
                                MAX_CURSOR_BYTES,
                            );
                            peer::send(&control, Body::CursorShape(shape)).await?;
                        }
                        VideoEvent::Frame(frame) => {
                            #[cfg(windows)]
                            let diag = video.control.diagnostics.get();
                            #[cfg(windows)]
                            if let (Some(stats), Some(queued)) = (diag, frame.enqueued) {
                                stats.dequeued(queued);
                            }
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
                            #[cfg(any(windows, target_os = "macos"))]
                            let write_start = Instant::now();
                            #[cfg(windows)]
                            if let Some(stats) = diag { stats.writing(write_start,frame.keyframe.then_some(capture_us)); }
                            let result = video.track.sample_writer(video.ssrc, video.payload_type).write_sample(&sample).await;
                            #[cfg(windows)]
                            if let Some(stats) = diag {
                                stats.written(write_start, capture_us, frame.keyframe, result.is_ok());
                            }
                            #[cfg(target_os = "macos")]
                            video.control.timing.lock().unwrap().written(capture_us, encoded_at_us, write_start.elapsed(), result.is_ok());
                            if let Err(e) = result {
                                log::debug!("[{session}] frame not sent: {e}");
                            }
                            video.stats.record(&session, capture_us, encoded_at_us, size, target_bitrate.load(Ordering::Relaxed));
                        }
                    }
                }
            }
        }
    }
    .await;

    if let Some(video) = &video {
        video.control.stop();
    }
    drop(takeover);
    let _ = signal.send(SignalMsg::Bye { session: session.clone() });
    let _ = pc.close().await;
    close_on_error.disarm();

    shared.sessions.leave(&session);
    shared.consents.done(&session);
    if asking {
        shared.events.send(HostEvent::ConsentClosed { session: session.clone(), outcome: ConsentOutcome::Unanswered });
    }
    let reason = match &outcome {
        Ok(reason) => reason.to_string(),
        Err(e) => format!("{e:#}"),
    };
    if started {
        shared.events.send(HostEvent::SessionEnded { session: session.clone(), reason });
    } else if let Some(address) = charged {
        // The attempt was charged when it began and never refunded.
        let recent_failures = shared.guard.recent_failures(&address);
        shared.events.send(HostEvent::AuthFailed { address, recent_failures });
    }

    match outcome {
        Ok(reason) => {
            log::info!("[{session}] ended: {reason}");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// A file of this host on its way to the viewer, for the connection log: told once, when the
/// sending ends, or when the session ends first and the task giving it is dropped.
struct GivenRecord {
    shared: Arc<Shared>,
    session: String,
    name: String,
    /// The bytes sent so far.
    gone: u64,
    told: bool,
}

impl GivenRecord {
    fn tell(&mut self, outcome: &Result<transfer::Delivered>) {
        if std::mem::replace(&mut self.told, true) {
            return;
        }
        let file = transfer::Received::sent(&self.name, self.gone, outcome);
        self.shared.events.send(HostEvent::FileGiven { session: self.session.clone(), file });
    }
}

impl Drop for GivenRecord {
    fn drop(&mut self) {
        self.tell(&Err(anyhow!("the session ended")));
    }
}

/// Files of this host being given to the viewer at once, a dialog to choose one included.
const MAX_GIVING: usize = 4;

/// Why the viewer may not have the host's files: `files_off` when there are no files at all,
/// else because it may not use this machine.
fn not_given(files: bool, files_off: &str) -> String {
    if files {
        "this host gives its files only to a viewer that may control it".to_string()
    } else {
        files_off.to_string()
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
    owner: Option<&InputOwner<'_>>,
) -> Result<()> {
    let display = video.map(|v| v.control.display_rect()).unwrap_or_default();
    // Until the capture has opened, which can take seconds, where the screen is is not known.
    // A position cannot be placed on it then, and placing it anyway put it in the corner of
    // the desktop: a click there is a click on whatever is in that corner.
    let placed = display.width > 0 && display.height > 0;
    match body {
        Body::MouseMove(m) => {
            if let (Some(owner), true) = (owner, placed) {
                owner.with_input(|i| i.mouse_move(display, m.x, m.y));
            }
        }
        Body::MouseButton(b) if label == channel::CONTROL => {
            // A release still goes through: the button it lets go of was pressed on a screen
            // that was known.
            if let (Some(owner), Ok(button), true) = (owner, proto::Button::try_from(b.button), placed || !b.down) {
                owner.with_input(|i| i.mouse_button(display, button, b.down, b.x, b.y));
            }
        }
        Body::MouseWheel(w) if label == channel::CONTROL => {
            if let Some(owner) = owner {
                owner.with_input(|i| i.mouse_wheel(w.dx, w.dy));
            }
        }
        Body::Key(k) if label == channel::CONTROL => {
            if let Some(owner) = owner {
                owner.with_input(|i| i.key(k.usb, k.down));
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

/// Starts the capture thread. Encoded frames and stream events arrive on the returned queue,
/// which is short and bounded so that a slow network shows up as dropped frames, not as latency
/// or memory. The end of the capture is reported on the session's event queue.
fn begin_video(
    session: &str,
    #[cfg(windows)]
    diagnostics: &std::sync::OnceLock<video::stats::Stats>,
    #[cfg(windows)]
    diagnostic_path: Option<&'static str>,
    settings: VideoSettings,
    target_bitrate: Arc<AtomicU64>,
    events: mpsc::UnboundedSender<Event>,
    track: Arc<TrackLocalStaticSample>,
    ssrc: u32,
    payload_type: u8,
) -> (Video, mpsc::Receiver<VideoEvent>) {
    // The encoder follows the congestion controller through this cell, scaled down for overhead.
    let encoder_bitrate = Arc::new(AtomicU64::new((target_bitrate.load(Ordering::Relaxed) as f64 * ENCODER_SHARE) as u64));
    let control = VideoControl::new(encoder_bitrate.clone());
    #[cfg(windows)]
    let reporter = {
        let stats = control.diagnostics.get_or_init(|| diagnostics.get_or_init(Default::default).clone());
        stats.encoder_start(encoder_bitrate.load(Ordering::Relaxed));
        stats.report(session, ssrc, target_bitrate.clone(), diagnostic_path)
    };
    #[cfg(target_os = "macos")]
    let report = {
        let observed = control.clone();
        lampodesk_core::video_log::Reporter::start(session, "host", move || {
            observed.timing.lock().unwrap().snapshot()
        })
    };
    let (frames_tx, frames_rx) = mpsc::channel::<VideoEvent>(FRAME_QUEUE);

    let thread_control = control.clone();
    let unstarted = events.clone();
    let spawned = std::thread::Builder::new().name("capture".into()).spawn(move || {
        let sink_control = thread_control.clone();
        // However the capture ends, the session hears of it. If it ended by panicking and
        // nothing said so, the session would stay: no picture, and a viewer still able to type.
        let run = std::panic::AssertUnwindSafe(|| video::displays::run(settings, thread_control, move |event| {
            encoder_bitrate
                .store((target_bitrate.load(Ordering::Relaxed) as f64 * ENCODER_SHARE) as u64, Ordering::Relaxed);
            let event = match event {
                VideoEvent::Frame(mut frame) => {
                    #[cfg(target_os = "macos")]
                    sink_control.timing.lock().unwrap().encoded(frame.capture_us, lampodesk_core::clock::now_us());
                    frame.data = lampodesk_core::h264::insert_timing_sei(&frame.data, frame.capture_us);
                    #[cfg(windows)]
                    { frame.enqueued = Some(Instant::now()); }
                    VideoEvent::Frame(frame)
                }
                other => other,
            };
            deliver(&frames_tx, &sink_control, event);
        }));
        let ended = match std::panic::catch_unwind(run) {
            Ok(result) => result.err().map(|e| format!("{e:#}")),
            Err(_) => Some("the screen capture stopped unexpectedly".to_string()),
        };
        let _ = events.send(Event::VideoEnded(ended));
    });
    if let Err(e) = spawned {
        log::error!("could not start the capture thread: {e}");
        control.stop();
        let _ = unstarted.send(Event::VideoEnded(Some(format!("could not start the screen capture: {e}"))));
    }
    (Video {
        #[cfg(windows)]
        _reporter: reporter,
        #[cfg(target_os = "macos")]
        _report: report,
        control, track, ssrc, payload_type, last_frame: None, stats: SendStats::default()
    }, frames_rx)
}

/// Hands one capture event to the session. Runs on the capture thread.
///
/// A frame that does not fit is dropped and a keyframe requested, because later frames may
/// depend on the one that was lost. Configuration and cursor updates are never dropped; they
/// wait for room.
fn deliver(queue: &mpsc::Sender<VideoEvent>, control: &VideoControl, event: VideoEvent) {
    let is_frame = matches!(event, VideoEvent::Frame(_));
    match queue.try_send(event) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) if is_frame => {
            #[cfg(windows)]
            if let Some(stats) = control.diagnostics.get() {
                stats.dropped();
            }
            #[cfg(target_os = "macos")]
            { control.timing.lock().unwrap().queue_drops += 1; }
            control.request_keyframe();
        }
        Err(mpsc::error::TrySendError::Full(event)) => {
            let _ = queue.blocking_send(event);
        }
        Err(mpsc::error::TrySendError::Closed(_)) => control.stop(),
    }
}

/// The next event of the running capture. Never resolves while there is none.
async fn next_video(frames: &mut Option<mpsc::Receiver<VideoEvent>>) -> VideoEvent {
    if let Some(queue) = frames {
        if let Some(event) = queue.recv().await {
            return event;
        }
        // The capture thread is gone; its end arrives on the session's event queue.
        *frames = None;
    }
    std::future::pending().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use lampodesk_core::auth::ViewerAuth;

    #[test]
    fn guard_locks_out_after_repeated_failures_and_recovers() {
        let guard = AuthGuard::new();
        let start = Instant::now();
        for _ in 0..AuthGuard::MAX_FAILURES {
            assert!(guard.begin_at("198.51.100.7", start).is_some());
        }
        assert!(guard.begin_at("198.51.100.7", start + Duration::from_secs(1)).is_none());
        assert!(guard.begin_at("198.51.100.7", start + AuthGuard::WINDOW - Duration::from_secs(5)).is_none());
        assert!(guard.begin_at("198.51.100.7", start + AuthGuard::WINDOW + Duration::from_secs(5)).is_some());
    }

    #[test]
    fn abandoned_attempts_count_as_failures() {
        // A guesser who disconnects after AuthChallenge never sends a wrong AuthFinish; starting
        // the attempt is what counts.
        let guard = AuthGuard::new();
        let now = Instant::now();
        for _ in 0..AuthGuard::MAX_FAILURES {
            let _abandoned = guard.begin_at("198.51.100.7", now).unwrap();
        }
        assert!(guard.begin_at("198.51.100.7", now).is_none());
    }

    #[test]
    fn successful_attempts_are_refunded() {
        let guard = AuthGuard::new();
        let now = Instant::now();
        for _ in 0..AuthGuard::MAX_FAILURES * 3 {
            let attempt = guard.begin_at("198.51.100.7", now).unwrap();
            guard.succeeded(&attempt);
        }
        assert!(guard.failures.lock().unwrap().is_empty());
    }

    #[test]
    fn one_source_cannot_lock_out_another() {
        let guard = AuthGuard::new();
        let now = Instant::now();
        while guard.begin_at("203.0.113.9", now).is_some() {}
        assert!(guard.begin_at("198.51.100.7", now).is_some());
    }

    #[test]
    fn sources_are_keyed_by_ip_and_ipv6_prefix() {
        assert_eq!(source_key("198.51.100.7").as_deref(), Some("198.51.100.7"));
        assert_eq!(source_key("::ffff:198.51.100.7").as_deref(), Some("198.51.100.7"));
        // Hopping addresses, or /64s, inside one /48 does not buy fresh attempts.
        assert_eq!(source_key("2001:db8:1:2::1"), source_key("[2001:db8:1:ffff:ffff:ffff:ffff:ffff]"));
        assert_ne!(source_key("2001:db8:1:2::1"), source_key("2001:db8:2:2::1"));
        assert_eq!(source_key("2001:db8:1:2::1").as_deref(), Some("2001:db8:1::/48"));
    }

    #[test]
    fn names_the_viewer_chose_are_not_a_source() {
        // An mDNS candidate keeps its `.local` name; a fresh name per attempt must not be a
        // fresh bucket.
        assert_eq!(source_key("0b9e1c4e-guess-17.local"), None);
        assert_eq!(source_key("198.051.100.7"), None);
        assert_eq!(source_key(""), None);
    }

    #[test]
    fn many_failing_sources_slow_every_answer_but_refuse_nobody() {
        let guard = AuthGuard::new();
        let now = Instant::now();
        // A handful of failures, wherever they come from, cost nothing.
        for i in 0..=AuthGuard::FREE_FAILURES {
            let attempt = guard.begin_at(&format!("203.0.113.{i}"), now).expect("a fresh source is never refused");
            assert!(attempt.delay.is_zero(), "attempt {i} was delayed");
        }
        // Beyond that every attempt waits longer, up to the cap.
        let next = guard.begin_at("198.51.100.1", now).unwrap();
        assert_eq!(next.delay, AuthGuard::DELAY_STEP);
        for i in 0..100 {
            guard.begin_at(&format!("192.0.2.{i}"), now).unwrap();
        }
        let owner = guard.begin_at("198.51.100.7", now).expect("the owner's own address is not locked out");
        assert_eq!(owner.delay, AuthGuard::MAX_DELAY);
        // The owner's success is refunded as usual, and the slowdown ends with the window.
        guard.succeeded(&owner);
        let later = guard.begin_at("198.51.100.7", now + AuthGuard::WINDOW + Duration::from_secs(1)).unwrap();
        assert!(later.delay.is_zero());
    }

    const SOURCE: &str = "198.51.100.7";

    #[test]
    fn a_large_pointer_is_shrunk_to_fit_a_message_and_keeps_its_point() {
        let pointer = |w: u32, h: u32| proto::CursorShape {
            width: w,
            height: h,
            hot_x: w - 1,
            hot_y: h / 2,
            rgba: (0..w * h).flat_map(|i| [(i % 251) as u8, (i / w) as u8, 7, 255]).collect(),
        };
        // An ordinary pointer goes as it is.
        assert_eq!(fit_cursor(pointer(32, 32), MAX_CURSOR_BYTES), pointer(32, 32));
        assert_eq!(fit_cursor(pointer(96, 96), MAX_CURSOR_BYTES), pointer(96, 96));

        // The largest the capture hands over, and the first size that did not fit.
        for (w, h) in [(128, 128), (512, 512), (500, 37), (129, 255)] {
            let small = fit_cursor(pointer(w, h), MAX_CURSOR_BYTES);
            assert!(small.rgba.len() <= MAX_CURSOR_BYTES, "{w}x{h} -> {} bytes", small.rgba.len());
            assert_eq!(small.rgba.len() as u32, small.width * small.height * 4);
            assert!(small.width > 0 && small.hot_x < small.width && small.hot_y < small.height);
            // The pixel it starts with is the one the original started with.
            assert_eq!(small.rgba[..4], pointer(w, h).rgba[..4]);
        }
        assert_eq!(fit_cursor(pointer(128, 128), MAX_CURSOR_BYTES).width, 64);

        // A hidden pointer, and one whose data does not match its size, are left alone.
        let hidden = proto::CursorShape { width: 0, height: 0, hot_x: 0, hot_y: 0, rgba: Vec::new() };
        assert_eq!(fit_cursor(hidden.clone(), MAX_CURSOR_BYTES), hidden);
        let odd = proto::CursorShape { width: 400, height: 400, hot_x: 0, hot_y: 0, rgba: vec![0; 70_000] };
        assert_eq!(fit_cursor(odd.clone(), MAX_CURSOR_BYTES), odd);
    }

    fn transcript() -> Transcript {
        Transcript::from_sdp("a=fingerprint:sha-256 aa:bb\r\n", "a=fingerprint:sha-256 cc:dd\r\n").unwrap()
    }

    #[test]
    fn a_correct_password_leaves_no_failure_behind() {
        let guard = AuthGuard::new();
        for _ in 0..AuthGuard::MAX_FAILURES * 2 {
            let (viewer, hello) = ViewerAuth::start("hunter2");
            let (state, attempt, challenge) =
                start_auth(&guard, "hunter2", SOURCE, &hello, Ok(transcript())).unwrap().expect("not locked out");
            let confirm = viewer.finish(&challenge.spake, &challenge.confirm, &transcript()).unwrap();
            let key = lampodesk_core::enroll::proof::DeviceKey::from_seed(&[9; 32]).unwrap();
            let device = confirm.sign(Role::Viewer, &key, "Test".into(), "test".into()).unwrap();
            assert!(finish_auth(&guard, &state, &attempt, &proto::AuthFinish {
                confirm: confirm.confirmation().to_vec(), device: Some(device),
            }).is_ok());
        }
        assert!(guard.failures.lock().unwrap().is_empty());
    }

    #[test]
    fn wrong_and_abandoned_attempts_lock_the_source_out() {
        let guard = AuthGuard::new();
        // One wrong answer...
        let (_viewer, hello) = ViewerAuth::start("guess");
        let (state, attempt, _) = start_auth(&guard, "hunter2", SOURCE, &hello, Ok(transcript())).unwrap().unwrap();
        assert!(finish_auth(&guard, &state, &attempt, &proto::AuthFinish { confirm: vec![0;32], device: None }).is_err());
        // ...and the rest abandoned after the challenge, as a guesser (or the stock viewer on a
        // wrong password) does.
        for _ in 1..AuthGuard::MAX_FAILURES {
            let (_viewer, hello) = ViewerAuth::start("guess");
            assert!(start_auth(&guard, "hunter2", SOURCE, &hello, Ok(transcript())).unwrap().is_some());
        }
        // Now even the right password is refused from there, but not from elsewhere.
        let (_viewer, hello) = ViewerAuth::start("hunter2");
        assert!(start_auth(&guard, "hunter2", SOURCE, &hello, Ok(transcript())).unwrap().is_none());
        assert!(start_auth(&guard, "hunter2", "203.0.113.9", &hello, Ok(transcript())).unwrap().is_some());
    }

    #[test]
    fn a_hello_that_cannot_be_answered_is_still_charged() {
        let guard = AuthGuard::new();
        assert!(start_auth(&guard, "hunter2", SOURCE, b"not a spake message", Ok(transcript())).is_err());
        let (_viewer, hello) = ViewerAuth::start("hunter2");
        assert!(start_auth(&guard, "hunter2", SOURCE, &hello, Err(anyhow!("auth before the answer"))).is_err());
        assert_eq!(guard.failures.lock().unwrap()[SOURCE].len(), 2);
    }

    /// Connects two peers on this machine and checks that the host can read a real address for
    /// the viewer, which is what the per-source limit stands on. It opens UDP sockets on a real
    /// network interface, so it only runs on request:
    /// `cargo test -p lampodesk-host -- --ignored viewer_source`.
    #[tokio::test]
    #[ignore = "opens UDP sockets on a real network interface"]
    async fn viewer_source_reads_the_peer_address_from_a_live_connection() {
        let (host_tx, mut host_events) = mpsc::unbounded_channel::<Event>();
        let (viewer_tx, mut viewer_events) = mpsc::unbounded_channel::<Event>();
        let Peer { pc: host, .. } =
            peer::build_peer(&[], false, Arc::new(Handler { events: host_tx.clone() }), Bitrates::default()).await.unwrap();
        let Peer { pc: viewer, .. } =
            peer::build_peer(&[], false, Arc::new(Handler { events: viewer_tx }), Bitrates::default()).await.unwrap();
        let control = host.create_data_channel(channel::CONTROL, None).await.unwrap();
        pump_channel(channel::CONTROL, control, host_tx, peer::message_room(),
            #[cfg(windows)]
            Default::default(),
        );

        let offer = host.create_offer(None).await.unwrap();
        host.set_local_description(offer).await.unwrap();
        let offer = host.local_description().await.unwrap();
        viewer.set_remote_description(RTCSessionDescription::offer(offer.sdp).unwrap()).await.unwrap();
        let answer = viewer.create_answer(None).await.unwrap();
        viewer.set_local_description(answer).await.unwrap();
        let answer = viewer.local_description().await.unwrap();
        host.set_remote_description(RTCSessionDescription::answer(answer.sdp).unwrap()).await.unwrap();

        let opened = async {
            loop {
                tokio::select! {
                    Some(event) = host_events.recv() => match event {
                        Event::LocalCandidate(init) => {
                            let _ = viewer.add_ice_candidate(init).await;
                        }
                        Event::Opened(_) => break,
                        _ => {}
                    },
                    Some(event) = viewer_events.recv() => {
                        if let Event::LocalCandidate(init) = event {
                            let _ = host.add_ice_candidate(init).await;
                        }
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(15), opened).await.expect("the control channel opened");

        let source = viewer_source(&host).await;
        println!("viewer source: {source}");
        assert_ne!(source, UNKNOWN_SOURCE);
        let _ = host.close().await;
        let _ = viewer.close().await;
    }

    #[test]
    fn initial_gcc_and_pacer_share_the_clamped_host_rate() {
        use rtc::interceptor::{BandwidthEstimator, Gcc};
        for (min, start, max, expected, bytes) in [
            (500, 6000, 30000, 6_000_000, 7500),
            (500, 6000, 5000, 5_000_000, 6250),
            (500, 10000, 30000, 10_000_000, 12500),
            (500, 100, 30000, 500_000, 1500),
            (2000, 1500, 1000, 1_000_000, 1500),
            (500, 6000, 0, 1000, 1500),
        ] {
            let settings = lampodesk_core::config::HostConfig {
                min_bitrate_kbps: min, start_bitrate_kbps: start, max_bitrate_kbps: max,
                ..Default::default()
            };
            let rates = host_bitrates(&settings);
            let gcc = Gcc::new(rates.start as f64, rates.min as f64, rates.max as f64);
            let pacer = video::pacer::WindowsPacer::new(Default::default(), gcc.target_bitrate());
            assert_eq!(rates.start, expected);
            assert_eq!(gcc.target_bitrate(), expected as f64);
            assert_eq!(pacer.target_bps(), gcc.target_bitrate());
            assert_eq!(pacer.burst_bits(), (bytes * 8) as f64);
        }
    }

    #[tokio::test]
    #[ignore = "opens UDP sockets on a real network interface"]
    async fn windows_sender_probe_loopback() {
        sender_probe(None).await;
    }

    /// Request one known packet during a large sample. The observer measures host-side
    /// NACK receipt to the retransmit's successful UDP write, independent of viewer clocks.
    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "measures retransmission behind a keyframe using two local WebRTC peers"]
    async fn windows_nack_timing_loopback() {
        for mbps in [5, 6, 10, 30] {
            sender_probe(Some(mbps)).await;
        }
    }

    async fn sender_probe(fixed_mbps: Option<u64>) {
        #[cfg(windows)]
        let _timer = video::capture_timer_for_test();
        let (host_tx, mut host_events) = mpsc::unbounded_channel::<Event>();
        let (viewer_tx, mut viewer_events) = mpsc::unbounded_channel::<Event>();
        let stats = video::stats::Stats::default();
        let diagnostics = Arc::new(std::sync::OnceLock::from(stats.clone()));
        let rates = fixed_mbps.map_or_else(Bitrates::default, |mbps| {
            let bps = mbps * 1_000_000;
            Bitrates { min: bps, start: bps, max: bps }
        });
        let config = lampodesk_core::config::HostConfig {
            min_bitrate_kbps: (rates.min / 1000) as u32,
            start_bitrate_kbps: (rates.start / 1000) as u32,
            max_bitrate_kbps: (rates.max / 1000) as u32,
            ..Default::default()
        };
        let Peer { pc: host, target_bitrate } = peer::build_peer_with_pacer(
            &[], false, Arc::new(Handler { events: host_tx.clone() }), rates,
            |gcc| {
                let pacer = video::pacer::WindowsPacer::new(diagnostics, gcc);
                stats.initial_rates(&config, rates.start, gcc, pacer.target_bps(), pacer.burst_bits());
                Some(pacer)
            },
        ).await.unwrap();
        // A receiver is created asynchronously when the first RTP packet arrives.
        // Querying get_receivers immediately after write_sample races that operation.
        use webrtc::media_stream::track_remote::TrackRemote;
        struct ProbeViewer {
            handler: Handler,
            tracks: mpsc::Sender<Arc<dyn TrackRemote>>,
        }
        #[async_trait::async_trait]
        impl PeerConnectionEventHandler for ProbeViewer {
            async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
                self.handler.on_ice_candidate(event).await;
            }
            async fn on_track(&self, track: Arc<dyn TrackRemote>) {
                let _ = self.tracks.try_send(track);
            }
        }
        let (tracks, mut incoming) = mpsc::channel(1);
        let observer = ProbeViewer { handler: Handler { events: viewer_tx }, tracks };
        let Peer { pc: viewer, .. } =
            peer::build_peer(&[], false, Arc::new(observer), Bitrates::default()).await.unwrap();
        let ssrc = 1234567 + fixed_mbps.unwrap_or_default() as u32;
        let codec = peer::video_codec();
        let track = Arc::new(TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new("probe".into(),"screen".into(),"screen".into(),RtpCodecKind::Video,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters { ssrc:Some(ssrc),..Default::default() },
                    codec:codec.rtp_codec.clone(),..Default::default()
                }]),
        ).unwrap());
        let sender = host.add_track(track.clone() as Arc<dyn TrackLocal>).await.unwrap();
        let control = host.create_data_channel(channel::CONTROL, None).await.unwrap();
        pump_channel(channel::CONTROL, control, host_tx, peer::message_room(),
            #[cfg(windows)]
            Default::default(),
        );

        let offer = host.create_offer(None).await.unwrap();
        host.set_local_description(offer).await.unwrap();
        let offer = host.local_description().await.unwrap();
        viewer.set_remote_description(RTCSessionDescription::offer(offer.sdp).unwrap()).await.unwrap();
        let answer = viewer.create_answer(None).await.unwrap();
        viewer.set_local_description(answer).await.unwrap();
        let answer = viewer.local_description().await.unwrap();
        host.set_remote_description(RTCSessionDescription::answer(answer.sdp).unwrap()).await.unwrap();

        let opened = async {
            loop {
                tokio::select! {
                    Some(event) = host_events.recv() => match event {
                        Event::LocalCandidate(init) => {
                            let _ = viewer.add_ice_candidate(init).await;
                        }
                        Event::Opened(_) => break,
                        _ => {}
                    },
                    Some(event) = viewer_events.recv() => {
                        if let Event::LocalCandidate(init) = event {
                            let _ = host.add_ice_candidate(init).await;
                        }
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(15), opened).await.expect("the control channel opened");

        let _report=stats.report("local-probe",ssrc,target_bitrate,Some("direct"));
        let pt=sender.get_parameters().await.unwrap().rtp_parameters.codecs[0].payload_type;
        let mut data=vec![0,0,0,1,0x65];
        data.resize(223_171,0x55);
        stats.requested();
        stats.submitting(123);
        stats.encoded(123,true,data.len());
        let now=Instant::now();
        stats.writing(now,Some(123));
        let sample=Sample {data:Bytes::from(data),duration:Duration::from_millis(16),..Sample::new(now)};
        let result=track.sample_writer(ssrc,pt).write_sample(&sample).await;
        stats.written(now,123,true,result.is_ok());
        result.unwrap();
        if let Some(rate) = fixed_mbps {
            use rtc::rtcp::transport_feedbacks::transport_layer_nack::{nack_pairs_from_sequence_numbers, TransportLayerNack};
            use webrtc::media_stream::track_remote::TrackRemoteEvent;
            let remote = tokio::time::timeout(Duration::from_secs(3), incoming.recv())
                .await.expect("video receiver timed out").expect("video receiver");
            let seq = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let TrackRemoteEvent::OnRtpPacket(packet) = remote.poll().await.expect("open track") {
                        assert_eq!(packet.header.ssrc, ssrc);
                        break packet.header.sequence_number;
                    }
                }
            }).await.expect("first packet");
            // One explicit NACK, without discarding data or modifying the network.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let nack = TransportLayerNack {
                sender_ssrc: 42, media_ssrc: ssrc,
                nacks: nack_pairs_from_sequence_numbers(&[seq]),
            };
            remote.write_rtcp(vec![Box::new(nack)]).await.unwrap();
            let elapsed = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(delay) = stats.nack_to_udp() { break delay; }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }).await.expect("retransmission must reach the UDP socket");
            println!("nack_probe rate_mbps={rate} sample_bytes=223171 nack_to_udp_us={}", elapsed.as_micros());
        }
        tokio::time::sleep(Duration::from_millis(1400)).await;
        stats.check_probe();
        let _ = host.close().await;
        let _ = viewer.close().await;
    }

    fn frame(n: u8) -> VideoEvent {
        VideoEvent::Frame(video::EncodedFrame { data: vec![n], keyframe: false, capture_us: 0,
            #[cfg(windows)]
            enqueued: None,
        })
    }

    fn video_control() -> Arc<VideoControl> {
        VideoControl::new(Arc::new(AtomicU64::new(0)))
    }

    #[test]
    fn a_full_frame_queue_drops_frames_and_asks_for_a_keyframe() {
        let (queue, mut session) = mpsc::channel(FRAME_QUEUE);
        let control = video_control();
        // The session is busy sending and takes nothing off the queue.
        for n in 0..200 {
            deliver(&queue, &control, frame(n));
        }
        let mut queued = 0;
        while session.try_recv().is_ok() {
            queued += 1;
        }
        assert_eq!(queued, FRAME_QUEUE, "the queue holds what fits and nothing more");
        #[cfg(target_os = "macos")]
        assert_eq!(control.timing.lock().unwrap().queue_drops, (200 - FRAME_QUEUE) as u64);
        assert!(control.take_keyframe_request(), "a dropped frame must be followed by a keyframe");
        assert!(!control.stopped());
    }

    #[test]
    fn stream_events_wait_for_room_instead_of_being_dropped() {
        let (queue, mut session) = mpsc::channel(1);
        let control = video_control();
        deliver(&queue, &control, frame(0));
        // A session that takes a moment to get to the queue.
        let consumer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            let mut kinds = Vec::new();
            while let Some(event) = session.blocking_recv() {
                kinds.push(match event {
                    VideoEvent::Frame(_) => "frame",
                    VideoEvent::Cursor(_) => "cursor",
                    VideoEvent::Config { .. } => "config",
                    VideoEvent::DisplayChanged { .. } => "display",
                });
            }
            kinds
        });
        let cursor = video::CursorImage { width: 1, height: 1, hot_x: 0, hot_y: 0, rgba: vec![0; 4] };
        deliver(&queue, &control, VideoEvent::Cursor(cursor));
        deliver(&queue, &control, VideoEvent::Config { width: 2, height: 2, fps: 60, encoder: "test".into() });
        drop(queue);
        assert_eq!(consumer.join().unwrap(), ["frame", "cursor", "config"]);
        assert!(!control.take_keyframe_request());
    }

    #[test]
    fn a_session_that_is_gone_stops_the_capture() {
        let (queue, session) = mpsc::channel(1);
        drop(session);
        let control = video_control();
        deliver(&queue, &control, frame(0));
        assert!(control.stopped());
    }

    #[tokio::test]
    async fn next_video_waits_without_a_capture_and_forgets_one_that_ended() {
        let pause = Duration::from_millis(50);
        let mut frames = None;
        assert!(tokio::time::timeout(pause, next_video(&mut frames)).await.is_err());

        let (queue, session) = mpsc::channel(FRAME_QUEUE);
        frames = Some(session);
        queue.send(frame(1)).await.ok().unwrap();
        assert!(matches!(next_video(&mut frames).await, VideoEvent::Frame(_)));

        // The capture thread ended: nothing more comes, and the queue is let go.
        drop(queue);
        assert!(tokio::time::timeout(pause, next_video(&mut frames)).await.is_err());
        assert!(frames.is_none());
    }

    #[test]
    fn recent_failures_follow_the_guard() {
        let guard = AuthGuard::new();
        assert_eq!(guard.recent_failures("198.51.100.7"), 0);
        let first = guard.begin("198.51.100.7").unwrap();
        let _second = guard.begin("198.51.100.7").unwrap();
        assert_eq!(guard.recent_failures("198.51.100.7"), 2);
        assert_eq!(guard.recent_failures("203.0.113.9"), 0, "another address has its own count");
        guard.succeeded(&first);
        assert_eq!(guard.recent_failures("198.51.100.7"), 1);
    }

    #[tokio::test]
    async fn sessions_can_be_ended_one_at_a_time_or_all_at_once() {
        let sessions = Sessions::default();
        let (a, b) = (sessions.join("a"), sessions.join("b"));
        async fn ended(session: &Notify) -> bool {
            tokio::time::timeout(Duration::from_millis(100), session.notified()).await.is_ok()
        }

        sessions.end(Some("a"));
        assert!(ended(&a).await);
        assert!(!ended(&b).await, "ending one session leaves the other alone");
        sessions.end(Some("no such session"));

        sessions.end(None);
        assert!(ended(&a).await && ended(&b).await);

        // A session that is over is no longer asked.
        sessions.leave("a");
        sessions.end(None);
        assert!(!ended(&a).await);
        assert!(ended(&b).await);
    }

    #[test]
    fn an_unreadable_trust_list_makes_every_device_unknown() {
        let device = lampodesk_trust::Device { key: "A".repeat(43), name: "office".into(), os: "test".into() };
        let mut list = lampodesk_trust::HostDevices::default();
        assert_eq!(standing(Some(&list), &device.key), (false, false));
        list.connected(device.clone(), 1, false).unwrap();
        assert_eq!(standing(Some(&list), &device.key), (false, true));
        list.connected(device.clone(), 2, true).unwrap();
        assert_eq!(standing(Some(&list), &device.key), (true, true));
        // Nobody is trusted on the word of a file that could not be read.
        assert_eq!(standing(None, &device.key), (false, false));
    }

    #[test]
    fn viewers_of_another_version_are_reported_sparsely() {
        let notices = Sparse::default();
        let start = Instant::now();
        assert!(notices.due(start));
        assert!(!notices.due(start));
        assert!(!notices.due(start + UPDATE_NOTICE_EVERY - Duration::from_secs(1)));
        assert!(notices.due(start + UPDATE_NOTICE_EVERY));
        assert!(!notices.due(start + UPDATE_NOTICE_EVERY + Duration::from_secs(1)));
    }

    #[tokio::test]
    async fn a_consent_request_is_answered_once_and_only_while_it_waits() {
        let consents = Consents::default();
        assert!(!consents.answer("nobody", true, None), "nothing is waiting under that name");

        let (tx, mut rx) = mpsc::unbounded_channel();
        consents.ask("s1", "viewer-key", tx);
        assert!(!consents.answer("s1", true, Some("wrong-key")));
        assert!(consents.answer("s1", false, None));
        assert!(matches!(rx.recv().await, Some(Event::Consent { allow: false, trust: false })));
        assert!(!consents.answer("s1", true, None), "a second answer changes nothing");
        assert!(rx.try_recv().is_err());

        // The viewer gave up, or the wait timed out.
        let (tx, mut rx) = mpsc::unbounded_channel();
        consents.ask("s2", "viewer-key", tx);
        consents.done("s2");
        assert!(!consents.answer("s2", true, None));
        assert!(rx.try_recv().is_err());

        // The session is gone but was never taken off the list.
        let (tx, rx) = mpsc::unbounded_channel();
        consents.ask("s3", "viewer-key", tx);
        drop(rx);
        assert!(!consents.answer("s3", true, None));
    }

    #[tokio::test]
    async fn newer_session_takes_over() {
        let active = ActiveSession::default();
        let first = active.take_over(None);
        let second = active.take_over(None);
        // The first session is told to leave; the second is not.
        tokio::time::timeout(Duration::from_millis(100), first.kicked.notified()).await.expect("first was kicked");
        assert!(tokio::time::timeout(Duration::from_millis(50), second.kicked.notified()).await.is_err());
        // A stale session releasing must not clear the current owner.
        drop(first);
        assert!(active.current.lock().unwrap().is_some());
        drop(second);
        assert!(active.current.lock().unwrap().is_none());
    }

    #[test]
    fn takeover_releases_before_new_input_and_rejects_stale_work() {
        #[derive(Default)]
        struct Trace(Arc<Mutex<Vec<&'static str>>>);

        impl Injector for Trace {
            fn key(&mut self, _: u32, down: bool) {
                self.0.lock().unwrap().push(if down { "down" } else { "up" });
            }
            fn mouse_move(&mut self, _: video::DisplayRect, _: f32, _: f32) { unreachable!() }
            fn mouse_button(&mut self, _: video::DisplayRect, _: proto::Button, _: bool, _: f32, _: f32) { unreachable!() }
            fn mouse_wheel(&mut self, _: f32, _: f32) { unreachable!() }
            fn release_all(&mut self) { self.0.lock().unwrap().push("release"); }
        }

        let active = ActiveSession::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let first = active.take_over(Some(Box::new(Trace(events.clone()))));
        first.with_input(|i| i.key(0x07_00e1, true));
        let second = active.take_over(Some(Box::new(Trace(events.clone()))));
        second.with_input(|i| i.key(0x07_00e1, true));
        first.with_input(|_| panic!("old owner could still send input"));
        drop(first);
        second.with_input(|i| i.key(0x07_00e1, false));
        // Taking over with input disabled still revokes and drains the old input owner.
        let view_only = active.take_over(None);
        second.with_input(|_| panic!("old owner survived a view-only takeover"));
        view_only.with_input(|_| panic!("input disabled"));
        drop(second);
        drop(view_only);
        assert_eq!(*events.lock().unwrap(), ["down", "release", "down", "up", "release"]);
    }
}

#[cfg(test)]
#[path = "session_trust_tests.rs"]
mod trust_tests;
