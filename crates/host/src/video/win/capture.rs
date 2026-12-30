//! Desktop Duplication capture.
//!
//! Each acquired frame is copied (GPU to GPU) into a texture this module owns, and the duplication
//! frame is released straight away. Owning the latest image lets the pipeline re-encode it later —
//! for an on-demand keyframe, or to refine quality once the screen has stopped changing — without
//! holding on to the compositor's surface.

use anyhow::{anyhow, Context, Result};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};

use super::d3d::Device;
use crate::video::CursorImage;

pub struct Capturer {
    duplication: IDXGIOutputDuplication,
    /// The most recent desktop image, BGRA.
    pub frame: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    has_image: bool,
    cursor_visible: bool,
    cursor_shape: Option<CursorImage>,
    shape_buffer: Vec<u8>,
}

#[derive(Default)]
pub struct Acquired {
    /// The desktop image changed and `Capturer::frame` holds the new one.
    pub image_changed: bool,
    /// The pointer's shape or visibility changed.
    pub cursor: Option<CursorImage>,
}

pub enum AcquireError {
    /// The duplication is no longer valid (mode change, desktop switch, UAC prompt, lock screen).
    /// The capturer must be recreated.
    AccessLost,
    Other(anyhow::Error),
}

impl Capturer {
    pub fn new(device: &Device, output: &IDXGIOutput1) -> Result<Self> {
        let duplication = unsafe { output.DuplicateOutput(&device.device) }.context("DuplicateOutput")?;
        let desc = unsafe { duplication.GetDesc() };
        let (width, height) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        if width == 0 || height == 0 {
            return Err(anyhow!("display reports a {width}x{height} mode"));
        }

        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut frame = None;
        unsafe { device.device.CreateTexture2D(&tex_desc, None, Some(&mut frame)) }
            .context("creating the frame texture")?;
        let frame = frame.ok_or_else(|| anyhow!("CreateTexture2D returned nothing"))?;

        Ok(Self {
            duplication,
            frame,
            width,
            height,
            has_image: false,
            cursor_visible: false,
            cursor_shape: None,
            shape_buffer: Vec::new(),
        })
    }

    /// True once at least one desktop image has been captured.
    pub fn has_image(&self) -> bool {
        self.has_image
    }

    /// The pointer's image while the pointer is on this display and shown.
    pub fn pointer(&self) -> Option<&CursorImage> {
        self.cursor_shape.as_ref().filter(|_| self.cursor_visible)
    }

    /// Waits up to `timeout_ms` for the desktop or the pointer to change.
    pub fn acquire(&mut self, device: &Device, timeout_ms: u32) -> Result<Acquired, AcquireError> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        match unsafe { self.duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Acquired::default()),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return Err(AcquireError::AccessLost),
            Err(e) => return Err(AcquireError::Other(anyhow!(e).context("AcquireNextFrame"))),
        }

        let mut acquired = Acquired::default();
        let result = (|| -> Result<()> {
            // LastPresentTime is zero when only the pointer moved.
            if info.LastPresentTime != 0 {
                let resource = resource.as_ref().ok_or_else(|| anyhow!("frame without a surface"))?;
                let texture: ID3D11Texture2D = resource.cast().context("frame surface is not a texture")?;
                unsafe { device.context.CopyResource(&self.frame, &texture) };
                self.has_image = true;
                acquired.image_changed = true;
            }
            acquired.cursor = self.read_cursor(&info)?;
            Ok(())
        })();

        // Always hand the frame back, even if processing it failed.
        drop(resource);
        let released = unsafe { self.duplication.ReleaseFrame() };
        result.map_err(AcquireError::Other)?;
        match released {
            Ok(()) => Ok(acquired),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => Err(AcquireError::AccessLost),
            Err(e) => Err(AcquireError::Other(anyhow!(e).context("ReleaseFrame"))),
        }
    }

    /// Returns the pointer image if its shape or visibility changed with this frame.
    fn read_cursor(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) -> Result<Option<CursorImage>> {
        let mut changed = false;

        if info.PointerShapeBufferSize > 0 {
            let size = info.PointerShapeBufferSize as usize;
            if self.shape_buffer.len() < size {
                self.shape_buffer.resize(size, 0);
            }
            let mut required = 0u32;
            let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            unsafe {
                self.duplication.GetFramePointerShape(
                    size as u32,
                    self.shape_buffer.as_mut_ptr().cast(),
                    &mut required,
                    &mut shape,
                )
            }
            .context("GetFramePointerShape")?;
            if let Some(image) = decode_pointer_shape(&shape, &self.shape_buffer[..size]) {
                if self.cursor_shape.as_ref() != Some(&image) {
                    self.cursor_shape = Some(image);
                    changed = true;
                }
            }
        }

        // LastMouseUpdateTime is zero when this frame carries no pointer news at all.
        if info.LastMouseUpdateTime != 0 {
            let visible = info.PointerPosition.Visible.as_bool();
            if visible != self.cursor_visible {
                self.cursor_visible = visible;
                changed = true;
            }
        }

        if !changed {
            return Ok(None);
        }
        Ok(Some(match (&self.cursor_shape, self.cursor_visible) {
            (Some(shape), true) => shape.clone(),
            _ => CursorImage { width: 0, height: 0, hot_x: 0, hot_y: 0, rgba: Vec::new() },
        }))
    }
}

