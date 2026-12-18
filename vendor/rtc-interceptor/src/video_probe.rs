//! Metadata-only instrumentation for the Windows video sender.
use std::sync::OnceLock;
use std::time::Instant;
pub enum Event {
    Frame(u32, usize),
    PacerDrop,
    Release(u32, u16, bool, usize, u64, Instant),
    Nack(usize),
    Resend,
    Report(u8, u32, u32),
    DriverError,
    Datagram(u32, u16, usize, Instant, bool),
}
pub static OBSERVER: OnceLock<fn(u32, Event)> = OnceLock::new();
pub fn emit(ssrc: u32, event: Event) {
    if let Some(observer) = OBSERVER.get() {
        observer(ssrc, event);
    }
}

// Extract only the clear RTP header, including when the UDP payload is TURN ChannelData
// or a TURN Send indication with a DATA attribute. No payload bytes are retained.
fn inner(mut b: &[u8]) -> Option<&[u8]> {
    if b.len() >= 4 && b[0] >> 6 == 1 {
        return b.get(4..4 + u16::from_be_bytes([b[2], b[3]]) as usize);
    }
    if b.len() >= 20 && b[..2] == [0, 0x16] && b[4..8] == [0x21, 0x12, 0xa4, 0x42] {
        b = &b[20..];
        while b.len() >= 4 {
            let len = u16::from_be_bytes([b[2], b[3]]) as usize;
            if b[..2] == [0, 0x13] {
                return b.get(4..4 + len);
            }
            b = b.get(4 + ((len + 3) & !3)..)?;
        }
        return None;
    }
    Some(b)
}
pub fn datagram(b: &[u8], start: Instant, ok: bool) {
    if OBSERVER.get().is_none() {
        return;
    }
    let Some(h) = inner(b) else { return };
    if h.len() < 12 || h[0] >> 6 != 2 || (192..=223).contains(&h[1]) {
        return;
    }
    let ssrc = u32::from_be_bytes(h[8..12].try_into().unwrap());
    let stamp = u32::from_be_bytes(h[4..8].try_into().unwrap());
    let seq = u16::from_be_bytes([h[2], h[3]]);
    emit(ssrc, Event::Datagram(stamp, seq, h.len(), start, ok));
}
