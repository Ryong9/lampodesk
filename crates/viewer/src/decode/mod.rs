//! H.264 decoding.
//!
//! Each platform has a preferred decoder (Media Foundation on Windows, VideoToolbox on macOS) and
//! every platform can fall back to the portable software decoder. All of them hand back NV12 in
//! system memory, which is what the renderer uploads.

#[cfg(windows)]
mod mf;
#[cfg(feature = "software-decoder")]
mod software;
#[cfg(target_os = "macos")]
mod videotoolbox;

use anyhow::Result;

/// A decoded picture: NV12, rows tightly packed (stride equals width), BT.709 studio range.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// `width * height` bytes.
    pub y: Vec<u8>,
    /// Interleaved Cb/Cr, `width * height / 2` bytes.
    pub uv: Vec<u8>,
    /// The timestamp that was passed to [`VideoDecoder::decode`] with this picture's data.
    pub timestamp_us: u64,
}

pub trait VideoDecoder {
    fn name(&self) -> &'static str;

    /// Whether this is the portable software decoder, the one there is nothing to fall back
    /// from.
    fn is_software(&self) -> bool {
        false
    }

    /// Decodes one access unit (Annex B). Finished pictures are appended to `out`; with a
    /// low-latency stream that is exactly one per call, but a decoder is free to deliver none (it
    /// is still waiting for a keyframe) or several.
    fn decode(&mut self, access_unit: &[u8], timestamp_us: u64, out: &mut Vec<Frame>) -> Result<()>;
}

/// Creates the best available decoder. Decoders hold thread-affine platform objects, so call this
/// on the thread that will do the decoding.
pub fn create_decoder(force_software: bool) -> Result<Box<dyn VideoDecoder>> {
    let mut errors: Vec<String> = Vec::new();

    if !force_software {
        #[cfg(windows)]
        match mf::MfDecoder::new() {
            Ok(d) => return Ok(Box::new(d)),
            Err(e) => errors.push(format!("Media Foundation: {e:#}")),
        }
        #[cfg(target_os = "macos")]
        match videotoolbox::VtDecoder::new() {
            Ok(d) => return Ok(Box::new(d)),
            Err(e) => errors.push(format!("VideoToolbox: {e:#}")),
        }
    }

    #[cfg(feature = "software-decoder")]
    match software::SoftwareDecoder::new() {
        Ok(d) => {
            if !errors.is_empty() {
                log::warn!("platform decoder unavailable ({}); using the software decoder", errors.join("; "));
            }
            return Ok(Box::new(d));
        }
        Err(e) => errors.push(format!("OpenH264: {e:#}")),
    }

    anyhow::bail!("no H.264 decoder available: {}", errors.join("; "))
}

/// Copies a plane with a larger stride into a tightly packed buffer.
pub(crate) fn pack_rows(src: &[u8], stride: usize, row_bytes: usize, rows: usize, dst: &mut Vec<u8>) {
    dst.reserve(row_bytes * rows);
    if stride == row_bytes {
        dst.extend_from_slice(&src[..row_bytes * rows]);
        return;
    }
    for row in 0..rows {
        let start = row * stride;
        dst.extend_from_slice(&src[start..start + row_bytes]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_rows_drops_stride_padding() {
        let src = [1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0];
        let mut dst = Vec::new();
        pack_rows(&src, 4, 3, 3, &mut dst);
        assert_eq!(dst, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]);
        let mut same = Vec::new();
        pack_rows(&src, 4, 4, 2, &mut same);
        assert_eq!(same, src[..8]);
    }
}
