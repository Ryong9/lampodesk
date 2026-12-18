//! Viewer telemetry. Keep timing metadata only, never compressed pictures or pixels.
use crate::render::SurfaceIssue;
use crate::rtp::RtpStats;
use std::fmt::Write;
use std::mem::take;
use std::time::{Duration, Instant};

const SAMPLE_LIMIT: usize = 512;
const DETAIL_LIMIT: usize = 16;
const SLOW: Duration = Duration::from_millis(100);

/// The previous instant survives a snapshot so a gap belongs to the window
/// containing its end. Quantiles are nearest-rank values, in microseconds.
#[derive(Default)]
struct Intervals {
    previous: Option<Instant>,
    count: u64,
    max: Duration,
    thresholds: [u64; 4],
    long_total: Duration,
    samples: Vec<u64>,
    omitted: u64,
}

impl Intervals {
    fn observe(&mut self, now: Instant) -> Duration {
        self.count += 1;
        let Some(previous) = self.previous.replace(now) else { return Duration::ZERO };
        let gap = now.saturating_duration_since(previous);
        self.max = self.max.max(gap);
        for (n, ms) in self.thresholds.iter_mut().zip([100, 200, 500, 1000]) {
            *n += u64::from(gap >= Duration::from_millis(ms));
        }
        if gap >= SLOW {
            self.long_total += gap;
        }
        if self.samples.len() < SAMPLE_LIMIT {
            self.samples.push(gap.as_micros() as u64);
        } else {
            self.omitted += 1;
        }
        gap
    }

    fn report(&mut self, name: &str, text: &mut String) {
        self.samples.sort_unstable();
        let quantile = |p: usize| {
            let rank = (self.samples.len() * p).div_ceil(100);
            self.samples.get(rank.saturating_sub(1)).copied().unwrap_or(0)
        };
        let [a, b, c, d] = self.thresholds;
        write!(
            text,
            "\nkind=interval stage={name} samples={} omitted={} p50_us={} p95_us={} p99_us={} \
            ge100={a} ge200={b} ge500={c} ge1000={d} ge100_total_us={}",
            self.samples.len(),
            self.omitted,
            quantile(50),
            quantile(95),
            quantile(99),
            self.long_total.as_micros()
        )
        .unwrap();
        self.samples.clear();
        *self = Self { previous: self.previous, samples: take(&mut self.samples), ..Self::default() };
    }
}

#[derive(Clone, Copy)]
pub struct Timing {
    pub capture_us: u64,
    pub first: Instant,
    pub last: Instant,
    pub complete: Instant,
    pub key: bool,
}

#[derive(Default)]
struct Period {
    rtp: RtpStats,
    queue_peak: usize,
    replaced: u64,
    skipped: u64,
    decode_errors: u64,
    unmatched: u64,
    attempts: u64,
    unavailable: u64,
    occluded: u64,
    timeout: u64,
    reconfigure: u64,
    validation: u64,
    render: Duration,
    ready_wait: Duration,
    gpu_callbacks: u64,
    gpu_callback_delay: Duration,
    packet_span: Duration,
    assembly_wait: Duration,
    events: Vec<String>,
    omitted: u64,
}

#[derive(Default)]
pub struct Window {
    received: Intervals,
    decoded: Intervals,
    presented: Intervals,
    pub queue_drops: u64,
    pub keyframe_requests: u64,
    pub queue_wait: Duration,
    pub decode_time: Duration,
    arrival_to_display: Duration,
    last_presented_capture_us: u64,
    period: Period,
    depth: usize,
    focused: Option<bool>,
    occluded: Option<bool>,
    minimized: Option<bool>,
    loss: Option<Instant>,
    lost_gap_since: Option<Instant>,
    recovered_key: Option<Instant>,
    pub gpu_pending: bool,
}

// Use monotonic time for all intervals, UTC only for locating events in the logs.
fn utc(at: Instant) -> u64 {
    lampodesk_core::clock::now_us().saturating_sub(at.elapsed().as_micros() as u64)
}

fn flag(state: Option<bool>) -> i8 {
    state.map_or(-1, i8::from)
}

