//! Starting the agent when this user logs in, so that after a restart the machine takes
//! connections again without anybody opening the window.
//!
//! What is started is the agent beside this controller, as the controller itself would start
//! it. Only this user's own entries are written: a LaunchAgent on macOS, the per-user `Run` key
//! on Windows. Neither needs an administrator, and either is removed by switching this off.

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

/// Sets the agent to start at login, or not. Takes effect at the next login; the agent that is
/// running now is left as it is.
pub fn set(on: bool) -> Result<()> {
    let program = std::fs::canonicalize(launch::sibling("lampodesk-agent")).unwrap_or_else(|_| launch::sibling("lampodesk-agent"));
    native::set(on, &program)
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

/// The command line Windows runs at login: the program, quoted for a path with spaces.
#[cfg_attr(not(windows), allow(dead_code))]
fn run_command(program: &str) -> String {
    format!("\"{program}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_windows_command_survives_spaces_in_the_path() {
        assert_eq!(run_command(r"C:\Program Files\lampodesk\lampodesk-agent.exe"), r#""C:\Program Files\lampodesk\lampodesk-agent.exe""#);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_launch_agent_runs_the_agent_once_in_the_users_session() {
        let plist = native::plist("/Applications/Lampodesk & Co.app/Contents/MacOS/lampodesk-agent");
        assert!(plist.contains("<string>/Applications/Lampodesk &amp; Co.app/Contents/MacOS/lampodesk-agent</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n\t<false/>"), "an agent asked to end stays ended");
        assert!(plist.contains("<string>Aqua</string>"), "only in a graphical session, where the screen is");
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
