//! lampodesk's icon, drawn as pixels: a monitor shaped like a D with an L on its screen, on a
//! tile with rounded corners. `docs/icons` has the same pictures as SVG, and why they were chosen.
//!
//! It is drawn here rather than shipped as image files so that every program gets it at any
//! size it asks for, in any colour: the tray shows the remote connection with a white outline or filled screen,
//! the viewer how its connection is in the screen's.

/// The app's blue.
pub const BLUE: [u8; 3] = [0x33, 0x40, 0xB8];
const WHITE: [u8; 3] = [0xFF, 0xFF, 0xFF];

/// Samples taken along each side of a pixel, to smooth the edges.
const SAMPLES: u32 = 4;

/// The colours of one icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Look {
    pub tile: Option<[u8; 3]>,
    /// What the monitor's screen is filled with. `None` leaves the tile showing through.
    pub screen: Option<[u8; 3]>,
    /// The L on the screen.
    pub letter: Option<[u8; 3]>,
}

impl Look {
    /// The app's own icon.
    pub const APP: Self = Self::tile(BLUE);
    /// White monitor, letter and stand on a transparent background for the system tray.
    pub const TRAY: Self = Self { tile: None, screen: None, letter: Some(WHITE) };
    pub const TRAY_CONNECTED: Self = Self { tile: None, screen: Some(WHITE), letter: None };

    /// The app's icon on a tile of another colour, in white.
    pub const fn tile(tile: [u8; 3]) -> Self {
        Self { tile: Some(tile), screen: None, letter: Some(WHITE) }
    }

    /// The viewer's icon: the app's, its screen lit in the colour of the connection.
    pub const fn viewer(link: Link) -> Self {
        let (screen, letter) = match link {
            Link::Connecting => ([0xC9, 0xCE, 0xDA], [0x3D, 0x43, 0x52]),
            // A screen that is on: white, with the app's blue L.
            Link::Connected => (WHITE, BLUE),
            Link::Trouble => ([0xFF, 0xB5, 0x47], [0x5A, 0x2E, 0x00]),
        };
        Self { tile: Some(BLUE), screen: Some(screen), letter: Some(letter) }
    }
}

/// How a viewer's connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Link {
    /// Not yet showing the other machine: finding it, connecting, signing in, waiting for leave.
    #[default]
    Connecting,
    /// Showing it.
    Connected,
    /// It was showing, and the connection has stopped for now.
    Trouble,
}

/// Signed distance from a box centred at `centre` with half-sizes `half`, its right corners
/// rounded by `right` and its left ones by `left`.
fn box_distance(x: f32, y: f32, centre: (f32, f32), half: (f32, f32), left: f32, right: f32) -> f32 {
    let (px, py) = (x - centre.0, y - centre.1);
    let radius = if px > 0.0 { right } else { left };
    let (qx, qy) = (px.abs() - half.0 + radius, py.abs() - half.1 + radius);
    qx.max(qy).min(0.0) + qx.max(0.0).hypot(qy.max(0.0)) - radius
}

fn segment_distance(x: f32, y: f32, (ax, ay): (f32, f32), (bx, by): (f32, f32)) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let t = (((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    (x - (ax + t * dx)).hypot(y - (ay + t * dy))
}

/// The colour at (x, y), in units of 1/64 of the side, or `None` outside the tile.
fn sample(look: &Look, x: f32, y: f32) -> Option<[u8; 3]> {
    if box_distance(x, y, (32.0, 32.0), (30.0, 30.0), 14.0, 14.0) > 0.0 {
        return None;
    }
    // The monitor: 38 by 34, square on the left and round on the right like a D, outlined 6 wide.
    let monitor = box_distance(x, y, (33.0, 29.0), (19.0, 17.0), 0.0, 16.0);
    // The L: two strokes 5 wide with round ends.
    let letter = segment_distance(x, y, (22.0, 20.0), (22.0, 38.0)).min(segment_distance(x, y, (22.0, 38.0), (31.0, 38.0)));
    // The stand: a neck under the monitor and a foot with round ends.
    let stand = ((30.5..=35.5).contains(&x) && (46.0..=53.0).contains(&y)) || segment_distance(x, y, (25.0, 53.0), (41.0, 53.0)) <= 2.5;

    if monitor.abs() <= 3.0 || stand {
        Some(WHITE)
    } else if letter <= 2.5 {
        look.letter
    } else if monitor < 0.0 {
        look.screen.or(look.tile)
    } else {
        look.tile
    }
}

/// How much of the picture a macOS app icon takes up. Apple's icons are a rounded square of 824
/// in a picture of 1024, with room around it that the Dock and the app switcher rely on: an icon
/// that fills its picture is drawn larger than every other, and the switcher's highlight behind
/// it is hidden. The tile here is 60 of the drawing's 64.
pub const MACOS_SHARE: f32 = 824.0 / 1024.0 * 64.0 / 60.0;

/// The icon as `size` × `size` RGBA pixels, filling them.
pub fn rgba(look: &Look, size: u32) -> Vec<u8> {
    rgba_in(look, size, 1.0)
}

/// The icon as `size` × `size` RGBA pixels, drawn `share` of their width across and centred:
/// [`MACOS_SHARE`] for macOS's Dock and app switcher.
pub fn rgba_in(look: &Look, size: u32, share: f32) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    let share = share.clamp(0.1, 1.0);
    let margin = (1.0 - share) / 2.0;
    let to_drawing = |pixel: f32| (pixel / size as f32 - margin) / share * 64.0;
    for py in 0..size {
        for px in 0..size {
            let (mut sum, mut covered) = ([0u32; 3], 0u32);
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let x = to_drawing(px as f32 + (sx as f32 + 0.5) / SAMPLES as f32);
                    let y = to_drawing(py as f32 + (sy as f32 + 0.5) / SAMPLES as f32);
                    if let Some(colour) = sample(look, x, y) {
                        covered += 1;
                        for (total, c) in sum.iter_mut().zip(colour) {
                            *total += u32::from(c);
                        }
                    }
                }
            }
            let channel = |total: u32| if covered == 0 { 0 } else { ((total as f32) / covered as f32).round() as u8 };
            let alpha = (covered as f32 / (SAMPLES * SAMPLES) as f32 * 255.0).round() as u8;
            pixels.extend_from_slice(&[channel(sum[0]), channel(sum[1]), channel(sum[2]), alpha]);
        }
    }
    pixels
}

