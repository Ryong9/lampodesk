//! The connection log: who connected to this machine, who tried and failed, for how long, and
//! which files they sent.
//!
//! It is kept in a file beside the configuration so that it survives the agent, and holds
//! addresses, times and verified peer identities; of a file, its size, kind and SHA-256, and
//! never its name. Old entries are dropped after [`KEEP_FOR_SECS`], whether or not
//! anything new is recorded: the agent looks every hour and before showing the log. When there
//! are too many, failed attempts go first, so that someone hammering the password cannot push
//! the record of real sessions out.

use std::path::{Path, PathBuf};

use lampodesk_control::{LogEntry, LogKind, LogReply};
use lampodesk_core::transfer::Received;

/// How long an entry is kept: 30 days.
pub const KEEP_FOR_SECS: u64 = 30 * 24 * 60 * 60;
/// Most entries kept.
const MAX_ENTRIES: usize = 500;

struct Record {
    entry: LogEntry,
    /// The session this entry is waiting on, while it is connected.
    session: Option<String>,
}

pub struct History {
    path: PathBuf,
    /// Oldest first.
    records: Vec<Record>,
    /// Whether the last write failed, to complain about it once.
    write_failed: bool,
}

fn shortened(text: &str) -> String {
    text.chars().take(LogReply::MAX_TEXT_CHARS).collect()
}

