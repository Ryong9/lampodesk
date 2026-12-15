//! Metadata only. The patched dependency copies emit these events at their real boundaries.
use super::*;
use rtc::interceptor::video_probe::{Event, OBSERVER};
use std::collections::HashMap;
use std::sync::{LazyLock, Weak};
type Registry = HashMap<u32, Weak<Mutex<State>>>;
static STREAMS: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_original_and_retransmit_separately_across_windows() {
        use rtc::interceptor::video_probe::datagram;
        let stats = Stats::default();
        let ssrc = 0x12345678;
        attach(ssrc, &stats);
        let now = Instant::now();
        let mut s = stats.0.lock().unwrap();
        s.net.writing_key = Some(123);
        s.network_event(Event::Frame(42, 2));
        s.network_event(Event::Release(42, 1, false, 1, 6000000, now));
        s.network_event(Event::Release(42, 1, true, 0, 6000000, now));
        drop(s);
        // A header-only test datagram, then TURN ChannelData, then a Send Indication.
        let mut header = [0x80, 96, 0, 1, 0, 0, 0, 42, 0x12, 0x34, 0x56, 0x78];
        datagram(&header, now, true);
        datagram(&[&[0x40, 1, 0, 12][..], &header].concat(), now, true);
        let mut s = stats.0.lock().unwrap();
        assert_eq!(s.net.window.retry_udp, 1);
        assert_eq!(s.net.keys[0].delivered, 1);
        s.take("test", Instant::now());
        s.network_event(Event::Release(42, 2, false, 0, 6000000, now));
        drop(s);
        header[3] = 2;
        let mut indication = vec![0, 0x16, 0, 16, 0x21, 0x12, 0xa4, 0x42];
        indication.resize(20, 0);
        indication.extend([0, 0x13, 0, 12]);
        indication.extend(header);
        datagram(&indication, now, true);
        let s = stats.0.lock().unwrap();
        assert!(s.net.keys.is_empty());
        assert!(s.window.events.iter().any(|e| e.contains("event=udp_key ")));
        assert_eq!(s.net.window.udp_packets, 1);
    }

    #[test]
    fn receiver_report_rtt_excludes_remote_delay() {
        let compact = (((2_208_988_800_000_000u128) << 16) / 1_000_000) as u32;
        assert_eq!(rtt(0, 0, 0), None);
        assert_eq!(rtt(0, compact.wrapping_sub(8192), 4096), Some(62500));
    }
}

pub(super) fn attach(ssrc: u32, stats: &Stats) {
    OBSERVER.get_or_init(|| observe);
    let mut streams = STREAMS.lock().unwrap();
    streams.retain(|_, s| s.strong_count() > 0);
    streams.insert(ssrc, Arc::downgrade(&stats.0));
}

fn observe(ssrc: u32, event: Event) {
    let state = STREAMS.lock().unwrap().get(&ssrc).and_then(Weak::upgrade);
    if let Some(state) = state {
        state.lock().unwrap().network_event(event);
    }
}

#[derive(Default)]
pub(super) struct Network {
    pub writing_key: Option<u64>,
    pub path: Option<&'static str>,
    pub target: Option<Arc<std::sync::atomic::AtomicU64>>,
    keys: VecDeque<Key>,
    released: VecDeque<(u32, u16, bool)>,
    last_batch: Option<Instant>,
    batch: usize,
    rate: Option<u64>,
    window: Counts,
}

#[derive(Default)]
struct Counts {
    nacks: u64,
    nack_packets: u64,
    retries: u64,
    retry_release: u64,
    retry_udp: u64,
    packets: u64,
    pacer_drop: u64,
    pacer_peak: usize,
    batch_max: usize,
    driver_errors: u64,
    bytes: u64,
    udp_packets: u64,
    udp_errors: u64,
    unmatched: u64,
    rr: u64,
    loss: Option<u8>,
    rtt_us: Option<u64>,
}

struct Key {
    capture: u64,
    stamp: u32,
    packets: usize,
    released: usize,
    delivered: usize,
    first_release: Option<u64>,
    first_udp: Option<u64>,
    start: Option<Instant>,
    requests: Vec<(u64, Instant)>,
    queued: Instant,
    batch: Option<Instant>,
    batch_size: usize,
    peak: usize,
}

fn stamp_us(at: Instant) -> u64 {
    utc_us().saturating_sub(at.elapsed().as_micros() as u64)
}

// RFC 3550 A - LSR - DLSR, in compact NTP units. Ignore absent and invalid samples.
fn rtt(now: u64, lsr: u32, delay: u32) -> Option<u64> {
    if lsr == 0 {
        return None;
    }
    let compact = (((now as u128 + 2_208_988_800_000_000) << 16) / 1_000_000) as u32;
    let diff = compact.wrapping_sub(lsr).wrapping_sub(delay);
    (diff < (1 << 31)).then_some(diff as u64 * 1_000_000 / 65536)
}

