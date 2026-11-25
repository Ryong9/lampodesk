use std::time::{SystemTime, UNIX_EPOCH};

/// Wall-clock microseconds since the Unix epoch. Used for capture timestamps and ping/pong, where
/// the two ends compare clocks after estimating their offset.
pub fn now_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0)
}
