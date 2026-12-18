//! Per-session send diagnostics. The recording thread never waits for a frame or a WebRTC write.
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
mod network;

#[derive(Default)]
struct Sizes {
    count: u64,
    bytes: u64,
    max: usize,
}
impl Sizes {
    fn add(&mut self, bytes: usize) {
        self.count += 1;
        self.bytes += bytes as u64;
        self.max = self.max.max(bytes);
    }
    fn avg(&self) -> u64 {
        self.bytes.checked_div(self.count).unwrap_or_default()
    }
}

const PERIOD: Duration = Duration::from_secs(2);
const LIMIT: usize = 128;
fn utc_us() -> u64 {
    lampodesk_core::clock::now_us()
}
fn ms(d: Duration) -> u64 {
    d.as_millis() as u64
}

#[derive(Clone, Default)]
pub(crate) struct Stats(Arc<Mutex<State>>);

struct Stage {
    last: Instant,
    count: u64,
    gap: Duration,
}

impl Stage {
    fn new(at: Instant) -> Self {
        Self {
            last: at,
            count: 0,
            gap: Duration::ZERO,
        }
    }
    fn mark(&mut self, at: Instant) {
        self.count += 1;
        self.gap = self.gap.max(at.saturating_duration_since(self.last));
        self.last = at;
    }
    // Include the unfinished gap and retain its origin across window boundaries.
    fn take(&mut self, at: Instant) -> (u64, u64) {
        (
            std::mem::take(&mut self.count),
            ms(std::mem::take(&mut self.gap).max(at.saturating_duration_since(self.last))),
        )
    }
}

#[derive(Default)]
struct Window {
    normal: Sizes,
    key: Sizes,
    capture_encode_us: u64,
    queue_wait: Duration,
    drops: u64,
    write: Duration,
    errors: u64,
    omitted: u64,
    events: Vec<String>,
}

struct State {
    net: network::Network,
    first_key: Option<u64>,
    first_change: bool,
    since: Instant,
    capture: Stage,
    encode: Stage,
    send: Stage,
    last_capture_us: u64,
    next_request: u64,
    requests: VecDeque<(u64, Instant)>,
    // Media Foundation returns the timestamp given to encode(), including for delayed output.
    inputs: VecDeque<(u64, Instant)>,
    keys: VecDeque<(u64, Instant)>,
    writing: Option<Instant>,
    window: Window,
}

impl Default for State {
    fn default() -> Self {
        let at = Instant::now();
        Self {
            since: at,
            net: network::Network::default(),
            first_key: None,
            first_change: false,
            capture: Stage::new(at),
            encode: Stage::new(at),
            send: Stage::new(at),
            last_capture_us: 0,
            next_request: 0,
            requests: VecDeque::new(),
            inputs: VecDeque::new(),
            keys: VecDeque::new(),
            writing: None,
            window: Window::default(),
        }
    }
}

fn push_bounded<T>(queue: &mut VecDeque<T>, item: T) -> bool {
    let full = queue.len() == LIMIT;
    if full {
        queue.pop_front();
    }
    queue.push_back(item);
    full
}

impl State {
    fn event(&mut self, event: String) {
        if self.window.events.len() < LIMIT {
            self.window.events.push(event);
        } else {
            self.window.omitted += 1;
        }
    }
    fn requested(&mut self, at: Instant) {
        self.next_request += 1;
        let id = self.next_request;
        if push_bounded(&mut self.requests, (id, at)) {
            self.window.omitted += 1;
        }
        self.event(format!(
            "utc_ms={} event=request request={id}",
            utc_us() / 1000
        ));
    }
    fn encoded(&mut self, at: Instant, capture_us: u64, key: bool, bytes: usize) {
        if key {
            self.window.key.add(bytes);
        } else {
            self.window.normal.add(bytes);
        }
        self.encode.mark(at);
        let now = utc_us();
        if capture_us > 0 {
            self.window.capture_encode_us = self
                .window
                .capture_encode_us
                .max(now.saturating_sub(capture_us));
        }
        let input = self
            .inputs
            .iter()
            .position(|(stamp, _)| *stamp == capture_us)
            .and_then(|i| self.inputs.remove(i));
        if key {
            if self.first_key.is_none() {
                self.first_key = Some(capture_us);
                self.event(format!(
                    "utc_ms={} event=first_key capture_us={capture_us} bytes={bytes}",
                    now / 1000
                ));
            }
            let start = input
                .map(|(_, t)| {
                    now.saturating_sub(at.saturating_duration_since(t).as_micros() as u64)
                        .to_string()
                })
                .unwrap_or_else(|| "na".into());
            if let Some(input) = input {
                push_bounded(&mut self.keys, input);
            }
            self.event(format!(
                "utc_ms={} event=encoded_key capture_us={capture_us} encode_start_us={start} encode_done_us={now} bytes={bytes}",
                now / 1000
            ));
        }
    }
    fn written(&mut self, at: Instant, start: Instant, capture_us: u64, key: bool, ok: bool) {
        self.writing = None;
        self.net.writing_key = None;
        self.window.write = self.window.write.max(at.saturating_duration_since(start));
        if ok {
            self.send.mark(at);
            self.last_capture_us = capture_us;
        } else {
            self.window.errors += 1;
        }
        if !key {
            return;
        }
        let done = utc_us();
        let now = done / 1000;
        let begun = done.saturating_sub(at.saturating_duration_since(start).as_micros() as u64);
        self.event(format!(
            "utc_ms={now} event=write_key capture_us={capture_us} write_start_us={begun} write_done_us={done} ok={ok}"
        ));
        let input = self
            .keys
            .iter()
            .position(|(stamp, _)| *stamp == capture_us)
            .and_then(|i| self.keys.remove(i));
        if let (true, Some((_, submit))) = (ok, input) {
            // An old keyframe already in the encoder or queue cannot satisfy a later request.
            while self
                .requests
                .front()
                .is_some_and(|(_, time)| *time <= submit)
            {
                let (id, requested) = self.requests.pop_front().unwrap();
                self.event(format!("utc_ms={now} event=request_to_sent request={id} capture_us={capture_us} request_to_sent_ms={}", ms(at.saturating_duration_since(requested))));
            }
        }
    }

