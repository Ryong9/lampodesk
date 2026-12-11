//! lampodesk's icon, drawn as pixels: a monitor with an L on its screen, on a tile with rounded
//! corners. `docs/icons` has the same pictures as SVG, and why they were chosen.
//!
//! It is drawn here rather than shipped as image files so that every program gets it at any
//! size it asks for, in any colour. The controller's is the outline of the monitor with a white
//! L, and never changes. The viewer's screen is lit, in the colour of its connection. The tray
//! is the outline until a remote screen shows, with dots in place of the L while one is being
//! reached, and orange when one that was showing has stopped.

/// The app's blue.
pub const BLUE: [u8; 3] = [0x33, 0x40, 0xB8];
const WHITE: [u8; 3] = [0xFF, 0xFF, 0xFF];

/// Samples taken along each side of a pixel, to smooth the edges.
const SAMPLES: u32 = 4;

/// What is on the monitor's screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// The L of lampodesk.
    Letter,
    /// Three dots in a row: something is on its way.
    Dots,
}

/// The colours of one icon, and what its screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Look {
    pub tile: Option<[u8; 3]>,
    /// What the monitor's screen is filled with. `None` draws the monitor as a white outline,
    /// the tile showing through.
    pub screen: Option<[u8; 3]>,
    /// The colour of what is on the screen. `None` on a filled screen cuts it out of the screen.
    pub letter: Option<[u8; 3]>,
    pub mark: Mark,
}

/// The screen of something that was showing and has stopped: the viewer's, and the tray's.
const TROUBLE: [u8; 3] = [0xFF, 0xB5, 0x47];

impl Look {
    /// The app's own icon, the controller's: the white outline of a monitor with a white L, on
    /// blue. It never changes: the controller shows a connection in the tray, not here.
    pub const APP: Self = Self::tile(BLUE);
    /// A white outline of the monitor, with the letter and the stand, on a transparent
    /// background for the system tray.
    pub const TRAY: Self = Self { tile: None, screen: None, letter: Some(WHITE), mark: Mark::Letter };
    /// The tray's outline with dots for the L: a remote screen is being reached.
    pub const TRAY_CONNECTING: Self = Self { tile: None, screen: None, letter: Some(WHITE), mark: Mark::Dots };
    /// The tray's monitor filled, the L cut out of it: a remote screen is showing.
    pub const TRAY_CONNECTED: Self = Self { tile: None, screen: Some(WHITE), letter: None, mark: Mark::Letter };
    /// The tray's monitor filled with the viewer's orange: the remote screen has stopped.
    pub const TRAY_TROUBLE: Self = Self { tile: None, screen: Some(TROUBLE), letter: None, mark: Mark::Letter };

    /// The app's icon on a tile of another colour, in white.
    pub const fn tile(tile: [u8; 3]) -> Self {
        Self { tile: Some(tile), screen: None, letter: Some(WHITE), mark: Mark::Letter }
    }

