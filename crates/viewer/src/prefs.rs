//! What the viewer remembers about its own window from one session to the next.
//!
//! It is kept in a file of its own beside the configuration. The configuration holds the host's
//! identity and password and is rewritten by the agent; a viewer that saved it back to remember
//! where a tab was could undo a change the agent made meanwhile.

use std::path::{Path, PathBuf};

use crate::overlay::HANDLE_DEFAULT;

const HANDLE_KEY: &str = "fullscreen_handle";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prefs {
    /// Where the full-screen tab sits along the right edge, as a share of the height.
    pub handle_at: f32,
}

impl Default for Prefs {
    fn default() -> Self {
        Self { handle_at: HANDLE_DEFAULT }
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
    format!("# Written by lampodesk-viewer.\n{HANDLE_KEY} = {:.4}\n", prefs.handle_at)
}

/// The file is `key = value` lines, which is also TOML; the viewer has no other use for a TOML
/// reader.
fn parse(text: &str) -> Prefs {
    let mut prefs = Prefs::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        if key.trim() != HANDLE_KEY {
            continue;
        }
        match value.trim().parse::<f32>() {
            Ok(at) if (0.0..=1.0).contains(&at) => prefs.handle_at = at,
            _ => log::warn!("ignoring {HANDLE_KEY} = {}: not a share between 0 and 1", value.trim()),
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
        save(&file, &Prefs { handle_at: 0.6875 }).unwrap();
        assert_eq!(load(&file), Prefs { handle_at: 0.6875 });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_file_falls_back_to_the_default() {
        for text in ["", "nonsense", "fullscreen_handle = high", "fullscreen_handle = 1.5", "fullscreen_handle = NaN", "other = 0.2"] {
            assert_eq!(parse(text), Prefs::default(), "{text:?}");
        }
        assert_eq!(parse("# note\nother = 1\n fullscreen_handle=0.25 \n"), Prefs { handle_at: 0.25 });
    }
}