impl State {
    fn network_event(&mut self, event: Event) {
        let n = &mut self.net;
        let w = &mut n.window;
        match event {
            Event::Frame(stamp, count) => {
                if let Some(capture) = n.writing_key {
                    let input = self.keys.iter().find(|(t, _)| *t == capture);
                    let requests = self
                        .requests
                        .iter()
                        .copied()
                        .filter(|(_, at)| input.is_some_and(|(_, submit)| at <= submit))
                        .collect();
                    let key = Key {
                        capture,
                        stamp,
                        packets: count,
                        released: 0,
                        delivered: 0,
                        first_release: None,
                        first_udp: None,
                        start: None,
                        requests,
                        queued: Instant::now(),
                        batch: None,
                        batch_size: 0,
                        peak: 0,
                    };
                    if n.keys.len() >= LIMIT {
                        n.keys.pop_front();
                        self.window.omitted += 1;
                    }
                    n.keys.push_back(key);
                    self.event(format!("utc_ms={} event=packetized capture_us={capture} rtp_packets={count} rtp_ts={stamp}",utc_us()/1000));
                }
            }
            Event::Nack(count) => {
                w.nacks += 1;
                w.nack_packets += count as u64;
            }
            Event::Resend => w.retries += 1,
            Event::PacerDrop => w.pacer_drop += 1,
            Event::DriverError => w.driver_errors += 1,
            Event::Report(loss, lsr, delay) => {
                w.rr += 1;
                w.loss = Some(loss);
                if let Some(value) = rtt(utc_us(), lsr, delay) {
                    w.rtt_us = Some(value);
                }
            }
            Event::Release(stamp, seq, retry, depth, rate, at) => {
                n.rate = Some(rate);
                w.packets += 1;
                w.pacer_peak = w.pacer_peak.max(depth + 1);
                if n.last_batch != Some(at) {
                    n.last_batch = Some(at);
                    n.batch = 0;
                }
                n.batch += 1;
                w.batch_max = w.batch_max.max(n.batch);
                if n.released.len() == 8192 {
                    n.released.pop_front();
                    w.unmatched += 1;
                }
                n.released.push_back((stamp, seq, retry));
                if retry {
                    w.retry_release += 1;
                    return;
                }
                if let Some(k) = n.keys.iter_mut().find(|k| k.stamp == stamp) {
                    let now = utc_us();
                    let first = *k.first_release.get_or_insert(now);
                    if k.batch != Some(at) {
                        k.batch = Some(at);
                        k.batch_size = 0;
                    }
                    k.batch_size += 1;
                    k.peak = k.peak.max(k.batch_size);
                    k.released += 1;
                    if k.released == k.packets {
                        let capture = k.capture;
                        let peak = k.peak;
                        self.event(format!("utc_ms={} event=paced_key capture_us={capture} first_release_us={first} last_release_us={now} key_batch_max={peak}",now/1000));
                    }
                }
            }
            Event::Datagram(stamp, seq, bytes, start, ok) => {
                let Some(index) = n
                    .released
                    .iter()
                    .position(|(t, s, _)| *t == stamp && *s == seq)
                else {
                    w.unmatched += 1;
                    return;
                };
                let (_, _, retry) = n.released.remove(index).unwrap();
                if !ok {
                    w.udp_errors += 1;
                    return;
                }
                w.bytes += bytes as u64;
                w.udp_packets += 1;
                if retry {
                    w.retry_udp += 1;
                    return;
                }
                if let Some(i) = n.keys.iter().position(|k| k.stamp == stamp) {
                    let k = &mut n.keys[i];
                    k.first_udp.get_or_insert_with(|| stamp_us(start));
                    k.start.get_or_insert(start);
                    k.delivered += 1;
                    if k.delivered == k.packets {
                        let k = n.keys.remove(i).unwrap();
                        let now = utc_us();
                        let done = Instant::now();
                        self.event(format!("utc_ms={} event=udp_key capture_us={} first_udp_us={} last_udp_us={now} udp_span_us={} packets={} requests={}",now/1000,k.capture,k.first_udp.unwrap(),done.duration_since(k.start.unwrap()).as_micros(),k.packets,k.requests.len()));
                        for (id, t) in k.requests {
                            self.event(format!("utc_ms={} event=request_to_udp capture_us={} request={id} request_to_udp_us={}",now/1000,k.capture,done.duration_since(t).as_micros()));
                        }
                    }
                }
            }
        }
    }
}

impl Network {
    pub(super) fn take(&mut self, window_ms: u64, events: &mut Vec<String>) {
        let w = std::mem::take(&mut self.window);
        let now = utc_us() / 1000;
        let target = self
            .target
            .as_ref()
            .map(|t| t.load(std::sync::atomic::Ordering::Relaxed));
        let fmt = |v: Option<u64>| v.map(|x| x.to_string()).unwrap_or_else(|| "na".into());
        let rate = if w.udp_packets == 0 && (w.packets > 0 || !self.released.is_empty()) {
            None
        } else {
            (w.bytes * 8000).checked_div(window_ms)
        };
        events.push(format!("utc_ms={now} event=network window_ms={window_ms} path={} gcc_bps={} pacer_bps={} udp_srtp_bps={} udp_packets={} nack={} nack_requested={} resend_queued={} resend_released={} resend_udp={} rr={} rr_loss_pct={} rr_rtt_us={}",
            self.path.unwrap_or("na"),fmt(target),fmt(self.rate),fmt(rate),w.udp_packets,w.nacks,w.nack_packets,w.retries,w.retry_release,w.retry_udp,w.rr,
            w.loss.map(|v|format!("{:.3}",v as f64*100.0/256.0)).unwrap_or_else(||"na".into()),fmt(w.rtt_us)));
        events.push(format!("utc_ms={now} event=transport window_ms={window_ms} pacer_released={} pacer_peak_at_release={} pacer_batch_max={} pacer_drop={} driver_errors={} udp_errors={} udp_unmatched={} release_pending={}",w.packets,w.pacer_peak,w.batch_max,w.pacer_drop,w.driver_errors,w.udp_errors,w.unmatched,self.released.len()));
        while self
            .keys
            .front()
            .is_some_and(|k| k.queued.elapsed() > Duration::from_secs(10))
        {
            let k = self.keys.pop_front().unwrap();
            events.push(format!("utc_ms={now} event=incomplete_key capture_us={} rtp_packets={} released={} udp_success={}", k.capture,k.packets,k.released,k.delivered));
        }
    }
}
