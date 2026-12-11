//! Which release this program was built from.
//!
//! A release is a commit that carries a version tag, `v1.0.1`. The version a program shows is
//! read from that tag when it is built: `1.0.1` on the tagged commit, `1.0.1+20261211` for a
//! commit after it, the part after the plus being the day of that commit. The number in
//! `Cargo.toml` is the same number: a release changes it in the commit that is then tagged.
//! Until that tag is there the number stands with the day after it, which is not a release.

pub mod describe;

/// What this build calls itself, as `--version` and the controller's window show it.
pub const VERSION: &str = env!("LAMPODESK_VERSION");

/// The day of the commit it was built from, `2026-12-11`. Empty where that could not be told.
pub const DATE: &str = env!("LAMPODESK_DATE");

/// The release this build belongs to, `1.0.1`: the version without what marks a build made
/// between releases.
pub fn release() -> &'static str {
    describe::release_of(VERSION)
}

/// Whether this is the tagged commit itself, and not a build made after it or without a tag.
pub fn is_release() -> bool {
    !VERSION.contains('+')
}

/// Writes this build's version where macOS's search keeps what it knows of a file, so that
/// Spotlight finds the executable by its version and `mdls` shows it. A bare executable has no
/// other place for it that the system reads: Finder's own "version" line is for app bundles.
///
/// It is kept in the file's extended attributes: the contents, and so the program's signature,
/// are as they were. Written only when it is not there already; where the file cannot be
/// written (installed for every user, say) nothing changes. Does nothing on other systems.
pub fn mark_executable() {
    #[cfg(target_os = "macos")]
    macos::mark(VERSION);
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::os::unix::ffi::OsStrExt;

    extern "C" {
        fn getxattr(path: *const c_char, name: *const c_char, value: *mut c_void, size: usize, position: u32, options: c_int) -> isize;
        fn setxattr(path: *const c_char, name: *const c_char, value: *const c_void, size: usize, position: u32, options: c_int) -> c_int;
    }

    /// The attribute Spotlight reads a file's version from.
    const NAME: &[u8] = b"com.apple.metadata:kMDItemVersion\0";

    pub fn mark(version: &str) {
        let Some(value) = plist_string(version) else { return };
        let Ok(executable) = std::env::current_exe().and_then(std::fs::canonicalize) else { return };
        let Ok(path) = CString::new(executable.as_os_str().as_bytes()) else { return };
        let mut there = [0u8; 96];
        // SAFETY: the path and the name end in a NUL, and the buffer is as long as is said.
        let read = unsafe { getxattr(path.as_ptr(), NAME.as_ptr().cast(), there.as_mut_ptr().cast(), there.len(), 0, 0) };
        if usize::try_from(read).is_ok_and(|n| n <= there.len() && there[..n] == value[..]) {
            return;
        }
        // SAFETY: as above; the value is read, `value.len()` bytes of it.
        unsafe { setxattr(path.as_ptr(), NAME.as_ptr().cast(), value.as_ptr().cast(), value.len(), 0, 0) };
    }

    /// `text` as the property list the system expects there: one ASCII string, in the binary
    /// form. `None` for what is not plain ASCII or is too long to be a version.
    pub fn plist_string(text: &str) -> Option<Vec<u8>> {
        let bytes = text.as_bytes();
        if bytes.is_empty() || bytes.len() > 64 || !bytes.iter().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        let mut out = b"bplist00".to_vec();
        if bytes.len() < 15 {
            out.push(0x50 | bytes.len() as u8);
        } else {
            // A longer string says its length as a number of its own.
            out.extend_from_slice(&[0x5F, 0x10, bytes.len() as u8]);
        }
        out.extend_from_slice(bytes);
        let table = out.len() as u64;
        // One object, at offset 8; offsets and references of one byte each.
        out.push(8);
        out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 1]);
        out.extend_from_slice(&1u64.to_be_bytes());
        out.extend_from_slice(&0u64.to_be_bytes());
        out.extend_from_slice(&table.to_be_bytes());
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::describe::*;

    #[test]
    fn a_tagged_commit_is_the_release_and_later_ones_carry_their_day() {
        assert_eq!(from_describe("v1.0.1", "2026-12-11").as_deref(), Some("1.0.1"));
        assert_eq!(from_describe("v1.0.1\n", "").as_deref(), Some("1.0.1"));
        assert_eq!(from_describe("v1.0.1-3-gabc1234", "2026-12-11").as_deref(), Some("1.0.1+20261211"));
        assert_eq!(from_describe("v12.0.34-120-g0123abcd", "2027-01-02").as_deref(), Some("12.0.34+20270102"));
        for other in ["", "1.0.1", "v1.0", "v1.0.x", "v1.0.1-rc1", "v1.0.1-3", "v1.0.1-x-gabc1234", "v1.0.1-3-abc1234", "backup/mac-keys", "v1..1"] {
            assert_eq!(from_describe(other, "2026-12-11"), None, "{other}");
        }
    }

    #[test]
    fn a_build_between_releases_is_marked_with_the_day_of_its_commit() {
        assert_eq!(between("1.0.1", "2026-12-11"), "1.0.1+20261211");
        assert_eq!(between("1.0.1", ""), "1.0.1");
        assert_eq!(between("1.0.1", "yesterday"), "1.0.1");
        assert_eq!(between("1.0.1", "2026-12-1"), "1.0.1");
        assert_eq!(release_of("1.0.1+20261211"), "1.0.1");
        assert_eq!(release_of("1.0.1"), "1.0.1");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_version_is_written_as_the_property_list_macos_reads() {
        // What Python's plistlib makes of the same strings.
        assert_eq!(
            super::macos::plist_string("1.0.1").unwrap(),
            [98, 112, 108, 105, 115, 116, 48, 48, 85, 49, 46, 48, 46, 49, 8, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 14]
        );
        assert_eq!(
            super::macos::plist_string("1.0.1+20261211-extra").unwrap(),
            [98, 112, 108, 105, 115, 116, 48, 48, 95, 16, 20, 49, 46, 48, 46, 49, 43, 50, 48, 50, 54, 49, 50, 49, 49, 45, 101, 120, 116, 114, 97, 8, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 31]
        );
        assert!(super::macos::plist_string("").is_none());
        assert!(super::macos::plist_string("한글").is_none());
    }

    #[test]
    fn this_build_knows_its_own_version() {
        // Whatever it was built from, the release it belongs to is the package's number.
        assert_eq!(super::release(), env!("CARGO_PKG_VERSION"));
        assert!(super::VERSION.starts_with(super::release()));
    }
}