impl History {
    /// Reads the log kept at `path`. A session the file still shows as connected belongs to an
    /// agent that stopped before the session ended; its end is unknown.
    pub fn load(path: PathBuf, now: u64) -> Self {
        let mut records = Vec::new();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                for line in text.lines().filter(|line| !line.trim().is_empty()) {
                    match serde_json::from_str::<LogEntry>(line) {
                        Ok(mut entry) => {
                            if entry.ongoing {
                                entry.ongoing = false;
                                entry.reason = Some("the agent stopped before this session ended".into());
                            }
                            records.push(Record { entry, session: None });
                        }
                        Err(e) => log::warn!("skipping an unreadable line in {}: {e}", path.display()),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("could not read the connection log {}: {e}", path.display()),
        }
        let mut history = Self { path, records, write_failed: false };
        // What was past its time while the agent was not running goes from the file too.
        history.expire(now);
        history
    }

    pub fn session_started(&mut self, session: &str, address: &str, now: u64, device: Option<lampodesk_trust::Device>) {
        self.records.push(Record {
            entry: LogEntry {
                device,
                kind: LogKind::Session,
                at_unix: now,
                address: shortened(address),
                ongoing: true,
                ended_unix: None,
                reason: None,
                recent_failures: None,
                bytes: None,
                file_kind: None,
                sha256: None,
            },
            session: Some(session.to_string()),
        });
        self.changed(now);
    }

    /// A file the viewer of `session` sent (`LogKind::FileReceived`) or took
    /// (`LogKind::FileGiven`): what became of it, without its name.
    pub fn file(&mut self, kind: LogKind, session: &str, file: &Received, now: u64) {
        // The address is the session's: the file came over the connection that is recorded.
        let address = self
            .records
            .iter()
            .rev()
            .find(|r| r.session.as_deref() == Some(session))
            .map(|r| r.entry.address.clone())
            .unwrap_or_default();
        self.records.push(Record {
            entry: LogEntry {
                device: None,
                kind,
                at_unix: now,
                address,
                ongoing: false,
                ended_unix: None,
                reason: file.failed.as_deref().map(shortened),
                recent_failures: None,
                bytes: Some(file.bytes),
                file_kind: Some(file.kind.chars().take(LogReply::MAX_KIND_CHARS).collect()),
                sha256: file.sha256.map(|digest| digest.iter().map(|byte| format!("{byte:02x}")).collect()),
            },
            session: None,
        });
        self.changed(now);
    }

    pub fn session_ended(&mut self, session: &str, reason: &str, now: u64) {
        let Some(record) = self.records.iter_mut().find(|r| r.session.as_deref() == Some(session)) else { return };
        close(record, reason, now);
        self.changed(now);
    }

    /// Ends every session still shown as connected: the host was stopped, which reports no
    /// endings of its own.
    pub fn close_all(&mut self, reason: &str, now: u64) {
        let mut any = false;
        for record in self.records.iter_mut().filter(|r| r.session.is_some()) {
            close(record, reason, now);
            any = true;
        }
        if any {
            self.changed(now);
        }
    }

    pub fn update_required(&mut self, address: &str, now: u64) {
        self.refused(LogKind::UpdateRequired, address, None, now);
    }

    pub fn auth_failed(&mut self, address: &str, recent_failures: u32, now: u64) {
        self.refused(LogKind::AuthFailed, address, Some(recent_failures), now);
    }

    /// A viewer that proved the password and was not let in: `kind` says whether this machine's
    /// user said no or did not answer.
    pub fn consent_refused(&mut self, kind: LogKind, address: &str, now: u64) {
        self.refused(kind, address, None, now);
    }

    fn refused(&mut self, kind: LogKind, address: &str, recent_failures: Option<u32>, now: u64) {
        self.records.push(Record {
            entry: LogEntry {
                device: None,
                kind,
                at_unix: now,
                address: shortened(address),
                ongoing: false,
                ended_unix: None,
                reason: None,
                recent_failures,
                bytes: None,
                file_kind: None,
                sha256: None,
            },
            session: None,
        });
        self.changed(now);
    }

    /// The newest entries, newest first.
    pub fn recent(&self) -> LogReply {
        // Device names and JSON escaping change the encoded size. Leave room for id, count and framing.
        let mut budget = lampodesk_control::MAX_LINE_BYTES - 256;
        let entries: Vec<_> = self.records.iter().rev().take(LogReply::MAX_ENTRIES).map_while(|r| {
            let bytes = serde_json::to_vec(&r.entry).ok()?.len() + 1;
            budget = budget.checked_sub(bytes)?;
            Some(r.entry.clone())
        }).collect();
        let older = (self.records.len() - entries.len()) as u32;
        LogReply { entries, older }
    }

    /// Drops what is past its time, and writes the file only if anything was.
    pub fn expire(&mut self, now: u64) {
        if self.prune(now) {
            self.save();
        }
    }

    fn changed(&mut self, now: u64) {
        self.prune(now);
        self.save();
    }

    /// Whether anything was dropped.
    fn prune(&mut self, now: u64) -> bool {
        let before = self.records.len();
        let oldest_kept = now.saturating_sub(KEEP_FOR_SECS);
        // A session that is still connected stays however long it has been.
        self.records.retain(|r| r.session.is_some() || r.entry.at_unix >= oldest_kept);
        let mut excess = self.records.len().saturating_sub(MAX_ENTRIES);
        if excess == 0 {
            return self.records.len() != before;
        }
        // Attempts that came to nothing first: sessions and the files that came with them are
        // what the log is for.
        self.records.retain(|r| {
            let drop = excess > 0 && !matches!(r.entry.kind, LogKind::Session | LogKind::FileReceived | LogKind::FileGiven);
            excess -= drop as usize;
            !drop
        });
        self.records.retain(|r| {
            let drop = excess > 0 && r.session.is_none();
            excess -= drop as usize;
            !drop
        });
        self.records.len() != before
    }

    fn save(&mut self) {
        let mut text = String::new();
        for record in &self.records {
            match serde_json::to_string(&record.entry) {
                Ok(line) => {
                    text.push_str(&line);
                    text.push('\n');
                }
                Err(e) => log::warn!("could not encode a connection log entry: {e}"),
            }
        }
        match write_private(&self.path, text.as_bytes()) {
            Ok(()) => self.write_failed = false,
            Err(e) => {
                if !self.write_failed {
                    log::warn!("could not write the connection log {}: {e}", self.path.display());
                }
                self.write_failed = true;
            }
        }
    }
}

fn close(record: &mut Record, reason: &str, now: u64) {
    record.session = None;
    record.entry.ongoing = false;
    record.entry.ended_unix = Some(now);
    record.entry.reason = Some(shortened(reason));
}

/// Replaces the file in one step, readable by its owner only: it says who connected and when.
/// On Windows the per-user profile directory already keeps other accounts out.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let partial = path.with_extension("partial");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&partial)?;
    // The mode above only applies to a file that did not exist yet.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    drop(file);
    std::fs::rename(&partial, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ldk-history-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("connections.jsonl")
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_file_is_recorded_with_its_sessions_address_and_without_a_name() {
        let path = path("file");
        let mut history = History::load(path.clone(), 1_000);
        history.session_started("s1", "203.0.113.24", 1_000, None);
        let whole = Received { bytes: 3_565_158, kind: "pdf".into(), sha256: Some([0xab; 32]), failed: None };
        history.file(LogKind::FileReceived, "s1", &whole, 1_100);
        let cut = Received { bytes: 512, kind: "x".repeat(40), sha256: None, failed: Some("cancelled".into()) };
        history.file(LogKind::FileReceived, "s1", &cut, 1_200);
        // A session the log does not know: the file is recorded, from nowhere it can name.
        history.file(LogKind::FileReceived, "gone", &whole, 1_300);
        // One the viewer took from this machine is recorded the same way.
        history.file(LogKind::FileGiven, "s1", &whole, 1_400);

        let entries = history.recent().entries;
        assert_eq!(entries.len(), 5);
        let given = &entries[0];
        assert_eq!((given.kind, given.address.as_str(), given.bytes), (LogKind::FileGiven, "203.0.113.24", Some(3_565_158)));
        let (unknown, failed, arrived) = (&entries[1], &entries[2], &entries[3]);
        assert_eq!((arrived.kind, arrived.address.as_str(), arrived.at_unix), (LogKind::FileReceived, "203.0.113.24", 1_100));
        assert_eq!((arrived.bytes, arrived.file_kind.as_deref(), arrived.reason.as_deref()), (Some(3_565_158), Some("pdf"), None));
        assert_eq!(arrived.sha256.as_deref(), Some("ab".repeat(32).as_str()));
        assert_eq!((failed.bytes, failed.sha256.as_deref(), failed.reason.as_deref()), (Some(512), None, Some("cancelled")));
        assert_eq!(failed.file_kind.as_deref().map(str::len), Some(LogReply::MAX_KIND_CHARS), "no room for a name in the kind");
        assert_eq!(unknown.address, "");
        // The session it came with is still shown connected, and both outlive the agent.
        assert!(entries[4].ongoing);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("file_received") && text.contains("file_given") && text.contains(&"ab".repeat(32)));
        let again = History::load(path.clone(), 1_500);
        assert_eq!(again.recent().entries[3], *arrived);
        cleanup(&path);
    }

