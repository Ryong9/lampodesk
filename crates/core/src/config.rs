use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rand::Rng;
use serde::{Deserialize, Serialize};

/// Settings shared by the host and the viewer, stored as TOML in the per-user config directory
/// (`%APPDATA%/lampodesk/config.toml`, `~/Library/Application Support/lampodesk/config.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Local identity namespace, never accepted from or written to a config file.
    #[serde(skip)]
    pub profile_path: Option<PathBuf>,
    /// Rendezvous server. `wss://` in production; `ws://` is for local development only.
    pub signal_url: String,
    /// The key this app was given for a signaling server that keeps keys. Empty on an app that
    /// was given none; such an app can use a server that serves anybody.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub signal_key: String,
    /// The server the key was given for. The key is shown to that server and to no other: an
    /// address changed by hand afterwards does not take the key along.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub signal_key_url: String,
    /// What tells this device from every other to that server. Made when a connection code is
    /// entered, and never shown.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub device_secret: String,
    pub ice_servers: Vec<IceServer>,
    /// Connect through a relay only, never directly. Slower, and it needs a relay among
    /// `ice_servers`; it is there for trying a relay out from a network where a direct
    /// connection would win, and for not showing the other side this machine's addresses.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ice_relay_only: bool,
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
    /// This server came with a connection code, and goes when another code is entered. One the
    /// user wrote into the file is theirs and is left alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_code: bool,
}

/// An id this machine was known by and no longer has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdChange {
    pub from: String,
    pub day: u64,
}

/// Days since 1970, by this machine's clock.
pub fn today() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() / 86_400)
}

/// How long a controller is told that this machine's id changed.
pub const ID_CHANGE_SHOWN_DAYS: u64 = 7;

