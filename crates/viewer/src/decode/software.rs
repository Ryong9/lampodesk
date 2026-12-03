//! Portable software decoding with OpenH264. Slower than a hardware decoder and CPU-bound, but
//! it works everywhere, which makes it the safety net on every platform.

use anyhow::{anyhow, Result};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

use super::{pack_rows, Frame, VideoDecoder};

pub struct SoftwareDecoder {
    decoder: Decoder,
}

impl SoftwareDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self { decoder: Decoder::new().map_err(|e| anyhow!("creating the OpenH264 decoder: {e}"))? })
    }
}

impl VideoDecoder for SoftwareDecoder {
    fn name(&self) -> &'static str {
        "OpenH264 (software)"
    }

    fn is_software(&self) -> bool {
        true
    }

    fn decode(&mut self, access_unit: &[u8], timestamp_us: u64, out: &mut Vec<Frame>) -> Result<()> {
        // Until the first keyframe arrives the decoder reports errors for every slice; that is
        // expected and not worth tearing the session down for.
        let yuv = match self.decoder.decode(access_unit) {
            Ok(Some(yuv)) => yuv,
            Ok(None) => return Ok(()),
            Err(e) => {
                log::debug!("OpenH264: {e}");
                return Ok(());
            }
        };

        let (width, height) = yuv.dimensions();
        let (y_stride, u_stride, v_stride) = yuv.strides();
        let (cw, ch) = (width / 2, height / 2);

        let mut y = Vec::new();
        pack_rows(yuv.y(), y_stride, width, height, &mut y);

        // I420 → NV12: interleave the two chroma planes.
        let (u, v) = (yuv.u(), yuv.v());
        let mut uv = Vec::with_capacity(cw * ch * 2);
        for row in 0..ch {
            let u_row = &u[row * u_stride..][..cw];
            let v_row = &v[row * v_stride..][..cw];
            for (a, b) in u_row.iter().zip(v_row) {
                uv.push(*a);
                uv.push(*b);
            }
        }

        out.push(Frame { width: (cw * 2) as u32, height: (ch * 2) as u32, y, uv, timestamp_us });
        Ok(())
    }
}
