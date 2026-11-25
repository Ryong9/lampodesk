//! Minimal H.264 Annex B helpers: splitting an access unit into NAL units, classifying them, and
//! carrying a capture timestamp inside the bitstream.
//!
//! The timestamp travels as a `user_data_unregistered` SEI message, which every decoder is
//! required to ignore if it does not recognise the UUID. That keeps the latency measurement
//! glued to the exact frame it describes without a side channel that could drift out of step.

pub const NAL_SLICE: u8 = 1;
pub const NAL_IDR: u8 = 5;
pub const NAL_SEI: u8 = 6;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;
pub const NAL_AUD: u8 = 9;

const SEI_USER_DATA_UNREGISTERED: u8 = 5;
/// Identifies lampodesk's timing SEI. Random, fixed forever.
const TIMING_UUID: [u8; 16] = [
    0x66, 0x61, 0x72, 0x6c, 0x69, 0x6e, 0x6b, 0x2d, 0x74, 0x69, 0x6d, 0x69, 0x6e, 0x67, 0x9c, 0x41,
];

/// One NAL unit inside an Annex B buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nal<'a> {
    /// Offset of the start code that introduces this NAL.
    pub start: usize,
    /// The NAL itself: header byte followed by the (still escaped) payload, no start code.
    pub data: &'a [u8],
}

impl Nal<'_> {
    pub fn kind(&self) -> u8 {
        self.data.first().map(|b| b & 0x1f).unwrap_or(0)
    }
}

/// Finds the next `00 00 01` at or after `from`. Returns (offset of the start code, its length);
/// a preceding zero byte is counted as part of the start code (the 4-byte form).
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            return Some(if i > from && data[i - 1] == 0 { (i - 1, 4) } else { (i, 3) });
        }
        i += 1;
    }
    None
}

pub struct NalIter<'a> {
    data: &'a [u8],
    next: Option<(usize, usize)>,
}

/// Iterates over the NAL units of an Annex B buffer.
pub fn nal_units(data: &[u8]) -> NalIter<'_> {
    NalIter { data, next: find_start_code(data, 0) }
}

impl<'a> Iterator for NalIter<'a> {
    type Item = Nal<'a>;

    fn next(&mut self) -> Option<Nal<'a>> {
        let (start, sc_len) = self.next?;
        let body = start + sc_len;
        self.next = find_start_code(self.data, body);
        let mut end = self.next.map(|(s, _)| s).unwrap_or(self.data.len());
        // trailing_zero_8bits belong to no NAL.
        while end > body && self.data[end - 1] == 0 {
            end -= 1;
        }
        Some(Nal { start, data: &self.data[body..end] })
    }
}

/// True if the access unit contains an IDR slice.
pub fn is_keyframe(au: &[u8]) -> bool {
    nal_units(au).any(|n| n.kind() == NAL_IDR)
}

/// True if the access unit carries its own SPS (and so can start a stream).
pub fn has_sps(au: &[u8]) -> bool {
    nal_units(au).any(|n| n.kind() == NAL_SPS)
}

/// Inserts emulation prevention bytes so the payload can never contain a start code.
fn escape_rbsp(rbsp: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
}

