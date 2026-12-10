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
//! A device key is tied to a second thing as well: the public signing key the device proved to
//! have when it first came with the key. That is what makes entering the code all there is to
//! enrolling a device. The server takes the signing key of whoever uses the code first, and
//! from then on the code lets in that device and no other. A shared key ties nothing, so the
//! devices that use one are still written down by the administrator (`device_policy`).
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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use lampodesk_enroll::{new_secret, unprotected_signal_url, valid_secret, valid_signal_url, ConnectionCode, Relay};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const FILE_VERSION: u32 = 1;
/// The most keys one server keeps. Each is a couple of hundred bytes, and every check walks
/// all of them.
pub const MAX_KEYS: usize = 10_000;
const MAX_NAME_CHARS: usize = 64;
/// How long a change waits for the lock. Whoever holds it is writing a small file; longer than
/// this and something is wrong, and a server that waited on it would stop serving meanwhile.
const LOCK_WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// Any number of devices.
    Shared,
    /// The device that shows it first.
    Device,
}

// No `Debug`: a shared key is in here as it is.
#[derive(Clone, Serialize, Deserialize)]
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
    /// The public signing key of the device a device key belongs to. None until that device
    /// first proves it has the key's other half; a key taken before servers asked for that
    /// gets it the next time its device comes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public: Option<String>,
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

#[derive(Default, Serialize, Deserialize)]
struct KeyFile {
    version: u32,
    /// Where apps reach this server. It goes into every connection code.
    public_url: String,
    /// A relay server for apps that cannot reach each other directly, with the account to use
    /// it by. It goes into every connection code made from then on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relay: Option<Relay>,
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
    /// A shared key, shown by a device the administrator has not written down.
    UnknownDevice,
    /// The key could not be looked into or written down just now. Not the caller's fault.
    Busy,
}

/// A device that has proved, on this connection, that it holds a signing key.
#[derive(Clone, Copy)]
pub struct Proven<'a> {
    /// The public half of that key.
    pub public: &'a str,
    /// Whether the administrator has written this device down in the device registry.
    pub registered: bool,
}

