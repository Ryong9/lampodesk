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
pub(crate) const REORDER_WAIT: Duration = Duration::from_millis(150);
/// Packets held behind a gap before the gap is declared lost regardless of time.
const MAX_HELD: usize = lampodesk_core::peer::SRTP_WINDOW;
/// The largest access unit that is put together. A keyframe of a 4K screen at the highest
/// bitrate is well under a megabyte; nothing honest comes near this.
const MAX_UNIT_BYTES: usize = 8 * 1024 * 1024;

struct Held {
    arrived: Instant,
    timestamp: u32,
    marker: bool,
    payload: Bytes,
}

/// A completed picture, including packets which arrived out of sequence.
pub struct Picture {
    pub data: Vec<u8>,
    pub first: Instant,
    pub last: Instant,
    pub key: bool,
    pub loss_count: u64,
}

/// Deltas since the previous handoff to the diagnostics reporter. Sequence
/// numbers alone cannot distinguish a successful retransmission from reordering.
#[derive(Default)]
pub struct RtpStats {
    pub missing: u64,
    pub filled: u64,
    pub late_or_duplicate: u64,
    pub skipped: u64,
    pub timeouts: u64,
    pub overflows: u64,
    pub discarded: u64,
    pub suppressed: u64,
    pub wait: Duration,
    pub first_gap: Option<Instant>,
    pub first_loss: Option<Instant>,
    pub lost_gap_since: Option<Instant>,
}

pub struct FrameAssembler {
    highest: Option<u64>,
    arrivals: Option<(Instant, Instant)>,
    pub stats: RtpStats,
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
            highest: None,
            arrivals: None,
            stats: RtpStats::default(),
            next: None,
            held: BTreeMap::new(),
            gap_since: None,
            current: Vec::new(),
            pending: 0,
            current_timestamp: None,
            damaged_timestamp: None,
            awaiting_keyframe: false,
            frames: 0,
            losses: 0,
        }
    }

    /// Stays set until a complete recovery picture is available, even if no more packets arrive.
    pub fn awaiting_keyframe(&self) -> bool {
        self.awaiting_keyframe
    }

    /// Feeds one RTP packet. Completed access units are appended to `out`.
    pub fn push(
        &mut self,
        sequence: u16,
        timestamp: u32,
        marker: bool,
        payload: Bytes,
        now: Instant,
        out: &mut Vec<Picture>,
    ) {
        let next = *self.next.get_or_insert(sequence as u64 + (1 << 16));
        // Unwrap the 16-bit sequence number relative to where we are.
        let delta = sequence.wrapping_sub(next as u16) as i16;
        let extended = next as i64 + delta as i64;
        if extended < next as i64 {
            self.stats.late_or_duplicate += 1;
            return;
        }
        let seq = extended as u64;
        match self.held.entry(seq) {
            std::collections::btree_map::Entry::Occupied(_) => self.stats.late_or_duplicate += 1,
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(Held { arrived: now, timestamp, marker, payload });
                if let Some(high) = self.highest {
                    if seq < high {
                        self.stats.filled += 1;
                    } else if seq > high + 1 {
                        self.stats.missing += seq - high - 1;
                        self.stats.first_gap.get_or_insert(now);
                    }
                }
                self.highest = Some(seq.max(self.highest.unwrap_or(seq)));
            }
        }
        self.drain(now, out);
    }

    /// Call periodically so a gap times out even when no further packets arrive.
    pub fn poll(&mut self, now: Instant, out: &mut Vec<Picture>) {
        self.drain(now, out);
    }

    fn drain(&mut self, now: Instant, out: &mut Vec<Picture>) {
        loop {
            let Some(next) = self.next else { return };
            if let Some(packet) = self.held.remove(&next) {
                self.next = Some(next + 1);
                if let Some(since) = self.gap_since.take() {
                    self.stats.wait = self.stats.wait.max(now.duration_since(since));
                }
                self.process(packet, now, out);
                continue;
            }
            let Some((&first_held, _)) = self.held.iter().next() else { return };
            // All held packets are beyond this gap. The earliest arrival already proved it
            // existed, even if other gaps blocked us first. Cache until 'next' advances.
            let since = *self.gap_since.get_or_insert_with(|| {
                self.held.values().map(|packet| packet.arrived).min().unwrap()
            });
            if now.duration_since(since) < REORDER_WAIT && self.held.len() < MAX_HELD {
                return;
            }
            if self.stats.first_loss.is_none() {
                self.stats.lost_gap_since = Some(since);
            }
            self.stats.skipped += first_held - next;
            self.stats.wait = self.stats.wait.max(now.duration_since(since));
            if now.duration_since(since) >= REORDER_WAIT {
                self.stats.timeouts += 1;
            } else {
                self.stats.overflows += 1;
            }
            self.next = Some(first_held);
            self.gap_since = None;
            self.discard_picture(now);
        }
    }

    /// Drop the partial picture, including the byte count used to detect a missing marker.
    /// Otherwise the next timestamp would report the same loss a second time.
    fn discard_picture(&mut self, now: Instant) {
        self.stats.first_loss.get_or_insert(now);
        self.stats.discarded += 1;
        self.arrivals = None;
        self.losses += 1;
        self.damaged_timestamp = self.current_timestamp;
        self.current.clear();
        self.pending = 0;
        self.depacketizer = H264Packet::default();
        self.awaiting_keyframe = true;
    }

    fn process(&mut self, packet: Held, now: Instant, out: &mut Vec<Picture>) {
        if self.current_timestamp != Some(packet.timestamp) {
            if self.pending > 0 {
                // The previous frame never saw its marker packet: treat it as lost. Whatever
                // the depacketizer still holds of it goes too, pieces of a fragment that never
                // ended included.
                self.discard_picture(now);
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
        let (first, last) = self.arrivals.get_or_insert((packet.arrived, packet.arrived));
        *first = (*first).min(packet.arrived);
        *last = (*last).max(packet.arrived);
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
                self.discard_picture(now);
                return;
            }
        }

        if packet.marker {
            let (first, last) = self.arrivals.take().unwrap();
            let unit = std::mem::take(&mut self.current);
            self.depacketizer = H264Packet::default();
            self.pending = 0;
            if unit.is_empty() {
                return;
            }
            if self.awaiting_keyframe {
                if !recovery_picture(&unit) {
                    self.stats.suppressed += 1;
                    return;
                }
                self.awaiting_keyframe = false;
            }
            self.frames += 1;
            let key = lampodesk_core::h264::is_keyframe(&unit);
            out.push(Picture { data: unit, first, last, key, loss_count: self.losses });
        }
    }
}