/// The icon as a PNG file, filling it.
pub fn png(look: &Look, size: u32) -> Result<Vec<u8>, png::EncodingError> {
    png_in(look, size, 1.0)
}

/// The icon as a PNG file, drawn `share` of its width across: see [`rgba_in`].
pub fn png_in(look: &Look, size: u32, share: f32) -> Result<Vec<u8>, png::EncodingError> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, size, size);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgba_in(look, size, share))?;
    Ok(bytes)
}

/// The sizes Windows picks from: title bars and small lists, the taskbar, Explorer's views.
pub const ICO_SIZES: [u32; 6] = [16, 24, 32, 48, 64, 256];

/// The icon as a Windows `.ico` file, one PNG image for each of [`ICO_SIZES`].
pub fn ico(look: &Look) -> Result<Vec<u8>, png::EncodingError> {
    let images = ICO_SIZES.iter().map(|&size| png(look, size)).collect::<Result<Vec<_>, _>>()?;
    let count = images.len() as u16;
    let mut file = Vec::new();
    // Reserved, type 1 (icon), number of images.
    for value in [0u16, 1, count] {
        file.extend_from_slice(&value.to_le_bytes());
    }
    let mut offset = 6 + 16 * u32::from(count);
    for (size, image) in ICO_SIZES.iter().zip(&images) {
        // A side of 256 is written as 0.
        let side = if *size >= 256 { 0 } else { *size as u8 };
        file.extend_from_slice(&[side, side, 0, 0]);
        // Colour planes, bits a pixel, bytes of the image, where it starts.
        file.extend_from_slice(&1u16.to_le_bytes());
        file.extend_from_slice(&32u16.to_le_bytes());
        file.extend_from_slice(&(image.len() as u32).to_le_bytes());
        file.extend_from_slice(&offset.to_le_bytes());
        offset += image.len() as u32;
    }
    for image in &images {
        file.extend_from_slice(image);
    }
    Ok(file)
}

/// For the build scripts of lampodesk's programs.
#[cfg(feature = "build")]
pub mod build {
    /// Gives the Windows executable being built the app's icon, which Explorer, shortcuts and a
    /// pinned taskbar button show before any window is open. Elsewhere, and when cross-building
    /// for Windows from another system, nothing is done: the resource compiler is Windows'.
    ///
    /// A missing resource compiler leaves the executable without an icon and says so; the
    /// program is the same either way.
    pub fn windows_executable() {
        println!("cargo:rerun-if-changed=build.rs");
        let for_windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
        #[cfg(windows)]
        if for_windows {
            if let Err(e) = embed() {
                println!("cargo:warning=the executable will have no icon: {e}");
            }
        }
        #[cfg(not(windows))]
        let _ = for_windows;
    }

