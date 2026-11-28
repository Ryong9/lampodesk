//! Injecting the viewer's mouse and keyboard input into this machine.

#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod win;

use lampodesk_proto as proto;

use crate::video::DisplayRect;

/// Platform input injection. Positions are normalised to the captured display.
pub trait Injector: Send {
    fn mouse_move(&mut self, display: DisplayRect, x: f32, y: f32);
    fn mouse_button(&mut self, display: DisplayRect, button: proto::Button, down: bool, x: f32, y: f32);
    fn mouse_wheel(&mut self, dx: f32, dy: f32);
    /// `usb` is `(usage page << 16) | usage`.
    fn key(&mut self, usb: u32, down: bool);
    /// Releases every key and button this injector is holding down. Called when a session ends,
    /// so a dropped connection can never leave a modifier stuck on the host.
    fn release_all(&mut self);
}

pub fn create() -> anyhow::Result<Box<dyn Injector>> {
    #[cfg(windows)]
    {
        Ok(Box::new(win::WinInjector::new()))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(mac::MacInjector::new()?))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        anyhow::bail!("input injection is not implemented for this platform yet")
    }
}

/// Splits a USB code as sent on the wire into (usage page, usage).
pub(crate) fn split_usb(usb: u32) -> (u16, u16) {
    ((usb >> 16) as u16, usb as u16)
}

/// Clamps a normalised coordinate; a NaN from a misbehaving peer becomes the centre.
pub(crate) fn unit(v: f32) -> f64 {
    if v.is_nan() {
        0.5
    } else {
        v.clamp(0.0, 1.0) as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_codes_split_into_page_and_usage() {
        assert_eq!(split_usb(0x07_0004), (0x07, 0x04));
        assert_eq!(split_usb(0x0c_00cd), (0x0c, 0xcd));
    }

    #[test]
    fn hostile_coordinates_are_contained() {
        assert_eq!(unit(-3.0), 0.0);
        assert_eq!(unit(7.5), 1.0);
        assert_eq!(unit(f32::NAN), 0.5);
        assert_eq!(unit(f32::INFINITY), 1.0);
        assert_eq!(unit(0.25), 0.25);
    }
}
