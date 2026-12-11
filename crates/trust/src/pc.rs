//! The viewer's trust list. The controller can open this without reading passwords or the device seed.
use super::*;
use std::path::Path;

/// Exit codes returned by the local device-change warning. All other outcomes abort.
pub const CONTINUE_ONCE: i32 = 40;
pub const TRUST_AND_CONTINUE: i32 = 41;

pub fn default_profile() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("lampodesk")
        .join("config.toml")
}

#[cfg(not(windows))]
fn location(profile: &Path) -> Result<PathBuf> {
    Ok(profile.to_owned())
}

/// The Windows list belongs to the PC. Standard users can read this directory, but cannot
/// create it or replace its files. Resolve it through Windows even for a standalone viewer.
#[cfg(windows)]
fn location(_: &Path) -> Result<PathBuf> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG},
    };
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KNOWN_FOLDER_FLAG(0), None) }?;
    let name = unsafe { path.to_string() };
    unsafe { CoTaskMemFree(Some(path.0.cast())) };
    Ok(PathBuf::from(name?)
        .join("lampodesk")
        .join("trust")
        .join("viewer"))
}

pub fn list(profile: &Path) -> Result<ViewerPcs> {
    read(&location(profile)?)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Change {
    Edit {
        key: String,
        name: Option<String>,
    },
    Connected {
        id: String,
        device: Device,
        reviewed: Match,
        remember: bool,
    },
}

pub fn apply(profile: &Path, change: Change) -> Result<()> {
    update(&location(profile)?, |pcs: &mut ViewerPcs| match change {
        Change::Edit { key, name } => pcs.edit(&key, name.as_deref()),
        Change::Connected {
            id,
            device,
            reviewed,
            remember,
        } => pcs.connected(&id, device, &reviewed, remember),
    })
}