    #[cfg(windows)]
    fn embed() -> Result<(), Box<dyn std::error::Error>> {
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").ok_or("OUT_DIR is not set")?);
        let path = out.join("lampodesk.ico");
        std::fs::write(&path, crate::ico(&crate::Look::APP)?)?;
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon(path.to_str().ok_or("OUT_DIR is not UTF-8")?);
        resource.compile()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(pixels: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * size + x) * 4) as usize;
        pixels[at..at + 4].try_into().unwrap()
    }

    fn opaque([r, g, b]: [u8; 3]) -> [u8; 4] {
        [r, g, b, 255]
    }

    #[test]
    fn the_app_icon_is_a_white_monitor_with_an_l_on_blue() {
        let size = 64;
        let app = rgba(&Look::APP, size);
        assert_eq!(app.len(), (size * size * 4) as usize);
        // The rounded corners are see-through; the edge in the middle is not.
        assert_eq!(pixel(&app, size, 0, 0)[3], 0);
        assert_eq!(pixel(&app, size, 63, 63)[3], 0);
        assert_eq!(pixel(&app, size, 2, 32)[3], 255);
        // The tile around the monitor is blue, and so is its empty screen.
        assert_eq!(pixel(&app, size, 5, 32), opaque(BLUE));
        assert_eq!(pixel(&app, size, 40, 28), opaque(BLUE));
        // The monitor's left edge, its round right side and its stand are white.
        assert_eq!(pixel(&app, size, 13, 28), opaque(WHITE));
        assert_eq!(pixel(&app, size, 51, 28), opaque(WHITE));
        assert_eq!(pixel(&app, size, 33, 52), opaque(WHITE));
        // The L: its upright and its foot.
        assert_eq!(pixel(&app, size, 21, 28), opaque(WHITE));
        assert_eq!(pixel(&app, size, 28, 37), opaque(WHITE));
        // The D's right corners are round: the box's corner itself is tile.
        assert_eq!(pixel(&app, size, 54, 11), opaque(BLUE));
    }

    #[test]
    fn the_viewer_lights_the_screen_in_the_colour_of_its_connection() {
        let size = 64;
        let looks = [Link::Connecting, Link::Connected, Link::Trouble].map(Look::viewer);
        for look in &looks {
            let pixels = rgba(look, size);
            assert_eq!(pixel(&pixels, size, 5, 32), opaque(BLUE), "the tile stays the app's");
            assert_eq!(pixel(&pixels, size, 40, 28), opaque(look.screen.unwrap()), "the screen is lit");
            assert_eq!(pixel(&pixels, size, 21, 28), opaque(look.letter.unwrap()), "the L stands out on it");
            assert_eq!(pixel(&pixels, size, 13, 28), opaque(WHITE), "the monitor is the app's");
        }
        // Each state looks different, and none like the app.
        for (i, a) in looks.iter().enumerate() {
            assert_ne!(rgba(a, 16), rgba(&Look::APP, 16));
            for b in &looks[i + 1..] {
                assert_ne!(rgba(a, 16), rgba(b, 16));
            }
        }
    }

    #[test]
    fn a_macos_icon_leaves_the_room_around_it_that_apples_do() {
        let size = 1024;
        let mac = rgba_in(&Look::APP, size, MACOS_SHARE);
        // The tile spans 824 of 1024 across the middle, as Apple's icons do: 100 clear each side.
        let row = 512;
        let opaque: Vec<u32> = (0..size).filter(|x| pixel(&mac, size, *x, row)[3] == 255).collect();
        let (first, last) = (*opaque.first().unwrap(), *opaque.last().unwrap());
        assert!((99..=101).contains(&first) && (922..=924).contains(&last), "the tile spans {first}..={last}");
        assert_eq!(pixel(&mac, size, 60, 512)[3], 0, "the room around it is clear");
        // Filling the picture, as for Windows, the tile nearly reaches the edges.
        let full = rgba(&Look::APP, size);
        assert_eq!(pixel(&full, size, 40, 512)[3], 255);
    }

    #[test]
    fn a_windows_icon_file_holds_every_size() {
        let file = ico(&Look::APP).unwrap();
        let word = |at: usize| u16::from_le_bytes([file[at], file[at + 1]]);
        let long = |at: usize| u32::from_le_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        assert_eq!((word(0), word(2), word(4)), (0, 1, ICO_SIZES.len() as u16));
        for (i, size) in ICO_SIZES.iter().enumerate() {
            let entry = 6 + 16 * i;
            let side = if *size == 256 { 0 } else { *size as u8 };
            assert_eq!((file[entry], file[entry + 1]), (side, side));
            let (len, at) = (long(entry + 8), long(entry + 12));
            assert!(at + len <= file.len(), "image {size} is inside the file");
            assert!(file[at..at + len].starts_with(b"\x89PNG"), "image {size} is a PNG");
        }
        // LAMPODESK_ICON_PREVIEW names a folder to write the pictures to, to look at them.
        if let Some(dir) = std::env::var_os("LAMPODESK_ICON_PREVIEW") {
            let dir = std::path::PathBuf::from(dir);
            std::fs::write(dir.join("app.ico"), &file).unwrap();
            for (name, look) in [
                ("app", Look::APP),
                ("viewer-connecting", Look::viewer(Link::Connecting)),
                ("viewer-connected", Look::viewer(Link::Connected)),
                ("viewer-trouble", Look::viewer(Link::Trouble)),
            ] {
                for size in [16, 32, 256] {
                    std::fs::write(dir.join(format!("{name}-{size}.png")), png(&look, size).unwrap()).unwrap();
                }
            }
        }
    }
}
