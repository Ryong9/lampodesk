//! Turns incoming RTP packets back into H.264 access units.
//!
//! A general-purpose jitter buffer delays every frame to smooth playback. A remote desktop wants
//! the opposite: show each frame the instant it is complete. So packets that arrive in order are
//! processed immediately, and only an actual gap makes the assembler wait — briefly, for the
//! retransmission the NACK machinery has already requested — before it gives up on the damaged
//! frame and asks for a keyframe.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytes::Bytes;
use rtc::rtp::codec::h264::H264Packet;
use rtc::rtp::packetizer::Depacketizer;

/// How long a gap may stay open waiting for a retransmission.
const REORDER_WAIT: Duration = Duration::from_millis(60);
/// Packets held behind a gap before the gap is declared lost regardless of time.
const MAX_HELD: usize = 512;
/// The largest access unit that is put together. A keyframe of a 4K screen at the highest
/// bitrate is well under a megabyte; nothing honest comes near this.
const MAX_UNIT_BYTES: usize = 8 * 1024 * 1024;

struct Held {
    timestamp: u32,
    marker: bool,
    payload: Bytes,
}

pub struct FrameAssembler {
    depacketizer: H264Packet,
    /// Extended sequence number of the next packet to process.
    next: Option<u64>,
    held: BTreeMap<u64, Held>,
    gap_since: Option<Instant>,
    /// The access unit being built, and the RTP timestamp that identifies it.
    current: Vec<u8>,
    current_timestamp: Option<u32>,
    /// Payload bytes taken for the unit being built. More than `current` holds while a
    /// fragmented NAL is under way: its pieces wait inside the depacketizer until the last.
    pending: usize,
    /// A frame with this timestamp lost data; its remaining packets are discarded.
    damaged_timestamp: Option<u32>,
    /// After a loss every frame is undecodable until the next keyframe.
    awaiting_keyframe: bool,
    /// Set when a loss was detected; the caller should ask the host for a keyframe.
    keyframe_wanted: bool,
    pub frames: u64,
    pub losses: u64,
}

impl Default for FrameAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameAssembler {
    pub fn new() -> Self {
        Self {
            depacketizer: H264Packet::default(),
            next: None,
            held: BTreeMap::new(),
            gap_since: None,
            current: Vec::new(),
            pending: 0,
            current_timestamp: None,
            damaged_timestamp: None,
            awaiting_keyframe: false,
            keyframe_wanted: false,
            frames: 0,
            losses: 0,
        }
    }

