//! Local, profile-scoped records of successful connections. A display code is never a key.
pub mod pc;

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
};

pub fn device_code(public: &str) -> Result<String> {
    ensure!(public.len() == 43, "invalid device key length");
    let raw: [u8; 32] = B64
        .decode(public)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid device key"))?;
    let hash = Sha256::digest(raw);
    Ok(hash[..8]
        .chunks_exact(2)
        .map(|b| format!("{:02X}{:02X}", b[0], b[1]))
        .collect::<Vec<_>>()
        .join("-"))
}

pub fn valid_pc_id(id: &str) -> bool {
    (6..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn valid_label(s: &str, max: usize) -> bool {
    !s.trim().is_empty()
        && s.len() <= max
        && !s.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub key: String,
    pub name: String,
    pub os: String,
}

impl Device {
    pub fn validate(&self) -> Result<()> {
        device_code(&self.key)?;
        ensure!(
            valid_label(&self.name, 128) && valid_label(&self.os, 32),
            "invalid device description"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    pub device: Device,
    pub alias: Option<String>,
    pub trusted: bool,
    pub last_seen: u64,
    pub connections: u64,
}
impl Seen {
    pub fn name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.device.name)
    }
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostDevices {
    pub entries: Vec<Seen>,
}

impl HostDevices {
    pub fn trusts(&self, key: &str) -> bool {
        self.entries
            .iter()
            .any(|e| e.trusted && e.device.key == key)
    }
    /// Call only after admission, including local consent where required.
    pub fn connected(&mut self, device: Device, now: u64, trust: bool) -> Result<()> {
        device.validate()?;
        if let Some(entry) = self.entries.iter_mut().find(|e| e.device.key == device.key) {
            entry.device = device;
            entry.last_seen = now;
            entry.connections = entry.connections.saturating_add(1);
            entry.trusted |= trust;
        } else {
            self.entries.push(Seen {
                device,
                alias: None,
                trusted: trust,
                last_seen: now,
                connections: 1,
            });
        }
        self.entries.sort_by_key(|e| std::cmp::Reverse(e.last_seen));
        Ok(())
    }
    pub fn trust_selected(&mut self, keys: &[String]) -> Result<()> {
        ensure!(
            keys.iter()
                .all(|k| self.entries.iter().any(|e| &e.device.key == k)),
            "unknown device"
        );
        for entry in &mut self.entries {
            entry.trusted |= keys.contains(&entry.device.key);
        }
        Ok(())
    }
    pub fn edit(&mut self, key: &str, new_name: Option<&str>) -> Result<()> {
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.trusted && e.device.key == key)
            .context("unknown trusted device")?;
        if let Some(name) = new_name {
            ensure!(valid_label(name.trim(), 128), "invalid device name");
            entry.alias = Some(name.trim().into());
        } else {
            entry.trusted = false;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Pc {
    pub device: Device,
    pub id: String,
    pub alias: Option<String>,
}
impl Pc {
    pub fn name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.device.name)
    }
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ViewerPcs {
    pub entries: Vec<Pc>,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub enum Match {
    New,
    Same,
    Moved { old_id: String },
    Changed { expected_key: String },
}

impl ViewerPcs {
    pub fn identify(&self, id: &str, key: &str) -> Match {
        if let Some(pc) = self.entries.iter().find(|e| e.id == id) {
            return if pc.device.key == key {
                Match::Same
            } else {
                Match::Changed {
                    expected_key: pc.device.key.clone(),
                }
            };
        }
        self.entries
            .iter()
            .find(|e| e.device.key == key)
            .map(|e| Match::Moved {
                old_id: e.id.clone(),
            })
            .unwrap_or(Match::New)
    }
    /// Commit only the decision the viewer actually saw. A concurrent edit requires a fresh decision.
    pub fn connected(
        &mut self,
        id: &str,
        device: Device,
        reviewed: &Match,
        remember: bool,
    ) -> Result<()> {
        device.validate()?;
        ensure!(valid_pc_id(id), "invalid PC ID");
        ensure!(
            self.identify(id, &device.key) == *reviewed,
            "trusted PC changed during connection"
        );
        match reviewed {
            Match::New | Match::Changed { .. } if !remember => return Ok(()),
            Match::Changed { .. } => self.entries.retain(|pc| pc.id != id),
            _ => {}
        }
        if let Some(pc) = self.entries.iter_mut().find(|e| e.device.key == device.key) {
            pc.id = id.to_owned();
            pc.device = device;
        } else {
            self.entries.push(Pc {
                device,
                id: id.to_owned(),
                alias: None,
            });
        }
        Ok(())
    }
    pub fn edit(&mut self, key: &str, new_name: Option<&str>) -> Result<()> {
        let pos = self
            .entries
            .iter()
            .position(|p| p.device.key == key)
            .context("unknown trusted PC")?;
        if let Some(name) = new_name {
            ensure!(valid_label(name.trim(), 128), "invalid PC name");
            self.entries[pos].alias = Some(name.trim().into());
        } else {
            self.entries.remove(pos);
        }
        Ok(())
    }
}

pub trait List: Default + Serialize + DeserializeOwned {
    const SUFFIX: &'static str;
    fn validate(&self) -> Result<()>;
}
impl List for HostDevices {
    const SUFFIX: &'static str = ".trusted-viewers.json";
    fn validate(&self) -> Result<()> {
        let mut keys = std::collections::HashSet::new();
        for e in &self.entries {
            e.device.validate()?;
            ensure!(
                keys.insert(&e.device.key)
                    && e.connections > 0
                    && e.alias.as_ref().is_none_or(|s| valid_label(s, 128)),
                "invalid viewer record"
            );
        }
        Ok(())
    }
}
impl List for ViewerPcs {
    const SUFFIX: &'static str = ".trusted-pcs.json";
    fn validate(&self) -> Result<()> {
        let (mut keys, mut ids) = (
            std::collections::HashSet::new(),
            std::collections::HashSet::new(),
        );
        for e in &self.entries {
            e.device.validate()?;
            ensure!(
                valid_pc_id(&e.id)
                    && keys.insert(&e.device.key)
                    && ids.insert(&e.id)
                    && e.alias.as_ref().is_none_or(|s| valid_label(s, 128)),
                "invalid trusted PC record"
            );
        }
        Ok(())
    }
}

fn beside(p: &Path, suffix: &str) -> PathBuf {
    let mut path = p.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}
fn options() -> OpenOptions {
    let mut o = OpenOptions::new();
    o.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o
}
pub fn read<L: List>(profile: &Path) -> Result<L> {
    // The file is named: whoever reads the message has to find it to mend or remove it.
    let path = beside(profile, L::SUFFIX);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(L::default()),
        Err(e) => bail!("reading the trusted device file {}: {e}", path.display()),
    };
    let invalid = || format!("invalid trusted device file {}", path.display());
    let list: L = serde_json::from_slice(&bytes).with_context(invalid)?;
    list.validate().with_context(invalid)?;
    Ok(list)
}
/// Serialize competing host, controller and viewer updates. Readers see either complete snapshot.
pub fn update<L: List, T>(profile: &Path, change: impl FnOnce(&mut L) -> Result<T>) -> Result<T> {
    if let Some(dir) = profile.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let path = beside(profile, L::SUFFIX);
    let lock = options()
        .read(true)
        .create(true)
        .truncate(false)
        .open(beside(&path, ".lock"))?;
    lock.lock()?;
    let mut list: L = read(profile)?;
    let result = change(&mut list)?;
    list.validate()?;
    let tmp = beside(&path, &format!(".{:016x}.tmp", rand::random::<u64>()));
    let mut f = options().create_new(true).open(&tmp)?;
    let write = (|| -> Result<()> {
        f.write_all(&serde_json::to_vec(&list)?)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write.is_err() {
        let _ = fs::remove_file(tmp);
    }
    write?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(b: u8) -> Device {
        Device {
            key: B64.encode([b; 32]),
            name: "Remote PC".into(),
            os: "macOS".into(),
        }
    }

    #[test]
    fn display_code_hashes_key_bytes_and_rejects_bad_encodings() {
        assert_eq!(device_code(&device(0).key).unwrap(), "6668-7AAD-F862-BD77");
        for key in ["", &"0".repeat(32), &"!".repeat(43), &"A".repeat(44)] {
            assert!(device_code(key).is_err());
        }
    }

    #[test]
    fn host_only_trusts_admitted_selected_devices_and_preserves_alias() {
        let (a, b, c) = (device(1), device(2), device(3));
        let mut list = HostDevices::default();
        list.connected(a.clone(), 2, false).unwrap();
        list.connected(b.clone(), 3, true).unwrap();
        assert!(!list.trusts(&a.key));
        assert!(list.trust_selected(&[a.key.clone(), c.key]).is_err());
        assert!(!list.trusts(&a.key));
        list.trust_selected(std::slice::from_ref(&a.key)).unwrap();
        list.edit(&a.key, Some("Office")).unwrap();
        list.connected(a.clone(), 4, false).unwrap();
        assert_eq!(
            (list.entries[0].connections, list.entries[0].name()),
            (2, "Office")
        );
        list.edit(&a.key, None).unwrap();
        assert!(!list.trusts(&a.key) && list.trusts(&b.key));
    }

    #[test]
    fn viewer_replacement_is_explicit_and_id_collision_warns_first() {
        let (a, b) = (device(1), device(2));
        let mut list = ViewerPcs::default();
        list.connected("111111111", a.clone(), &Match::New, false).unwrap();
        assert!(list.entries.is_empty());
        list.connected("111111111", a.clone(), &Match::New, true).unwrap();
        list.edit(&a.key, Some("Home")).unwrap();
        let moved = list.identify("222222222", &a.key);
        assert_eq!(moved, Match::Moved { old_id: "111111111".into() });
        list.connected("222222222", a.clone(), &moved, false).unwrap();
        assert_eq!(list.entries[0].name(), "Home");
        assert_eq!(list.identify("222222222", &a.key), Match::Same);
        list.connected("111111111", b.clone(), &Match::New, true).unwrap();
        let changed = list.identify("222222222", &b.key);
        assert_eq!(
            changed,
            Match::Changed {
                expected_key: a.key.clone()
            }
        );
        list.connected("222222222", b.clone(), &changed, false).unwrap();
        assert_eq!(list.identify("222222222", &b.key), changed);
        assert!(list.connected("222222222", b.clone(), &Match::New, true).is_err());
        list.connected("222222222", b.clone(), &changed, true).unwrap();
        assert_eq!(list.entries.len(), 1);
        assert_eq!(list.identify("222222222", &b.key), Match::Same);
        list.edit(&b.key, None).unwrap();
        assert!(list.entries.is_empty());
    }

    #[test]
    fn concurrent_writers_keep_all_connections_and_corrupt_files_fail_closed() {
        let dir =
            std::env::temp_dir().join(format!("lampodesk-trust-{:016x}", rand::random::<u64>()));
        let path = dir.join("profile");
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    update(&path, |l: &mut HostDevices| {
                        l.connected(device(1), 10, false)
                    })
                    .unwrap()
                });
            }
        });
        let list: HostDevices = read(&path).unwrap();
        assert_eq!(list.entries[0].connections, 8);
        let file = beside(&path, HostDevices::SUFFIX);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::write(&file, b"{").unwrap();
        assert!(update(&path, |l: &mut HostDevices| l.connected(
            device(2),
            11,
            true
        ))
        .is_err());
        assert_eq!(fs::read(&file).unwrap(), b"{");
        fs::remove_dir_all(dir).unwrap();
    }
}
