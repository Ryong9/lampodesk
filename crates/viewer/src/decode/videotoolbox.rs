//! Adapter from the VideoToolbox decoder crate to the viewer's decoder interface.

use anyhow::Result;

use super::{Frame, VideoDecoder};

pub struct VtDecoder {
    inner: lampodesk_vt::Decoder,
}

impl VtDecoder {
    pub fn new() -> Result<Self> {
        // The session is created lazily from the first keyframe's parameter sets, so there is
        // nothing that can fail here; a machine without a usable decoder fails on first decode,
        // which makes the pipeline recreate the decoder.
        Ok(Self { inner: lampodesk_vt::Decoder::new() })
    }
}

impl VideoDecoder for VtDecoder {
    fn name(&self) -> &'static str {
        "VideoToolbox H.264"
    }

    fn decode(&mut self, access_unit: &[u8], timestamp_us: u64, out: &mut Vec<Frame>) -> Result<()> {
        for picture in self.inner.decode(access_unit, timestamp_us)? {
            out.push(Frame {
                width: picture.width,
                height: picture.height,
                y: picture.y,
                uv: picture.uv,
                timestamp_us: picture.timestamp_us,
            });
        }
        Ok(())
    }
}