/// Whether `id` can be a device id: what a server may hand out and a viewer may dial.
pub fn valid_device_id(id: &str) -> bool {
    (6..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HostConfig {
    /// Public identifier viewers dial. Not a secret.
    pub device_id: String,
    /// Secret that proves ownership of `device_id` to the signaling server.
    pub token: String,
    /// The signaling server that last took `device_id` as this machine's. Empty until one has.
    /// An id that a server took and now gives away was this machine's known id, and losing it
    /// is something to say; one no server took yet was only drawn, and is swapped quietly.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub registered_with: String,
    /// The id this machine was known by until the server gave it another, and the day (since
    /// 1970) that happened: what a controller tells the person at this machine for a while.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id_changed: Option<IdChange>,
    /// Access password. Never leaves this machine: viewers prove knowledge of it with a PAKE.
    pub password: String,
    /// Whether the agent should be sharing this machine. Kept here so that the choice survives a
    /// restart. `lampodesk-host run` shares for as long as it runs and does not read this.
    pub sharing: bool,
    /// Pictures a second, at most. A session uses [`capture_fps`] of it.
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

/// The frame rate every display shows and every encoder takes: the one a host starts with, and
/// the one it falls back to when a higher one is refused.
pub const USUAL_FPS: u32 = 60;

/// No frame rate above this is tried, whatever a configuration file says.
pub const MAX_FPS: u32 = 240;

/// The frame rate to capture and encode at: the one asked for, kept within reason, and not above
/// what the shared display shows, when that is known.
///
/// A display refreshed 60 times a second gives 60 pictures a second however many are asked for.
/// An encoder opened for 120 would then spend each picture half the bits it could have had.
pub fn capture_fps(wanted: u32, refresh_hz: Option<u32>) -> u32 {
    let wanted = wanted.clamp(1, MAX_FPS);
    match refresh_hz {
        Some(hz) if hz > 0 => wanted.min(hz),
        _ => wanted,
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            profile_path: None,
            signal_url: "ws://127.0.0.1:8443".into(),
            signal_key: String::new(),
            signal_key_url: String::new(),
            device_secret: String::new(),
            ice_servers: vec![IceServer {
                urls: vec!["stun:stun.l.google.com:19302".into()],
                username: String::new(),
                credential: String::new(),
                from_code: false,
            }],
            ice_relay_only: false,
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
            registered_with: String::new(),
            id_changed: None,
            password: String::new(),
            sharing: true,
            fps: USUAL_FPS,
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
    /// the server the code names, with the key the code carries. Nothing is changed when the
    /// code is not one.
    ///
    /// The device's own secret is kept through a new code for the same server, so that the
    /// server finds the same device. For another server a new one is made: the secret is what a
    /// key is tied to, and the old server's secret is not this one's to know.
    pub fn enroll(&mut self, code: &str) -> Result<()> {
        let code = lampodesk_enroll::ConnectionCode::decode(code)?;
        if lampodesk_enroll::unprotected_signal_url(&code.signal_url) {
            anyhow::bail!(
                "this connection code names a server at an address that is not encrypted (ws://). The key would be \
                 readable on the way there. Ask the administrator for a code with a wss:// address"
            );
        }
        if code.signal_url != self.signal_key_url || !lampodesk_enroll::valid_secret(&self.device_secret) {
            self.device_secret = lampodesk_enroll::new_secret();
        }
        self.signal_url = code.signal_url.clone();
        self.signal_key_url = code.signal_url;
        self.signal_key = code.key;
        // The relay an earlier code named goes with that code, whether or not this one names one.
        self.ice_servers.retain(|server| !server.from_code);
        if let Some(relay) = code.relay {
            self.ice_servers.push(IceServer {
                urls: relay.urls,
                username: relay.username,
                credential: relay.credential,
                from_code: true,
            });
        }
        Ok(())
    }

    /// Whether this app uses its server by a connection code: it has a key, and the server is
    /// still the one the key was given for.
    pub fn enrolled(&self) -> bool {
        !self.signal_key.is_empty() && self.signal_key_url == self.signal_url
    }

    /// What to show the signaling server with every connection, if this app was given a key
    /// for that server.
    pub fn signal_access(&self) -> Option<crate::signal::Access> {
        let usable = self.enrolled()
            && lampodesk_enroll::valid_secret(&self.signal_key)
            && lampodesk_enroll::valid_secret(&self.device_secret);
        usable.then(|| crate::signal::Access { key: self.signal_key.clone(), device: self.device_secret.clone() })
    }

    pub fn default_path() -> PathBuf {
        dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("lampodesk").join("config.toml")
    }

    pub fn log_dir() -> PathBuf {
        dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".")).join("lampodesk").join("logs")
    }

    /// Loads the file, or returns defaults if it does not exist yet.
    pub fn load(path: &Path) -> Result<Self> {
        let mut config: Self = match std::fs::read_to_string(path) {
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
        }?;
        config.profile_path = Some(path.to_path_buf());
        Ok(config)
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
        lampodesk_enroll::unprotected_signal_url(&self.signal_url)
    }

    /// Fills in the host identity on first run. Returns true if anything was generated, in which
    /// case the caller should save the config.
    /// Notes that the signaling server took this machine's id. True when that is news and the
    /// configuration is to be saved.
    pub fn note_registered(&mut self) -> bool {
        if self.host.registered_with == self.signal_url {
            return false;
        }
        self.host.registered_with = self.signal_url.clone();
        true
    }

    /// Takes the id the signaling server gave this machine in place of its own, which was
    /// another machine's there. `None` when it is no id, or the one this machine has.
    ///
    /// `Some(true)` when the id that is given up was one this server had taken as this
    /// machine's before: people may know this machine by it, and are to be told. `Some(false)`
    /// when it had only been drawn and never registered: nobody knows it, and nothing is lost.
    pub fn take_assigned_id(&mut self, id: &str, day: u64) -> Option<bool> {
        if !valid_device_id(id) || id == self.host.device_id {
            return None;
        }
        let known = !self.host.registered_with.is_empty() && self.host.registered_with == self.signal_url;
        let old = std::mem::replace(&mut self.host.device_id, id.to_string());
        if known {
            self.host.id_changed = Some(IdChange { from: old, day });
        }
        // The server tied the new id to this machine's token as it gave it.
        self.host.registered_with = self.signal_url.clone();
        Some(known)
    }

    /// The id this machine was known by until lately, for as long as that is told.
    pub fn recent_id_change(&self, day: u64) -> Option<&str> {
        let change = self.host.id_changed.as_ref()?;
        (day.saturating_sub(change.day) < ID_CHANGE_SHOWN_DAYS).then_some(change.from.as_str())
    }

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

/// Eight characters from an alphabet without look-alikes (no 0/O, 1/l/I).
pub fn random_password() -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyzABCDEFGHJKMNPQRSTUVWXYZ23456789";
    let mut rng = rand::rng();
    (0..8).map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char).collect()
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
        // A relay the user wrote into the file themselves.
        let own = IceServer { urls: vec!["turn:mine.example:3478".into()], username: "me".into(), credential: "mine".into(), from_code: false };
        config.ice_servers.push(own.clone());

        let relay = Relay { urls: vec!["turn:relay.example:3478?transport=udp".into()], username: "u".into(), credential: new_secret() };
        let code = ConnectionCode { signal_url: "wss://signal.example".into(), key: new_secret(), relay: Some(relay.clone()) };
        config.enroll(&code.encode()).unwrap();
        assert_eq!(config.signal_url, "wss://signal.example");
        let access = config.signal_access().expect("an enrolled app shows its key");
        assert_eq!((access.key.as_str(), access.device.as_str()), (code.key.as_str(), config.device_secret.as_str()));
        // The address-only server and the user's own relay stay; the code's relay is added.
        assert_eq!(config.ice_servers.len(), 3);
        assert_eq!(config.ice_servers[1], own);
        assert_eq!(config.ice_servers[2].credential, relay.credential);

        // A later code for the same server keeps the device, and its relay replaces the code's.
        let device = config.device_secret.clone();
        let other = Relay { credential: new_secret(), ..relay };
        let again = ConnectionCode { relay: Some(other.clone()), key: new_secret(), ..code.clone() };
        config.enroll(&again.encode()).unwrap();
        assert_eq!(config.device_secret, device);
        assert_eq!(config.ice_servers.len(), 3);
        assert_eq!(config.ice_servers[2].credential, other.credential);

        // A code without a relay takes the earlier code's relay away, and leaves the user's.
        config.enroll(&ConnectionCode { relay: None, ..again.clone() }.encode()).unwrap();
        assert_eq!(config.ice_servers.len(), 2);
        assert_eq!(config.ice_servers[1], own);

        // Another server is not told the first one's secret for this device.
        let elsewhere = ConnectionCode { signal_url: "wss://other.example".into(), key: new_secret(), relay: None };
        config.enroll(&elsewhere.encode()).unwrap();
        assert_ne!(config.device_secret, device);

        // A key is not sent where it can be read on the way; this machine itself is not a way.
        let before = (config.signal_url.clone(), config.signal_key.clone());
        let plain = ConnectionCode { signal_url: "ws://signal.example".into(), key: new_secret(), relay: None };
        let error = config.enroll(&plain.encode()).unwrap_err().to_string();
        assert!(error.contains("wss://") && !error.contains(&plain.key), "{error}");
        assert_eq!((config.signal_url.clone(), config.signal_key.clone()), before);
        let local = ConnectionCode { signal_url: "ws://127.0.0.1:8443".into(), key: new_secret(), relay: None };
        assert!(Config::default().enroll(&local.encode()).is_ok());

        // What is written to disk reads back the same.
        let text = toml::to_string_pretty(&config).unwrap();
        let read: Config = toml::from_str(&text).unwrap();
        assert!(read.enrolled());
        assert_eq!((read.signal_key, read.device_secret), (config.signal_key.clone(), config.device_secret.clone()));
        // An address changed by hand afterwards does not take the key along.
        let mut moved = config.clone();
        moved.signal_url = "wss://somewhere-else.example".into();
        assert!(!moved.enrolled() && moved.signal_access().is_none());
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
        assert_eq!(pw.len(), 8);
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

    #[test]
    fn an_id_given_by_the_server_is_taken_and_a_known_one_given_up_is_remembered() {
        let mut config = Config { signal_url: "wss://one.example".into(), ..Default::default() };
        config.host.device_id = "111111111".into();
        // Drawn and never registered: swapped, and nothing to tell.
        assert_eq!(config.take_assigned_id("222222222", 100), Some(false));
        assert_eq!(config.host.device_id, "222222222");
        assert_eq!(config.host.id_changed, None);
        assert_eq!(config.recent_id_change(100), None);
        // The server tied the new id to this machine as it gave it.
        assert_eq!(config.host.registered_with, "wss://one.example");
        assert!(!config.note_registered(), "already noted");

        // Known at this server, and given away: remembered, and told for a week.
        assert_eq!(config.take_assigned_id("333333333", 200), Some(true));
        assert_eq!(config.host.device_id, "333333333");
        assert_eq!(config.recent_id_change(200), Some("222222222"));
        assert_eq!(config.recent_id_change(206), Some("222222222"));
        assert_eq!(config.recent_id_change(207), None);

        // At another server the id is new again: one given there in its place is no loss.
        config.signal_url = "wss://two.example".into();
        assert_eq!(config.take_assigned_id("444444444", 300), Some(false));
        assert_eq!(config.host.id_changed.as_ref().map(|c| c.from.as_str()), Some("222222222"), "the older change is kept");
        // And a server that takes the id as it is makes it known there.
        config.signal_url = "wss://three.example".into();
        assert!(config.note_registered());
        assert_eq!(config.host.registered_with, "wss://three.example");

        // No id, or the one it has: left alone.
        for bad in ["", "12345", "has space", "444444444", &"9".repeat(33)] {
            assert_eq!(config.take_assigned_id(bad, 400), None, "{bad:?}");
        }
        assert_eq!(config.host.device_id, "444444444");

        // What is new in the file is left out of it until there is something to say.
        let fresh = toml::to_string(&Config::default()).unwrap();
        assert!(!fresh.contains("registered_with") && !fresh.contains("id_changed"), "{fresh}");
        let text = toml::to_string(&config).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.host.id_changed, config.host.id_changed);
        assert_eq!(back.host.registered_with, "wss://three.example");
    }

    #[test]
    fn the_frame_rate_stays_within_what_the_display_shows() {
        // Asked for and shown.
        assert_eq!(capture_fps(120, Some(120)), 120);
        assert_eq!(capture_fps(120, Some(144)), 120);
        // More than the display shows is not captured.
        assert_eq!(capture_fps(120, Some(60)), 60);
        assert_eq!(capture_fps(60, Some(59)), 59);
        // Less than it shows is.
        assert_eq!(capture_fps(30, Some(120)), 30);
        // A display that does not tell, or tells nothing of use, does not limit.
        assert_eq!(capture_fps(120, None), 120);
        assert_eq!(capture_fps(120, Some(0)), 120);
        // What a hand-edited file may hold.
        assert_eq!(capture_fps(0, None), 1);
        assert_eq!(capture_fps(100_000, None), MAX_FPS);
    }
}
