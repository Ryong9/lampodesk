//! Every display in one picture.
//!
//! Desktop Duplication gives one display to a duplication, so there is one for each. The video
//! processor scales the newest image of each into its place in a picture of the whole desk, on
//! the GPU, and that picture goes to the converter and the encoder as one display's image does.
//!
//! All of it is on one device, so the displays have to be driven by one adapter: an image does
//! not pass from one adapter's device to another's without going through system memory.

use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC};

use super::capture::{AcquireError, Acquired, Capturer};
use super::d3d::{Device, Display};
use crate::video::displays::{Mosaic, Tile};
use crate::video::{CursorImage, DisplayRect};

/// A display that gives no image is waited for this long before the others are shown without
/// it. A duplication gives the screen as it is with its first frame, so this is only for one
/// that is asleep or going away.
const PATIENCE: Duration = Duration::from_secs(1);
/// How often the displays are asked for again. A duplication is lost when its own display
/// changes its mode; a display that came, or one that was only moved, is seen here.
const LAYOUT_CHECK: Duration = Duration::from_secs(1);

/// `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` with every bit clear: RGB, 0 to 255. The same on the way
/// in and out, so the processor only scales.
const COLOR_SPACE_RGB_FULL: u32 = 0;

/// Whether one device reaches every display: they are all driven by the same adapter.
pub fn on_one_adapter(displays: &[Display]) -> bool {
    displays.windows(2).all(|pair| pair[0].adapter_id == pair[1].adapter_id)
}

/// Scales one display's image into its place in the picture.
struct Place {
    processor: ID3D11VideoProcessor,
    input: ID3D11VideoProcessorInputView,
    output: ID3D11VideoProcessorOutputView,
}

impl Place {
    fn new(
        video_device: &ID3D11VideoDevice,
        video_context: &ID3D11VideoContext,
        source: &ID3D11Texture2D,
        (source_width, source_height): (u32, u32),
        picture: &ID3D11Texture2D,
        tile: Tile,
        fps: u32,
    ) -> Result<Self> {
        let rate = DXGI_RATIONAL { Numerator: fps.max(1), Denominator: 1 };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: source_width,
            InputHeight: source_height,
            OutputFrameRate: rate,
            OutputWidth: tile.width,
            OutputHeight: tile.height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator: ID3D11VideoProcessorEnumerator =
            unsafe { video_device.CreateVideoProcessorEnumerator(&content) }.context("CreateVideoProcessorEnumerator")?;
        let processor =
            unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }.context("CreateVideoProcessor")?;

        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
        };
        let mut input = None;
        unsafe { video_device.CreateVideoProcessorInputView(source, &enumerator, &input_desc, Some(&mut input)) }
            .context("CreateVideoProcessorInputView")?;
        let input = input.ok_or_else(|| anyhow!("no video processor input view"))?;

        let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut output = None;
        unsafe { video_device.CreateVideoProcessorOutputView(picture, &enumerator, &output_desc, Some(&mut output)) }
            .context("CreateVideoProcessorOutputView")?;
        let output = output.ok_or_else(|| anyhow!("no video processor output view"))?;

        let whole = RECT { left: 0, top: 0, right: source_width as i32, bottom: source_height as i32 };
        let place = RECT {
            left: tile.x as i32,
            top: tile.y as i32,
            right: (tile.x + tile.width) as i32,
            bottom: (tile.y + tile.height) as i32,
        };
        let rgb = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: COLOR_SPACE_RGB_FULL };
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &rgb);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &rgb);
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&whole));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&place));
            // Nothing outside the display's place is written: the other displays are there.
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&place));
        }
        Ok(Self { processor, input, output })
    }

    fn draw(&self, video_context: &ID3D11VideoContext) -> Result<()> {
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.input.clone())),
            ..Default::default()
        };
        let result =
            unsafe { video_context.VideoProcessorBlt(&self.processor, &self.output, 0, std::slice::from_ref(&stream)) };
        // The stream struct holds a COM reference that `ManuallyDrop` would otherwise leak.
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        result.context("VideoProcessorBlt")
    }
}

struct Member {
    capturer: Capturer,
    place: Place,
    /// The capturer holds an image newer than the one in the picture.
    newer: bool,
}

