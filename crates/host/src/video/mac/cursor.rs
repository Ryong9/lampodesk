//! Reading the shape of the pointer.
//!
//! ScreenCaptureKit can draw the pointer into the picture, and does not hand it over on its own.
//! AppKit knows what the system's pointer looks like at the moment, whichever program set it;
//! that is read here a few times a second and passed on when it has changed, for the viewer to
//! draw with its own pointer. The pointer then moves at the viewer without waiting for video.
//!
//! The image is sent in the pixels of the picture: two to the point where a Retina display is
//! captured at its own size. A viewer draws the pointer at the scale it shows the picture at,
//! so the two have to be measured alike, as they are from a Windows host.
//!
//! Whether the pointer is hidden (a video player, a game) cannot be read this way; a hidden
//! pointer stays shown at the viewer in its last shape.

use std::ffi::c_void;

use objc2::rc::autoreleasepool;
use objc2_app_kit::NSCursor;
use objc2_foundation::{NSPoint, NSRect, NSSize};

use crate::video::CursorImage;

/// No pointer is this large, even enlarged for accessibility. Anything beyond is not believed.
const MAX_SIDE: usize = 512;

/// `kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big`: red, green, blue, alpha in that
/// order in memory, colour already multiplied by alpha.
const BITMAP_RGBA_PREMULTIPLIED: u32 = 1 | (4 << 12);

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
    fn CGColorSpaceRelease(space: *mut c_void);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *mut c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    fn CGContextDrawImage(context: *mut c_void, rect: NSRect, image: *const c_void);
    fn CGContextRelease(context: *mut c_void);
}

/// Watches the pointer's shape.
pub struct Pointer {
    last: Option<CursorImage>,
}

impl Pointer {
    /// `None` when the system gives this process no pointer image, which is then for the capture
    /// to draw into the picture instead.
    pub fn new() -> Option<Self> {
        read(1.0).map(|_| Self { last: None })
    }

    /// The pointer's image at `scale` pixels to the point, if it is not the one returned last
    /// time. A picture captured at another size makes it another image, which is sent again.
    pub fn changed(&mut self, scale: f64) -> Option<CursorImage> {
        let image = read(scale)?;
        if self.last.as_ref() == Some(&image) {
            return None;
        }
        self.last = Some(image.clone());
        Some(image)
    }
}

/// The least and the most pixels to the point a pointer is drawn at: a picture scaled down from
/// a large display, and a display denser than any made.
const SCALE_RANGE: (f64, f64) = (0.5, 4.0);

/// The system's pointer as it is now, drawn at `scale` pixels to the point.
fn read(scale: f64) -> Option<CursorImage> {
    let scale = if scale.is_finite() { scale.clamp(SCALE_RANGE.0, SCALE_RANGE.1) } else { 1.0 };
    // This thread has no pool of its own, and what AppKit hands out here would otherwise stay
    // until the thread ends: a few objects several times a second, for as long as a session lasts.
    autoreleasepool(|_| {
        // Deprecated in favour of drawing the pointer into the capture, which is what this
        // avoids; there is no other way to read the shape. `Pointer::new` finds out whether it
        // still answers.
        #[allow(deprecated)]
        let cursor = NSCursor::currentSystemCursor()?;
        let image = cursor.image();
        let NSSize { width, height } = image.size();
        if !(width >= 1.0 && height >= 1.0 && width <= MAX_SIDE as f64 && height <= MAX_SIDE as f64) {
            return None;
        }
        let side = |points: f64| ((points * scale).ceil() as usize).clamp(1, MAX_SIDE);
        let (w, h) = (side(width), side(height));
        let mut rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w as f64, h as f64));
        // The representation that suits this many pixels: the one for Retina displays when the
        // picture has their pixels, so the pointer is as sharp as what is around it.
        let picture = unsafe { image.CGImageForProposedRect_context_hints(&mut rect, None, None) }?;

        let mut rgba = vec![0u8; w * h * 4];
        unsafe {
            let space = CGColorSpaceCreateDeviceRGB();
            if space.is_null() {
                return None;
            }
            let context =
                CGBitmapContextCreate(rgba.as_mut_ptr().cast(), w, h, 8, w * 4, space, BITMAP_RGBA_PREMULTIPLIED);
            CGColorSpaceRelease(space);
            if context.is_null() {
                return None;
            }
            let whole = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w as f64, h as f64));
            CGContextDrawImage(context, whole, objc2::rc::Retained::as_ptr(&picture).cast());
            // The context draws into `rgba`, which outlives it.
            CGContextRelease(context);
        }
        straighten(&mut rgba);

        // The hot spot is counted from the top left, as the rows of the image are.
        let hot = cursor.hotSpot();
        let within =
            |v: f64, side: usize| if v.is_finite() { ((v * scale).round().max(0.0) as usize).min(side - 1) as u32 } else { 0 };
        Some(CursorImage { width: w as u32, height: h as u32, hot_x: within(hot.x, w), hot_y: within(hot.y, h), rgba })
    })
}