    fn take(&mut self, session: &str, at: Instant) -> (String, Vec<String>) {
        let mut w = std::mem::take(&mut self.window);
        let window_ms = ms(at.saturating_duration_since(self.since));
        self.net.take(window_ms, &mut w.events);
        w.events.push(format!("utc_ms={} event=sizes window_ms={window_ms} delta_count={} delta_avg_bytes={} delta_max_bytes={} key_count={} key_avg_bytes={} key_max_bytes={} encoded_bps={}",
             utc_us()/1000,w.normal.count,w.normal.avg(),w.normal.max,w.key.count,w.key.avg(),w.key.max,
             ((w.key.bytes+w.normal.bytes)*8000).checked_div(window_ms).unwrap_or(0)));
        self.since = at;
        let (cap, cg) = self.capture.take(at);
        let (enc, eg) = self.encode.take(at);
        let (sent, sg) = self.send.take(at);
        let inflight = self
            .writing
            .map_or(0, |t| ms(at.saturating_duration_since(t)));
        (format!("VIDEO_TX session={session} utc_ms={} window_ms={window_ms} captured={cap} encoded={enc} sent={sent} capture_gap_ms={cg} encode_gap_ms={eg} send_gap_ms={sg} capture_to_encode_max_us={} queue_wait_max_ms={} queue_drop={} write_max_ms={} writing_ms={inflight} write_errors={} last_sent_capture_us={} omitted={}",
            utc_us()/1000, w.capture_encode_us, ms(w.queue_wait), w.drops, ms(w.write), w.errors, self.last_capture_us, w.omitted), w.events)
    }
}

impl Stats {
    pub(crate) fn initial_rates(
        &self,
        config: &lampodesk_core::config::HostConfig,
        effective: u64,
        gcc: f64,
        pacer: f64,
        burst: f64,
    ) {
        self.0.lock().unwrap().event(format!(
            "utc_ms={} event=init min_kbps={} max_kbps={} start_kbps={} effective_bps={effective} gcc_bps={gcc:.0} pacer_bps={pacer:.0} burst_bits={:.0}",
            utc_us()/1000,config.min_bitrate_kbps,config.max_bitrate_kbps,config.start_bitrate_kbps,burst.floor()
        ));
    }
    pub(crate) fn encoder_start(&self, target: u64) {
        self.0.lock().unwrap().event(format!(
            "utc_ms={} event=encoder_start encoder_target_bps={target}",
            utc_us() / 1000
        ));
    }
    pub(crate) fn gcc_changed(&self, old: f64, new: f64) {
        let mut s = self.0.lock().unwrap();
        if !s.first_change {
            s.first_change = true;
            s.event(format!(
                "utc_ms={} event=first_gcc_change old_bps={old:.0} new_bps={new:.0}",
                utc_us() / 1000
            ));
        }
    }