    /// True (once) after a loss; the caller should request a keyframe.
    pub fn take_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_wanted)
    }

    /// Feeds one RTP packet. Completed access units are appended to `out`.
    pub fn push(
        &mut self,
        sequence: u16,
        timestamp: u32,
        marker: bool,
        payload: Bytes,
        now: Instant,
        out: &mut Vec<Vec<u8>>,
    ) {
        let next = *self.next.get_or_insert(sequence as u64 + (1 << 16));
        // Unwrap the 16-bit sequence number relative to where we are.
        let delta = sequence.wrapping_sub(next as u16) as i16;
        let extended = next as i64 + delta as i64;
        if extended < next as i64 {
            return; // duplicate, or a retransmission that arrived after we gave up on it
        }
        self.held.entry(extended as u64).or_insert(Held { timestamp, marker, payload });
        self.drain(now, out);
    }

    /// Call periodically so a gap times out even when no further packets arrive.
    pub fn poll(&mut self, now: Instant, out: &mut Vec<Vec<u8>>) {
        self.drain(now, out);
    }

    fn drain(&mut self, now: Instant, out: &mut Vec<Vec<u8>>) {
        loop {
            let Some(next) = self.next else { return };
            if let Some(packet) = self.held.remove(&next) {
                self.next = Some(next + 1);
                self.gap_since = None;
                self.process(packet, out);
                continue;
            }
            let Some((&first_held, _)) = self.held.iter().next() else { return };
            // There is a gap between `next` and the oldest held packet.
            let since = *self.gap_since.get_or_insert(now);
            if now.duration_since(since) < REORDER_WAIT && self.held.len() < MAX_HELD {
                return;
            }
            self.lose(first_held);
        }
    }

    /// Gives up on everything before `resume_at`.
    fn lose(&mut self, resume_at: u64) {
        self.losses += 1;
        self.next = Some(resume_at);
        self.gap_since = None;
        // Whatever frame was in progress is incomplete, and so is the frame the next packet
        // belongs to unless that packet happens to start a new one — which we cannot know, so its
        // timestamp is treated as damaged if it matches the frame in progress.
        self.damaged_timestamp = self.current_timestamp;
        self.current.clear();
        self.depacketizer = H264Packet::default();
        self.awaiting_keyframe = true;
        self.keyframe_wanted = true;
    }

    fn process(&mut self, packet: Held, out: &mut Vec<Vec<u8>>) {
        if self.current_timestamp != Some(packet.timestamp) {
            if self.pending > 0 {
                // The previous frame never saw its marker packet: treat it as lost. Whatever
                // the depacketizer still holds of it goes too, pieces of a fragment that never
                // ended included.
                self.current.clear();
                self.depacketizer = H264Packet::default();
                self.pending = 0;
                self.awaiting_keyframe = true;
                self.keyframe_wanted = true;
                self.losses += 1;
            }
            self.current_timestamp = Some(packet.timestamp);
        }
        if self.damaged_timestamp == Some(packet.timestamp) {
            return;
        }
        self.damaged_timestamp = None;
        // Padding-only packets (bandwidth probes) occupy a sequence number but carry no video.
        if packet.payload.is_empty() {
            return;
        }

        // What arrives is counted, not what the depacketizer hands back: it hands back nothing
        // for the pieces of a fragmented NAL until the last one, and a sender that never sends
        // the last one would have them pile up inside it.
        self.pending += packet.payload.len();
        let piece = if self.pending > MAX_UNIT_BYTES {
            Err("access unit too large".to_string())
        } else if !well_formed(&packet.payload) {
            // The depacketizer reads the lengths inside an aggregation packet without checking
            // them against the packet, and a wrong one makes it panic.
            Err("malformed aggregation packet".to_string())
        } else {
            self.depacketizer.depacketize(&packet.payload).map_err(|e| e.to_string())
        };
        match piece {
            Ok(nal) => self.current.extend_from_slice(&nal),
            Err(e) => {
                log::debug!("undecodable RTP payload: {e}");
                self.damaged_timestamp = Some(packet.timestamp);
                self.current.clear();
                self.depacketizer = H264Packet::default();
                self.pending = 0;
                self.awaiting_keyframe = true;
                self.keyframe_wanted = true;
                self.losses += 1;
                return;
            }
        }

        if packet.marker {
            let unit = std::mem::take(&mut self.current);
            self.depacketizer = H264Packet::default();
            self.pending = 0;
            if unit.is_empty() {
                return;
            }
            if self.awaiting_keyframe {
                if !lampodesk_core::h264::has_sps(&unit) {
                    return;
                }
                self.awaiting_keyframe = false;
            }
            self.frames += 1;
            out.push(unit);
        }
    }
}

