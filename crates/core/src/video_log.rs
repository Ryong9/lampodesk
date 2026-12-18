//! Local measurements from an authenticated video session. Both peers derive the same
//! log label without recording the signaling ID. No wire messages are needed.
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Frame counts and the longest interval between two observed frames. An interval
/// can span report boundaries, including an unchanged desktop.
#[derive(Default)]
pub struct Frames {
    previous: Option<Instant>,
    count: u64,
    longest: Duration,
}

impl Frames {
    pub fn observe(&mut self, now: Instant) {
        if let Some(previous) = self.previous.replace(now) {
            self.longest = self.longest.max(now.saturating_duration_since(previous));
        }
        self.count += 1;
    }

    pub fn take(&mut self) -> (u64, u128) {
        (std::mem::take(&mut self.count), std::mem::take(&mut self.longest).as_millis())
    }
}

fn label(session: &str) -> String {
    let digest = Sha256::digest(session.as_bytes());
    format!("{:012x}", u64::from_be_bytes([0, 0, digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]]))
}

/// Uses a separate timer so a blocked send, decoder, or silent source still
/// produces observations. The final partial window is flushed on session exit.
pub struct Reporter {
    task: tokio::task::JoinHandle<()>,
    report: Arc<dyn Fn() + Send + Sync>,
}

impl Reporter {
    pub fn start(session: &str, side: &'static str, snapshot: impl Fn() -> String + Send + Sync + 'static) -> Self {
        let label = label(session);
        let since = Mutex::new(Instant::now());
        let report = Arc::new(move || {
            let mut since = since.lock().unwrap();
            let window = since.elapsed().as_millis();
            *since = Instant::now();
            let utc_ms = crate::clock::now_us() / 1000;
            // Each note is capped at 600 characters. Keep the original summary intact
            // and mark continuation records separately for existing log readers.
            for (index, line) in snapshot().lines().enumerate() {
                let suffix = if index == 0 { "" } else { "_detail" };
                crate::logging::note(&format!(
                    "video session={label} side={side}{suffix} utc_ms={utc_ms} window_ms={window} {line}"
                ));
            }
        });
        let periodic = report.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                periodic();
            }
        });
        Self { task, report }
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        self.task.abort();
        (self.report)();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_windows_have_zero_frames_and_the_resumed_gap_is_preserved() {
        let start = Instant::now();
        let mut frames = Frames::default();
        frames.observe(start);
        assert_eq!(frames.take(), (1, 0));
        assert_eq!(frames.take(), (0, 0));
        frames.observe(start + Duration::from_millis(2150));
        assert_eq!(frames.take(), (1, 2150));
    }
}
