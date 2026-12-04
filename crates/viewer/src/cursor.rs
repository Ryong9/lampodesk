//! The size of the remote pointer at this viewer.
//!
//! The host sends its pointer as an image in the pixels of its picture, and the viewer hands it
//! to the system to draw as its own pointer. The picture is rarely shown at its own size: a
//! large screen in a smaller window is shown smaller, and a display that packs two pixels to the
//! point has the system draw every pixel of a pointer image over two of its own. Drawn as it
//! came, the pointer is then too large beside the picture: twice or more on a Retina display.
//!
//! So the image is brought to the scale the picture is shown at. It is not made smaller than a
//! pointer has to be to be found and aimed with.

/// The pointer's longer side is not made shorter than this, in points of this display, however
/// small the picture is shown. A pointer image that is smaller to begin with is left as it is.
const MIN_SIDE_POINTS: f64 = 20.0;

/// No side of a pointer handed to the system is longer than this.
const MAX_SIDE: f64 = 256.0;

/// How many pixels of this display the system covers with one pixel of a pointer image.
fn display_pixels_per_image_pixel(window_scale: f64) -> f64 {
    // AppKit takes the image's size in points. Elsewhere a pointer image is in display pixels.
    if cfg!(target_os = "macos") {
        window_scale
    } else {
        1.0
    }
}

/// The size to hand a `width` by `height` pointer image to the system at.
///
/// `picture_scale` is how many pixels of this display one pixel of the picture covers, and
/// `window_scale` how many of them make a point.
pub fn size_for(width: u32, height: u32, picture_scale: f64, window_scale: f64) -> (u16, u16) {
    let (w, h) = (width.max(1) as f64, height.max(1) as f64);
    let long = w.max(h);
    let window_scale = if window_scale.is_finite() && window_scale > 0.0 { window_scale } else { 1.0 };
    let picture_scale = if picture_scale.is_finite() && picture_scale > 0.0 { picture_scale } else { 1.0 };
    // In pixels of this display: as the picture is scaled, but large enough to see.
    let least = (MIN_SIDE_POINTS * window_scale).min(long);
    let most = MAX_SIDE * display_pixels_per_image_pixel(window_scale);
    let shown_long = (long * picture_scale).max(least).min(most);
    let factor = shown_long / long / display_pixels_per_image_pixel(window_scale);
    let side = |v: f64| (v * factor).round().clamp(1.0, MAX_SIDE) as u16;
    (side(w), side(h))
}

/// Where a hot spot at `hot` of `side` pixels lies once that side is `new_side` pixels.
pub fn hot_spot(hot: u32, side: u32, new_side: u16) -> u16 {
    let side = side.max(1) as u64;
    let moved = (hot.min(side as u32 - 1) as u64 * 2 + 1) * new_side as u64 / (side * 2);
    moved.min(new_side.max(1) as u64 - 1) as u16
}

/// Which source pixels make up each destination pixel along one side, and how much of each.
fn taps(from: usize, to: usize) -> Vec<Vec<(usize, f32)>> {
    let ratio = from as f64 / to as f64;
    (0..to)
        .map(|d| {
            if to < from {
                // Smaller: every source pixel under the destination pixel, by how much of it is.
                let (start, end) = (d as f64 * ratio, (d + 1) as f64 * ratio);
                let last = (end.ceil() as usize).min(from);
                (start.floor() as usize..last)
                    .map(|s| (s, ((s as f64 + 1.0).min(end) - (s as f64).max(start)) as f32))
                    .filter(|&(_, weight)| weight > 0.0)
                    .collect()
            } else {
                // Larger: between the two nearest source pixels.
                let centre = ((d as f64 + 0.5) * ratio - 0.5).clamp(0.0, (from - 1) as f64);
                let low = centre.floor() as usize;
                let high = (low + 1).min(from - 1);
                let part = (centre - low as f64) as f32;
                vec![(low, 1.0 - part), (high, part)]
            }
        })
        .collect()
}