pub struct Store {
    path: PathBuf,
    file: KeyFile,
    /// What the file looked like when `file` was read, to notice a change by.
    stamp: Option<Stamp>,
    /// What the file looked like when it could last not be read. It is not read again, and
    /// not complained about again, until it looks different: every connection asks.
    unreadable: Option<Stamp>,
    /// How often each device key was shown by a device it does not belong to, since the last
    /// time that was said in the log.
    strangers: HashMap<String, u32>,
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

/// A file beside the key file: the key file's name with `suffix` added. Added, and not put in
/// place of the extension: `keys.json` and `state.json` in one folder would otherwise both
/// write through `*.partial`, and one would end up with the other's content.
pub fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// Time, size and, where there is one, the file's own number: each write makes a new file.
type Stamp = (SystemTime, u64, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let number = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let number = 0;
    Some((meta.modified().ok()?, meta.len(), number))
}

/// Refuses to change a key file that belongs to another account. The file written in its
/// place would belong to whoever ran the command (root, as a rule), and the server, running as
/// the file's owner, could no longer read it: the command would report a key revoked that the
/// server went on accepting.
fn same_owner(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata(path) {
            // SAFETY: takes no arguments and cannot fail.
            let me = unsafe { libc::geteuid() };
            if meta.uid() != me {
                bail!(
                    "{} belongs to another account. Run this as that account (for example with `sudo -u <account>`), not as root",
                    path.display()
                );
            }
        }
    }
    let _ = path;
    Ok(())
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
    let partial = beside(path, ".partial");
    // Made new each time: one left there by somebody else, or a link put in its place, is not
    // written through.
    let _ = std::fs::remove_file(&partial);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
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
    let lock_path = beside(path, ".lock");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    // Its owner's alone: whoever can open the file can hold the lock.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&lock_path).with_context(|| format!("opening {}", lock_path.display()))?;
    // Not waited for without end: the server takes this lock while it serves.
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!("{} is held by another program for more than {}s", lock_path.display(), LOCK_WAIT.as_secs())
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e).with_context(|| format!("locking {}", lock_path.display())),
        }
    }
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
        // Every app would send its key there in the clear, and apps refuse a code that says so.
        if unprotected_signal_url(public_url) {
            bail!("the public address has to be encrypted (wss://): keys travel to it. ws:// is for this machine's own address");
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty() && !d.exists()) {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            // A folder made for the keys is their owner's alone. One that is already there is
            // left as it is.
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.create(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let _lock = lock(path)?;
        if path.symlink_metadata().is_ok() {
            bail!("{} already exists; it is left as it is", path.display());
        }
        write(path, &KeyFile { version: FILE_VERSION, public_url: public_url.to_string(), relay: None, keys: Vec::new() })?;
        drop(_lock);
        let mut store = Self::open(path)?;
        let code = if shared { Some(store.add("shared", Kind::Shared)?.1) } else { None };
        Ok((store, code))
    }

    pub fn open(path: &Path) -> Result<Self> {
        // Looked at before it is read: a change in between is then seen as one.
        let stamp = stamp(path);
        let file = read(path)?;
        Ok(Self { path: path.to_path_buf(), file, stamp, unreadable: None, used: HashMap::new(), strangers: HashMap::new() })
    }

    pub fn public_url(&self) -> &str {
        &self.file.public_url
    }

    /// The relay connection codes carry, as where it is. Its account is not told.
    pub fn relay_urls(&mut self) -> Option<Vec<String>> {
        self.refresh();
        self.file.relay.as_ref().map(|relay| relay.urls.clone())
    }

    /// Sets, or with `None` takes away, the relay that connection codes carry. Codes handed out
    /// before do not change: an app learns of the relay when it is given a code made after.
    pub fn set_relay(&mut self, relay: Option<Relay>) -> Result<()> {
        self.change(|file| {
            file.relay = relay;
            Ok(())
        })
    }

    /// Reads the file again if a command has changed it since it was read.
    fn refresh(&mut self) {
        let current = stamp(&self.path);
        if current == self.stamp || (current.is_some() && current == self.unreadable) {
            return;
        }
        match read(&self.path) {
            Ok(file) => {
                self.file = file;
                self.stamp = current;
                self.unreadable = None;
            }
            // Keeps what it has: a file that cannot be read must not turn every app away, and
            // must not let everyone in either. Said once for each state the file is found in,
            // and said loudly: keys revoked since are still accepted until this is put right.
            Err(e) => {
                self.unreadable = current;
                log::error!(
                    "the key file changed and cannot be read. The keys from before are kept, so a key revoked since \
                     is STILL ACCEPTED. Check the file and who owns it: {e:#}"
                );
            }
        }
    }

    /// Changes the file under the lock, starting from the file as it is at that moment.
    fn change<T>(&mut self, change: impl FnOnce(&mut KeyFile) -> Result<T>) -> Result<T> {
        let _lock = lock(&self.path)?;
        same_owner(&self.path)?;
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
        self.unreadable = None;
        self.used.clear();
        Ok(out)
    }

    /// Whether a connection that shows `key` and `device` is let in. Ties a device key to the
    /// device on its first use.
    #[cfg(test)]
    pub fn check(&mut self, key: Option<&str>, device: Option<&str>, addr: IpAddr) -> Result<String, Denied> {
        self.check_access(key, device, addr, true, None)
    }

    /// `bind` is false for the look at the request alone, which writes nothing down. `proven`
    /// is the signing key the device has proved by then, on a server that asks for one: a
    /// device key is tied to it as it is to the device's secret, and a shared key is let in
    /// only for a device the administrator registered.
    pub(super) fn check_access(
        &mut self,
        key: Option<&str>,
        device: Option<&str>,
        addr: IpAddr,
        bind: bool,
        proven: Option<Proven>,
    ) -> Result<String, Denied> {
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
        let (id, kind, owner, signer) = (record.id.clone(), record.kind, record.device.clone(), record.public.clone());
        match kind {
            Kind::Device => {
                // A device key shown without a device's secret is an app that cannot be told from
                // any other, which is what this kind of key is there to prevent.
                let device = device.filter(|d| valid_secret(d)).ok_or(Denied::Invalid)?;
                let device_hash = sha256_hex(device);
                let public = proven.map(|proven| proven.public);
                let mine = owner.as_deref().is_none_or(|owner| same(owner, &device_hash))
                    && signer.as_deref().zip(public).is_none_or(|(signer, public)| same(signer, public));
                if !mine {
                    *self.strangers.entry(id).or_default() += 1;
                    return Err(Denied::OtherDevice);
                }
                // Something of this device is not written down yet: its secret on the key's
                // first use, its signing key the first time it proves one.
                if bind && (owner.is_none() || (signer.is_none() && public.is_some())) {
                    self.bind(&id, &device_hash, public)?;
                }
            }
            // Nothing ties a shared key to a device, so the device itself has to be known.
            Kind::Shared if proven.is_some_and(|proven| !proven.registered) => return Err(Denied::UnknownDevice),
            Kind::Shared => {}
        }
        if bind {
            self.used.insert(id.clone(), (now(), addr.to_string()));
        }
        Ok(id)
    }

    /// Whether `id` is a key that belongs to one device.
    pub(super) fn is_device_key(&self, id: &str) -> bool {
        self.file.keys.iter().any(|k| k.id == id && k.kind == Kind::Device)
    }

    /// Writes down that the key is this device's: its secret, and its signing key when it has
    /// proved one. Decided against the file as it is under the lock: two devices enrolling at
    /// once do not both get it.
    fn bind(&mut self, id: &str, device_hash: &str, public: Option<&str>) -> Result<(), Denied> {
        let bound = self.change(|file| {
            let record = file.keys.iter_mut().find(|k| k.id == id).context("the key is gone")?;
            if record.revoked {
                bail!("the key was revoked");
            }
            let mine = record.device.as_deref().is_none_or(|owner| same(owner, device_hash))
                && record.public.as_deref().zip(public).is_none_or(|(signer, public)| same(signer, public));
            if !mine {
                return Ok(None);
            }
            let first = record.device.is_none();
            record.device = Some(device_hash.to_string());
            if record.public.is_none() {
                record.public = public.map(str::to_string);
            }
            Ok(Some(first))
        });
        match bound {
            Ok(Some(true)) => {
                log::info!("key {id} now belongs to the device that enrolled with it");
                Ok(())
            }
            Ok(Some(false)) => {
                log::info!("key {id} is now tied to its device's signing key");
                Ok(())
            }
            Ok(None) => Err(Denied::OtherDevice),
            // Not written down is not let in: the next device would be taken for the first.
            // But it is the server that could not write, and the app is told so, not that its
            // key is bad.
            Err(e) => {
                log::error!("key {id} could not be tied to its device: {e:#}");
                Err(Denied::Busy)
            }
        }
    }

    /// Makes a key and returns it with its connection code. A device key's code exists only in
    /// what this returns.
    pub fn add(&mut self, name: &str, kind: Kind) -> Result<(KeyRecord, String)> {
        let name = clean_name(name)?;
        let key = new_secret();
        let mut heading = (String::new(), None);
        let record = self.change(|file| {
            // Read under the lock with the rest: the address and the relay as they are now.
            heading = (file.public_url.clone(), file.relay.clone());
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
                public: None,
                created: now(),
                last_used: None,
                last_addr: None,
                revoked: false,
            };
            file.keys.push(record.clone());
            Ok(record)
        })?;
        Ok((record, ConnectionCode { signal_url: heading.0, key, relay: heading.1 }.encode()))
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
        Ok(ConnectionCode { signal_url: self.file.public_url.clone(), key, relay: self.file.relay.clone() }.encode())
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
        // A code that got into the wrong hands shows as this: the key's own device is fine, and
        // somebody else keeps trying it.
        for (id, times) in self.strangers.drain() {
            log::warn!("key {id} was shown {times} times by a device it does not belong to; if its code may have leaked, revoke it");
        }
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

        store.revoke(&record.id).unwrap();
        assert_eq!(store.check(Some(&key), Some(&first), addr()), Err(Denied::Invalid));
        assert_eq!(store.check(Some(&key), Some(&second), addr()), Err(Denied::Invalid));
    }

    #[test]
    fn a_device_key_is_tied_to_the_signing_key_its_device_proves() {
        let path = temp("signer");
        let (mut store, _) = Store::create(&path, URL, false).unwrap();
        let (record, code) = store.add("a", Kind::Device).unwrap();
        let (key, device) = (key_of(&code), new_secret());
        let proven = |public| Some(Proven { public, registered: false });
        let mut show = |device: &str, bind, proven| store.check_access(Some(&key), Some(device), addr(), bind, proven);

        // Looking at the request ties nothing, with or without a signing key.
        assert_eq!(show(&device, false, None), Ok(record.id.clone()));
        assert_eq!(show(&device, false, proven("first")), Ok(record.id.clone()));
        // The first device to prove a signing key with the key has it, registered or not,
        assert_eq!(show(&device, true, proven("first")), Ok(record.id.clone()));
        assert_eq!(show(&device, true, proven("first")), Ok(record.id.clone()));
        // and no other signing key comes in by it, even with the device's secret.
        assert_eq!(show(&device, true, proven("second")), Err(Denied::OtherDevice));
        assert_eq!(show(&new_secret(), true, proven("first")), Err(Denied::OtherDevice));
        // What was tied is in the file: a server started afresh holds to it.
        let mut again = Store::open(&path).unwrap();
        assert_eq!(again.check_access(Some(&key), Some(&device), addr(), true, proven("second")), Err(Denied::OtherDevice));
        assert_eq!(again.check_access(Some(&key), Some(&device), addr(), true, proven("first")), Ok(record.id));

        // A shared key ties nothing, so its devices are the ones the administrator registered.
        let (shared, code) = again.add("everybody", Kind::Shared).unwrap();
        let key = key_of(&code);
        let registered = |registered| Some(Proven { public: "third", registered });
        assert_eq!(again.check_access(Some(&key), Some(&device), addr(), true, registered(false)), Err(Denied::UnknownDevice));
        assert_eq!(again.check_access(Some(&key), Some(&device), addr(), true, registered(true)), Ok(shared.id));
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
        assert!(!beside(&path, ".partial").exists());
        assert_eq!(beside(&path, ".lock").file_name().unwrap(), "keys.json.lock");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(beside(&path, ".lock")).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn codes_carry_the_relay_from_when_it_is_set() {
        let path = temp("relay");
        let (mut store, code) = Store::create(&path, URL, true).unwrap();
        assert!(ConnectionCode::decode(&code.unwrap()).unwrap().relay.is_none());
        assert!(store.relay_urls().is_none());

        let relay = Relay { urls: vec!["turn:203.0.113.9:3478?transport=udp".into()], username: "lampodesk".into(), credential: new_secret() };
        store.set_relay(Some(relay.clone())).unwrap();
        assert_eq!(store.relay_urls().unwrap(), relay.urls);
        // A new key's code, and the shared key's code shown again, both carry it now.
        let (_, device_code) = store.add("a", Kind::Device).unwrap();
        assert_eq!(ConnectionCode::decode(&device_code).unwrap().relay, Some(relay.clone()));
        let shared = store.list()[0].id.clone();
        assert_eq!(ConnectionCode::decode(&store.code(&shared).unwrap()).unwrap().relay, Some(relay.clone()));
        // Another program sees it, and its account is in the file its owner alone reads.
        assert_eq!(Store::open(&path).unwrap().relay_urls().unwrap(), relay.urls);

        store.set_relay(None).unwrap();
        let (_, later) = store.add("b", Kind::Device).unwrap();
        assert!(ConnectionCode::decode(&later).unwrap().relay.is_none());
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
        // Keys travel to the public address; it is encrypted, or it is this machine.
        assert!(Store::create(&temp("plain-url"), "ws://signal.example.com", true).is_err());
        assert!(Store::create(&temp("local-url"), "ws://127.0.0.1:8443", true).is_ok());
        let mut store = Store::open(&path).unwrap();
        assert!(store.add("", Kind::Device).is_err());
        assert!(store.add("two\nlines", Kind::Device).is_err());
        assert!(store.add(&"x".repeat(MAX_NAME_CHARS + 1), Kind::Device).is_err());
        assert!(store.revoke("no-such-key").is_err());

        std::fs::write(&path, b"{ not json").unwrap();
        assert!(Store::open(&path).is_err());
        // A server that already has its keys keeps them when the file goes bad under it, and
        // does not read the bad file again for every caller.
        assert_eq!(store.list().len(), 1);
        let seen = store.unreadable;
        assert!(seen.is_some());
        assert_eq!(store.check(None, None, addr()), Err(Denied::Required));
        assert_eq!(store.unreadable, seen);
    }
}
