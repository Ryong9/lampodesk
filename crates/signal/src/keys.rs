//! The keys this server lets apps in by.
//!
//! A server started with a key file serves only apps that show one of its keys. There are two
//! kinds. A *shared* key is one that any number of devices use. A *device* key belongs to the
//! device that shows it first: the app sends a secret of its own with the key, the server ties
//! the key to that secret's hash, and the same key shown with another secret is turned away.
//! That is "the first device to enrol owns the key", not a tie to hardware: a configuration
//! file copied whole to another machine carries both. What it stops is someone who only got
//! hold of the code.
//!
//! The file is the only place keys are kept, and more than one program writes it: the server
//! (tying a key to a device, noting when a key was used) and the `key` commands an
//! administrator runs beside it. Every change takes a lock, reads the file as it is then, and
//! writes it whole beside itself before moving it into place, so neither loses the other's
//! change and nothing is left half written. The server looks at the file's time and size
//! before every check and reads it again when they differ, so a key revoked by a command is
//! refused from the next connection on.

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use lampodesk_enroll::{new_secret, valid_secret, valid_signal_url, ConnectionCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const FILE_VERSION: u32 = 1;
/// The most keys one server keeps. Each is a couple of hundred bytes, and every check walks
/// all of them.
pub const MAX_KEYS: usize = 10_000;
const MAX_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// Any number of devices.
    Shared,
    /// The device that shows it first.
    Device,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyRecord {
    /// What an administrator names the key by in commands. Not a secret.
    pub id: String,
    /// What the administrator called it: whose it is.
    pub name: String,
    pub kind: Kind,
    /// SHA-256 of the key. A key is 32 random bytes, so its hash gives nothing away.
    hash: String,
    /// The key itself, for a shared key only: its code is handed to every newcomer, so it has
    /// to be there to be shown again. A device key is shown once, when it is made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
    /// SHA-256 of the secret of the device a device key belongs to. None until it is first used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<String>,
    pub created: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_addr: Option<String>,
    #[serde(default)]
    pub revoked: bool,
}

impl KeyRecord {
    /// Whether a device has taken this key.
    pub fn bound(&self) -> bool {
        self.device.is_some()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct KeyFile {
    version: u32,
    /// Where apps reach this server. It goes into every connection code.
    public_url: String,
    #[serde(default)]
    keys: Vec<KeyRecord>,
}

/// Why a connection is not let in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denied {
    /// No key was shown.
    Required,
    /// Unknown, revoked, or shown in a way that cannot be right.
    Invalid,
    /// A device key that another device has.
    OtherDevice,
}

pub struct Store {
    path: PathBuf,
    file: KeyFile,
    /// The file's time and size when `file` was read, to notice a change by.
    stamp: Option<(SystemTime, u64)>,
    /// When each key was last used and from where, not yet written: a file written for every
    /// connection would be written all day.
    used: HashMap<String, (u64, String)>,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Compares without stopping at the first difference.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn read(path: &Path) -> Result<KeyFile> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let file: KeyFile =
        serde_json::from_slice(&bytes).ok().with_context(|| format!("{} is not a key file", path.display()))?;
    if file.version != FILE_VERSION {
        bail!("{} is a key file of version {}, and this server reads version {FILE_VERSION}", path.display(), file.version);
    }
    if !valid_signal_url(&file.public_url) {
        bail!("{} does not say where apps reach this server", path.display());
    }
    Ok(file)
}

/// Writes the whole file beside itself and moves it into place, readable by its owner only.
fn write(path: &Path, file: &KeyFile) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(file).context("serialising the keys")?;
    let partial = path.with_extension("partial");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options.open(&partial).with_context(|| format!("writing {}", partial.display()))?;
    out.write_all(&bytes).and_then(|()| out.sync_all()).with_context(|| format!("writing {}", partial.display()))?;
    drop(out);
    std::fs::rename(&partial, path).with_context(|| format!("replacing {}", path.display()))
}

/// Held while the key file is read, changed and written. The lock is on a file of its own:
/// the key file itself is replaced by each write, and a lock on what was replaced holds nobody.
fn lock(path: &Path) -> Result<File> {
    let lock_path = path.with_extension("lock");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    file.lock().with_context(|| format!("locking {}", lock_path.display()))?;
    Ok(file)
}

fn clean_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        bail!("a key's name is 1 to {MAX_NAME_CHARS} characters, without line breaks");
    }
    Ok(name.to_string())
}

