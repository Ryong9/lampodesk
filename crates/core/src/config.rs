use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rand::Rng;
use serde::{Deserialize, Serialize};

/// Settings shared by the host and the viewer, stored as TOML in the per-user config directory
/// (`%APPDATA%/lampodesk/config.toml`, `~/Library/Application Support/lampodesk/config.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Rendezvous server. `wss://` in production; `ws://` is for local development only.
    pub signal_url: String,
    /// The key this app was given for a signaling server that keeps keys. Empty on an app that
    /// was given none; such an app can use a server that serves anybody.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub signal_key: String,
    /// What tells this device from every other to that server. Made when a connection code is
    /// entered, and never shown.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub device_secret: String,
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
    /// Whether the agent should be sharing this machine. Kept here so that the choice survives a
    /// restart. `lampodesk-host run` shares for as long as it runs and does not read this.
    pub sharing: bool,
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
    /// Ask the person at this machine before letting in a viewer that proved the password. Off
    /// by default: with it on, nobody can connect while nobody is there to answer.
    pub require_consent: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ViewerConfig {
    /// Accept files the host sends. Off unless turned on: a viewer connects to machines it does
    /// not control, and those must not be able to drop files onto this one unasked.
    pub accept_files: bool,
    /// Where received files are stored. Empty means the user's Downloads folder.
    pub download_dir: String,
}

/// Shortest access password a host will run with.
pub const MIN_PASSWORD_LEN: usize = 8;

impl Default for Config {
    fn default() -> Self {
        Self {
            signal_url: "ws://127.0.0.1:8443".into(),
            signal_key: String::new(),
            device_secret: String::new(),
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
            sharing: true,
            fps: 60,
            min_bitrate_kbps: 500,
            max_bitrate_kbps: 30_000,
            start_bitrate_kbps: 6_000,
            allow_input: true,
            allow_clipboard: true,
            allow_file_transfer: true,
            download_dir: String::new(),
            require_consent: false,
        }
    }
}

impl Config {
    /// Takes a connection code as an administrator handed it over: from now on this app uses
    /// the server the code names, with the key the code carries. The device's own secret is
    /// made the first time and kept through later codes, so that a new code for the same
    /// server finds the same device.
    pub fn enroll(&mut self, code: &str) -> Result<()> {
        let code = lampodesk_enroll::ConnectionCode::decode(code)?;
        self.signal_url = code.signal_url;
        self.signal_key = code.key;
        if !lampodesk_enroll::valid_secret(&self.device_secret) {
            self.device_secret = lampodesk_enroll::new_secret();
        }
        if let Some(relay) = code.relay {
            // The relay the code names takes the place of one an earlier code named; servers
            // that only tell an address (STUN) are kept.
            self.ice_servers.retain(|server| server.credential.is_empty());
            self.ice_servers.push(IceServer { urls: relay.urls, username: relay.username, credential: relay.credential });
        }
        Ok(())
    }

    /// Whether a connection code has been entered.
    pub fn enrolled(&self) -> bool {
        !self.signal_key.is_empty()
    }

    /// What to show the signaling server with every connection, if this app was given a key.
    pub fn signal_access(&self) -> Option<crate::signal::Access> {
        self.enrolled().then(|| crate::signal::Access { key: self.signal_key.clone(), device: self.device_secret.clone() })
    }

    pub fn default_path() -> PathBuf {
        dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("lampodesk").join("config.toml")
    }

