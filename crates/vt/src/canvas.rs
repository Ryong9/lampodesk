//! Pictures put together here rather than captured: the one of every display, made from the
//! pictures of each.
//!
//! This is the one place where a picture passes through system memory on the host. The system
//! captures one display to a stream and has no stream of several, so their pictures are copied
//! side by side into one the encoder takes.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use anyhow::{bail, Context, Result};

use crate::encode::{dictionary, number_i64};
use crate::ffi::*;
use crate::{check, PixelBuffer};

/// Studio range black: the least brightness, and no colour.
const BLACK_LUMA: u8 = 16;
const NO_CHROMA: u8 = 128;

/// Hands out pictures of one size to draw into, taking back the ones nobody holds any more:
/// a picture is some megabytes, and one is made for every frame.
pub struct Canvases {
    pool: NonNull<c_void>,
    width: u32,
    height: u32,
}

// A pool may be used from any thread, one at a time, and this is owned by one.
unsafe impl Send for Canvases {}

impl Canvases {
    /// For pictures of `width` by `height` pixels, both even, in the layout the encoder takes.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if width < 2 || height < 2 || width % 2 != 0 || height % 2 != 0 {
            bail!("a picture of {width}x{height} cannot be put together: its sides are not even");
        }
        // SAFETY: plain Core Foundation calls with objects alive for the calls; the keys are
        // constants of CoreVideo.
        unsafe {
            let number = |value: u32| number_i64(value as i64).context("CFNumberCreate failed");
            let (wide, high, format) = (number(width)?, number(height)?, number(K_CV_PIXEL_FORMAT_420V)?);
            // Backed by an IOSurface, as captured pictures are: the hardware encoder takes
            // such a one as it is.
            let surface = dictionary(&[], &[])?;
            let attributes = dictionary(
                &[
                    kCVPixelBufferWidthKey,
                    kCVPixelBufferHeightKey,
                    kCVPixelBufferPixelFormatTypeKey,
                    kCVPixelBufferIOSurfacePropertiesKey,
                ],
                &[wide.0.cast_const(), high.0.cast_const(), format.0.cast_const(), surface.0.cast_const()],
            )?;
            let mut pool: CVPixelBufferPoolRef = ptr::null_mut();
            check(CVPixelBufferPoolCreate(ptr::null(), ptr::null(), attributes.0.cast_const(), &mut pool), "CVPixelBufferPoolCreate")?;
            let pool = NonNull::new(pool).context("CVPixelBufferPoolCreate gave no pool")?;
            Ok(Self { pool, width, height })
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// A picture to draw into. It holds whatever the picture it was before held: all of it is
    /// to be drawn, or it is to be cleared first.
    pub fn take(&self) -> Result<PixelBuffer> {
        let mut buffer: CVImageBufferRef = ptr::null_mut();
        // SAFETY: the pool is alive, and the buffer it makes is owned by the caller.
        check(unsafe { CVPixelBufferPoolCreatePixelBuffer(ptr::null(), self.pool.as_ptr(), &mut buffer) }, "CVPixelBufferPoolCreatePixelBuffer")?;
        let buffer = PixelBuffer(NonNull::new(buffer).context("the pool gave no picture")?);
        if !buffer.is_nv12() || buffer.width() != self.width || buffer.height() != self.height {
            bail!("the pool gave a picture of another kind than it was made for");
        }
        Ok(buffer)
    }
}

impl Drop for Canvases {
    fn drop(&mut self) {
        // SAFETY: created by this value and released once. Pictures still out stay valid.
        unsafe { CFRelease(self.pool.as_ptr().cast_const()) };
    }
}

/// A picture's memory, mapped for as long as this value is.
struct Mapped<'a> {
    picture: &'a PixelBuffer,
    flags: u64,
}

