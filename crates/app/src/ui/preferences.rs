//! Only UI choices belong in the macOS preferences domain. Identity, credentials,
//! trust lists and history stay in the protected Application Support profile.
use std::{fs, io, path::{Path, PathBuf}, process::Command};

pub(super) const APPEARANCE: &str = "Appearance";
pub(super) const LOGIN_ANSWERED: &str = "LoginStartAnswered";

fn domain() -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("missing home directory"))?;
    Ok(PathBuf::from(home).join("Library/Preferences/com.lampodesk.app"))
}

// Use the defaults system rather than overwriting a plist managed by cfprefsd.
// The absolute domain also keeps disposable HOME profiles separate.
pub(super) fn read(key: &str) -> Option<String> {
    let out = Command::new("/usr/bin/defaults").arg("read").arg(domain().ok()?).arg(key).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub(super) fn write(key: &str, value: &str) -> io::Result<()> {
    let domain = domain()?;
    fs::create_dir_all(domain.parent().unwrap())?;
    let (kind, value) = if key == LOGIN_ANSWERED { ("-bool", "true") } else { ("-string", value) };
    let out = Command::new("/usr/bin/defaults").arg("write").arg(domain).args([key, kind, value]).output()?;
    if !out.status.success() {
        return Err(io::Error::other("macOS could not save the preference"));
    }
    Ok(())
}

pub(super) fn load_or_migrate(key: &str, legacy: &Path) -> Option<String> {
    if let Some(value) = read(key) {
        return Some(value);
    }
    let value = if key == LOGIN_ANSWERED && legacy.is_file() {
        "1".to_string()
    } else if key == APPEARANCE {
        let old = fs::read_to_string(legacy).ok()?;
        match old.trim() {
            "light" | "dark" | "system" => old.trim().to_owned(),
            _ => return None,
        }
    } else {
        return None;
    };
    if write(key, &value).is_ok() && read(key).as_ref() == Some(&value) {
        let _ = fs::remove_file(legacy);
    }
    Some(value)
}