    #[cfg(test)]
    pub(crate) fn check_probe(&self) {
        let (_, events) = self.0.lock().unwrap().take("test", Instant::now());
        for e in &events {
            println!("probe {e}");
        }
        assert!(events.iter().any(|e| e.contains("event=udp_key ")));
        for name in ["init", "first_key", "first_key_udp"] {
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e.contains(&format!("event={name} ")))
                    .count(),
                1
            );
        }
    }
    pub fn captured(&self) {
        self.0.lock().unwrap().capture.mark(Instant::now());
    }
    pub fn submitting(&self, stamp: u64) {
        let mut s = self.0.lock().unwrap();
        if push_bounded(&mut s.inputs, (stamp, Instant::now())) {
            s.window.omitted += 1;
        }
    }
    pub fn encoded(&self, stamp: u64, key: bool, bytes: usize) {
        self.0
            .lock()
            .unwrap()
            .encoded(Instant::now(), stamp, key, bytes);
    }
    pub fn requested(&self) {
        self.0.lock().unwrap().requested(Instant::now());
    }
    pub fn dropped(&self) {
        self.0.lock().unwrap().window.drops += 1;
    }
    pub fn dequeued(&self, queued: Instant) {
        let mut s = self.0.lock().unwrap();
        s.window.queue_wait = s.window.queue_wait.max(queued.elapsed());
    }
    pub fn writing(&self, at: Instant, key: Option<u64>) {
        let mut s = self.0.lock().unwrap();
        s.writing = Some(at);
        s.net.writing_key = key;
    }
    pub fn written(&self, start: Instant, stamp: u64, key: bool, ok: bool) {
        self.0
            .lock()
            .unwrap()
            .written(Instant::now(), start, stamp, key, ok);
    }
    pub fn report(
        &self,
        session: &str,
        ssrc: u32,
        target: Arc<std::sync::atomic::AtomicU64>,
        path: Option<&'static str>,
    ) -> mpsc::Sender<()> {
        network::attach(ssrc, self);
        {
            let mut state = self.0.lock().unwrap();
            state.net.path = path;
            state.net.target = Some(target);
        }
        let (tx, rx) = mpsc::channel();
        let stats = self.clone();
        let session = format!("{:x}", Sha256::digest(session.as_bytes()))[..12].to_owned();
        if let Err(e) = std::thread::Builder::new()
            .name("video-tx-log".into())
            .spawn(move || loop {
                let ended = rx.recv_timeout(PERIOD) != Err(mpsc::RecvTimeoutError::Timeout);
                let (summary, events) = stats.0.lock().unwrap().take(&session, Instant::now());
                for event in events {
                    let tag = if event.contains(" window_ms=")
                        || event.contains(" event=init ")
                        || event.contains(" event=first_gcc_change ")
                        || event.contains(" event=encoder_start ")
                    {
                        "VIDEO_NET"
                    } else {
                        "VIDEO_KEY"
                    };
                    lampodesk_core::logging::note(&format!("{tag} session={session} {event}"));
                }
                lampodesk_core::logging::note(&summary);
                if ended {
                    break;
                }
            })
        {
            log::warn!("could not start video diagnostics: {e}");
        }
        tx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first_rate_change_and_key_are_not_repeated_in_later_windows() {
        let stats = Stats::default();
        stats.encoded(10, false, 100);
        stats.encoded(20, true, 1000);
        stats.gcc_changed(500_000.0, 800_000.0);
        let (_, events) = stats.0.lock().unwrap().take("test", Instant::now());
        assert!(events
            .iter()
            .any(|s| s.contains("event=first_key capture_us=20 bytes=1000")));
        assert!(events
            .iter()
            .any(|s| s.contains("event=first_gcc_change old_bps=500000 new_bps=800000")));
        stats.gcc_changed(800_000.0, 700_000.0);
        stats.encoded(30, true, 1500);
        let (_, events) = stats.0.lock().unwrap().take("test", Instant::now());
        assert!(!events.iter().any(|s| s.contains("event=first_")));
    }
    #[test]
    fn a_stall_crosses_silent_windows() {
        let mut s = State::default();
        let t = s.since;
        s.capture.mark(t);
        assert_eq!(s.capture.take(t + PERIOD), (1, 2000));
        assert_eq!(s.capture.take(t + PERIOD * 2), (0, 4000));
        s.capture.mark(t + Duration::from_millis(4250));
        assert_eq!(s.capture.take(t + PERIOD * 3), (1, 4250));
    }
    #[test]
    fn only_a_successful_new_key_completes_a_request() {
        let mut s = State::default();
        let t = s.since;
        s.requested(t + PERIOD);
        for (stamp, submit, ok) in [(1, t, true), (2, t + PERIOD, false), (3, t + PERIOD, true)] {
            s.inputs.push_back((stamp, submit));
            s.encoded(t + PERIOD * 2, stamp, true, 1400);
            s.written(t + PERIOD * 3, t + PERIOD * 2, stamp, true, ok);
            assert_eq!(s.requests.is_empty(), stamp == 3);
        }
        assert_eq!(s.send.count, 2);
        assert_eq!(s.window.errors, 1);
        assert!(s
            .window
            .events
            .last()
            .unwrap()
            .contains("request_to_sent_ms=4000"));
    }
}