    #[test]
    fn files_are_kept_like_sessions_when_there_are_too_many_entries() {
        let path = path("file-prune");
        let mut history = History::load(path.clone(), 0);
        history.session_started("s1", "203.0.113.24", 1, None);
        history.file(LogKind::FileReceived, "s1", &Received { bytes: 1, kind: "txt".into(), sha256: Some([1; 32]), failed: None }, 2);
        for i in 0..(MAX_ENTRIES as u64 * 2) {
            history.auth_failed("198.51.100.7", 5, 3 + i);
        }
        assert_eq!(history.records.len(), MAX_ENTRIES);
        assert!(history.records.iter().any(|r| r.entry.kind == LogKind::FileReceived), "failed attempts go first");
        cleanup(&path);
    }

    #[test]
    fn a_session_is_shown_connected_until_it_ends() {
        let path = path("session");
        let mut history = History::load(path.clone(), 1_000);
        history.session_started("s1", "203.0.113.24", 1_000, None);
        let entry = history.recent().entries[0].clone();
        assert_eq!((entry.kind, entry.ongoing, entry.ended_unix), (LogKind::Session, true, None));

        history.session_ended("s1", "viewer disconnected", 1_600);
        history.session_ended("s1", "said twice", 1_700);
        history.session_ended("never-started", "ignored", 1_800);
        let entries = history.recent().entries;
        assert_eq!(entries.len(), 1);
        assert_eq!((entries[0].ongoing, entries[0].ended_unix), (false, Some(1_600)));
        assert_eq!(entries[0].reason.as_deref(), Some("viewer disconnected"));
        cleanup(&path);
    }