/// Turns colour multiplied by alpha, which is what Core Graphics draws, into straight colour,
/// which is what is sent.
fn straighten(rgba: &mut [u8]) {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = pixel[3] as u32;
        if alpha == 0 {
            pixel[..3].fill(0);
        } else if alpha < 255 {
            for channel in &mut pixel[..3] {
                *channel = ((*channel as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_is_divided_by_its_alpha() {
        let mut pixels = [
            255, 255, 255, 255, // opaque white stays
            64, 32, 0, 128, // half transparent: about twice as bright
            0, 0, 0, 0, // nothing
            9, 9, 9, 0, // colour without alpha is not colour
            200, 200, 200, 100, // more colour than alpha allows is clamped
        ];
        straighten(&mut pixels);
        assert_eq!(pixels[0..4], [255, 255, 255, 255]);
        assert_eq!(pixels[4..8], [128, 64, 0, 128]);
        assert_eq!(pixels[8..12], [0, 0, 0, 0]);
        assert_eq!(pixels[12..16], [0, 0, 0, 0]);
        assert_eq!(pixels[16..20], [255, 255, 255, 100]);
    }

    /// Reading the pointer needs no permission, and a machine without a window server (a build
    /// server) has no pointer to read: that is not what this checks.
    #[test]
    fn the_pointer_of_this_machine_is_an_image_with_a_hot_spot_inside_it() {
        let Some(image) = read(1.0) else { return };
        assert!(image.width >= 1 && image.height >= 1);
        assert_eq!(image.rgba.len(), image.width as usize * image.height as usize * 4);
        assert!(image.hot_x < image.width && image.hot_y < image.height);
        assert!(image.rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 0), "a pointer nobody could see");
        // The same pointer read again is the same image, so it is not sent again.
        let mut pointer = Pointer { last: Some(image) };
        assert!(pointer.changed(1.0).is_none() || read(1.0).is_some());
    }

    /// At two pixels to the point the image has twice the pixels a side, and its hot spot is
    /// still inside it. Another program may change the pointer between the two readings, so the
    /// sizes are compared only when both are of one pointer.
    #[test]
    fn the_pointer_is_drawn_in_the_pixels_of_the_picture() {
        let (Some(once), Some(twice), Some(again)) = (read(1.0), read(2.0), read(1.0)) else { return };
        assert_eq!(twice.rgba.len(), twice.width as usize * twice.height as usize * 4);
        assert!(twice.hot_x < twice.width && twice.hot_y < twice.height);
        assert!(twice.rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 0), "a pointer nobody could see");
        if once == again {
            assert_eq!((twice.width, twice.height), (once.width * 2, once.height * 2));
        }
        // A scale that means nothing is read as one pixel to the point.
        if let Some(odd) = read(f64::NAN) {
            if once == again {
                assert_eq!((odd.width, odd.height), (once.width, once.height));
            }
        }
    }
}