/// Duplications of every display, read as one. Its image is [`All::picture`].
pub struct All {
    members: Vec<Member>,
    /// The displays' newest images, each in its place. BGRA; black where no display is.
    pub picture: ID3D11Texture2D,
    video_context: ID3D11VideoContext,
    /// Where every display stood on the desktop when this was opened.
    rects: Vec<DisplayRect>,
    /// How many pixels of the picture one pixel of the desktop takes.
    scale: f64,
    /// The pointer as it was last told.
    pointer: Option<CursorImage>,
    started: Instant,
    checked: Instant,
}

impl All {
    /// Duplicates `displays`, to be put together as `layout` says, which was made from them in
    /// this order. `rects` is the whole list they were taken from.
    pub fn new(device: &Device, displays: &[Display], rects: Vec<DisplayRect>, layout: &Mosaic, fps: u32) -> Result<Self> {
        if displays.is_empty() || displays.len() != layout.tiles.len() {
            bail!("{} displays do not go into {} places", displays.len(), layout.tiles.len());
        }
        if layout.tiles.iter().any(|tile| tile.x + tile.width > layout.width || tile.y + tile.height > layout.height) {
            bail!("a display's place is outside the {}x{} picture", layout.width, layout.height);
        }
        if !on_one_adapter(displays) {
            bail!("the displays are driven by more than one graphics adapter");
        }
        let video_device: ID3D11VideoDevice = device.device.cast().context("ID3D11VideoDevice")?;
        let video_context: ID3D11VideoContext = device.context.cast().context("ID3D11VideoContext")?;

        let desc = D3D11_TEXTURE2D_DESC {
            Width: layout.width,
            Height: layout.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut picture = None;
        unsafe { device.device.CreateTexture2D(&desc, None, Some(&mut picture)) }.context("creating the picture of every display")?;
        let picture = picture.ok_or_else(|| anyhow!("CreateTexture2D returned nothing"))?;
        // Black once: a display writes only its own place, so what is between them stays.
        let mut whole = None;
        unsafe { device.device.CreateRenderTargetView(&picture, None, Some(&mut whole)) }.context("CreateRenderTargetView")?;
        let whole = whole.ok_or_else(|| anyhow!("no render target view"))?;
        unsafe { device.context.ClearRenderTargetView(&whole, &[0.0, 0.0, 0.0, 1.0]) };

        let mut members = Vec::with_capacity(displays.len());
        for (display, &tile) in displays.iter().zip(&layout.tiles) {
            // The first one a secure desktop refuses says so, and the caller waits for the desktop.
            let capturer = Capturer::new(device, &display.output)?;
            let place = Place::new(
                &video_device,
                &video_context,
                &capturer.frame,
                (capturer.width, capturer.height),
                &picture,
                tile,
                fps,
            )?;
            members.push(Member { capturer, place, newer: false });
        }
        let scale = if layout.rect.width > 0 { layout.width as f64 / layout.rect.width as f64 } else { 1.0 };
        let now = Instant::now();
        Ok(Self { members, picture, video_context, rects, scale, pointer: None, started: now, checked: now })
    }

    /// True once there is an image of every display, or of some of them after a while.
    pub fn has_image(&self) -> bool {
        let have = self.members.iter().filter(|member| member.capturer.has_image()).count();
        have == self.members.len() || (have > 0 && self.started.elapsed() >= PATIENCE)
    }

    /// Looks at every display once. A display that changed makes the picture change; so does
    /// nothing else. The displays standing differently than when this was opened counts as the
    /// duplication lost: the picture is laid out for how they stood.
    pub fn acquire(&mut self, device: &Device, timeout_ms: u32) -> Result<Acquired, AcquireError> {
        if self.checked.elapsed() >= LAYOUT_CHECK {
            self.checked = Instant::now();
            if super::display_rects().ok().as_ref() != Some(&self.rects) {
                return Err(AcquireError::AccessLost);
            }
        }
        let mut acquired = Acquired::default();
        let mut pointer_news = false;
        for member in &mut self.members {
            let one = member.capturer.acquire(device, timeout_ms)?;
            if one.image_changed {
                member.newer = true;
                acquired.image_changed = true;
            }
            pointer_news |= one.cursor.is_some();
        }
        if pointer_news {
            // The pointer is on one display at a time. Each display tells when it comes and
            // goes, in no order between them, so what is shown is asked of all of them.
            let shown = self
                .members
                .iter()
                .find_map(|member| member.capturer.pointer())
                .map(|image| scaled(image, self.scale))
                .unwrap_or(CursorImage { width: 0, height: 0, hot_x: 0, hot_y: 0, rgba: Vec::new() });
            if self.pointer.as_ref() != Some(&shown) {
                self.pointer = Some(shown.clone());
                acquired.cursor = Some(shown);
            }
        }
        Ok(acquired)
    }

    /// Brings the picture up to date with the displays' newest images.
    pub fn compose(&mut self) -> Result<()> {
        for member in &mut self.members {
            if member.newer {
                member.place.draw(&self.video_context)?;
                member.newer = false;
            }
        }
        Ok(())
    }
}

/// The pointer's image at `scale` times its size: the viewer draws it as large as the picture
/// beside it, and the picture of every display is smaller than the desktop.
fn scaled(image: &CursorImage, scale: f64) -> CursorImage {
    if !(scale > 0.0 && scale < 1.0) || image.width == 0 || image.height == 0 {
        return image.clone();
    }
    let (from_w, from_h) = (image.width as usize, image.height as usize);
    if image.rgba.len() != from_w * from_h * 4 {
        return image.clone();
    }
    let size = |length: usize| ((length as f64 * scale).round() as usize).clamp(1, length);
    let (to_w, to_h) = (size(from_w), size(from_h));
    // Each new pixel is the mean of the old ones it covers, weighted by how opaque they are, so
    // that a transparent pixel's colour does not show at the edge.
    let span = |at: usize, from: usize, to: usize| {
        let start = at * from / to;
        let end = ((at + 1) * from).div_ceil(to).clamp(start + 1, from);
        start..end
    };
    let mut rgba = Vec::with_capacity(to_w * to_h * 4);
    for y in 0..to_h {
        for x in 0..to_w {
            let (mut colour, mut alpha, mut count) = ([0u32; 3], 0u32, 0u32);
            for from_y in span(y, from_h, to_h) {
                for from_x in span(x, from_w, to_w) {
                    let px = &image.rgba[(from_y * from_w + from_x) * 4..][..4];
                    let a = px[3] as u32;
                    for (sum, &value) in colour.iter_mut().zip(px) {
                        *sum += value as u32 * a;
                    }
                    alpha += a;
                    count += 1;
                }
            }
            if alpha == 0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                rgba.extend(colour.iter().map(|&sum| ((sum + alpha / 2) / alpha) as u8));
                rgba.push(((alpha + count / 2) / count) as u8);
            }
        }
    }
    let spot = |at: u32, to: usize| ((at as f64 * scale) as u32).min(to as u32 - 1);
    CursorImage { width: to_w as u32, height: to_h as u32, hot_x: spot(image.hot_x, to_w), hot_y: spot(image.hot_y, to_h), rgba }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32, pixel: [u8; 4]) -> CursorImage {
        CursorImage { width, height, hot_x: width - 1, hot_y: height / 2, rgba: pixel.repeat((width * height) as usize) }
    }

    #[test]
    fn the_pointer_is_as_small_as_the_picture_of_the_desk() {
        let small = scaled(&image(32, 32, [10, 20, 30, 255]), 4096.0 / 7680.0);
        assert_eq!((small.width, small.height), (17, 17));
        assert_eq!(small.rgba.len(), 17 * 17 * 4);
        assert!(small.rgba.chunks(4).all(|px| px == [10, 20, 30, 255]), "a plain image stays plain");
        // The spot that points stays inside, at the same place in proportion.
        assert_eq!((small.hot_x, small.hot_y), (16, 8));
    }

    #[test]
    fn a_transparent_neighbour_lends_no_colour() {
        // White beside transparent black, halved: half as opaque, and still white.
        let mut pointer = image(2, 1, [255, 255, 255, 255]);
        pointer.rgba[4..8].copy_from_slice(&[0, 0, 0, 0]);
        pointer.hot_x = 0;
        let small = scaled(&pointer, 0.5);
        assert_eq!((small.width, small.height), (1, 1));
        assert_eq!(small.rgba, [255, 255, 255, 128]);
    }

    #[test]
    fn a_picture_as_large_as_the_desk_leaves_the_pointer_as_it_is() {
        let pointer = image(32, 32, [1, 2, 3, 4]);
        assert!(scaled(&pointer, 1.0) == pointer);
        let hidden = CursorImage { width: 0, height: 0, hot_x: 0, hot_y: 0, rgba: Vec::new() };
        assert!(scaled(&hidden, 0.5) == hidden);
        // Never smaller than one pixel.
        assert_eq!(scaled(&image(1, 1, [9, 9, 9, 9]), 0.1).rgba, [9, 9, 9, 9]);
    }
}
