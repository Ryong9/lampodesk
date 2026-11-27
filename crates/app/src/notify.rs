//! Telling the person at this machine, outside the window, that something happened: the
//! controller may be hidden behind its tray icon when a viewer connects.
//!
//! Windows shows a toast. Elsewhere this only writes to the log: nothing but Windows can be
//! connected to yet, and a notification on macOS needs an application bundle, which comes with
//! the macOS host.

/// Call once at start-up, before the first notification.
pub fn prepare() {
    #[cfg(windows)]
    if let Err(e) = native::register() {
        log::warn!("could not register the name notifications are shown under: {e}");
    }
}

/// Shows a notification with a title and one line under it.
pub fn show(title: &str, body: &str) {
    #[cfg(windows)]
    if let Err(e) = native::toast(title, body) {
        log::warn!("could not show a notification ({title}): {e}");
    }
    #[cfg(not(windows))]
    log::info!("{title}: {body}");
}

/// `text` as it may stand inside an XML element.
#[cfg_attr(not(windows), allow(dead_code))]
fn xml_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Control characters are not allowed in XML at all, escaped or not.
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// What Windows is asked to show: a title and one line of text.
#[cfg_attr(not(windows), allow(dead_code))]
fn toast_xml(title: &str, body: &str) -> String {
    format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
        xml_text(title),
        xml_text(body)
    )
}

#[cfg(windows)]
mod native {
    use windows::core::{w, Result, HSTRING};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::Win32::System::Registry::{RegCloseKey, RegCreateKeyW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, REG_SZ};

    /// The identity toasts are sent under. Windows only shows toasts from an identity it knows,
    /// and names them by what is registered for it.
    const APP_ID: &str = "Lampodesk.Controller";

    /// Makes the identity known to Windows, for this user, with the name to show beside a toast.
    /// A program that is not installed as a package has no other way to get one; an installer
    /// would write the same key.
    pub fn register() -> Result<()> {
        let name: Vec<u16> = "lampodesk".encode_utf16().chain(std::iter::once(0)).collect();
        let bytes: Vec<u8> = name.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        let mut key = HKEY::default();
        // SAFETY: the strings are NUL-terminated literals, `key` outlives the calls that use it
        // and is closed once, and `bytes` is a NUL-terminated UTF-16 string as REG_SZ requires.
        unsafe {
            RegCreateKeyW(HKEY_CURRENT_USER, w!("Software\\Classes\\AppUserModelId\\Lampodesk.Controller"), &mut key).ok()?;
            let set = RegSetValueExW(key, w!("DisplayName"), None, REG_SZ, Some(&bytes));
            let _ = RegCloseKey(key);
            set.ok()
        }
    }

    pub fn toast(title: &str, body: &str) -> Result<()> {
        let document = XmlDocument::new()?;
        document.LoadXml(&HSTRING::from(super::toast_xml(title, body)))?;
        let toast = ToastNotification::CreateToastNotification(&document)?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_from_outside_cannot_break_out_of_the_notification() {
        // An address comes from the host, which got it from the network.
        let xml = toast_xml("원격 접속 시작", "</text><actions>&\"'\u{0}\n");
        assert_eq!(
            xml,
            "<toast><visual><binding template=\"ToastGeneric\"><text>원격 접속 시작</text>\
             <text>&lt;/text&gt;&lt;actions&gt;&amp;&quot;&apos;  </text></binding></visual></toast>"
        );
        assert_eq!(xml.matches("<text>").count(), 2);
    }
}