    #[test]
    fn the_log_survives_the_agent_and_never_keeps_a_ghost_session() {
        let path = path("restart");
        let mut history = History::load(path.clone(), 1_000);
        history.auth_failed("198.51.100.7", 2, 1_000);
        history.session_started("s1", "203.0.113.24", 1_010, None);
        drop(history);

        let history = History::load(path.clone(), 2_000);
        let entries = history.recent().entries;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, LogKind::Session, "newest first");
        assert!(!entries[0].ongoing, "nobody is connected to an agent that has only just started");
        assert_eq!(entries[0].ended_unix, None, "and when it ended is not known");
        assert!(entries[0].reason.is_some());
        assert_eq!((entries[1].kind, entries[1].recent_failures), (LogKind::AuthFailed, Some(2)));
        cleanup(&path);
    }

    #[test]
    fn stopping_the_host_ends_what_was_connected() {
        let path = path("closeall");
        let mut history = History::load(path.clone(), 0);
        history.session_started("s1", "203.0.113.24", 10, None);
        history.session_started("s2", "203.0.113.25", 20, None);
        history.session_ended("s1", "viewer disconnected", 30);
        history.close_all("sharing was stopped on this machine", 40);
        let entries = history.recent().entries;
        assert_eq!((entries[0].ended_unix, entries[1].ended_unix), (Some(40), Some(30)));
        assert_eq!(entries[1].reason.as_deref(), Some("viewer disconnected"), "an ended session keeps its reason");
        cleanup(&path);
    }

    #[test]
    fn a_month_old_entry_goes_even_when_nothing_new_happens() {
        let day = 24 * 60 * 60;
        let path = path("expire");
        let mut history = History::load(path.clone(), 0);
        history.session_started("s1", "203.0.113.24", 0, None);
        history.session_ended("s1", "viewer disconnected", 60);
        history.auth_failed("198.51.100.7", 1, 2 * day);
        assert_eq!(KEEP_FOR_SECS, 30 * day);

        // 29 days on, both are kept, and the file is left as it is.
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        history.expire(29 * day);
        assert_eq!(history.recent().entries.len(), 2);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), written, "nothing to drop, nothing written");

        // A month and a day on, the session has gone, from the file too.
        history.expire(31 * day);
        assert_eq!(history.recent().entries.len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1);

        // An agent started after a long stop drops what went past its time meanwhile, from the
        // file as well as from what it shows.
        drop(history);
        let mut history = History::load(path.clone(), 40 * day);
        assert!(history.recent().entries.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 0);

        // A session still connected stays, however long ago it began.
        history.session_started("long", "203.0.113.25", 31 * day, None);
        history.expire(90 * day);
        let entries = history.recent().entries;
        assert_eq!(entries.len(), 1);
        assert!(entries[0].ongoing);
        cleanup(&path);
    }

    #[test]
    fn old_entries_are_dropped_and_failures_go_before_sessions() {
        let path = path("prune");
        let mut history = History::load(path.clone(), 0);
        history.session_started("old", "203.0.113.24", 0, None);
        history.session_ended("old", "viewer disconnected", 5);
        history.auth_failed("198.51.100.7", 1, KEEP_FOR_SECS);
        assert_eq!(history.recent().entries.len(), 2, "exactly 30 days old is still kept");
        history.auth_failed("198.51.100.7", 2, KEEP_FOR_SECS + 1);
        let entries = history.recent().entries;
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.kind == LogKind::AuthFailed), "the session from 30 days ago is gone");

        let now = KEEP_FOR_SECS + 10;
        history.session_started("kept", "203.0.113.24", now, None);
        history.session_ended("kept", "viewer disconnected", now + 1);
        for i in 0..(MAX_ENTRIES as u64 * 2) {
            history.auth_failed("198.51.100.7", 5, now + 2 + i);
        }
        assert_eq!(history.records.len(), MAX_ENTRIES);
        assert!(
            history.records.iter().any(|r| r.entry.kind == LogKind::Session),
            "a flood of failed attempts does not push a real session out"
        );
        let reply = history.recent();
        assert_eq!(reply.entries.len(), LogReply::MAX_ENTRIES);
        assert_eq!(reply.older as usize, MAX_ENTRIES - LogReply::MAX_ENTRIES);
        assert!(reply.entries[0].at_unix > reply.entries[1].at_unix, "newest first");
        cleanup(&path);
    }

    #[test]
    fn long_text_from_the_host_is_cut() {
        let path = path("long");
        let mut history = History::load(path.clone(), 0);
        history.session_started("s", &"a".repeat(500), 1, None);
        history.session_ended("s", &"r".repeat(500), 2);
        let entry = &history.recent().entries[0];
        assert_eq!(entry.address.chars().count(), LogReply::MAX_TEXT_CHARS);
        assert_eq!(entry.reason.as_ref().unwrap().chars().count(), LogReply::MAX_TEXT_CHARS);
        cleanup(&path);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let path = path("mode");
        let mut history = History::load(path.clone(), 0);
        history.auth_failed("198.51.100.7", 1, 1);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        cleanup(&path);
    }
}
