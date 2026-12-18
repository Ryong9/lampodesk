//! Timings at encoder output and at the WebRTC sample writer, per viewer.
use lampodesk_core::video_log::Frames;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct SendWindow {
    encoded: Frames,
    sent: Frames,
    capture_to_encoded_us: u64,
    capture_to_write_us: u64,
    write_time: Duration,
    last_sent_capture_us: u64,
    pub queue_drops: u64,
    write_errors: u64,
}

impl SendWindow {
    pub fn encoded(&mut self, capture_us: u64, now_us: u64) {
        self.encoded.observe(Instant::now());
        self.capture_to_encoded_us = self.capture_to_encoded_us.max(now_us.saturating_sub(capture_us));
    }

    pub fn written(&mut self, capture_us: u64, start_us: u64, elapsed: Duration, ok: bool) {
        self.capture_to_write_us = self.capture_to_write_us.max(start_us.saturating_sub(capture_us));
        self.write_time = self.write_time.max(elapsed);
        if ok {
            self.sent.observe(Instant::now());
            self.last_sent_capture_us = capture_us;
        } else {
            self.write_errors += 1;
        }
    }

    pub fn snapshot(&mut self) -> String {
        use std::mem::take;
        let (encoded, encode_gap) = self.encoded.take();
        let (sent, send_gap) = self.sent.take();
        format!("encoded={encoded} encoded_gap_ms={encode_gap} sent={sent} sent_gap_ms={send_gap} capture_to_encoded_max_ms={} capture_to_write_max_ms={} write_max_ms={} queue_drops={} write_errors={} last_sent_capture_us={}",
            take(&mut self.capture_to_encoded_us)/1000, take(&mut self.capture_to_write_us)/1000,
            take(&mut self.write_time).as_millis(), take(&mut self.queue_drops), take(&mut self.write_errors), self.last_sent_capture_us)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_writes_do_not_advance_the_last_capture_and_counters_reset() {
        let mut window = SendWindow::default();
        window.encoded(1000, 3100);
        window.written(1000, 4200, Duration::from_millis(7), true);
        window.written(2000, 5100, Duration::from_millis(4), false);
        let first = window.snapshot();
        assert!(first.contains("sent=1 ") && first.contains("write_max_ms=7 "));
        assert!(first.contains("write_errors=1 last_sent_capture_us=1000"));
        let next = window.snapshot();
        assert!(next.contains("sent=0 ") && next.contains("write_errors=0 last_sent_capture_us=1000"));
    }
}
