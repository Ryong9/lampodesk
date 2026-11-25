//! BGRA → NV12 on the GPU, using the Direct3D 11 video processor.
//!
//! Hardware H.264 encoders take NV12. Doing the conversion with the video processor keeps the
//! frame in GPU memory the whole way from the compositor to the encoder.

use std::mem::ManuallyDrop;

use anyhow::{anyhow, Context, Result};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_TEX2D_VPIV,
    D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};

use super::d3d::Device;

/// How many NV12 textures rotate through the encoder. The encoder reads its input asynchronously,
/// so a texture must not be overwritten while a frame using it may still be in flight. The
/// pipeline feeds one frame at a time, which makes a small ring ample.
const POOL_SIZE: usize = 6;

/// `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` is a C bitfield:
/// bit 0 Usage, bit 1 RGB_Range, bit 2 YCbCr_Matrix, bit 3 YCbCr_xvYCC, bits 4-5 Nominal_Range.
const COLOR_SPACE_RGB_FULL: u32 = 0;
/// BT.709 matrix (bit 2), studio range 16-235 (Nominal_Range = 1).
const COLOR_SPACE_BT709_LIMITED: u32 = (1 << 2) | (1 << 4);

struct Target {
    texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorOutputView,
}

pub struct Converter {
    video_context: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    input_view: ID3D11VideoProcessorInputView,
    pool: Vec<Target>,
    next: usize,
}

impl Converter {
    /// `source` is the BGRA texture every conversion reads from. Output is `width` x `height`,
    /// which must both be even (NV12 subsamples chroma 2x2).
    pub fn new(
        device: &Device,
        source: &ID3D11Texture2D,
        src_width: u32,
        src_height: u32,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        let video_device: ID3D11VideoDevice = device.device.cast().context("ID3D11VideoDevice")?;
        let video_context: ID3D11VideoContext = device.context.cast().context("ID3D11VideoContext")?;

        let rate = DXGI_RATIONAL { Numerator: fps, Denominator: 1 };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: src_width,
            InputHeight: src_height,
            OutputFrameRate: rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator: ID3D11VideoProcessorEnumerator =
            unsafe { video_device.CreateVideoProcessorEnumerator(&content) }
                .context("CreateVideoProcessorEnumerator")?;
        let processor =
            unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }.context("CreateVideoProcessor")?;

        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut input_view = None;
        unsafe {
            video_device.CreateVideoProcessorInputView(source, &enumerator, &input_desc, Some(&mut input_view))
        }
        .context("CreateVideoProcessorInputView")?;
        let input_view = input_view.ok_or_else(|| anyhow!("no video processor input view"))?;

        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut pool = Vec::with_capacity(POOL_SIZE);
        for _ in 0..POOL_SIZE {
            let mut texture = None;
            unsafe { device.device.CreateTexture2D(&tex_desc, None, Some(&mut texture)) }
                .context("creating an NV12 texture")?;
            let texture = texture.ok_or_else(|| anyhow!("CreateTexture2D returned nothing"))?;
            let mut view = None;
            unsafe {
                video_device.CreateVideoProcessorOutputView(&texture, &enumerator, &output_desc, Some(&mut view))
            }
            .context("CreateVideoProcessorOutputView")?;
            pool.push(Target { texture, view: view.ok_or_else(|| anyhow!("no video processor output view"))? });
        }

        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            // Desktop pixels are full-range sRGB; the encoder is told BT.709 studio range, and the
            // viewer converts back with the same matrix.
            video_context.VideoProcessorSetStreamColorSpace(
                &processor,
                0,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: COLOR_SPACE_RGB_FULL },
            );
            video_context.VideoProcessorSetOutputColorSpace(
                &processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: COLOR_SPACE_BT709_LIMITED },
            );
            // No driver "enhancements" (denoise, sharpening, dynamic contrast) on desktop content.
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
        }

        Ok(Self { video_context, processor, input_view, pool, next: 0 })
    }

    /// Converts the current contents of the source texture and returns the NV12 texture holding
    /// the result. The texture stays untouched for the next `POOL_SIZE - 1` conversions.
    pub fn convert(&mut self) -> Result<ID3D11Texture2D> {
        let target = &self.pool[self.next];
        self.next = (self.next + 1) % self.pool.len();

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
            ..Default::default()
        };
        let result = unsafe {
            self.video_context.VideoProcessorBlt(&self.processor, &target.view, 0, std::slice::from_ref(&stream))
        };
        // The stream struct holds a COM reference that `ManuallyDrop` would otherwise leak.
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        result.context("VideoProcessorBlt")?;
        Ok(target.texture.clone())
    }
}
