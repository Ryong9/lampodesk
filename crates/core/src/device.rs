//! Per-profile signing identity. The connection code and the old device secret are never signing keys.
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use lampodesk_enroll::proof::{valid_public_key, DeviceKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    public_key: String,
    protected_seed: String,
}

fn beside(profile: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(profile);
    name.push(suffix);
    name.into()
}

fn options() -> OpenOptions {
    let mut opt = OpenOptions::new();
    opt.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opt.mode(0o600);
    }
    opt
}

fn read(path: &Path) -> Result<Option<Stored>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => Zeroizing::new(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let identity: Stored = serde_json::from_slice(&bytes)
        .ok()
        .context("invalid device identity file")?;
    ensure!(
        valid_public_key(&identity.public_key),
        "invalid stored device public key"
    );
    Ok(Some(identity))
}

fn stored(profile: &Path) -> Result<Stored> {
    let path = beside(profile, ".device.json");
    if let Some(id) = read(&path)? {
        return Ok(id);
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    // Host and viewer may start together. Recheck after acquiring the interprocess lock.
    let lock = options()
        .read(true)
        .create(true)
        .truncate(false)
        .open(beside(profile, ".device.lock"))?;
    lock.lock().context("locking device identity")?;
    if let Some(id) = read(&path)? {
        return Ok(id);
    }
    let seed = Zeroizing::new(rand::random::<[u8; 32]>());
    let public_key = DeviceKey::from_seed(seed.as_slice())?.public();
    let id = Stored {
        protected_seed: protect(seed.as_slice())?,
        public_key,
    };
    let tmp = beside(profile, &format!(".device-{:016x}.tmp", rand::random::<u64>()));
    let mut file: File = options().create_new(true).open(&tmp)?;
    let result = (|| -> Result<()> {
        file.write_all(&Zeroizing::new(serde_json::to_vec(&id)?))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result?;
    Ok(id)
}

/// The peer supplies a display label; trust decisions always use the verified full key.
pub fn computer_name() -> String {
    let name = gethostname::gethostname().to_string_lossy().into_owned();
    let mut label = String::new();
    for c in name.trim().chars().filter(|c| !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')) {
        if label.len() + c.len_utf8() > 128 { break; }
        label.push(c);
    }
    if label.trim().is_empty() { std::env::consts::OS.to_string() } else { label }
}

pub fn public_key(profile: &Path) -> Result<String> {
    Ok(stored(profile)?.public_key)
}

/// Reading a service profile from another Windows account must never create a key for that account.
pub fn existing_public_key(profile: &Path) -> Result<String> {
    Ok(read(&beside(profile, ".device.json"))?
        .context("this profile has not created its device key yet")?
        .public_key)
}

pub fn load_key(profile: &Path) -> Result<DeviceKey> {
    let id = stored(profile)?;
    let seed = unprotect(&id.protected_seed)?;
    let key = DeviceKey::from_seed(&seed)?;
    ensure!(
        key.public() == id.public_key,
        "device identity does not match stored public key"
    );
    Ok(key)
}

// Windows seals the seed to the account with DPAPI. Elsewhere the file itself, which only its owner
// can read, is the protection: a macOS Keychain item is tied to the program that made it, so the
// viewer reading the agent's key, or either one after an update, stops at a password window that
// nobody is there to answer on an unattended host.
fn protect(seed: &[u8]) -> Result<String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    #[cfg(windows)]
    return Ok(STANDARD.encode(dpapi(seed, true)?.as_slice()));
    #[cfg(not(windows))]
    Ok(STANDARD.encode(seed))
}

fn unprotect(encoded: &str) -> Result<Zeroizing<Vec<u8>>> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let bytes = Zeroizing::new(STANDARD.decode(encoded).ok().context("invalid stored device key")?);
    #[cfg(windows)]
    return dpapi(&bytes, false);
    #[cfg(not(windows))]
    Ok(bytes)
}

#[cfg(windows)]
fn dpapi(bytes: &[u8], protect: bool) -> Result<Zeroizing<Vec<u8>>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    use zeroize::Zeroize;
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into()?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error()).context("accessing the Windows device key");
        }
        let data = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let result = Zeroizing::new(data.to_vec());
        data.zeroize();
        LocalFree(output.pbData.cast());
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_starts_share_one_identity_and_corruption_is_not_a_rotation() {
        let dir = std::env::temp_dir().join(format!("lampodesk-proof-{:016x}", rand::random::<u64>()));
        let path = dir.join("config.toml");
        assert!(existing_public_key(&path).is_err());
        assert!(!dir.exists());
        let keys = std::thread::scope(|scope| {
            (0..5)
                .map(|_| scope.spawn(|| load_key(&path).unwrap().public()))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(keys.iter().all(|key| key == &existing_public_key(&path).unwrap()));
        assert_ne!(public_key(&dir.join("second.toml")).unwrap(), keys[0]);
        fs::write(beside(&path, ".device.json"), "{}").unwrap();
        assert!(load_key(&path).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