/// The host repeats the parameter sets with each independently decodable picture.
pub fn recovery_picture(unit: &[u8]) -> bool {
    lampodesk_core::h264::has_sps(unit) && lampodesk_core::h264::is_keyframe(unit)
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
        out: Vec<Picture>,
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
            self.out.iter().map(|u| nal_units(&u.data).map(|n| n.kind()).collect()).collect()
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
        assert!(!f.assembler.awaiting_keyframe());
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
        let idr = nal_units(&f.out[0].data).find(|n| n.kind() == NAL_IDR).unwrap();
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
    fn retransmission_after_a_full_nack_cycle_still_repairs_the_gap() {
        let mut f = Feed::new();
        f.push(1, 1, false, SPS);
        f.push(2, 1, true, IDR);
        f.push(4, 3, true, P);
        // A 100 ms NACK cycle followed by a 20 ms round trip.
        f.advance(Duration::from_millis(120));
        f.push(3, 2, true, P);
        assert_eq!(f.kinds(), [vec![NAL_SPS, NAL_IDR], vec![NAL_SLICE], vec![NAL_SLICE]]);
        assert!(!f.assembler.awaiting_keyframe());
    }

    #[test]
    fn gaps_share_time_already_spent_waiting_for_retransmissions() {
        let mut f = Feed::new();
        f.push(1, 1, false, SPS);
        f.push(2, 1, true, IDR);
        for n in 0..19 {
            f.push(4 + 2 * n, u32::from(n) + 2, true, P);
        }
        f.advance(Duration::from_millis(50));
        f.push(41, 100, false, SPS);
        f.push(42, 100, true, IDR);
        f.advance(REORDER_WAIT - Duration::from_millis(50));
        assert_eq!(f.assembler.losses, 19);
        assert_eq!(f.kinds(), [vec![NAL_SPS, NAL_IDR], vec![NAL_SPS, NAL_IDR]]);
        assert!(!f.assembler.awaiting_keyframe(), "the queued keyframe already repaired the loss");
    }

    #[test]
    fn a_later_gap_still_gets_its_own_retransmission_window() {
        let mut f = Feed::new();
        f.push(1, 1, false, SPS);
        f.push(2, 1, true, IDR);
        f.push(4, 3, true, P);
        f.advance(REORDER_WAIT / 2);
        f.push(6, 4, true, IDR);
        f.advance(REORDER_WAIT / 2);
        assert_eq!(f.assembler.losses, 1);
        assert!(f.assembler.awaiting_keyframe());
        f.push(5, 4, false, SPS);
        assert_eq!(f.out.len(), 2);
        assert!(!f.assembler.awaiting_keyframe());
    }

    #[test]
    fn a_reordered_packet_does_not_reset_an_older_gaps_deadline() {
        let mut f = Feed::new();
        f.push(1, 1, false, SPS);
        f.push(2, 1, true, IDR);
        f.push(7, 5, false, SPS);
        f.push(8, 5, true, IDR);
        f.advance(REORDER_WAIT / 2);
        f.push(4, 3, true, P);
        f.push(6, 4, true, P);
        f.advance(REORDER_WAIT / 2);
        assert_eq!(f.assembler.losses, 2);
        assert_eq!(f.out.len(), 2);
    }

    #[test]
    fn unrepaired_loss_skips_to_the_next_keyframe() {
        let mut f = Feed::new();
        f.push(1, 1, false, SPS);
        f.push(2, 1, true, IDR);
        f.push(4, 3, true, P); // 3 never arrives
        f.advance(REORDER_WAIT + Duration::from_millis(1));
        assert_eq!(f.out.len(), 1, "frames after a loss are not decodable");
        assert!(f.assembler.awaiting_keyframe());
        f.push(5, 4, true, P);
        f.advance(Duration::from_secs(3));
        assert!(f.assembler.awaiting_keyframe());
        assert_eq!(f.out.len(), 1);
        f.push(6, 5, false, SPS);
        f.push(7, 5, true, IDR);
        f.push(8, 6, true, P);
        assert_eq!(f.kinds()[1..], [vec![NAL_SPS, NAL_IDR], vec![NAL_SLICE]]);
        assert_eq!(f.assembler.losses, 1);
        assert!(!f.assembler.awaiting_keyframe());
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
        assert_eq!(f.assembler.losses, 1, "the lost fragment already accounted for the missing marker");
    }

    #[test]
    fn parameter_sets_without_a_picture_do_not_finish_recovery() {
        let mut f = Feed::new();
        f.push(1, 1, false, SPS);
        f.push(2, 1, true, IDR);
        f.push(4, 3, true, SPS);
        f.advance(REORDER_WAIT);
        assert!(f.assembler.awaiting_keyframe());
        assert_eq!(f.out.len(), 1);
        f.push(5, 4, false, SPS);
        f.push(6, 4, true, IDR);
        assert!(!f.assembler.awaiting_keyframe());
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

    #[test]
    fn late_arrival_fills_one_hole_across_sequence_wrap() {
        let mut f = Feed::new();
        let start = f.now;
        f.push(65534, 1, false, SPS);
        f.push(0, 1, true, IDR);
        f.push(0, 1, true, IDR); // duplicate in the held set
        f.advance(Duration::from_millis(90));
        f.push(65535, 1, false, SPS);
        f.push(65535, 1, false, SPS); // duplicate after delivery
        let stats = &f.assembler.stats;
        assert_eq!((stats.missing, stats.filled, stats.skipped), (1, 1, 0));
        assert_eq!(stats.late_or_duplicate, 2);
        assert_eq!(stats.wait, Duration::from_millis(90));
        assert_eq!(f.out[0].first, start);
        assert_eq!(f.out[0].last, f.now);
        assert!(f.out[0].key);
    }

    #[test]
    fn timeout_and_full_reorder_buffer_have_distinct_causes() {
        let mut f = Feed::new();
        f.push(1, 1, true, P);
        f.push(4, 3, true, P);
        f.advance(REORDER_WAIT - Duration::from_millis(1));
        assert_eq!(f.assembler.stats.discarded, 0);
        f.advance(Duration::from_millis(1));
        f.push(3, 2, true, P);
        let d = &f.assembler.stats;
        assert_eq!((d.missing, d.filled, d.skipped, d.late_or_duplicate), (2, 0, 2, 1));
        assert_eq!((d.timeouts, d.overflows, d.suppressed), (1, 0, 1));
        assert_eq!(d.first_loss.unwrap() - d.lost_gap_since.unwrap(), REORDER_WAIT);

        let mut f = Feed::new();
        f.push(1, 1, true, P);
        for i in 0..MAX_HELD {
            f.push(3 + i as u16, 3 + i as u32, true, P);
        }
        let d = &f.assembler.stats;
        assert_eq!((d.timeouts, d.overflows, d.skipped), (0, 1, 1));
    }
}