impl Window {
    fn event(&mut self, line: String) {
        if self.period.events.len() < DETAIL_LIMIT {
            self.period.events.push(line);
        } else {
            self.period.omitted += 1;
        }
    }

    pub fn packets(&mut self, r: RtpStats) {
        let p = &mut self.period.rtp;
        p.missing += r.missing;
        p.filled += r.filled;
        p.late_or_duplicate += r.late_or_duplicate;
        p.skipped += r.skipped;
        p.timeouts += r.timeouts;
        p.overflows += r.overflows;
        p.discarded += r.discarded;
        p.suppressed += r.suppressed;
        p.wait = p.wait.max(r.wait);
        if p.first_gap.is_none() {
            p.first_gap = r.first_gap;
        }
        if let Some(at) = r.first_loss {
            if self.loss.is_none() {
                self.loss = Some(at);
                self.lost_gap_since = r.lost_gap_since;
                self.event(format!("kind=loss at_us={} gap_since_us={}", utc(at), r.lost_gap_since.map_or(0, utc)));
            }
            self.recovered_key = None;
        }
    }

    pub fn request(&mut self, at: Instant) {
        self.keyframe_requests += 1;
        self.event(format!("kind=request at_us={}", utc(at)));
    }

    pub fn complete(&mut self, t: Timing, current: bool) {
        let gap = self.received.observe(t.complete);
        self.period.packet_span = self.period.packet_span.max(t.last - t.first);
        self.period.assembly_wait = self.period.assembly_wait.max(t.complete - t.last);
        if current && t.key && self.loss.is_some() && self.recovered_key.is_none() {
            self.recovered_key = Some(t.complete);
        }
        if t.key || gap >= SLOW {
            self.event(format!(
                "kind=complete capture_us={} key={} first_us={} last_us={} complete_us={} gap_us={}",
                t.capture_us,
                u8::from(t.key),
                utc(t.first),
                utc(t.last),
                utc(t.complete),
                gap.as_micros()
            ));
        }
    }

    pub fn enqueued(&mut self) {
        self.depth += 1;
        self.period.queue_peak = self.period.queue_peak.max(self.depth);
    }