/// A `width` by `height` image of straight-alpha RGBA drawn again as `new_width` by
/// `new_height`. Colour is weighed by its alpha, so a transparent neighbour does not darken
/// the edge of the pointer.
pub fn resample(rgba: &[u8], width: usize, height: usize, new_width: usize, new_height: usize) -> Vec<u8> {
    assert_eq!(rgba.len(), width * height * 4);
    assert!(width > 0 && height > 0 && new_width > 0 && new_height > 0);
    let multiplied: Vec<[f32; 4]> = rgba
        .chunks_exact(4)
        .map(|p| {
            let alpha = p[3] as f32 / 255.0;
            [p[0] as f32 * alpha, p[1] as f32 * alpha, p[2] as f32 * alpha, p[3] as f32]
        })
        .collect();

    // Across, then down.
    let across = taps(width, new_width);
    let mut wide = vec![[0f32; 4]; new_width * height];
    for y in 0..height {
        for (x, parts) in across.iter().enumerate() {
            let total: f32 = parts.iter().map(|&(_, weight)| weight).sum();
            let out = &mut wide[y * new_width + x];
            for &(source, weight) in parts {
                let pixel = multiplied[y * width + source];
                for channel in 0..4 {
                    out[channel] += pixel[channel] * weight / total;
                }
            }
        }
    }
    let down = taps(height, new_height);
    let mut result = Vec::with_capacity(new_width * new_height * 4);
    for parts in &down {
        let total: f32 = parts.iter().map(|&(_, weight)| weight).sum();
        for x in 0..new_width {
            let mut out = [0f32; 4];
            for &(source, weight) in parts {
                let pixel = wide[source * new_width + x];
                for channel in 0..4 {
                    out[channel] += pixel[channel] * weight / total;
                }
            }
            let alpha = out[3].round().clamp(0.0, 255.0);
            if alpha == 0.0 {
                result.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let straight = |v: f32| (v * 255.0 / out[3]).round().clamp(0.0, 255.0) as u8;
                result.extend_from_slice(&[straight(out[0]), straight(out[1]), straight(out[2]), alpha as u8]);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One pixel of a pointer image on a display with `window_scale` pixels to the point.
    fn image_pixel(window_scale: f64) -> f64 {
        display_pixels_per_image_pixel(window_scale)
    }

    #[test]
    fn the_pointer_is_shown_at_the_scale_of_the_picture() {
        // A 64 pixel pointer of a screen shown a little larger than half its size, on a display
        // of one pixel to the point: about half.
        assert_eq!(size_for(64, 64, 0.55, 1.0), (35, 35));
        // The picture at its own size: the pointer as it came.
        assert_eq!(size_for(32, 32, 1.0, 1.0), (32, 32));
        // The picture enlarged: the pointer with it.
        assert_eq!(size_for(32, 32, 2.0, 1.0), (64, 64));
        // The shape of the image is kept.
        let (w, h) = size_for(34, 46, 0.7, 1.0);
        assert_eq!((w, h), (24, 32));
    }

    #[test]
    fn a_display_of_two_pixels_to_the_point_does_not_double_the_pointer() {
        // What the system draws is the image times `image_pixel`: that product is what has to
        // match the picture.
        let (w, _) = size_for(64, 64, 1.1, 2.0);
        let drawn = w as f64 * image_pixel(2.0);
        assert!((drawn - 64.0 * 1.1).abs() <= image_pixel(2.0), "{drawn}");
    }

    #[test]
    fn a_small_picture_does_not_make_the_pointer_too_small_to_use() {
        // A large screen in a small window: the pointer stops at the least size.
        let (w, h) = size_for(48, 48, 0.2, 1.0);
        assert_eq!((w, h), (20, 20));
        let (w, _) = size_for(48, 48, 0.2, 2.0);
        assert_eq!(w as f64 * image_pixel(2.0), 40.0);
        // A pointer that is smaller than that to begin with is not enlarged for it.
        assert_eq!(size_for(12, 12, 0.5, 1.0), (12, 12));
    }

    #[test]
    fn nonsense_is_not_believed() {
        assert_eq!(size_for(32, 32, f64::NAN, 1.0), (32, 32));
        assert_eq!(size_for(32, 32, 0.0, 1.0), (32, 32));
        assert_eq!(size_for(32, 32, 1.0, f64::INFINITY), (32, 32));
        let (w, h) = size_for(4000, 10, 50.0, 1.0);
        assert!(w <= 256 && h >= 1);
        assert_eq!(size_for(0, 0, 1.0, 1.0), (1, 1));
    }

    #[test]
    fn the_hot_spot_moves_with_the_image() {
        assert_eq!(hot_spot(0, 32, 16), 0);
        assert_eq!(hot_spot(31, 32, 16), 15);
        assert_eq!(hot_spot(16, 32, 16), 8);
        assert_eq!(hot_spot(10, 32, 64), 21);
        // Outside the image, or an image of nothing: still inside the new one.
        assert_eq!(hot_spot(99, 32, 16), 15);
        assert_eq!(hot_spot(5, 0, 8), 4);
        assert_eq!(hot_spot(3, 8, 1), 0);
    }

    #[test]
    fn halving_averages_and_keeps_the_colour_of_an_edge() {
        // Opaque white beside nothing: half as opaque, and still white.
        let image = [255, 255, 255, 255, 9, 9, 9, 0, 255, 255, 255, 255, 9, 9, 9, 0];
        assert_eq!(resample(&image, 2, 2, 1, 1), [255, 255, 255, 128]);
        // Nothing stays nothing, without a colour.
        assert_eq!(resample(&[7, 7, 7, 0, 7, 7, 7, 0], 2, 1, 1, 1), [0, 0, 0, 0]);
        // Red beside blue, both opaque.
        assert_eq!(resample(&[255, 0, 0, 255, 0, 0, 255, 255], 2, 1, 1, 1), [128, 0, 128, 255]);
    }

    #[test]
    fn every_size_gives_an_image_of_that_size() {
        let image: Vec<u8> = (0..7 * 5 * 4).map(|i| (i * 37 % 256) as u8).collect();
        for (w, h) in [(1, 1), (3, 2), (7, 5), (10, 9), (14, 10), (5, 13)] {
            let out = resample(&image, 7, 5, w, h);
            assert_eq!(out.len(), w * h * 4, "{w}x{h}");
        }
        // The same size changes nothing.
        let opaque: Vec<u8> = (0..4 * 4).flat_map(|i| [i as u8 * 10, 3, 200, 255]).collect();
        assert_eq!(resample(&opaque, 4, 4, 4, 4), opaque);
    }

    #[test]
    fn a_larger_image_keeps_solid_colour_solid() {
        let green = [0u8, 200, 0, 255].repeat(3 * 3);
        let out = resample(&green, 3, 3, 8, 7);
        assert!(out.chunks_exact(4).all(|p| p == [0, 200, 0, 255]));
    }
}
