//! Starting the agent when this user logs in, so that after a restart the machine takes
//! connections again without anybody opening the window.
//!
//! What is started is the agent beside this controller, as the controller itself would start
//! it. Only this user's own entries are written: a LaunchAgent on macOS, the per-user `Run` key
//! on Windows. Neither needs an administrator, and either is removed by switching this off.
//!
//! On Windows the `Run` key names this controller with [`START_AGENT`], not the agent: the agent
//! is a console program, and started by Windows at login it would come with a console window
//! that ends it when closed. The controller starts it out of sight and goes, without a window.

use anyhow::Result;

use crate::launch;

/// Whether this system has a way to start the agent at login that this build knows.
pub fn supported() -> bool {
    cfg!(any(windows, target_os = "macos"))
}

/// Whether the agent is set to start at login.
pub fn enabled() -> bool {
    native::enabled()
}

/// The controller's argument for starting the agent and going, as Windows runs it at login.
pub const START_AGENT: &str = "--start-agent";

/// Sets the agent to start at login, or not. Takes effect at the next login; the agent that is
/// running now is left as it is.
pub fn set(on: bool) -> Result<()> {
    // Windows runs this controller, which starts the agent; macOS runs the agent itself.
    let name = if cfg!(windows) { "lampodesk" } else { "lampodesk-agent" };
    let program = std::fs::canonicalize(launch::sibling(name)).map(plain).unwrap_or_else(|_| launch::sibling(name));
    native::set(on, &program)
}

/// The path without the `\\?\` that Windows puts before a full path made canonical: what runs
/// the command at login is not bound to take it. Network paths keep it, having no plain form.
fn plain(path: std::path::PathBuf) -> std::path::PathBuf {
    match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with(r"UNC\") => rest.into(),
        _ => path,
    }
}

/// Writes the login entry again if there is one, so that one made by an earlier version, or for
/// a controller since moved, starts the agent the way this one does.
pub fn refresh() {
    if cfg!(windows) && enabled() {
        if let Err(e) = set(true) {
            log::warn!("could not bring the login entry up to date: {e:#}");
        }
    }
}

#[cfg(target_os = "macos")]
mod native {
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};

    const LABEL: &str = "com.lampodesk.agent";

    fn plist_path() -> Option<PathBuf> {
        dirs_home().map(|home| home.join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
    }

    fn dirs_home() -> Option<PathBuf> {
        std::env::var_os("HOME").map(PathBuf::from)
    }

    pub fn enabled() -> bool {
        plist_path().is_some_and(|path| path.exists())
    }

    pub fn set(on: bool, program: &Path) -> Result<()> {
        let path = plist_path().context("there is no home folder to put a LaunchAgent in")?;
        if !on {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("removing {}", path.display())),
                _ => Ok(()),
            };
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        std::fs::write(&path, plist(&program.to_string_lossy())).with_context(|| format!("writing {}", path.display()))
    }

    /// The LaunchAgent: run the agent once at login, in the user's graphical session (the screen
    /// can only be captured there), and do not start it again if it ends, which it only does
    /// when asked to.
    pub(super) fn plist(program: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>AssociatedBundleIdentifiers</key>
	<array>
		<string>com.lampodesk.app</string>
	</array>
	<key>ProgramArguments</key>
	<array>
		<string>{}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<false/>
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
"#,
            escape(program)
        )
    }

    fn escape(text: &str) -> String {
        text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }
}

#[cfg(windows)]
mod native {
    use std::path::Path;

    use anyhow::{bail, Result};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ};

    const RUN: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    const NAME: PCWSTR = w!("lampodesk-agent");

    pub fn enabled() -> bool {
        // SAFETY: the key and value names are NUL-terminated literals; no data is asked for.
        unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN, NAME, RRF_RT_REG_SZ, None, None, None) == ERROR_SUCCESS }
    }

    pub fn set(on: bool, program: &Path) -> Result<()> {
        if !on {
            // SAFETY: as above.
            let result = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, NAME) };
            if result != ERROR_SUCCESS && result != ERROR_FILE_NOT_FOUND {
                bail!("could not remove the agent from the programs started at login ({result:?})");
            }
            return Ok(());
        }
        let command = super::run_command(&program.to_string_lossy());
        let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 string, as REG_SZ requires, and outlives the
        // call; its length is given in bytes.
        let result = unsafe {
            RegSetKeyValueW(HKEY_CURRENT_USER, RUN, NAME, REG_SZ.0, Some(wide.as_ptr().cast()), (wide.len() * 2) as u32)
        };
        if result != ERROR_SUCCESS {
            bail!("could not add the agent to the programs started at login ({result:?})");
        }
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod native {
    use std::path::Path;

    use anyhow::{bail, Result};

    pub fn enabled() -> bool {
        false
    }

    pub fn set(_on: bool, _program: &Path) -> Result<()> {
        bail!("starting the agent at login is not supported on this system")
    }
}

/// The command line Windows runs at login: the controller, quoted for a path with spaces, told to
/// start this user's agent.
#[cfg_attr(not(windows), allow(dead_code))]
fn run_command(program: &str) -> String {
    format!("\"{program}\" {START_AGENT} {}", launch::USER_MODE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_windows_command_survives_spaces_in_the_path() {
        assert_eq!(
            run_command(r"C:\Program Files\lampodesk\lampodesk.exe"),
            r#""C:\Program Files\lampodesk\lampodesk.exe" --start-agent --user-mode"#
        );
    }

    #[test]
    fn the_login_entry_names_a_plain_path() {
        use std::path::PathBuf;
        assert_eq!(plain(r"\\?\C:\Users\A B\lampodesk.exe".into()), PathBuf::from(r"C:\Users\A B\lampodesk.exe"));
        assert_eq!(plain(r"\\?\UNC\server\share\lampodesk.exe".into()), PathBuf::from(r"\\?\UNC\server\share\lampodesk.exe"));
        assert_eq!(plain("/Applications/lampodesk.app".into()), PathBuf::from("/Applications/lampodesk.app"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_launch_agent_runs_the_agent_once_in_the_users_session() {
        let plist = native::plist("/Applications/Lampodesk & Co.app/Contents/MacOS/lampodesk-agent");
        assert!(plist.contains("<string>/Applications/Lampodesk &amp; Co.app/Contents/MacOS/lampodesk-agent</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n\t<false/>"), "an agent asked to end stays ended");
        assert!(plist.contains("<string>Aqua</string>"), "only in a graphical session, where the screen is");
        assert!(plist.contains("<key>AssociatedBundleIdentifiers</key>") && plist.contains("<string>com.lampodesk.app</string>"));
        // A property list macOS can read.
        let dir = std::env::temp_dir().join(format!("ldk-autostart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("agent.plist");
        std::fs::write(&file, &plist).unwrap();
        let lint = std::process::Command::new("plutil").arg("-lint").arg(&file).output().unwrap();
        assert!(lint.status.success(), "{}", String::from_utf8_lossy(&lint.stdout));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
