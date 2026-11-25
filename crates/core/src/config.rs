use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rand::Rng;
use serde::{Deserialize, Serialize};

/// Settings shared by the host and the viewer, stored as TOML in the per-user config directory
/// (`%APPDATA%/lampodesk/config.toml`, `~/Library/Application Support/lampodesk/config.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Rendezvous server. `wss://` in production; `ws://` is for local development only.
    pub signal_url: String,
    pub ice_servers: Vec<IceServer>,
    pub host: HostConfig,
    pub viewer: ViewerConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IceServer {
    /// `stun:host:port`, `turn:host:port?transport=udp`, ...
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub credential: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HostConfig {
    /// Public identifier viewers dial. Not a secret.
    pub device_id: String,
    /// Secret that proves ownership of `device_id` to the signaling server.
    pub token: String,
    /// Access password. Never leaves this machine: viewers prove knowledge of it with a PAKE.
    pub password: String,
    pub fps: u32,
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub start_bitrate_kbps: u32,
    /// Allow viewers to control mouse and keyboard.
    pub allow_input: bool,
    pub allow_clipboard: bool,
    pub allow_file_transfer: bool,
    /// Where received files are stored. Empty means the user's Downloads folder.
    pub download_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ViewerConfig {
    /// Where received files are stored. Empty means the user's Downloads folder.
    pub download_dir: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            signal_url: "ws://127.0.0.1:8443".into(),
            ice_servers: vec![IceServer {
                urls: vec!["stun:stun.l.google.com:19302".into()],
                username: String::new(),
                credential: String::new(),
            }],
            host: HostConfig::default(),
            viewer: ViewerConfig::default(),
        }
    }
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            token: String::new(),
            password: String::new(),
            fps: 60,
            min_bitrate_kbps: 500,
            max_bitrate_kbps: 30_000,
            start_bitrate_kbps: 6_000,
            allow_input: true,
            allow_clipboard: true,
            allow_file_transfer: true,
            download_dir: String::new(),
        }
    }
}

impl Config {
    pub fn default_path() -> PathBuf {
        dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("lampodesk").join("config.toml")
    }

    pub fn log_dir() -> PathBuf {
        dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".")).join("lampodesk").join("logs")
    }

    /// Loads the file, or returns defaults if it does not exist yet.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let text = toml::to_string_pretty(self)?;
        // Write-then-rename so a crash mid-write cannot leave a truncated config (and with it a
        // lost device identity).
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(())
    }

    /// Fills in the host identity on first run. Returns true if anything was generated, in which
    /// case the caller should save the config.
    pub fn ensure_host_identity(&mut self) -> bool {
        let mut changed = false;
        if self.host.device_id.is_empty() {
            self.host.device_id = random_device_id();
            changed = true;
        }
        if self.host.token.len() < 16 {
            self.host.token = random_token();
            changed = true;
        }
        if self.host.password.is_empty() {
            self.host.password = random_password();
            changed = true;
        }
        changed
    }

    pub fn download_dir(configured: &str) -> PathBuf {
        if !configured.is_empty() {
            return PathBuf::from(configured);
        }
        dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."))
    }
}

/// Nine digits, shown grouped as `123-456-789`. Easy to read out over the phone.
pub fn random_device_id() -> String {
    let mut rng = rand::rng();
    let n: u32 = rng.random_range(100_000_000..1_000_000_000);
    n.to_string()
}

pub fn random_token() -> String {
    let bytes: [u8; 24] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Twelve characters from an alphabet without look-alikes (no 0/O, 1/l/I): about 69 bits.
pub fn random_password() -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyzABCDEFGHJKMNPQRSTUVWXYZ23456789";
    let mut rng = rand::rng();
    (0..12).map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char).collect()
}

/// Accepts `123456789`, `123-456-789` or `123 456 789`.
pub fn normalize_device_id(input: &str) -> String {
    input.chars().filter(|c| !c.is_whitespace() && *c != '-').collect()
}

pub fn format_device_id(id: &str) -> String {
    if id.len() == 9 && id.bytes().all(|b| b.is_ascii_digit()) {
        format!("{}-{}-{}", &id[0..3], &id[3..6], &id[6..9])
    } else {
        id.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_generated_once() {
        let mut c = Config::default();
        assert!(c.ensure_host_identity());
        let (id, pw) = (c.host.device_id.clone(), c.host.password.clone());
        assert_eq!(id.len(), 9);
        assert_eq!(pw.len(), 12);
        assert!(!c.ensure_host_identity());
        assert_eq!(c.host.device_id, id);
    }

    #[test]
    fn device_id_formatting() {
        assert_eq!(normalize_device_id(" 123-456 789 "), "123456789");
        assert_eq!(format_device_id("123456789"), "123-456-789");
    }

    #[test]
    fn config_roundtrips_and_tolerates_missing_fields() {
        let mut c = Config::default();
        c.ensure_host_identity();
        let text = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.host.device_id, c.host.device_id);
        let partial: Config = toml::from_str("signal_url = \"wss://example.test\"").unwrap();
        assert_eq!(partial.signal_url, "wss://example.test");
        assert_eq!(partial.host.fps, 60);
    }
}