impl<'a> Mapped<'a> {
    fn new(picture: &'a PixelBuffer, read_only: bool) -> Result<Self> {
        if !picture.is_nv12() {
            bail!("the picture is not in the layout pictures are put together in");
        }
        let flags = if read_only { K_CV_PIXEL_BUFFER_LOCK_READ_ONLY } else { 0 };
        // SAFETY: a valid pixel buffer, unlocked again when this value is dropped.
        check(unsafe { CVPixelBufferLockBaseAddress(picture.0.as_ptr(), flags) }, "CVPixelBufferLockBaseAddress")?;
        Ok(Self { picture, flags })
    }

    /// Where plane `index` starts, the bytes from one of its rows to the next, and how many
    /// bytes of a row and how many rows belong to the picture. The first plane is brightness,
    /// a byte a pixel; the second is colour, two bytes for every two pixels, on every other row.
    fn plane(&self, index: usize) -> Result<(*mut u8, usize, usize, usize)> {
        let buffer = self.picture.0.as_ptr();
        // SAFETY: the buffer is locked for as long as `self` is.
        unsafe {
            let base = CVPixelBufferGetBaseAddressOfPlane(buffer, index).cast::<u8>();
            let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, index);
            let row = (CVPixelBufferGetWidth(buffer) & !1).min(stride);
            let rows = (CVPixelBufferGetHeight(buffer) & !1) / if index == 0 { 1 } else { 2 };
            if base.is_null() || CVPixelBufferGetPlaneCount(buffer) != 2 || CVPixelBufferGetHeightOfPlane(buffer, index) < rows {
                bail!("plane {index} of the picture is not there or is smaller than the picture");
            }
            Ok((base, stride, row, rows))
        }
    }
}

impl Drop for Mapped<'_> {
    fn drop(&mut self) {
        // SAFETY: locked with the same flags in `new`.
        unsafe { CVPixelBufferUnlockBaseAddress(self.picture.0.as_ptr(), self.flags) };
    }
}

impl PixelBuffer {
    /// Makes all of the picture black.
    pub fn clear(&self) -> Result<()> {
        let mapped = Mapped::new(self, false)?;
        for (index, value) in [(0, BLACK_LUMA), (1, NO_CHROMA)] {
            let (base, stride, row, rows) = mapped.plane(index)?;
            for y in 0..rows {
                // SAFETY: within the plane, which is mapped for writing and nobody else's.
                unsafe { ptr::write_bytes(base.add(y * stride), value, row) };
            }
        }
        Ok(())
    }

