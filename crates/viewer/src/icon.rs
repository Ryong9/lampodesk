//! The viewer's icon: the app's, its screen lit in the colour of the connection. It changes as the
//! connection does, so that the taskbar or the Dock tells whether the other machine is showing.

use lampodesk_icon::{Link, Look};

/// The icon of the viewer's window, where the system shows one (Windows' title bar and taskbar).
pub fn window_icon(link: Link) -> Option<winit::window::Icon> {
    const SIZE: u32 = 64;
    winit::window::Icon::from_rgba(lampodesk_icon::rgba(&Look::viewer(link), SIZE), SIZE, SIZE).ok()
}

/// Puts the icon in the Dock. A bare executable has none of its own, and macOS shows a blank
/// one for it. Only the main thread may do this.
#[cfg(target_os = "macos")]
pub fn show_in_dock(link: Link) {
    use objc2::AllocAnyThread;
    let Some(main_thread) = objc2::MainThreadMarker::new() else { return };
    // With the room around it that every macOS app's icon has.
    let bytes = match lampodesk_icon::png_in(&Look::viewer(link), 512, lampodesk_icon::MACOS_SHARE) {
        Ok(bytes) => bytes,
        Err(e) => {
            log::warn!("drawing the icon: {e}");
            return;
        }
    };
    let data = objc2_foundation::NSData::with_bytes(&bytes);
    let Some(image) = objc2_app_kit::NSImage::initWithData(objc2_app_kit::NSImage::alloc(), &data) else { return };
    let app = objc2_app_kit::NSApplication::sharedApplication(main_thread);
    // SAFETY: on the main thread, with an image that lives as long as the call.
    unsafe { app.setApplicationIconImage(Some(&image)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_state_has_a_window_icon() {
        for link in [Link::Connecting, Link::Connected, Link::Trouble] {
            assert!(window_icon(link).is_some(), "{link:?}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn appkit_takes_the_icon_for_the_dock() {
        use objc2::AllocAnyThread;
        let data = objc2_foundation::NSData::with_bytes(&lampodesk_icon::png(&Look::viewer(Link::Connected), 512).unwrap());
        let image = objc2_app_kit::NSImage::initWithData(objc2_app_kit::NSImage::alloc(), &data);
        let size = image.expect("an image AppKit can read").size();
        assert_eq!((size.width, size.height), (512.0, 512.0));
    }
}
