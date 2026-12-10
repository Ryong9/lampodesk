//! What the viewer remembers about its own window from one session to the next.
//!
//! It is kept in a file of its own beside the configuration. The configuration holds the host's
//! identity and password and is rewritten by the agent; a viewer that saved it back to remember
//! where a tab was could undo a change the agent made meanwhile.

use std::path::{Path, PathBuf};

use crate::overlay::HANDLE_DEFAULT;
use crate::shortcuts::{Function, Shortcuts};

const HANDLE_KEY: &str = "fullscreen_handle";
const SYSTEM_KEYS_KEY: &str = "system_keys";
/// What the key of a function's shortcuts starts with: `shortcut_hangul` and so on.
const SHORTCUT_KEY: &str = "shortcut_";

#[derive(Debug, Clone, PartialEq)]
pub struct Prefs {
    /// Where the full-screen tab sits along the right edge, as a share of the height.
    pub handle_at: f32,
    /// When the keys Windows keeps for itself (the Windows key, Alt+Tab and the like) are
    /// taken from it and sent to the remote machine.
    pub system_keys: SystemKeys,
    /// The key combinations the viewer keeps for itself.
    pub shortcuts: Shortcuts,
}

impl Default for Prefs {
    fn default() -> Self {
        Self { handle_at: HANDLE_DEFAULT, system_keys: SystemKeys::FullScreen, shortcuts: Shortcuts::default() }
    }
}

/// When the keys Windows keeps for itself go to the remote machine, the window having the
/// keyboard. In a window they switch this PC's windows, as they would anywhere else; a full
/// screen is all remote machine, and there they go to it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SystemKeys {
    FullScreen,
    Always,
    Never,
}

impl SystemKeys {
    /// Whether the keys are taken, the window being in full screen or not.
    pub fn taken(self, fullscreen: bool) -> bool {
        match self {
            Self::FullScreen => fullscreen,
            Self::Always => true,
            Self::Never => false,
        }
    }

    pub const ALL: [Self; 3] = [Self::FullScreen, Self::Always, Self::Never];

    fn name(self) -> &'static str {
        match self {
            Self::FullScreen => "fullscreen",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.name() == name)
    }
}

/// The file that goes with the configuration at `config_path`.
pub fn path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("viewer-window.toml")
}

/// Reads the file. Anything missing or unreadable is left at its default: nothing here is worth
/// refusing to start over.
pub fn load(path: &Path) -> Prefs {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Prefs::default(),
        Err(e) => {
            log::warn!("could not read {}: {e}", path.display());
            Prefs::default()
        }
    }
}

pub fn save(path: &Path, prefs: &Prefs) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, format(prefs))
}

fn format(prefs: &Prefs) -> String {
    let mut text = format!(
        "# Written by lampodesk-viewer.\n{HANDLE_KEY} = {:.4}\n{SYSTEM_KEYS_KEY} = {}\n",
        prefs.handle_at,
        prefs.system_keys.name()
    );
    for function in Function::ALL {
        text.push_str(&format!("{SHORTCUT_KEY}{} = \"{}\"\n", function.name(), prefs.shortcuts.stored(function)));
    }
    text
}

/// The file is `key = value` lines, which is also TOML; the viewer has no other use for a TOML
/// reader.
fn parse(text: &str) -> Prefs {
    let mut prefs = Prefs::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        match key.trim() {
            HANDLE_KEY => match value.trim().parse::<f32>() {
                Ok(at) if (0.0..=1.0).contains(&at) => prefs.handle_at = at,
                _ => log::warn!("ignoring {HANDLE_KEY} = {}: not a share between 0 and 1", value.trim()),
            },
            SYSTEM_KEYS_KEY => match SystemKeys::from_name(value.trim()) {
                Some(mode) => prefs.system_keys = mode,
                None => log::warn!("ignoring {SYSTEM_KEYS_KEY} = {}: not fullscreen, always or never", value.trim()),
            },
            key => {
                let function = key.strip_prefix(SHORTCUT_KEY).and_then(|name| Function::ALL.into_iter().find(|f| f.name() == name));
                if let Some(function) = function {
                    prefs.shortcuts.read(function, value.trim().trim_matches('"'));
                }
            }
        }
    }
    prefs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_saved_is_read_back() {
        let dir = std::env::temp_dir().join(format!("ldk-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = path(&dir.join("config.toml"));
        assert_eq!(file, dir.join("viewer-window.toml"));

        assert_eq!(load(&file), Prefs::default(), "no file yet");
        let mut shortcuts = Shortcuts::default();
        for system_keys in SystemKeys::ALL {
            let prefs = Prefs { handle_at: 0.6875, system_keys, shortcuts: shortcuts.clone() };
            save(&file, &prefs).unwrap();
            assert_eq!(load(&file), prefs);
            // One more each time round: none, one of one function, two of two.
            let (function, line) = if shortcuts == Shortcuts::default() {
                (Function::Hangul, "Shift+Space")
            } else {
                (Function::Disconnect, "Ctrl+Shift+F12, Ctrl+Alt+Q")
            };
            shortcuts.read(function, line);
        }
        assert_eq!(load(&file).shortcuts.stored(Function::Hangul), "Shift+Space");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_file_falls_back_to_the_default() {
        for text in [
            "",
            "nonsense",
            "fullscreen_handle = high",
            "fullscreen_handle = 1.5",
            "fullscreen_handle = NaN",
            "other = 0.2",
            "system_keys = true",
        ] {
            assert_eq!(parse(text), Prefs::default(), "{text:?}");
        }
        assert_eq!(
            parse("# note\nother = 1\n fullscreen_handle=0.25 \nsystem_keys = never"),
            Prefs { handle_at: 0.25, system_keys: SystemKeys::Never, shortcuts: Shortcuts::default() }
        );
        // A shortcut that cannot be one is left out, and the rest of the file still counts.
        let prefs = parse("shortcut_hangul = \"A, Shift+Space\"\nshortcut_other = \"F9\"\nshortcut_files = F9\nsystem_keys = always");
        assert_eq!(prefs.shortcuts.stored(Function::Hangul), "Shift+Space");
        assert_eq!(prefs.shortcuts.stored(Function::Files), "F9");
        assert_eq!(prefs.system_keys, SystemKeys::Always);
    }

    #[test]
    fn the_system_keys_are_taken_in_full_screen_by_default() {
        let mode = Prefs::default().system_keys;
        assert_eq!((mode.taken(false), mode.taken(true)), (false, true));
        assert_eq!((SystemKeys::Always.taken(false), SystemKeys::Always.taken(true)), (true, true));
        assert_eq!((SystemKeys::Never.taken(false), SystemKeys::Never.taken(true)), (false, false));
    }
}