/// Converts the three Desktop Duplication pointer formats to straight-alpha RGBA.
///
/// Two of them can express "invert the pixel underneath", which an ordinary cursor image cannot.
/// Those pixels are drawn black with a white halo so they stay visible on any background — the
/// same compromise other remote desktop clients make for the text I-beam.
fn decode_pointer_shape(shape: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, data: &[u8]) -> Option<CursorImage> {
    let width = shape.Width as usize;
    let pitch = shape.Pitch as usize;
    let kind = shape.Type;
    let mono = kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
    // A monochrome shape stacks the AND mask on top of the XOR mask, so it is twice as tall.
    let height = if mono { shape.Height as usize / 2 } else { shape.Height as usize };
    if width == 0 || height == 0 || width > 512 || height > 512 {
        return None;
    }

    let mut rgba = vec![0u8; width * height * 4];
    let mut inverted = vec![false; width * height];

    if mono {
        if data.len() < pitch * height * 2 || pitch * 8 < width {
            return None;
        }
        for y in 0..height {
            for x in 0..width {
                let bit = 0x80u8 >> (x % 8);
                let and = data[y * pitch + x / 8] & bit != 0;
                let xor = data[(y + height) * pitch + x / 8] & bit != 0;
                let px = &mut rgba[(y * width + x) * 4..][..4];
                match (and, xor) {
                    (false, false) => px.copy_from_slice(&[0, 0, 0, 255]),
                    (false, true) => px.copy_from_slice(&[255, 255, 255, 255]),
                    (true, false) => {}
                    (true, true) => inverted[y * width + x] = true,
                }
            }
        }
    } else if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32
        || kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32
    {
        if data.len() < pitch * height || pitch < width * 4 {
            return None;
        }
        let masked = kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32;
        for y in 0..height {
            for x in 0..width {
                let src = &data[y * pitch + x * 4..][..4]; // BGRA
                let px = &mut rgba[(y * width + x) * 4..][..4];
                if masked {
                    // Alpha is a mask here: 0 = replace with RGB, 0xFF = XOR RGB with the screen.
                    if src[3] == 0 {
                        px.copy_from_slice(&[src[2], src[1], src[0], 255]);
                    } else if src[0] | src[1] | src[2] != 0 {
                        inverted[y * width + x] = true;
                    }
                } else {
                    px.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
                }
            }
        }
    } else {
        return None;
    }

    if inverted.iter().any(|&i| i) {
        for y in 0..height {
            for x in 0..width {
                if inverted[y * width + x] {
                    rgba[(y * width + x) * 4..][..4].copy_from_slice(&[0, 0, 0, 255]);
                    continue;
                }
                if rgba[(y * width + x) * 4 + 3] != 0 {
                    continue;
                }
                let near_inverted = [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)].iter().any(|(dx, dy)| {
                    let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                    nx >= 0
                        && ny >= 0
                        && (nx as usize) < width
                        && (ny as usize) < height
                        && inverted[ny as usize * width + nx as usize]
                });
                if near_inverted {
                    rgba[(y * width + x) * 4..][..4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
        }
    }

    Some(CursorImage {
        width: width as u32,
        height: height as u32,
        hot_x: (shape.HotSpot.x.max(0) as u32).min(width as u32 - 1),
        hot_y: (shape.HotSpot.y.max(0) as u32).min(height as u32 - 1),
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::POINT;

    fn shape(kind: i32, width: u32, height: u32, pitch: u32) -> DXGI_OUTDUPL_POINTER_SHAPE_INFO {
        DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: kind as u32,
            Width: width,
            Height: height,
            Pitch: pitch,
            HotSpot: POINT { x: 1, y: 0 },
        }
    }

    #[test]
    fn color_cursor_is_swapped_to_rgba() {
        let info = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0, 2, 1, 8);
        let bgra = [10, 20, 30, 255, 1, 2, 3, 0];
        let img = decode_pointer_shape(&info, &bgra).unwrap();
        assert_eq!((img.width, img.height, img.hot_x, img.hot_y), (2, 1, 1, 0));
        assert_eq!(img.rgba, vec![30, 20, 10, 255, 3, 2, 1, 0]);
    }

    #[test]
    fn monochrome_cursor_maps_all_four_mask_combinations() {
        // 4x1 image, AND row then XOR row. Pixels: black, white, transparent, inverted.
        let info = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0, 4, 2, 1);
        let data = [0b0011_0000, 0b0101_0000];
        let img = decode_pointer_shape(&info, &data).unwrap();
        assert_eq!(img.height, 1);
        assert_eq!(&img.rgba[0..4], &[0, 0, 0, 255]);
        assert_eq!(&img.rgba[4..8], &[255, 255, 255, 255]);
        // The transparent pixel sits next to the inverted one, so it becomes the white halo.
        assert_eq!(&img.rgba[8..12], &[255, 255, 255, 255]);
        assert_eq!(&img.rgba[12..16], &[0, 0, 0, 255]);
    }

    #[test]
    fn truncated_or_absurd_shapes_are_rejected() {
        let info = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0, 2, 2, 8);
        assert!(decode_pointer_shape(&info, &[0; 8]).is_none());
        let huge = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0, 4096, 4096, 16384);
        assert!(decode_pointer_shape(&huge, &[]).is_none());
        let unknown = shape(99, 1, 1, 4);
        assert!(decode_pointer_shape(&unknown, &[0; 4]).is_none());
    }
}