fn unescape_rbsp(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &b in data {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// Builds a complete SEI NAL (with start code) carrying `capture_us`.
pub fn build_timing_sei(capture_us: u64) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(27);
    rbsp.push(SEI_USER_DATA_UNREGISTERED);
    rbsp.push(24); // payload size: uuid + timestamp
    rbsp.extend_from_slice(&TIMING_UUID);
    rbsp.extend_from_slice(&capture_us.to_be_bytes());
    rbsp.push(0x80); // rbsp_trailing_bits

    let mut nal = Vec::with_capacity(rbsp.len() + 8);
    nal.extend_from_slice(&[0, 0, 0, 1, NAL_SEI]);
    escape_rbsp(&rbsp, &mut nal);
    nal
}

/// Returns a copy of `au` with a timing SEI placed where the standard wants it: after any access
/// unit delimiter and parameter sets, before the first slice.
pub fn insert_timing_sei(au: &[u8], capture_us: u64) -> Vec<u8> {
    let at = nal_units(au)
        .find(|n| !matches!(n.kind(), NAL_AUD | NAL_SPS | NAL_PPS))
        .map(|n| n.start)
        .unwrap_or(au.len());
    let sei = build_timing_sei(capture_us);
    let mut out = Vec::with_capacity(au.len() + sei.len());
    out.extend_from_slice(&au[..at]);
    out.extend_from_slice(&sei);
    out.extend_from_slice(&au[at..]);
    out
}

/// Extracts the capture timestamp written by [`insert_timing_sei`], if present.
pub fn parse_timing_sei(au: &[u8]) -> Option<u64> {
    for nal in nal_units(au) {
        match nal.kind() {
            NAL_SEI => {
                let rbsp = unescape_rbsp(&nal.data[1..]);
                if rbsp.len() >= 26
                    && rbsp[0] == SEI_USER_DATA_UNREGISTERED
                    && rbsp[1] == 24
                    && rbsp[2..18] == TIMING_UUID
                {
                    return Some(u64::from_be_bytes(rbsp[18..26].try_into().ok()?));
                }
            }
            // The SEI precedes the slices; no point scanning megabytes of picture data.
            NAL_SLICE | NAL_IDR => return None,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_au() -> Vec<u8> {
        let mut au = Vec::new();
        au.extend_from_slice(&[0, 0, 0, 1, 0x09, 0xf0]); // AUD
        au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x33]); // SPS
        au.extend_from_slice(&[0, 0, 1, 0x68, 0xee, 0x3c, 0x80]); // PPS, 3-byte start code
        au.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x10]); // IDR slice
        au
    }

    #[test]
    fn splits_mixed_start_codes() {
        let au = sample_au();
        let kinds: Vec<u8> = nal_units(&au).map(|n| n.kind()).collect();
        assert_eq!(kinds, vec![NAL_AUD, NAL_SPS, NAL_PPS, NAL_IDR]);
        let pps = nal_units(&au).nth(2).unwrap();
        assert_eq!(pps.data, &[0x68, 0xee, 0x3c, 0x80]);
        assert!(is_keyframe(&au) && has_sps(&au));
    }

    #[test]
    fn empty_and_garbage_input() {
        assert_eq!(nal_units(&[]).count(), 0);
        assert_eq!(nal_units(&[1, 2, 3, 4]).count(), 0);
        assert!(!is_keyframe(&[0, 0, 1]));
    }

    #[test]
    fn timing_sei_roundtrips_for_awkward_timestamps() {
        // Values chosen to force emulation prevention inside the timestamp bytes.
        for ts in [0u64, 1, 0x0000_0000_0000_0300, 0x0000_0100_0002_0000, 1_780_000_000_123_456, u64::MAX] {
            let au = insert_timing_sei(&sample_au(), ts);
            assert_eq!(parse_timing_sei(&au), Some(ts), "ts={ts:#x}");
            // The SEI must not have disturbed the other NALs or introduced a bogus one.
            let kinds: Vec<u8> = nal_units(&au).map(|n| n.kind()).collect();
            assert_eq!(kinds, vec![NAL_AUD, NAL_SPS, NAL_PPS, NAL_SEI, NAL_IDR], "ts={ts:#x}");
        }
    }

    #[test]
    fn sei_goes_first_when_there_are_no_parameter_sets() {
        let slice = [0, 0, 0, 1, 0x41, 0x9a, 0x02];
        let au = insert_timing_sei(&slice, 42);
        let kinds: Vec<u8> = nal_units(&au).map(|n| n.kind()).collect();
        assert_eq!(kinds, vec![NAL_SEI, NAL_SLICE]);
        assert_eq!(parse_timing_sei(&au), Some(42));
        assert_eq!(parse_timing_sei(&slice), None);
    }
}