    /// Copies all of `source` into this picture, its top left corner at `x`, `y`: both even,
    /// since colour is kept for every two pixels. It must fit.
    pub fn paste(&self, source: &PixelBuffer, x: u32, y: u32) -> Result<()> {
        let (x, y) = (x as usize, y as usize);
        let (wide, high) = (source.width() as usize & !1, source.height() as usize & !1);
        if x % 2 != 0 || y % 2 != 0 || x + wide > self.width() as usize || y + high > self.height() as usize {
            bail!(
                "a {wide}x{high} picture does not go at {x},{y} of one of {}x{}",
                self.width(),
                self.height()
            );
        }
        let from = Mapped::new(source, true)?;
        let to = Mapped::new(self, false)?;
        for index in 0..2 {
            let (from_base, from_stride, from_row, from_rows) = from.plane(index)?;
            let (to_base, to_stride, to_row, to_rows) = to.plane(index)?;
            // Colour: half the rows, and the same bytes across for half the pixels.
            let down = if index == 0 { y } else { y / 2 };
            if x + from_row > to_row || down + from_rows > to_rows {
                bail!("plane {index} of the picture pasted is larger than its place");
            }
            for row in 0..from_rows {
                // SAFETY: both planes are mapped, the bounds were checked above, and the two
                // pictures are different buffers.
                unsafe {
                    ptr::copy_nonoverlapping(from_base.add(row * from_stride), to_base.add((down + row) * to_stride + x), from_row);
                }
            }
        }
        // What the pictures say of their colours goes with them: the encoder writes it into
        // the stream.
        // SAFETY: two valid buffers.
        unsafe { CVBufferPropagateAttachments(source.0.as_ptr(), self.0.as_ptr()) };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The brightness at `x`, `y`, and the two bytes of colour that go with it.
    fn pixel(picture: &PixelBuffer, x: usize, y: usize) -> (u8, u8, u8) {
        let mapped = Mapped::new(picture, true).unwrap();
        let (luma, luma_stride, _, _) = mapped.plane(0).unwrap();
        let (chroma, chroma_stride, _, _) = mapped.plane(1).unwrap();
        // SAFETY: within the mapped planes.
        unsafe {
            let colour = chroma.add((y / 2) * chroma_stride + (x & !1));
            (*luma.add(y * luma_stride + x), *colour, *colour.add(1))
        }
    }

    /// A picture of one brightness and one colour.
    fn flat(width: u32, height: u32, luma: u8, colour: (u8, u8)) -> PixelBuffer {
        let picture = Canvases::new(width, height).unwrap().take().unwrap();
        let mapped = Mapped::new(&picture, false).unwrap();
        let (base, stride, row, rows) = mapped.plane(0).unwrap();
        for y in 0..rows {
            unsafe { ptr::write_bytes(base.add(y * stride), luma, row) };
        }
        let (base, stride, row, rows) = mapped.plane(1).unwrap();
        for y in 0..rows {
            for x in (0..row).step_by(2) {
                unsafe {
                    *base.add(y * stride + x) = colour.0;
                    *base.add(y * stride + x + 1) = colour.1;
                }
            }
        }
        drop(mapped);
        picture
    }

    #[test]
    fn pictures_are_pasted_side_by_side_and_the_rest_is_black() {
        let canvases = Canvases::new(64, 32).unwrap();
        assert_eq!((canvases.width(), canvases.height()), (64, 32));
        let canvas = canvases.take().unwrap();
        canvas.clear().unwrap();
        let left = flat(30, 32, 200, (90, 160));
        let right = flat(34, 20, 60, (140, 70));
        canvas.paste(&left, 0, 0).unwrap();
        canvas.paste(&right, 30, 12).unwrap();
        // Each where it was put, to its last pixel.
        assert_eq!(pixel(&canvas, 0, 0), (200, 90, 160));
        assert_eq!(pixel(&canvas, 29, 31), (200, 90, 160));
        assert_eq!(pixel(&canvas, 30, 12), (60, 140, 70));
        assert_eq!(pixel(&canvas, 63, 31), (60, 140, 70));
        // Above the lower picture nothing was put.
        assert_eq!(pixel(&canvas, 30, 11), (BLACK_LUMA, NO_CHROMA, NO_CHROMA));
        assert_eq!(pixel(&canvas, 63, 0), (BLACK_LUMA, NO_CHROMA, NO_CHROMA));

        // What does not fit, or would split a pair of pixels, is refused and nothing is written.
        assert!(canvas.paste(&right, 32, 14).is_err());
        assert!(canvas.paste(&right, 31, 12).is_err());
        assert!(canvas.paste(&right, 30, 13).is_err());
        assert_eq!(pixel(&canvas, 63, 0), (BLACK_LUMA, NO_CHROMA, NO_CHROMA));
    }

    #[test]
    fn pictures_are_handed_out_for_as_long_as_they_are_asked_for() {
        let canvases = Canvases::new(128, 64).unwrap();
        // Held ones are not handed out twice, and ones let go of do not run the pool dry.
        let first = canvases.take().unwrap();
        let second = canvases.take().unwrap();
        assert_ne!(first.0.as_ptr(), second.0.as_ptr());
        drop((first, second));
        for _ in 0..64 {
            let picture = canvases.take().unwrap();
            assert_eq!((picture.width(), picture.height()), (128, 64));
        }
        assert!(Canvases::new(127, 64).is_err());
        assert!(Canvases::new(0, 0).is_err());
    }
}