    /// The viewer's icon: the app's monitor, its screen lit in the colour of the connection.
    /// White with the app's blue L when the other machine is showing.
    pub const fn viewer(link: Link) -> Self {
        let (screen, letter) = match link {
            Link::Connecting => ([0xC9, 0xCE, 0xDA], [0x3D, 0x43, 0x52]),
            Link::Connected => (WHITE, BLUE),
            Link::Trouble => (TROUBLE, [0x5A, 0x2E, 0x00]),
        };
        Self { tile: Some(BLUE), screen: Some(screen), letter: Some(letter), mark: Mark::Letter }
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

/// The monitor's screen: 46 by 33 with rounded corners, above the middle of the tile to leave
/// room for the stand.
const SCREEN_CENTRE: (f32, f32) = (32.0, 27.5);
const SCREEN_HALF: (f32, f32) = (23.0, 16.5);
const SCREEN_RADIUS: f32 = 7.0;
/// How wide the outline of a monitor that is not filled is.
const OUTLINE: f32 = 4.5;

/// A capital L of two strokes with round ends: the corners of its strokes' middle line, and
/// half the strokes' width.
struct Letter {
    top: (f32, f32),
    corner: (f32, f32),
    end: (f32, f32),
    half_width: f32,
}

impl Letter {
    /// An L `height` tall, `width` wide and `thickness` thick, where it looks centred on the
    /// screen. An L is heavy at the bottom left: centred by its box it looks low and to the
    /// left, centred by its weight too far the other way, so it is put halfway between.
    fn centred(height: f32, width: f32, thickness: f32) -> Self {
        let (upright, foot) = (thickness * height, (width - thickness) * thickness);
        let weight_x = (upright * thickness / 2.0 + foot * (width + thickness) / 2.0) / (upright + foot);
        let weight_y = (upright * height / 2.0 + foot * (height - thickness / 2.0)) / (upright + foot);
        let left = SCREEN_CENTRE.0 - (width / 2.0 + weight_x) / 2.0;
        let top = SCREEN_CENTRE.1 - (height / 2.0 + weight_y) / 2.0;
        let half = thickness / 2.0;
        Self {
            top: (left + half, top + half),
            corner: (left + half, top + height - half),
            end: (left + width - half, top + height - half),
            half_width: half,
        }
    }

    /// The L on a filled screen.
    fn on_screen() -> Self {
        Self::centred(21.0, 15.0, 6.0)
    }

    /// The L inside an outlined monitor, smaller to stay clear of the outline.
    fn in_outline() -> Self {
        Self::centred(16.0, 11.5, 4.6)
    }

    fn covers(&self, x: f32, y: f32) -> bool {
        segment_distance(x, y, self.top, self.corner).min(segment_distance(x, y, self.corner, self.end)) <= self.half_width
    }
}

/// Three dots in a row across the middle of the screen: how far apart their centres are, and
/// their radius. Larger on a filled screen, as the L is.
fn dots(filled: bool) -> (f32, f32) {
    if filled {
        (11.0, 3.4)
    } else {
        (9.5, 2.9)
    }
}

/// Whether what the screen shows covers (x, y).
fn mark_covers(mark: Mark, filled: bool, x: f32, y: f32) -> bool {
    match mark {
        Mark::Letter if filled => Letter::on_screen().covers(x, y),
        Mark::Letter => Letter::in_outline().covers(x, y),
        Mark::Dots => {
            let (apart, radius) = dots(filled);
            [-apart, 0.0, apart].iter().any(|dx| (x - SCREEN_CENTRE.0 - dx).hypot(y - SCREEN_CENTRE.1) <= radius)
        }
    }
}

/// The colour at (x, y), in units of 1/64 of the side, or `None` where nothing is drawn.
fn sample(look: &Look, x: f32, y: f32) -> Option<[u8; 3]> {
    if box_distance(x, y, (32.0, 32.0), (30.0, 30.0), 14.0, 14.0) > 0.0 {
        return None;
    }
    // The stand: a neck under the monitor and a foot with round ends.
    let stand = ((29.5..=34.5).contains(&x) && (44.0..=53.0).contains(&y)) || segment_distance(x, y, (25.0, 53.0), (39.0, 53.0)) <= 2.5;
    let monitor = box_distance(x, y, SCREEN_CENTRE, SCREEN_HALF, SCREEN_RADIUS, SCREEN_RADIUS);

    if monitor > 0.0 {
        return if stand { Some(WHITE) } else { look.tile };
    }
    match look.screen {
        // A lit screen with the L on it, or cut out of it.
        Some(screen) => {
            if mark_covers(look.mark, true, x, y) {
                look.letter
            } else {
                Some(screen)
            }
        }
        // An outline with the L inside.
        None => {
            if monitor >= -OUTLINE {
                Some(WHITE)
            } else if mark_covers(look.mark, false, x, y) {
                look.letter
            } else {
                look.tile
            }
        }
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
#[cfg(all(target_os = "macos", feature = "macos-look"))]
pub mod macos {
    //! What a lampodesk program with a window needs to look at home on macOS: an icon the
    //! system knows of, and a title bar like other applications'.
    //!
    //! # The icon of a bare executable
    //!
    //! An application in a bundle names its icon in the bundle. A bare executable has none, and
    //! macOS shows the one it has for every Unix program, a black tile that says "exec":
    //! on the corner of a minimized window in the Dock, in Finder, and wherever else the system
    //! draws the program rather than the program itself. What a running program sets as its
    //! application icon changes its Dock tile only.
    //!
    //! macOS lets a file carry an icon of its own, kept beside its contents and not in them.
    //! Giving the executable the app's icon there is what the system then shows for it.

    use std::path::Path;

    /// Whether `executable` is inside an application bundle, which brings its own icon.
    pub fn in_bundle(executable: &Path) -> bool {
        let mut parts = executable.components().rev().map(|c| c.as_os_str());
        // <name>.app/Contents/MacOS/<executable>
        parts.next().is_some()
            && parts.next().is_some_and(|c| c == "MacOS")
            && parts.next().is_some_and(|c| c == "Contents")
            && parts.next().is_some_and(|c| Path::new(c).extension().is_some_and(|e| e == "app"))
    }

    /// Gives this program's executable the icon `look`, unless it runs from a bundle. Called
    /// first thing, on the main thread: the system reads the icon when the program becomes an
    /// application, and a program that set it after that shows the old one until it runs again.
    ///
    /// The icon is kept in the file's extended attributes: the contents, and so the program's
    /// signature, are as they were. Where the file cannot be written (installed for every user,
    /// say) nothing changes and the program runs as before.
    pub fn mark_executable(look: &crate::Look) {
        let Ok(executable) = std::env::current_exe().and_then(std::fs::canonicalize) else { return };
        if in_bundle(&executable) {
            return;
        }
        let Some(path) = executable.to_str() else { return };
        let Ok(bytes) = crate::png_in(look, 512, crate::MACOS_SHARE) else { return };
        if !set_file_icon(path, &bytes) {
            log_once(path);
        }
    }

    fn set_file_icon(path: &str, png: &[u8]) -> bool {
        use objc2::runtime::AnyObject;
        use objc2::AllocAnyThread;
        let data = objc2_foundation::NSData::with_bytes(png);
        let Some(image) = objc2_app_kit::NSImage::initWithData(objc2_app_kit::NSImage::alloc(), &data) else { return false };
        let path = objc2_foundation::NSString::from_str(path);
        // SAFETY: `sharedWorkspace` returns the one workspace object, and
        // `setIcon:forFile:options:` takes an image, a path and option bits (none here) and
        // returns a BOOL. Both objects live across the call.
        unsafe {
            let workspace: *mut AnyObject = objc2::msg_send![objc2::class!(NSWorkspace), sharedWorkspace];
            if workspace.is_null() {
                return false;
            }
            objc2::msg_send![workspace, setIcon: &*image, forFile: &*path, options: 0usize]
        }
    }

    /// `NSWindowToolbarStyleUnifiedCompact`.
    const TOOLBAR_UNIFIED_COMPACT: isize = 4;
    /// `NSApplicationPresentationAutoHideMenuBar`, `…FullScreen` and `…AutoHideToolbar`.
    const AUTO_HIDE_MENU_BAR: usize = 1 << 2;
    const FULL_SCREEN: usize = 1 << 10;
    const AUTO_HIDE_TOOLBAR: usize = 1 << 11;

    /// Gives the window that holds `ns_view` the title bar of an application with a toolbar,
    /// the lower of the two kinds.
    ///
    /// A window with a title and nothing else gets the shortest title bar there is, 32 points,
    /// and its close, minimize and zoom buttons sit 9 points under the window's edge. Most
    /// applications have a toolbar, which makes the bar taller and puts the buttons lower and
    /// further in, and beside them a plain window's buttons look pushed up into the corner. An
    /// empty toolbar in the compact style is the smallest step to that look: a bar of 40
    /// points, the buttons 13 under the edge.
    ///
    /// In full screen a toolbar stays on show where a bare title bar slides away with the menu
    /// bar. The window is made to say that its toolbar hides with the menu bar too.
    ///
    /// # Safety
    /// `ns_view` is a live `NSView`, and this is the main thread.
    pub unsafe fn roomy_title_bar(ns_view: *mut std::ffi::c_void) {
        use objc2::rc::{Allocated, Retained};
        use objc2::runtime::AnyObject;
        let window: *mut AnyObject = objc2::msg_send![ns_view as *mut AnyObject, window];
        if window.is_null() {
            return;
        }
        let existing: *mut AnyObject = objc2::msg_send![window, toolbar];
        if !existing.is_null() {
            return;
        }
        // What the window was made to hold. The taller bar is to be added above it, not taken
        // out of it or, as AppKit does on its own, padded with the old bar's height as well.
        let content: *mut AnyObject = objc2::msg_send![window, contentView];
        let wanted: Option<objc2_foundation::NSRect> = (!content.is_null()).then(|| objc2::msg_send![content, frame]);

        let delegate: *mut AnyObject = objc2::msg_send![window, delegate];
        hide_toolbar_in_full_screen(delegate);

        let identifier = objc2_foundation::NSString::from_str("lampodesk");
        let allocated: Allocated<AnyObject> = objc2::msg_send![objc2::class!(NSToolbar), alloc];
        let toolbar: Retained<AnyObject> = objc2::msg_send![allocated, initWithIdentifier: &*identifier];
        // The style first: a toolbar put in before it is, for a moment, of the tall kind.
        let _: () = objc2::msg_send![window, setToolbarStyle: TOOLBAR_UNIFIED_COMPACT];
        // The window keeps the toolbar.
        let _: () = objc2::msg_send![window, setToolbar: &*toolbar];
        if let Some(wanted) = wanted {
            let _: () = objc2::msg_send![window, setContentSize: wanted.size];
        }
    }

    /// `-[NSWindowDelegate window:willUseFullScreenPresentationOptions:]` as it has to be typed.
    type PresentationOptions =
        extern "C-unwind" fn(*mut objc2::runtime::AnyObject, objc2::runtime::Sel, *mut objc2::runtime::AnyObject, usize) -> usize;

    /// The window delegate's own answer to what full screen is to look like, from before it
    /// was replaced, if it had one. Every window of a program has the same delegate class.
    static ASKED_BEFORE: std::sync::OnceLock<Option<PresentationOptions>> = std::sync::OnceLock::new();

    /// Adds "and the toolbar hides with the menu bar" to what full screen looks like. AppKit
    /// takes that only together with full screen and a menu bar that hides.
    fn with_hidden_toolbar(options: usize) -> usize {
        if options & FULL_SCREEN != 0 && options & AUTO_HIDE_MENU_BAR != 0 {
            options | AUTO_HIDE_TOOLBAR
        } else {
            options
        }
    }

    extern "C-unwind" fn presentation_options(
        this: *mut objc2::runtime::AnyObject,
        selector: objc2::runtime::Sel,
        window: *mut objc2::runtime::AnyObject,
        proposed: usize,
    ) -> usize {
        let options = match ASKED_BEFORE.get().copied().flatten() {
            Some(before) => before(this, selector, window, proposed),
            None => proposed,
        };
        with_hidden_toolbar(options)
    }

    /// Has the class of `delegate` answer `window:willUseFullScreenPresentationOptions:` with
    /// the toolbar hidden. The toolkit's delegate already answers; its answer is asked for
    /// first and added to. Done once: the class is the same for every window.
    ///
    /// # Safety
    /// `delegate` is a live object or null, and this is the main thread.
    unsafe fn hide_toolbar_in_full_screen(delegate: *mut objc2::runtime::AnyObject) {
        use objc2::runtime::{AnyClass, Imp};
        if delegate.is_null() || ASKED_BEFORE.get().is_some() {
            return;
        }
        let class = objc2::ffi::object_getClass(delegate.cast()) as *mut AnyClass;
        let selector = objc2::sel!(window:willUseFullScreenPresentationOptions:);
        let ours: Imp = std::mem::transmute(presentation_options as PresentationOptions);
        let method = objc2::ffi::class_getInstanceMethod(class, selector);
        if method.is_null() {
            // An unsigned long from an object, a selector, an object and an unsigned long.
            let _ = ASKED_BEFORE.set(None);
            objc2::ffi::class_addMethod(class, selector, ours, c"Q@:@Q".as_ptr());
        } else {
            // The old answer is kept before the new one can be asked for it.
            let before = objc2::ffi::method_getImplementation(method);
            let _ = ASKED_BEFORE.set(before.map(|imp| std::mem::transmute::<Imp, PresentationOptions>(imp)));
            objc2::ffi::method_setImplementation(method as *mut _, ours);
        }
    }

    /// Said on standard error, where a program started by hand shows it and one started by the
    /// system does not: no logger is up this early.
    fn log_once(path: &str) {
        if std::env::var_os("LAMPODESK_LOG").is_some() {
            eprintln!("the icon of {path} could not be set; minimized windows show the system's");
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_toolbar_hides_in_full_screen_only_where_appkit_takes_that() {
            // What macOS proposes for a window going full screen: the Dock and the menu bar
            // hide on their own.
            let proposed = FULL_SCREEN | AUTO_HIDE_MENU_BAR | (1 << 0);
            assert_eq!(with_hidden_toolbar(proposed), proposed | AUTO_HIDE_TOOLBAR);
            // Not full screen, or a menu bar that is hidden for good: left as it is, since
            // AppKit refuses the toolbar's option without the other two.
            assert_eq!(with_hidden_toolbar(0), 0);
            assert_eq!(with_hidden_toolbar(AUTO_HIDE_MENU_BAR), AUTO_HIDE_MENU_BAR);
            let games = FULL_SCREEN | (1 << 1) | (1 << 3);
            assert_eq!(with_hidden_toolbar(games), games);
        }

        #[test]
        fn a_program_in_a_bundle_is_told_from_a_bare_one() {
            assert!(in_bundle(Path::new("/Applications/Lampodesk.app/Contents/MacOS/lampodesk")));
            assert!(in_bundle(Path::new("/Users/someone/Applications/Lampodesk LAN.app/Contents/MacOS/lampodesk-viewer")));
            assert!(!in_bundle(Path::new("/usr/local/bin/lampodesk")));
            assert!(!in_bundle(Path::new("/Users/someone/dev/lampodesk/target/debug/lampodesk")));
            // A folder that only looks like part of one.
            assert!(!in_bundle(Path::new("/tmp/Contents/MacOS/lampodesk")));
            assert!(!in_bundle(Path::new("/tmp/Lampodesk.app/MacOS/lampodesk")));
            assert!(!in_bundle(Path::new("lampodesk")));
        }

        /// A file given the icon carries it in its attributes, with its contents untouched.
        #[test]
        fn a_file_takes_the_icon_beside_its_contents() {
            let path = std::env::temp_dir().join(format!("ldk-file-icon-{}", std::process::id()));
            std::fs::write(&path, b"not a program").unwrap();
            let png = crate::png_in(&crate::Look::APP, 512, crate::MACOS_SHARE).unwrap();
            let set = set_file_icon(path.to_str().unwrap(), &png);
            let contents = std::fs::read(&path).unwrap();
            let fork = std::fs::metadata(path.join("..namedfork/rsrc")).map(|m| m.len()).unwrap_or(0);
            let _ = std::fs::remove_file(&path);
            assert!(set, "the system took the icon");
            assert_eq!(contents, b"not a program");
            assert!(fork > 0, "the icon is in the file's resource fork");
        }
    }
}

#[cfg(feature = "build")]
pub mod build {
    //! For build scripts: what the system shows of the executable file itself, before any
    //! window is open. On Windows the icon and the version in the file's properties; on macOS
    //! the version in the information the file carries about itself.

    /// Marks the executable being built with the app's icon and this build's version.
    ///
    /// The icon is Windows' only: Explorer, shortcuts and a pinned taskbar button show it. It
    /// needs Windows' resource compiler, so nothing of it is done when building elsewhere, for
    /// Windows included. A missing resource compiler leaves the executable without icon and
    /// version and says so; the program is the same either way.
    pub fn executable() {
        mark(Some(&crate::Look::APP))
    }

    /// The same, with another of the icons: the viewer's executable has the viewer's.
    pub fn executable_as(look: &crate::Look) {
        mark(Some(look))
    }

    /// The version alone, for programs without a window: the host and the servers.
    pub fn executable_without_icon() {
        mark(None)
    }

    fn mark(look: Option<&crate::Look>) {
        println!("cargo:rerun-if-changed=build.rs");
        let target = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
        if target == "macos" {
            if let Err(e) = macos_info() {
                println!("cargo:warning=the executable will not carry its version: {e}");
            }
        }
        #[cfg(windows)]
        if target == "windows" {
            if let Err(e) = windows_resource(look) {
                println!("cargo:warning=the executable will have no icon and no version in its properties: {e}");
            }
        }
        #[cfg(not(windows))]
        let _ = look;
    }

    /// What the program is called where its file is described: the controller is the app itself.
    fn program() -> String {
        match std::env::var("CARGO_PKG_NAME").as_deref() {
            Ok("lampodesk-app") | Err(_) => "lampodesk".to_string(),
            Ok(name) => name.to_string(),
        }
    }

    /// macOS reads what a program says of itself from an Info.plist: beside it in an app
    /// bundle, or, for a bare executable as these are, from a section of the file. Finder's
    /// information window and Spotlight show the version from there. No identifier is given:
    /// the permissions macOS keeps for a program go by what it is signed as, and this is not to
    /// change that.
    fn macos_info() -> Result<(), Box<dyn std::error::Error>> {
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").ok_or("OUT_DIR is not set")?);
        let path = out.join("Info.plist");
        let plist = format!(
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                "<plist version=\"1.0\">\n<dict>\n",
                "\t<key>CFBundleInfoDictionaryVersion</key>\n\t<string>6.0</string>\n",
                "\t<key>CFBundleName</key>\n\t<string>{name}</string>\n",
                "\t<key>CFBundleShortVersionString</key>\n\t<string>{release}</string>\n",
                "\t<key>CFBundleVersion</key>\n\t<string>{version}</string>\n",
                "</dict>\n</plist>\n",
            ),
            name = program(),
            release = lampodesk_buildinfo::release(),
            version = lampodesk_buildinfo::VERSION,
        );
        std::fs::write(&path, plist)?;
        let path = path.to_str().ok_or("OUT_DIR is not UTF-8")?;
        if path.contains(',') {
            return Err("OUT_DIR has a comma in it".into());
        }
        println!("cargo:rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{path}");
        Ok(())
    }

    #[cfg(windows)]
    fn windows_resource(look: Option<&crate::Look>) -> Result<(), Box<dyn std::error::Error>> {
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").ok_or("OUT_DIR is not set")?);
        // The numbers of the file and product version come from the package's own, as the
        // resource compiler wants four numbers. The words beside them say the build exactly.
        let mut resource = winresource::WindowsResource::new();
        if let Some(look) = look {
            let path = out.join("lampodesk.ico");
            std::fs::write(&path, crate::ico(look)?)?;
            resource.set_icon(path.to_str().ok_or("OUT_DIR is not UTF-8")?);
        }
        let program = program();
        resource.set("ProductName", "lampodesk");
        resource.set("FileDescription", &program);
        resource.set("InternalName", &program);
        resource.set("OriginalFilename", &format!("{program}.exe"));
        resource.set("ProductVersion", lampodesk_buildinfo::VERSION);
        resource.set("FileVersion", lampodesk_buildinfo::VERSION);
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
    fn the_app_icon_is_a_white_outline_of_a_monitor_with_a_white_l_on_blue() {
        let size = 64;
        let app = rgba(&Look::APP, size);
        assert_eq!(app.len(), (size * size * 4) as usize);
        // The rounded corners are see-through; the edge in the middle is not.
        assert_eq!(pixel(&app, size, 0, 0)[3], 0);
        assert_eq!(pixel(&app, size, 63, 63)[3], 0);
        assert_eq!(pixel(&app, size, 2, 32)[3], 255);
        // The tile around the monitor is blue, and so is its screen.
        assert_eq!(pixel(&app, size, 5, 32), opaque(BLUE));
        assert_eq!(pixel(&app, size, 32, 7), opaque(BLUE));
        assert_eq!(pixel(&app, size, 44, 20), opaque(BLUE));
        assert_eq!(pixel(&app, size, 20, 36), opaque(BLUE));
        // The monitor's outline on every side, and the stand under it, are white.
        assert_eq!(pixel(&app, size, 10, 27), opaque(WHITE));
        assert_eq!(pixel(&app, size, 53, 27), opaque(WHITE));
        assert_eq!(pixel(&app, size, 32, 12), opaque(WHITE));
        assert_eq!(pixel(&app, size, 32, 42), opaque(WHITE));
        assert_eq!(pixel(&app, size, 32, 48), opaque(WHITE));
        assert_eq!(pixel(&app, size, 30, 53), opaque(WHITE));
        // The L: its upright and its foot, white, and the screen in its crook.
        assert_eq!(pixel(&app, size, 29, 26), opaque(WHITE));
        assert_eq!(pixel(&app, size, 34, 32), opaque(WHITE));
        assert_eq!(pixel(&app, size, 35, 24), opaque(BLUE));
        // The monitor's corners are round: the box's corner itself is tile.
        assert_eq!(pixel(&app, size, 9, 11), opaque(BLUE));
        assert_eq!(pixel(&app, size, 54, 43), opaque(BLUE));
    }

    #[test]
    fn the_viewer_showing_a_screen_is_a_white_screen_with_a_blue_l_on_blue() {
        let size = 64;
        let lit = rgba(&Look::viewer(Link::Connected), size);
        assert_eq!(pixel(&lit, size, 5, 32), opaque(BLUE));
        // The screen is white from edge to edge, and so is the stand under it.
        assert_eq!(pixel(&lit, size, 10, 27), opaque(WHITE));
        assert_eq!(pixel(&lit, size, 53, 27), opaque(WHITE));
        assert_eq!(pixel(&lit, size, 44, 20), opaque(WHITE));
        assert_eq!(pixel(&lit, size, 32, 48), opaque(WHITE));
        // The L: its upright and its foot, and the screen in its crook.
        assert_eq!(pixel(&lit, size, 28, 24), opaque(BLUE));
        assert_eq!(pixel(&lit, size, 36, 33), opaque(BLUE));
        assert_eq!(pixel(&lit, size, 36, 24), opaque(WHITE));
    }

    #[test]
    fn the_l_looks_centred_on_the_screen() {
        // Centred by its box the L would sit low and left of where it looks centred; by its
        // weight, high and right. Its box is a little up and right of the screen's centre.
        let letter = Letter::on_screen();
        let box_centre = ((letter.top.0 + letter.end.0) / 2.0, (letter.top.1 + letter.corner.1) / 2.0);
        assert!(box_centre.0 > SCREEN_CENTRE.0 && box_centre.0 - SCREEN_CENTRE.0 < 2.0, "{box_centre:?}");
        assert!(box_centre.1 < SCREEN_CENTRE.1 && SCREEN_CENTRE.1 - box_centre.1 < 2.0, "{box_centre:?}");
        // Both sizes stay on the screen, the small one clear of the outline.
        for (letter, inset) in [(Letter::on_screen(), 0.0), (Letter::in_outline(), OUTLINE)] {
            let (left, right) = (letter.top.0 - letter.half_width, letter.end.0 + letter.half_width);
            let (top, bottom) = (letter.top.1 - letter.half_width, letter.corner.1 + letter.half_width);
            assert!(left > SCREEN_CENTRE.0 - SCREEN_HALF.0 + inset + 1.0 && right < SCREEN_CENTRE.0 + SCREEN_HALF.0 - inset - 1.0);
            assert!(top > SCREEN_CENTRE.1 - SCREEN_HALF.1 + inset + 1.0 && bottom < SCREEN_CENTRE.1 + SCREEN_HALF.1 - inset - 1.0);
        }
    }

    #[test]
    fn the_viewer_shows_its_connection_in_the_colour_of_the_screen() {
        let size = 64;
        let looks = [Link::Connecting, Link::Connected, Link::Trouble].map(Look::viewer);
        for look in &looks {
            let pixels = rgba(look, size);
            assert_eq!(pixel(&pixels, size, 5, 32), opaque(BLUE), "the tile stays the app's");
            assert_eq!(pixel(&pixels, size, 44, 20), opaque(look.screen.unwrap()), "the screen has the colour");
            assert_eq!(pixel(&pixels, size, 10, 27), opaque(look.screen.unwrap()), "to its edge");
            assert_eq!(pixel(&pixels, size, 28, 24), opaque(look.letter.unwrap()), "the L stands out on it");
            assert_eq!(pixel(&pixels, size, 32, 48), opaque(WHITE), "the stand is the app's");
        }
        // Each state looks different, and none like the app: the controller and a viewer sit
        // side by side in the Dock and the taskbar.
        for (i, a) in looks.iter().enumerate() {
            assert_ne!(rgba(a, 16), rgba(&Look::APP, 16));
            for b in &looks[i + 1..] {
                assert_ne!(rgba(a, 16), rgba(b, 16));
            }
        }
    }

    #[test]
    fn the_tray_tells_four_things_apart_on_nothing() {
        let size = 64;
        let idle = rgba(&Look::TRAY, size);
        let reaching = rgba(&Look::TRAY_CONNECTING, size);
        let lit = rgba(&Look::TRAY_CONNECTED, size);
        let stopped = rgba(&Look::TRAY_TROUBLE, size);
        for pixels in [&idle, &reaching, &lit, &stopped] {
            assert_eq!(pixel(pixels, size, 5, 32)[3], 0, "no tile");
            assert_eq!(pixel(pixels, size, 32, 48), opaque(WHITE), "the stand");
        }
        for pixels in [&idle, &reaching, &lit] {
            assert!(pixels.chunks_exact(4).filter(|p| p[3] > 0).all(|p| p[..3] == WHITE), "nothing but white");
            assert_eq!(pixel(pixels, size, 10, 27), opaque(WHITE), "the monitor's edge");
        }
        // Idle: an outline, the L white inside it, the rest of the screen clear.
        assert_eq!(pixel(&idle, size, 44, 20)[3], 0);
        assert_eq!(pixel(&idle, size, 29, 26), opaque(WHITE));
        // Reaching a remote screen: the outline, and three dots where the L was.
        assert_eq!(pixel(&reaching, size, 44, 20)[3], 0);
        for x in [22, 32, 41] {
            assert_eq!(pixel(&reaching, size, x, 27), opaque(WHITE), "a dot at {x}");
        }
        assert_eq!(pixel(&reaching, size, 27, 27)[3], 0, "clear between the dots");
        assert_eq!(pixel(&reaching, size, 29, 21)[3], 0, "no L");
        // Showing a remote screen: filled, the L cut out.
        assert_eq!(pixel(&lit, size, 44, 20), opaque(WHITE));
        assert_eq!(pixel(&lit, size, 28, 24)[3], 0);
        // Stopped: filled with the orange the viewer's screen has then, the L cut out.
        assert_eq!(pixel(&stopped, size, 44, 20), opaque(TROUBLE));
        assert_eq!(pixel(&stopped, size, 10, 27), opaque(TROUBLE));
        assert_eq!(pixel(&stopped, size, 28, 24)[3], 0);
        assert_eq!(Look::viewer(Link::Trouble).screen, Some(TROUBLE), "the same orange as the viewer's");
        // No two of them look alike at the size a tray draws them.
        let all = [&Look::TRAY, &Look::TRAY_CONNECTING, &Look::TRAY_CONNECTED, &Look::TRAY_TROUBLE];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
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
                ("tray", Look::TRAY),
                ("tray-connecting", Look::TRAY_CONNECTING),
                ("tray-connected", Look::TRAY_CONNECTED),
                ("tray-trouble", Look::TRAY_TROUBLE),
            ] {
                for size in [16, 32, 256] {
                    std::fs::write(dir.join(format!("{name}-{size}.png")), png(&look, size).unwrap()).unwrap();
                }
            }
        }
    }
}
