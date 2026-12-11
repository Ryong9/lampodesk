// How a version is read from what git says of a commit. Shared by the build script, which
// includes this file, and the library, which tests it.

/// The version a build shows, from `git describe --tags --match 'v[0-9]*'` and the day of the
/// commit, `2026-12-11`.
///
/// * `v1.0.1`, the tagged commit itself: `1.0.1`. This is a release.
/// * `v1.0.1-3-gabc1234`, a commit after it: `1.0.1+20261211`. Not a release; the part after
///   the plus is the day of the commit it was built from.
///
/// `None` for anything else, a tag that is not a version among them.
pub fn from_describe(text: &str, day: &str) -> Option<String> {
    let text = text.trim().strip_prefix('v')?;
    let (version, rest) = match text.split_once('-') {
        Some((version, rest)) => (version, Some(rest)),
        None => (text, None),
    };
    let numbers: Vec<&str> = version.split('.').collect();
    if numbers.len() != 3 || numbers.iter().any(|n| n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    match rest {
        None => Some(version.to_string()),
        Some(rest) => {
            let (ahead, commit) = rest.split_once('-')?;
            let hash = commit.strip_prefix('g')?;
            if ahead.is_empty() || !ahead.bytes().all(|b| b.is_ascii_digit()) || hash.is_empty() || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            Some(between(version, day))
        }
    }
}

/// The version of a build that is not a release: the number with the day of its commit after
/// it, so that it is not taken for the release of that number. The number alone where the day
/// is not known, which is where nothing of the commit is.
pub fn between(version: &str, day: &str) -> String {
    match compact(day) {
        Some(day) => format!("{version}+{day}"),
        None => version.to_string(),
    }
}

/// The release a shown version belongs to: what stands before any plus.
pub fn release_of(version: &str) -> &str {
    version.split('+').next().unwrap_or(version)
}

/// `2026-12-11` as `20261211`. `None` for what is not a day written that way.
fn compact(day: &str) -> Option<String> {
    let parts: Vec<&str> = day.trim().split('-').collect();
    let digits = |text: &str, len: usize| text.len() == len && text.bytes().all(|b| b.is_ascii_digit());
    (parts.len() == 3 && digits(parts[0], 4) && digits(parts[1], 2) && digits(parts[2], 2)).then(|| parts.concat())
}
