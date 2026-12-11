//! Works out which release this is a build of, and hands it to the library as two constants.
//!
//! The version tag decides: `git describe` in a checkout, and in a source archive the same
//! thing filled in by `git archive` (`archive-stamp.txt`, marked `export-subst`). Where neither
//! is to be had, the package's own number stands, with the day of the commit if that much is known.
use std::path::{Path, PathBuf};
use std::process::Command;

include!("src/describe.rs");

fn main() {
    let here = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    let package = std::env::var("CARGO_PKG_VERSION").expect("cargo sets it");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/describe.rs");
    println!("cargo:rerun-if-changed=archive-stamp.txt");

    let (described, day) = stamped(&here).unwrap_or_else(|| asked(&here));
    let version = match described.as_deref().and_then(|text| from_describe(text, &day)) {
        // The tag and Cargo.toml agree on the release: the tag says the rest.
        Some(version) if release_of(&version) == package => version,
        Some(version) => {
            if !version.contains('+') {
                // The tagged commit itself, and Cargo.toml names another release: the tag sits
                // on the wrong commit, or the number was not changed with it.
                println!("cargo:warning=this commit is tagged v{version} and Cargo.toml says {package}");
            }
            // Cargo.toml was moved on to the next release and its tag is not there yet.
            between(&package, &day)
        }
        None => between(&package, &day),
    };
    println!("cargo:rustc-env=LAMPODESK_VERSION={version}");
    println!("cargo:rustc-env=LAMPODESK_DATE={day}");
}

/// What `git archive` wrote into the stamp, when this is a source archive: the description of
/// the commit, absent where no version tag reaches it, and the day of the commit.
fn stamped(here: &Path) -> Option<(Option<String>, String)> {
    let text = std::fs::read_to_string(here.join("archive-stamp.txt")).ok()?;
    let mut lines = text.lines();
    let (described, day) = (lines.next()?.trim(), lines.next()?.trim());
    if described.contains("$Format") || day.contains("$Format") {
        return None;
    }
    Some(((!described.is_empty()).then(|| described.to_string()), day.to_string()))
}

/// What git says in a checkout. Nothing, where there is no git or no repository.
fn asked(here: &Path) -> (Option<String>, String) {
    let git = |args: &[&str]| {
        let out = Command::new("git").arg("-C").arg(here).args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
    };
    // Built again when the commit or the tags change: the files git keeps them in.
    for dir in ["--absolute-git-dir", "--git-common-dir"] {
        if let Some(dir) = git(&["rev-parse", dir]) {
            let dir = if Path::new(&dir).is_absolute() { PathBuf::from(dir) } else { here.join(dir) };
            for name in ["HEAD", "refs/heads", "refs/tags", "packed-refs"] {
                let path = dir.join(name);
                if path.exists() {
                    println!("cargo:rerun-if-changed={}", path.display());
                }
            }
        }
    }
    let described = git(&["describe", "--tags", "--match", "v[0-9]*", "--abbrev=7"]);
    // The day the commit was made, as its committer's clock had it.
    let day = git(&["log", "-1", "--format=%cs"]).unwrap_or_default();
    (described, day)
}
