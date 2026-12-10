use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use lampodesk_enroll::proof::valid_public_key;
use serde::Deserialize;

#[cfg(windows)]
mod windows;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    devices: Vec<String>,
}

#[derive(Default)]
pub(super) struct Policy {
    devices: HashSet<String>,
}

impl Policy {
    pub fn load(path: &Path) -> Result<Self> {
        const LIMIT: u64 = 1024 * 1024;
        let mut bytes = Vec::new();
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // A FIFO accidentally installed in place of the policy must not stall revocation.
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = options.open(path)?;
        let info = file.metadata()?;
        ensure!(info.is_file(), "device policy must be a regular file");
        #[cfg(windows)]
        windows::check(path, &file).context("unsafe device policy permissions")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let uid = unsafe { libc::geteuid() };
            for entry in [info, std::fs::metadata(parent)?] {
                ensure!(
                    (entry.uid() == uid || entry.uid() == 0) && entry.mode() & 0o022 == 0,
                    "device policy and its directory must be writable only by their trusted owner"
                );
            }
        }
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= LIMIT, "device policy too large");
        Self::parse(&bytes)
    }

    pub(super) fn parse(bytes: &[u8]) -> Result<Self> {
        let doc: Document = serde_json::from_slice(bytes).context("invalid device policy")?;
        let mut devices = HashSet::new();
        for key in doc.devices {
            ensure!(valid_public_key(&key), "invalid device public key");
            ensure!(devices.insert(key), "duplicate device public key");
        }
        Ok(Self { devices })
    }

    pub fn known(&self, key: &str) -> bool {
        self.devices.contains(key)
    }
}

#[cfg(test)]
pub(super) fn private_test_dir(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    #[cfg(windows)]
    {
        // Some developer and CI temp roots grant other local accounts Modify.
        let script = r#"$ErrorActionPreference='Stop'
            $acl=[Security.AccessControl.DirectorySecurity]::new()
            $acl.SetAccessRuleProtection($true,$false)
            $me=[Security.Principal.WindowsIdentity]::GetCurrent().User
            $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($me,'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
            [IO.Directory]::SetAccessControl($env:LAMPODESK_TEST_POLICY_DIR,$acl)"#;
        let result = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("LAMPODESK_TEST_POLICY_DIR", dir)
            .status()
            .unwrap();
        assert!(result.success());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_policy_never_grants_partial_access() {
        let key = lampodesk_enroll::proof::DeviceKey::from_seed(&[9; 32])
            .unwrap()
            .public();
        let host = serde_json::json!({"id":"123456789", "public_key":key, "viewers":[]});
        for invalid in [
            serde_json::json!({"hosts":[host]}),
            serde_json::json!({"devices":[key, key]}),
            serde_json::json!({"devices":[key, "bad"]}),
            serde_json::json!({"devices":[], "allow_all":true}),
        ] {
            assert!(Policy::parse(invalid.to_string().as_bytes()).is_err());
        }
        assert!(!Policy::default().known(&key));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_writable_policy() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("lampodesk-acl-{:016x}", rand::random::<u64>()));
        private_test_dir(&dir);
        let file = dir.join("policy.json");
        std::fs::write(&file, br#"{"devices":[]}"#).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(Policy::load(&file).is_ok());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(Policy::load(&file).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn ordinary_users_must_not_be_able_to_edit_the_windows_policy() {
        let dir = std::env::temp_dir().join(format!("lampodesk-acl-{:016x}", rand::random::<u64>()));
        private_test_dir(&dir);
        let file = dir.join("policy.json");
        std::fs::write(&file, br#"{"devices":[]}"#).unwrap();
        Policy::load(&file).expect("private test directory");
        let acl = std::process::Command::new("icacls.exe")
            .arg(&file)
            .args(["/grant", "*S-1-5-32-545:(M)"])
            .output()
            .unwrap();
        assert!(acl.status.success());
        assert!(Policy::load(&file).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