    pub fn log_dir() -> PathBuf {
        dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".")).join("lampodesk").join("logs")
    }

    /// Loads the file, or returns defaults if it does not exist yet.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                restrict_to_owner(path);
                // The error is worded here rather than passed on: the library's own text quotes
                // the offending line, and that line may be the password, the token or a
                // credential.
                toml::from_str(&text).map_err(|e| {
                    let line = e.span().map(|span| text[..span.start.min(text.len())].matches('\n').count() + 1);
                    match line {
                        Some(line) => anyhow::anyhow!("parsing {}: line {line}: {}", path.display(), e.message()),
                        None => anyhow::anyhow!("parsing {}: {}", path.display(), e.message()),
                    }
                })
            }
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
        write_private(&tmp, text.as_bytes()).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(())
    }

    /// Refuses an access password too short to stand up to guessing. An empty one is fine here:
    /// [`Config::ensure_host_identity`] replaces it with a random one.
    pub fn check_host_password(&self) -> Result<()> {
        let length = self.host.password.trim().chars().count();
        if length != 0 && length < MIN_PASSWORD_LEN {
            bail!(
                "the access password in the configuration is shorter than {MIN_PASSWORD_LEN} characters; \
                 choose a new one with `lampodesk-host set-password`"
            );
        }
        Ok(())
    }

    /// True if the signaling server is reached without TLS over a network. The host's token
    /// would travel in the clear; `ws://` is meant for a server on this machine only.
    pub fn signal_url_is_unprotected(&self) -> bool {
        let Some(rest) = self.signal_url.trim().strip_prefix("ws://") else { return false };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host_port = authority.rsplit('@').next().unwrap_or("");
        let host = match host_port.strip_prefix('[') {
            Some(bracketed) => bracketed.split(']').next().unwrap_or(""),
            None => host_port.rsplit_once(':').map_or(host_port, |(host, _)| host),
        };
        let local = host.eq_ignore_ascii_case("localhost")
            || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
        !local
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
        // Spaces alone count as none: the password is compared without the spaces around it,
        // so a password of spaces would be an empty one that anybody can give.
        if self.host.password.trim().is_empty() {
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

/// Writes a file only its owner can read: the configuration holds the access password, the
/// signaling token and TURN credentials. On Windows the per-user profile directory already
/// keeps other accounts out.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // The mode above only applies to a file that did not exist yet.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.sync_all()
}

/// Tightens a configuration file other accounts could read, as one written by an older version
/// or by hand typically is.
fn restrict_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(metadata) = std::fs::metadata(path) else { return };
        if metadata.permissions().mode() & 0o077 == 0 {
            return;
        }
        match std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            Ok(()) => log::warn!("{} was readable by other accounts; restricted it to its owner", path.display()),
            Err(e) => log::warn!("{} is readable by other accounts and could not be restricted: {e}", path.display()),
        }
    }
    #[cfg(not(unix))]
    let _ = path;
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
    fn a_connection_code_names_the_server_and_a_relay() {
        use lampodesk_enroll::{new_secret, ConnectionCode, Relay};

        let mut config = Config::default();
        assert!(!config.enrolled() && config.signal_access().is_none());
        assert!(config.enroll("LD1.nonsense").is_err());
        assert!(!config.enrolled(), "a bad code leaves the configuration alone");

        let relay = Relay { urls: vec!["turn:relay.example:3478?transport=udp".into()], username: "u".into(), credential: new_secret() };
        let code = ConnectionCode { signal_url: "wss://signal.example".into(), key: new_secret(), relay: Some(relay.clone()) };
        config.enroll(&code.encode()).unwrap();
        assert_eq!(config.signal_url, "wss://signal.example");
        let access = config.signal_access().expect("an enrolled app shows its key");
        assert_eq!(access.key, code.key);
        assert_eq!(access.device, config.device_secret);
        // The address-only server from before stays; the relay is added with its account.
        assert_eq!(config.ice_servers.len(), 2);
        assert_eq!(config.ice_servers[1].credential, relay.credential);

        // A later code with another relay replaces the relay and keeps the device.
        let device = config.device_secret.clone();
        let other = Relay { credential: new_secret(), ..relay };
        let again = ConnectionCode { relay: Some(other.clone()), key: new_secret(), ..code };
        config.enroll(&again.encode()).unwrap();
        assert_eq!(config.device_secret, device);
        assert_eq!(config.ice_servers.len(), 2);
        assert_eq!(config.ice_servers[1].credential, other.credential);

        // What is written to disk reads back the same.
        let text = toml::to_string_pretty(&config).unwrap();
        let read: Config = toml::from_str(&text).unwrap();
        assert_eq!((read.signal_key, read.device_secret), (config.signal_key, config.device_secret));
        // And a configuration from before keys reads as not enrolled.
        let old: Config = toml::from_str("signal_url = \"ws://127.0.0.1:8443\"\n").unwrap();
        assert!(!old.enrolled());
    }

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
    fn short_passwords_are_refused_and_empty_ones_left_to_be_generated() {
        let mut c = Config::default();
        assert!(c.check_host_password().is_ok());
        c.host.password = "1".into();
        assert!(c.check_host_password().is_err());
        c.host.password = "  1234567  ".into();
        assert!(c.check_host_password().is_err());
        c.host.password = "12345678".into();
        assert!(c.check_host_password().is_ok());
        c.host.password = random_password();
        assert!(c.check_host_password().is_ok());
    }

    #[test]
    fn a_password_of_spaces_is_no_password_and_is_replaced() {
        // It is compared without the spaces around it, so it would be the empty password.
        let mut c = Config::default();
        c.host.password = "   \t ".into();
        assert!(c.ensure_host_identity());
        assert!(c.host.password.trim().chars().count() >= MIN_PASSWORD_LEN);
    }

    #[test]
    fn a_broken_configuration_is_reported_without_quoting_it() {
        let dir = std::env::temp_dir().join(format!("lampodesk-config-broken-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        // A slip on the very line that holds the secret.
        std::fs::write(&path, "signal_url = \"wss://signal.example.com\"\n[host]\npassword = \"hunter2-secret\n").unwrap();
        let error = format!("{:#}", Config::load(&path).unwrap_err());
        assert!(!error.contains("hunter2"), "{error}");
        assert!(error.contains("line 3"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_loopback_signaling_may_skip_tls() {
        let unprotected = |url: &str| Config { signal_url: url.into(), ..Config::default() }.signal_url_is_unprotected();
        assert!(!unprotected("ws://127.0.0.1:8443"));
        assert!(!unprotected("ws://localhost:8443/path"));
        assert!(!unprotected("ws://[::1]:8443"));
        assert!(!unprotected("wss://signal.example.com"));
        assert!(unprotected("ws://10.120.70.3:8443"));
        assert!(unprotected("ws://signal.example.com"));
        assert!(unprotected("ws://signal.example.com:80/x"));
        // A loopback-looking user name or path does not make a remote server local.
        assert!(unprotected("ws://localhost@signal.example.com:8443"));
        assert!(unprotected("ws://signal.example.com/127.0.0.1"));
        assert!(unprotected("ws://localhost.example.com"));
    }

    #[cfg(unix)]
    #[test]
    fn saved_and_loaded_configs_are_private_to_their_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("lampodesk-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        let mut c = Config::default();
        c.ensure_host_identity();
        c.save(&path).unwrap();
        assert_eq!(mode(&path), 0o600);

        // A file left world-readable, and a stale temporary file, are both tightened.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.host.device_id, c.host.device_id);
        assert_eq!(mode(&path), 0o600);
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, "stale").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        c.save(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        let _ = std::fs::remove_dir_all(dir);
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