/// Whether an RTP payload that aggregates several NAL units (STAP-A) adds up: each unit is given
/// as a two-byte length and that many bytes, and together they are the whole payload. Any other
/// kind of payload passes.
fn well_formed(payload: &[u8]) -> bool {
    const STAP_A: u8 = 24;
    if payload.first().map(|header| header & 0x1f) != Some(STAP_A) {
        return true;
    }
    let mut rest = &payload[1..];
    while !rest.is_empty() {
        let Some((length, after)) = rest.split_first_chunk::<2>() else { return false };
        let length = u16::from_be_bytes(*length) as usize;
        if length > after.len() {
            return false;
        }
        rest = &after[length..];
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use lampodesk_core::h264::{nal_units, NAL_IDR, NAL_SLICE, NAL_SPS};

    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x33, 0xac];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x21];
    const P: &[u8] = &[0x41, 0x9a, 0x02, 0x05];

    struct Feed {
        assembler: FrameAssembler,
        out: Vec<Vec<u8>>,
        now: Instant,
    }

    impl Feed {
        fn new() -> Self {
            Self { assembler: FrameAssembler::new(), out: Vec::new(), now: Instant::now() }
        }

        fn push(&mut self, seq: u16, ts: u32, marker: bool, payload: &[u8]) {
            self.assembler.push(seq, ts, marker, Bytes::copy_from_slice(payload), self.now, &mut self.out);
        }

        fn advance(&mut self, by: Duration) {
            self.now += by;
            self.assembler.poll(self.now, &mut self.out);
        }

        fn kinds(&self) -> Vec<Vec<u8>> {
            self.out.iter().map(|u| nal_units(u).map(|n| n.kind()).collect()).collect()
        }
    }

    /// Splits a NAL into FU-A fragments of `chunk` payload bytes.
    fn fu_a(nal: &[u8], chunk: usize) -> Vec<Vec<u8>> {
        let (header, body) = (nal[0], &nal[1..]);
        let indicator = (header & 0xe0) | 28;
        let pieces: Vec<&[u8]> = body.chunks(chunk).collect();
        pieces
            .iter()
            .enumerate()
            .map(|(i, piece)| {
                let mut fu_header = header & 0x1f;
                if i == 0 {
                    fu_header |= 0x80;
                }
                if i == pieces.len() - 1 {
                    fu_header |= 0x40;
                }
                let mut packet = vec![indicator, fu_header];
                packet.extend_from_slice(piece);
                packet
            })
            .collect()
    }

    #[test]
    fn a_fragment_that_never_ends_does_not_grow_for_ever() {
        let mut f = Feed::new();
        // The first piece of a fragmented NAL, and then more of them with never a last one,
        // each under a new timestamp so that no frame ever looks unfinished.
        let piece = {
            let mut packet = vec![0x7c, 0x85];
            packet.extend_from_slice(&[0u8; 1200]);
            packet
        };
        for i in 0..20_000u32 {
            let mut packet = piece.clone();
            if i > 0 {
                packet[1] = 0x05; // a middle piece: neither the first nor the last
            }
            f.push(i as u16, 1000 + i * 3000, false, &packet);
            assert!(f.assembler.pending <= MAX_UNIT_BYTES, "after {i} packets");
        }
        assert!(f.out.is_empty());
        // A new timestamp drops what the old one left, so nothing of 24 MB is being kept.
        assert!(f.assembler.pending <= piece.len());

        // And within one timestamp the limit stops it.
        let mut f = Feed::new();
        for i in 0..8_000u32 {
            let mut packet = piece.clone();
            if i > 0 {
                packet[1] = 0x05;
            }
            f.push(i as u16, 1000, false, &packet);
            assert!(f.assembler.pending <= MAX_UNIT_BYTES);
        }
        assert!(f.assembler.losses > 0, "the unit was given up on");
    }

    #[test]
    fn an_aggregation_packet_whose_lengths_do_not_add_up_is_dropped_not_read() {
        assert!(well_formed(SPS) && well_formed(&[]) && well_formed(&[0x18]));
        assert!(well_formed(&[0x18, 0x00, 0x02, 0x41, 0x9a, 0x00, 0x01, 0x41]));
        // One byte left over, which is where the library reads past the end and panics.
        assert!(!well_formed(&[0x18, 0x00, 0x01, 0x41, 0x00]));
        // A length that reaches past the packet.
        assert!(!well_formed(&[0x18, 0x00, 0x09, 0x41]));

        let mut f = Feed::new();
        f.push(1, 1000, true, &[0x18, 0x00, 0x01, 0x41, 0x00]);
        assert!(f.out.is_empty());
        assert_eq!(f.assembler.losses, 1);
        // The stream carries on from the next keyframe.
        f.push(2, 4000, false, SPS);
        f.push(3, 4000, true, IDR);
        assert_eq!(f.out.len(), 1);
    }

    #[test]
    fn in_order_packets_produce_frames_immediately() {
        let mut f = Feed::new();
        f.push(10, 1000, false, SPS);
        f.push(11, 1000, true, IDR);
        assert_eq!(f.kinds(), vec![vec![NAL_SPS, NAL_IDR]]);
        f.push(12, 4000, true, P);
        assert_eq!(f.kinds().len(), 2);
        assert_eq!(f.kinds()[1], vec![NAL_SLICE]);
        assert!(!f.assembler.take_keyframe_request());
    }

    #[test]
    fn fragmented_nal_is_reassembled() {
        let big_idr: Vec<u8> = std::iter::once(0x65).chain((0..50u8).map(|b| b | 0x80)).collect();
        let mut f = Feed::new();
        f.push(1, 90, false, SPS);
        let fragments = fu_a(&big_idr, 16);
        assert!(fragments.len() > 2);
        for (i, fragment) in fragments.iter().enumerate() {
            f.push(2 + i as u16, 90, i == fragments.len() - 1, fragment);
        }
        assert_eq!(f.out.len(), 1);
        let idr = nal_units(&f.out[0]).find(|n| n.kind() == NAL_IDR).unwrap();
        assert_eq!(idr.data, &big_idr[..]);
    }

    #[test]
    fn reordered_packets_are_put_back_in_order() {
        let mut f = Feed::new();
        f.push(100, 1, false, SPS);
        f.push(102, 2, true, P); // arrives early
        assert!(f.out.is_empty());
        f.push(101, 1, true, IDR);
        assert_eq!(f.kinds(), vec![vec![NAL_SPS, NAL_IDR], vec![NAL_SLICE]]);
        assert_eq!(f.assembler.losses, 0);
    }

    #[test]
    fn retransmission_inside_the_wait_window_repairs_the_gap() {
        let mut f = Feed::new();
        f.push(1, 1, false, SPS);
        f.push(2, 1, true, IDR);
        f.push(4, 3, true, P); // 3 is missing
        f.advance(REORDER_WAIT / 2);
        assert_eq!(f.out.len(), 1);
        f.push(3, 2, true, P); // the retransmission
        assert_eq!(f.out.len(), 3);
        assert_eq!(f.assembler.losses, 0);
    }

    #[test]
    fn unrepaired_loss_skips_to_the_next_keyframe() {
        let mut f = Feed::new();
        f.push(1, 1, false, SPS);
        f.push(2, 1, true, IDR);
        f.push(4, 3, true, P); // 3 never arrives
        f.advance(REORDER_WAIT + Duration::from_millis(1));
        assert_eq!(f.out.len(), 1, "frames after a loss are not decodable");
        assert!(f.assembler.take_keyframe_request());
        assert!(!f.assembler.take_keyframe_request(), "the request is reported once");
        f.push(5, 4, true, P);
        assert_eq!(f.out.len(), 1);
        f.push(6, 5, false, SPS);
        f.push(7, 5, true, IDR);
        f.push(8, 6, true, P);
        assert_eq!(f.kinds()[1..], [vec![NAL_SPS, NAL_IDR], vec![NAL_SLICE]]);
        assert_eq!(f.assembler.losses, 1);
    }

    #[test]
    fn rest_of_a_damaged_frame_is_discarded() {
        let mut f = Feed::new();
        f.push(1, 1, false, SPS);
        f.push(2, 1, true, IDR);
        // Frame with timestamp 2 spans packets 3..=5; 4 is lost.
        f.push(3, 2, false, P);
        f.push(5, 2, true, P);
        f.advance(REORDER_WAIT + Duration::from_millis(1));
        assert_eq!(f.out.len(), 1);
        // The tail of the damaged frame must not have been emitted as a frame of its own.
        f.push(6, 3, false, SPS);
        f.push(7, 3, true, IDR);
        assert_eq!(f.out.len(), 2);
    }

    #[test]
    fn sequence_numbers_wrap() {
        let mut f = Feed::new();
        f.push(65534, 1, false, SPS);
        f.push(65535, 1, true, IDR);
        f.push(0, 2, true, P);
        f.push(1, 3, true, P);
        assert_eq!(f.out.len(), 3);
        assert_eq!(f.assembler.losses, 0);
    }

    #[test]
    fn duplicates_are_ignored() {
        let mut f = Feed::new();
        f.push(1, 1, false, SPS);
        f.push(2, 1, true, IDR);
        f.push(2, 1, true, IDR);
        f.push(1, 1, false, SPS);
        f.push(3, 2, true, P);
        assert_eq!(f.out.len(), 2);
    }
}