    pub fn dequeued(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    pub fn skipped(&mut self, error: bool) {
        self.period.skipped += 1;
        self.period.decode_errors += u64::from(error);
    }

    pub fn decoded(&mut self, at: Instant, matched: bool) {
        self.decoded.observe(at);
        self.period.unmatched += u64::from(!matched);
    }

    pub fn replaced(&mut self, count: usize) {
        self.period.replaced += count as u64;
    }

    pub fn visibility(&mut self, focused: Option<bool>, occluded: Option<bool>, minimized: Option<bool>) {
        let before = (self.focused, self.occluded, self.minimized);
        self.focused = focused.or(self.focused);
        self.occluded = occluded.or(self.occluded);
        self.minimized = minimized.or(self.minimized);
        if before != (self.focused, self.occluded, self.minimized) {
            self.event(format!(
                "kind=visibility at_us={} focused={} occluded={} minimized={}",
                lampodesk_core::clock::now_us(),
                flag(self.focused),
                flag(self.occluded),
                flag(self.minimized)
            ));
        }
    }

    pub fn render_attempt(&mut self, issue: Option<SurfaceIssue>, duration: Duration) {
        self.period.attempts += 1;
        if let Some(issue) = issue {
            self.period.unavailable += 1;
            match issue {
                SurfaceIssue::Occluded => self.period.occluded += 1,
                SurfaceIssue::Timeout => self.period.timeout += 1,
                SurfaceIssue::Reconfigure => self.period.reconfigure += 1,
                SurfaceIssue::Validation => self.period.validation += 1,
            }
        }
        self.period.render = self.period.render.max(duration);
    }

    // Callback dispatch can lag GPU completion until the next submission.
    pub fn gpu_callback(&mut self, delay: Duration) {
        self.gpu_pending = false;
        self.period.gpu_callbacks += 1;
        self.period.gpu_callback_delay = self.period.gpu_callback_delay.max(delay);
    }

    pub fn present(
        &mut self,
        capture: u64,
        timing: Option<Timing>,
        decode: Instant,
        ready: Instant,
        picked: Instant,
        now: Instant,
    ) {
        let gap = self.presented.observe(now);
        self.last_presented_capture_us = capture;
        self.period.ready_wait = self.period.ready_wait.max(picked.saturating_duration_since(ready));
        let Some(t) = timing else { return };
        let local = now - t.complete;
        self.arrival_to_display = self.arrival_to_display.max(local);
        let mut recovery = false;
        if let (Some(loss), Some(key)) = (self.loss, self.recovered_key) {
            // A keyframe can be replaced in the latest-frame slot before a redraw.
            if t.complete >= key {
                let gap_to_present = self.lost_gap_since.take().map_or(0, |at| (now - at).as_micros());
                self.event(format!(
                    "kind=recovery capture_us={capture} loss_us={} key_us={} present_us={} \
                    loss_to_key_us={} loss_to_present_us={} gap_to_present_us={gap_to_present}",
                    utc(loss),
                    utc(key),
                    utc(now),
                    (key - loss).as_micros(),
                    (now - loss).as_micros()
                ));
                self.loss = None;
                self.recovered_key = None;
                recovery = true;
            }
        }
        if recovery || t.key || gap >= SLOW || local >= SLOW {
            self.event(format!(
                "kind=present capture_us={capture} key={} first_us={} last_us={} complete_us={} \
                decode_start_us={} decode_end_us={} picked_us={} present_us={} gap_us={}",
                u8::from(t.key),
                utc(t.first),
                utc(t.last),
                utc(t.complete),
                utc(decode),
                utc(ready),
                utc(picked),
                utc(now),
                gap.as_micros()
            ));
        }
    }

    pub fn snapshot(&mut self) -> String {
        let p = take(&mut self.period);
        self.period.queue_peak = self.depth;
        let r = p.rtp;
        let mut text = format!(
            "received={} receive_gap_ms={} decoded={} decode_gap_ms={} presented={} present_gap_ms={} \
             queue_drops={} loss_events={} keyframe_requests={} queue_wait_max_ms={} decode_max_ms={} \
             arrival_to_display_max_ms={} last_presented_capture_us={}",
            self.received.count,
            self.received.max.as_millis(),
            self.decoded.count,
            self.decoded.max.as_millis(),
            self.presented.count,
            self.presented.max.as_millis(),
            take(&mut self.queue_drops),
            r.discarded,
            take(&mut self.keyframe_requests),
            take(&mut self.queue_wait).as_millis(),
            take(&mut self.decode_time).as_millis(),
            take(&mut self.arrival_to_display).as_millis(),
            self.last_presented_capture_us
        );
        self.received.report("complete", &mut text);
        self.decoded.report("decode", &mut text);
        self.presented.report("present", &mut text);
        write!(
            text,
            "\nkind=rtp missing={} filled={} late_or_duplicate={} skipped={} timeouts={} \
            overflows={} discarded={} suppressed={} wait_max_us={} first_gap_us={} span_max_us={} \
            assembly_wait_max_us={} recovering={} queue_depth={} queue_peak={} decode_skipped={} \
            decode_errors={} unmatched={}",
            r.missing,
            r.filled,
            r.late_or_duplicate,
            r.skipped,
            r.timeouts,
            r.overflows,
            r.discarded,
            r.suppressed,
            r.wait.as_micros(),
            r.first_gap.map_or(0, utc),
            p.packet_span.as_micros(),
            p.assembly_wait.as_micros(),
            u8::from(self.loss.is_some()),
            self.depth,
            p.queue_peak,
            p.skipped,
            p.decode_errors,
            p.unmatched
        )
        .unwrap();
        write!(text, "\nkind=display focused={} occluded={} minimized={} attempts={} unavailable={} replaced={} \
            surface_occluded={} timeout={} reconfigure={} validation={} render_max_us={} ready_wait_max_us={} gpu_callbacks={} gpu_pending={} gpu_callback_max_us={} omitted={}",
            flag(self.focused), flag(self.occluded), flag(self.minimized), p.attempts, p.unavailable,
            p.replaced, p.occluded, p.timeout, p.reconfigure, p.validation, p.render.as_micros(), p.ready_wait.as_micros(), p.gpu_callbacks, u8::from(self.gpu_pending),
            p.gpu_callback_delay.as_micros(), p.omitted).unwrap();
        for line in p.events {
            text.push('\n');
            text.push_str(&line);
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_display_stall_is_visible_while_reception_continues() {
        let start = Instant::now();
        let mut window = Window::default();
        window.received.observe(start);
        window.presented.observe(start);
        window.snapshot();

        window.received.observe(start + Duration::from_millis(40));
        assert!(window.snapshot().contains("received=1 receive_gap_ms=40 decoded=0 decode_gap_ms=0 presented=0"));
        window.presented.observe(start + Duration::from_secs(2));
        assert!(window.snapshot().contains("presented=1 present_gap_ms=2000"));
    }

    #[test]
    fn intervals_are_per_frame_and_span_report_boundaries() {
        let mut w = Window::default();
        let mut now = Instant::now();
        w.received.observe(now);
        w.snapshot();
        for ms in [16, 100, 200, 500, 1000] {
            now += Duration::from_millis(ms);
            w.received.observe(now);
        }
        let text = w.snapshot();
        assert!(text.contains("samples=5 omitted=0 p50_us=200000 p95_us=1000000 p99_us=1000000"));
        assert!(text.contains("ge100=4 ge200=3 ge500=2 ge1000=1 ge100_total_us=1800000"));
        assert!(w.snapshot().contains("stage=complete samples=0"));
    }

    #[test]
    fn keyframe_recovery_ends_on_presentation_not_assembly() {
        let start = Instant::now();
        let mut w = Window::default();
        w.packets(RtpStats {
            first_loss: Some(start),
            lost_gap_since: Some(start - Duration::from_millis(150)),
            discarded: 1,
            ..Default::default()
        });
        w.request(start);
        let key = start + Duration::from_millis(380);
        let t = Timing { capture_us: 123, first: start, last: key, complete: key, key: true };
        w.complete(t, true);
        let text = w.snapshot();
        assert!(text.contains("loss_events=1 keyframe_requests=1"));
        assert!(text.contains("kind=complete capture_us=123 key=1"));
        assert!(text.contains("recovering=1"));
        let old = Timing { complete: start, key: false, capture_us: 1, ..t };
        w.present(1, Some(old), start, start, start, key);
        assert!(!w.snapshot().contains("kind=recovery"));
        let after = key + Duration::from_millis(20);
        let newer = Timing { complete: after, key: false, capture_us: 124, ..t };
        w.present(124, Some(newer), after, after, after, after);
        let text = w.snapshot();
        assert!(text.contains("kind=recovery capture_us=124"));
        assert!(text.contains("loss_to_key_us=380000 loss_to_present_us=400000"));
        assert!(text.contains("gap_to_present_us=550000"));
        assert!(text.contains("recovering=0"));
    }

    #[test]
    fn bounded_samples_and_events_preserve_counts_and_fit_the_record() {
        let mut w = Window::default();
        let now = Instant::now();
        for _ in 0..10_000 {
            w.received.observe(now);
            w.request(now);
        }
        let text = w.snapshot();
        assert!(text.contains("received=10000"));
        assert!(text.contains("samples=512 omitted=9487"));
        assert!(text.contains("omitted=9984"));
        assert_eq!(text.matches("kind=request").count(), DETAIL_LIMIT);
        assert!(text.lines().all(|l| l.len() < 480));
        assert!(!w.snapshot().contains("kind=request"));
    }

    #[test]
    fn queue_and_hidden_window_state_survive_a_report() {
        let mut w = Window::default();
        w.visibility(Some(false), Some(true), Some(true));
        w.enqueued();
        w.enqueued();
        w.dequeued();
        w.replaced(3);
        w.render_attempt(Some(SurfaceIssue::Occluded), Duration::from_millis(4));
        let first = w.snapshot();
        assert!(first.contains("queue_depth=1 queue_peak=2"));
        assert!(first.contains("surface_occluded=1 timeout=0"));
        let next = w.snapshot();
        assert!(next.contains("queue_depth=1 queue_peak=1"));
        assert!(next.contains("focused=0 occluded=1 minimized=1 attempts=0 unavailable=0 replaced=0"));
        w.dequeued();
        assert!(w.snapshot().contains("queue_depth=0 queue_peak=1"));
    }
}