fn new_id(taken: &[KeyRecord]) -> String {
    loop {
        let bytes: [u8; 4] = rand::random();
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        if !taken.iter().any(|k| k.id == id) {
            return id;
        }
    }
}

impl Store {
    /// Makes the key file of a new server. With `shared`, it starts with one shared key, whose
    /// connection code is returned. Refuses to touch a file that is already there: it holds
    /// keys that apps are using.
    pub fn create(path: &Path, public_url: &str, shared: bool) -> Result<(Self, Option<String>)> {
        if !valid_signal_url(public_url) {
            bail!("the public address has to be a WebSocket address apps can reach, like wss://signal.example.com");
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let _lock = lock(path)?;
        if path.symlink_metadata().is_ok() {
            bail!("{} already exists; it is left as it is", path.display());
        }
        write(path, &KeyFile { version: FILE_VERSION, public_url: public_url.to_string(), keys: Vec::new() })?;
        drop(_lock);
        let mut store = Self::open(path)?;
        let code = if shared { Some(store.add("shared", Kind::Shared)?.1) } else { None };
        Ok((store, code))
    }

    pub fn open(path: &Path) -> Result<Self> {
        let file = read(path)?;
        Ok(Self { path: path.to_path_buf(), file, stamp: stamp(path), used: HashMap::new() })
    }

    pub fn public_url(&self) -> &str {
        &self.file.public_url
    }

    /// Reads the file again if a command has changed it since it was read.
    fn refresh(&mut self) {
        let current = stamp(&self.path);
        if current == self.stamp {
            return;
        }
        match read(&self.path) {
            Ok(file) => {
                self.file = file;
                self.stamp = current;
            }
            // Keeps what it has: a file that cannot be read for a moment must not turn every
            // app away, and must not let everyone in either.
            Err(e) => log::warn!("the key file changed and cannot be read; the keys from before are kept: {e:#}"),
        }
    }

    /// Changes the file under the lock, starting from the file as it is at that moment.
    fn change<T>(&mut self, change: impl FnOnce(&mut KeyFile) -> Result<T>) -> Result<T> {
        let _lock = lock(&self.path)?;
        let mut file = read(&self.path)?;
        for key in &mut file.keys {
            if let Some((at, addr)) = self.used.get(&key.id) {
                if key.last_used.is_none_or(|before| before <= *at) {
                    key.last_used = Some(*at);
                    key.last_addr = Some(addr.clone());
                }
            }
        }
        let out = change(&mut file)?;
        write(&self.path, &file)?;
        self.file = file;
        self.stamp = stamp(&self.path);
        self.used.clear();
        Ok(out)
    }

    /// Whether a connection that shows `key` and `device` is let in. Ties a device key to the
    /// device on its first use.
    pub fn check(&mut self, key: Option<&str>, device: Option<&str>, addr: IpAddr) -> Result<String, Denied> {
        self.refresh();
        let key = key.ok_or(Denied::Required)?;
        if !valid_secret(key) {
            return Err(Denied::Invalid);
        }
        let hash = sha256_hex(key);
        // Every record is looked at, whichever one matches.
        let mut found = None;
        for (index, record) in self.file.keys.iter().enumerate() {
            if same(&record.hash, &hash) {
                found = Some(index);
            }
        }
        let record = &self.file.keys[found.ok_or(Denied::Invalid)?];
        if record.revoked {
            return Err(Denied::Invalid);
        }
        let (id, kind, owner) = (record.id.clone(), record.kind, record.device.clone());
        if kind == Kind::Device {
            // A device key shown without a device's secret is an app that cannot be told from
            // any other, which is what this kind of key is there to prevent.
            let device = device.filter(|d| valid_secret(d)).ok_or(Denied::Invalid)?;
            let device_hash = sha256_hex(device);
            match owner {
                Some(owner) if same(&owner, &device_hash) => {}
                Some(_) => return Err(Denied::OtherDevice),
                None => self.bind(&id, &device_hash)?,
            }
        }
        self.used.insert(id.clone(), (now(), addr.to_string()));
        Ok(id)
    }

    /// Writes down that the key is this device's. Decided against the file as it is under the
    /// lock: two devices enrolling at once do not both get it.
    fn bind(&mut self, id: &str, device_hash: &str) -> Result<(), Denied> {
        let bound = self.change(|file| {
            let record = file.keys.iter_mut().find(|k| k.id == id).context("the key is gone")?;
            if record.revoked {
                bail!("the key was revoked");
            }
            match &record.device {
                Some(owner) => Ok(same(owner, device_hash)),
                None => {
                    record.device = Some(device_hash.to_string());
                    Ok(true)
                }
            }
        });
        match bound {
            Ok(true) => {
                log::info!("key {id} now belongs to the device that enrolled with it");
                Ok(())
            }
            Ok(false) => Err(Denied::OtherDevice),
            // Not written down is not let in: the next device would be taken for the first.
            Err(e) => {
                log::error!("key {id} could not be tied to its device: {e:#}");
                Err(Denied::Invalid)
            }
        }
    }

    /// Makes a key and returns it with its connection code. A device key's code exists only in
    /// what this returns.
    pub fn add(&mut self, name: &str, kind: Kind) -> Result<(KeyRecord, String)> {
        let name = clean_name(name)?;
        let key = new_secret();
        let public_url = self.file.public_url.clone();
        let record = self.change(|file| {
            if file.keys.len() >= MAX_KEYS {
                bail!("this server already keeps {MAX_KEYS} keys; revoked ones are removed with `key prune`");
            }
            let record = KeyRecord {
                id: new_id(&file.keys),
                name,
                kind,
                hash: sha256_hex(&key),
                secret: (kind == Kind::Shared).then(|| key.clone()),
                device: None,
                created: now(),
                last_used: None,
                last_addr: None,
                revoked: false,
            };
            file.keys.push(record.clone());
            Ok(record)
        })?;
        Ok((record, ConnectionCode { signal_url: public_url, key, relay: None }.encode()))
    }

    /// The keys as they are now, with when each was last used.
    pub fn list(&mut self) -> Vec<KeyRecord> {
        self.refresh();
        let mut keys = self.file.keys.clone();
        for key in &mut keys {
            if let Some((at, addr)) = self.used.get(&key.id) {
                key.last_used = Some(*at);
                key.last_addr = Some(addr.clone());
            }
        }
        keys
    }

    /// The ids of the keys that still let a connection in.
    pub fn live(&mut self) -> Vec<String> {
        self.refresh();
        self.file.keys.iter().filter(|k| !k.revoked).map(|k| k.id.clone()).collect()
    }

    fn change_one(&mut self, id: &str, change: impl FnOnce(&mut KeyRecord) -> Result<()>) -> Result<KeyRecord> {
        self.change(|file| {
            let record = file.keys.iter_mut().find(|k| k.id == id).with_context(|| format!("there is no key {id}"))?;
            change(record)?;
            Ok(record.clone())
        })
    }

    /// Stops a key from letting anything in, for good. The record stays, to say what happened.
    pub fn revoke(&mut self, id: &str) -> Result<KeyRecord> {
        self.change_one(id, |record| {
            record.revoked = true;
            // What could bring it back is not kept.
            record.secret = None;
            Ok(())
        })
    }

    /// Lets a device key be taken by the next device that shows it: for a machine that was
    /// set up again and lost its secret.
    pub fn unbind(&mut self, id: &str) -> Result<KeyRecord> {
        self.change_one(id, |record| {
            if record.kind != Kind::Device {
                bail!("key {} is shared; it belongs to no device", record.id);
            }
            if record.revoked {
                bail!("key {} was revoked", record.id);
            }
            record.device = None;
            Ok(())
        })
    }

    /// The connection code of a shared key, to hand to someone new.
    pub fn code(&mut self, id: &str) -> Result<String> {
        self.refresh();
        let record = self.file.keys.iter().find(|k| k.id == id).with_context(|| format!("there is no key {id}"))?;
        if record.revoked {
            bail!("key {id} was revoked");
        }
        let key = record.secret.clone().with_context(|| {
            format!("key {id} is a device key: its code was shown once, when it was made. Make a new key instead")
        })?;
        Ok(ConnectionCode { signal_url: self.file.public_url.clone(), key, relay: None }.encode())
    }

    /// Removes the records of revoked keys.
    pub fn prune(&mut self) -> Result<usize> {
        self.change(|file| {
            let before = file.keys.len();
            file.keys.retain(|k| !k.revoked);
            Ok(before - file.keys.len())
        })
    }

    /// Writes down when keys were last used, if any were since the last write.
    pub fn flush(&mut self) {
        if self.used.is_empty() {
            return;
        }
        if let Err(e) = self.change(|_| Ok(())) {
            log::warn!("could not write down when keys were last used: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "wss://signal.example.com";

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lampodesk-keys-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("keys.json")
    }

    fn addr() -> IpAddr {
        "203.0.113.7".parse().unwrap()
    }

    fn key_of(code: &str) -> String {
        ConnectionCode::decode(code).unwrap().key
    }

    #[test]
    fn a_shared_key_lets_any_device_in_until_it_is_revoked() {
        let path = temp("shared");
        let (mut store, code) = Store::create(&path, URL, true).unwrap();
        let code = code.expect("a shared server starts with its key");
        assert_eq!(ConnectionCode::decode(&code).unwrap().signal_url, URL);
        let key = key_of(&code);

        let (one, two) = (new_secret(), new_secret());
        let id = store.check(Some(&key), Some(&one), addr()).unwrap();
        assert_eq!(store.check(Some(&key), Some(&two), addr()).unwrap(), id);
        assert_eq!(store.check(Some(&key), None, addr()).unwrap(), id, "a shared key asks nothing of the device");

        assert_eq!(store.check(None, Some(&one), addr()), Err(Denied::Required));
        assert_eq!(store.check(Some(&new_secret()), Some(&one), addr()), Err(Denied::Invalid));
        assert_eq!(store.check(Some("not a key"), Some(&one), addr()), Err(Denied::Invalid));

        // The code can be shown again, and is the same key.
        assert_eq!(key_of(&store.code(&id).unwrap()), key);

        store.revoke(&id).unwrap();
        assert_eq!(store.check(Some(&key), Some(&one), addr()), Err(Denied::Invalid));
        assert!(store.code(&id).is_err());
        assert!(store.live().is_empty());
    }

    #[test]
    fn a_device_key_belongs_to_the_first_device_that_shows_it() {
        let path = temp("device");
        let (mut store, code) = Store::create(&path, URL, false).unwrap();
        assert!(code.is_none(), "a per-device server starts with no key");
        assert_eq!(store.check(Some(&new_secret()), Some(&new_secret()), addr()), Err(Denied::Invalid));

        let (record, code) = store.add("  Kim's laptop ", Kind::Device).unwrap();
        assert_eq!(record.name, "Kim's laptop");
        assert!(!record.bound());
        let key = key_of(&code);
        let (first, second) = (new_secret(), new_secret());

        // Without a device's secret a device key cannot be taken by anybody.
        assert_eq!(store.check(Some(&key), None, addr()), Err(Denied::Invalid));
        assert_eq!(store.check(Some(&key), Some("short"), addr()), Err(Denied::Invalid));

        assert_eq!(store.check(Some(&key), Some(&first), addr()).unwrap(), record.id);
        assert_eq!(store.check(Some(&key), Some(&first), addr()).unwrap(), record.id, "the same device, again");
        assert_eq!(store.check(Some(&key), Some(&second), addr()), Err(Denied::OtherDevice));
        assert!(store.list()[0].bound());

        // Its code was shown once.
        assert!(store.code(&record.id).is_err());

        // Untied, the next device to show it is its owner, and the first one is the stranger.
        store.unbind(&record.id).unwrap();
        assert_eq!(store.check(Some(&key), Some(&second), addr()).unwrap(), record.id);
        assert_eq!(store.check(Some(&key), Some(&first), addr()), Err(Denied::OtherDevice));

        store.revoke(&record.id).unwrap();
        assert_eq!(store.check(Some(&key), Some(&second), addr()), Err(Denied::Invalid));
        assert!(store.unbind(&record.id).is_err());
    }

    #[test]
    fn the_file_keeps_no_device_key_and_is_the_owners_alone() {
        let path = temp("file");
        let (mut store, _) = Store::create(&path, URL, false).unwrap();
        let (_, device_code) = store.add("a", Kind::Device).unwrap();
        let (_, shared_code) = store.add("everyone", Kind::Shared).unwrap();
        let device_secret = new_secret();
        store.check(Some(&key_of(&device_code)), Some(&device_secret), addr()).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&key_of(&device_code)), "a device key is not in the file");
        assert!(!text.contains(&device_secret), "nor is the device's secret");
        assert!(text.contains(&key_of(&shared_code)), "a shared key is, to be shown again");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(!path.with_extension("partial").exists());
    }

    #[test]
    fn a_change_made_by_another_program_is_seen_and_not_undone() {
        let path = temp("two-writers");
        let (mut server, _) = Store::create(&path, URL, false).unwrap();
        // The administrator's command, as another program with the same file.
        let mut command = Store::open(&path).unwrap();
        let (record, code) = command.add("a", Kind::Device).unwrap();
        let key = key_of(&code);
        let device = new_secret();

        // The server did not make the key, and lets it in.
        assert_eq!(server.check(Some(&key), Some(&device), addr()).unwrap(), record.id);
        // The command sees what the server wrote down, and when the key was used once flushed.
        server.flush();
        let seen = command.list();
        assert!(seen[0].bound());
        assert_eq!(seen[0].last_addr.as_deref(), Some("203.0.113.7"));

        // A second key made by the command leaves the first one's owner alone.
        command.add("b", Kind::Device).unwrap();
        assert_eq!(server.check(Some(&key), Some(&new_secret()), addr()), Err(Denied::OtherDevice));

        command.revoke(&record.id).unwrap();
        assert_eq!(server.check(Some(&key), Some(&device), addr()), Err(Denied::Invalid));
        assert_eq!(server.live().len(), 1);
        assert_eq!(command.prune().unwrap(), 1);
        assert_eq!(server.list().len(), 1);
    }

    #[test]
    fn what_is_there_is_not_replaced_and_what_is_wrong_is_refused() {
        let path = temp("refuse");
        Store::create(&path, URL, true).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(Store::create(&path, URL, false).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);

        assert!(Store::create(&temp("bad-url"), "https://signal.example.com", true).is_err());
        let mut store = Store::open(&path).unwrap();
        assert!(store.add("", Kind::Device).is_err());
        assert!(store.add("two\nlines", Kind::Device).is_err());
        assert!(store.add(&"x".repeat(MAX_NAME_CHARS + 1), Kind::Device).is_err());
        assert!(store.revoke("no-such-key").is_err());
        let shared = store.list()[0].id.clone();
        assert!(store.unbind(&shared).is_err(), "a shared key has no owner to let go of");

        std::fs::write(&path, b"{ not json").unwrap();
        assert!(Store::open(&path).is_err());
        // A server that already has its keys keeps them when the file goes bad under it.
        assert_eq!(store.list().len(), 1);
    }
}
