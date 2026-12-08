//! File transfer over the dedicated data channel.
//!
//! ```text
//! sender → FileOffer { id, name, size }
//! receiver → FileAccept { id }            (or FileResult { ok: false } to refuse)
//! sender → FileChunk { id, data } ...
//! sender → FileEnd { id, sha256 }
//! receiver → FileResult { id, ok, detail }
//! ```
//!
//! The receiver never trusts the sender's file name beyond its final component, writes into a
//! `.part` file, and only moves it into place once the size and SHA-256 both check out.
//!
//! Either side may send. The viewer sends what its user drops or picks; the host sends a file
//! of its own only when the viewer asks for one with a `FilePick` and the file is chosen at the
//! host's screen; it goes under the pick's id.
//! A receiver stops a transfer by answering with a `FileResult` that is not ok.

use std::collections::HashMap;
use std::fs::File;
#[cfg(not(any(windows, target_os = "macos")))]
use std::fs::rename as move_without_link;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use lampodesk_proto::{self as proto, Body};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use unicode_normalization::UnicodeNormalization;
use webrtc::data_channel::DataChannel;

use crate::peer;

/// Payload bytes per chunk. Small enough for every SCTP implementation's message size limit.
pub const CHUNK_BYTES: usize = 16 * 1024;
/// Largest file accepted.
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_CONCURRENT: usize = 4;

/// Reduces a peer-supplied name to something safe to create inside the download directory.
pub fn sanitize_file_name(name: &str) -> String {
    // Only the last path component, whichever separator the sender's OS uses.
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    // Composed: macOS hands out names decomposed (a Hangul syllable as its separate letters),
    // which Windows keeps as they are and shows letter by letter.
    let mut clean: String = base
        .nfc()
        .map(|c| if c.is_control() || is_direction_mark(c) || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    // Windows silently strips trailing dots and spaces, which could turn one name into another.
    while clean.ends_with(['.', ' ']) {
        clean.pop();
    }
    let mut clean = clean.trim_start().to_string();
    if clean.len() > 200 {
        let mut cut = 200;
        while !clean.is_char_boundary(cut) {
            cut -= 1;
        }
        clean.truncate(cut);
        // Cutting can bring a dot or a space to the end again.
        while clean.ends_with(['.', ' ']) {
            clean.pop();
        }
    }
    // Windows decides that a name is a device by what stands before the first dot, ignoring
    // spaces there, and counts the superscript digits as digits.
    let stem: Vec<char> = clean.split('.').next().unwrap_or("").trim_end().to_uppercase().chars().collect();
    let word: String = stem.iter().take(3).collect();
    let reserved = match stem.len() {
        3 => matches!(word.as_str(), "CON" | "PRN" | "AUX" | "NUL"),
        4 => matches!(word.as_str(), "COM" | "LPT") && (stem[3].is_ascii_digit() || matches!(stem[3], '\u{b9}' | '\u{b2}' | '\u{b3}')),
        _ => false,
    };
    if clean.is_empty() || clean == "." || clean == ".." {
        "file".to_string()
    } else if reserved || clean.starts_with('.') {
        // A name that starts with a dot is a hidden file, and in a home directory may be one
        // that programs read when they start.
        format!("_{clean}")
    } else {
        clean
    }
}

/// Marks that change the direction text is shown in. In a file name they can make
/// `photo<mark>gpj.exe` read as `photoexe.jpg`.
fn is_direction_mark(c: char) -> bool {
    matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Whether something is at `path`, a link that leads nowhere included.
fn taken(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Gives a finished file its name without replacing whatever has appeared under that name since
/// it was chosen: a transfer can take long, and the name was only free when it began. Returns
/// the name the file got.
fn move_into_place(part: &Path, wanted: &Path) -> std::io::Result<PathBuf> {
    let dir = wanted.parent().unwrap_or(Path::new("."));
    let name = wanted.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let mut target = wanted.to_path_buf();
    for _ in 0..100 {
        // A link is made only if nothing is there, in one step.
        match std::fs::hard_link(part, &target) {
            Ok(()) => {
                let _ = std::fs::remove_file(part);
                return Ok(target);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => target = unique_path(dir, &name),
            Err(_) if taken(&target) => target = unique_path(dir, &name),
            Err(_) => match move_without_link(part, &target) {
                Ok(()) => return Ok(target),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => target = unique_path(dir, &name),
                Err(e) => return Err(e),
            },
        }
    }
    Err(std::io::Error::other("no free name for the file"))
}

/// Gives the file its name on a macOS volume without hard links (exFAT, FAT, a network share),
/// refusing a name that is taken. A plain rename replaces whatever is under the new name, and
/// the name was only free when it was looked at.
#[cfg(target_os = "macos")]
fn move_without_link(part: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let c_path = |path: &Path| {
        std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    };
    let (from, to) = (c_path(part)?, c_path(target)?);
    // SAFETY: both strings are NUL-terminated and live across this synchronous call.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    // A volume that cannot rename this way. What is left is to look and then rename: the gap
    // between the two is the one there was before, on these volumes only.
    if matches!(error.raw_os_error(), Some(libc::ENOTSUP) | Some(libc::EINVAL)) {
        if taken(target) {
            return Err(std::io::ErrorKind::AlreadyExists.into());
        }
        return std::fs::rename(part, target);
    }
    Err(error)
}

/// Publish within the download directory on Windows volumes without hard links. MoveFileW
/// also refuses a name taken between selecting the destination and making this call.
#[cfg(windows)]
fn move_without_link(part: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;

    // Canonicalizing the existing directory supplies a long-path prefix for both siblings.
    let dir = std::fs::canonicalize(part.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")))?;
    let wide = |file: &Path| -> Vec<u16> {
        dir.join(file.file_name().expect("a file in the download directory"))
            .as_os_str().encode_wide().chain([0]).collect()
    };
    let from = wide(part);
    let to = wide(target);
    // SAFETY: both buffers are NUL-terminated and live across this synchronous call.
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Picks a path in `dir` that does not exist yet: `name`, `name (1)`, `name (2)`, ...
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !taken(&candidate) && !taken(&part_path(&candidate)) {
        return candidate;
    }
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){extension}")))
        .find(|p| !taken(p) && !taken(&part_path(p)))
        .expect("an unused name exists")
}

fn part_path(final_path: &Path) -> PathBuf {
    let mut name = final_path.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    final_path.with_file_name(name)
}

struct Incoming {
    final_path: PathBuf,
    part: PathBuf,
    file: File,
    expected: u64,
    received: u64,
    hasher: Sha256,
    kind: String,
}

/// What became of a file a receiver was offered, or of one sent (see [`Received::sent`]), for
/// whoever keeps a record of files. The file's name is not in it, nor where it was put: a record
/// that outlives the file must not say what it was called.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    /// The bytes that arrived: all of the file's when it arrived whole.
    pub bytes: u64,
    /// The extension of the file's name, lower case and without the dot; empty when it has
    /// none worth the name. It says what kind of file it was.
    pub kind: String,
    /// The SHA-256 of the contents, of a file that arrived whole: with it, a file that turns up
    /// later can be told to be this one or not.
    pub sha256: Option<[u8; 32]>,
    /// Why it did not arrive whole; `None` when it did.
    pub failed: Option<String>,
}

impl Received {
    /// The record of a file sent under `name`: `bytes` of it went out, and `outcome` is what
    /// [`send`] returned.
    pub fn sent(name: &str, bytes: u64, outcome: &Result<Delivered>) -> Self {
        match outcome {
            Ok(delivered) => Self { bytes, kind: kind_of(name), sha256: Some(delivered.sha256), failed: None },
            Err(e) => Self { bytes, kind: kind_of(name), sha256: None, failed: Some(e.to_string()) },
        }
    }
}

/// The kind of a file by its (already cleaned) name: see [`Received::kind`].
fn kind_of(name: &str) -> String {
    let extension = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    // What is not a plain, short extension is part of a name.
    let plain = !extension.is_empty() && extension.len() <= 10 && extension.bytes().all(|b| b.is_ascii_alphanumeric());
    if plain { extension } else { String::new() }
}

/// Receives files into a directory. Feed it every message from the file channel; it returns the
/// replies to send back.
pub struct FileReceiver {
    dir: PathBuf,
    incoming: HashMap<u64, Incoming>,
    /// Told what became of each file, if anybody keeps a record.
    record: Option<Box<dyn FnMut(Received) + Send>>,
}

impl FileReceiver {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, incoming: HashMap::new(), record: None }
    }

    /// A receiver that tells `record` what became of every file it was offered: one that
    /// arrived, one that did not, and one still on its way when the receiver goes.
    pub fn recording(dir: PathBuf, record: impl FnMut(Received) + Send + 'static) -> Self {
        Self { dir, incoming: HashMap::new(), record: Some(Box::new(record)) }
    }

    fn tell(&mut self, received: Received) {
        if let Some(record) = self.record.as_mut() {
            record(received);
        }
    }

    fn fail(&mut self, id: u64, detail: impl Into<String>) -> Option<Body> {
        let detail = detail.into();
        if let Some(incoming) = self.incoming.remove(&id) {
            drop(incoming.file);
            let _ = std::fs::remove_file(&incoming.part);
            self.tell(Received { bytes: incoming.received, kind: incoming.kind, sha256: None, failed: Some(detail.clone()) });
        }
        Some(Body::FileResult(proto::FileResult { id, ok: false, detail }))
    }

    /// Turns an offer away before anything of it is kept.
    fn refuse(&mut self, offer: &proto::FileOffer, detail: impl Into<String>) -> Option<Body> {
        let detail = detail.into();
        self.tell(Received { bytes: 0, kind: kind_of(&sanitize_file_name(&offer.name)), sha256: None, failed: Some(detail.clone()) });
        Some(Body::FileResult(proto::FileResult { id: offer.id, ok: false, detail }))
    }

    /// Handles one message. Messages that are not for a receiver are ignored.
    pub fn handle(&mut self, body: Body) -> Option<Body> {
        match body {
            Body::FileOffer(offer) => {
                let id = offer.id;
                if self.incoming.contains_key(&id) {
                    return self.fail(id, "duplicate transfer id");
                }
                if self.incoming.len() >= MAX_CONCURRENT {
                    return self.refuse(&offer, "too many transfers in progress");
                }
                if offer.size > MAX_FILE_BYTES {
                    return self.refuse(&offer, "file is too large");
                }
                let name = sanitize_file_name(&offer.name);
                let opened = std::fs::create_dir_all(&self.dir).and_then(|()| {
                    let final_path = unique_path(&self.dir, &name);
                    let part = part_path(&final_path);
                    // Only if nothing is there, a link included: the name was just found free.
                    std::fs::OpenOptions::new().write(true).create_new(true).open(&part).map(|file| (final_path, part, file))
                });
                match opened {
                    Ok((final_path, part, file)) => {
                        log::info!("receiving '{}' ({} bytes) into {}", name, offer.size, final_path.display());
                        let incoming =
                            Incoming { final_path, part, file, expected: offer.size, received: 0, hasher: Sha256::new(), kind: kind_of(&name) };
                        self.incoming.insert(id, incoming);
                        Some(Body::FileAccept(proto::FileAccept { id }))
                    }
                    Err(e) => self.refuse(&offer, format!("cannot create the file: {e}")),
                }
            }
            Body::FileChunk(chunk) => {
                let id = chunk.id;
                let incoming = self.incoming.get_mut(&id)?;
                incoming.received += chunk.data.len() as u64;
                if incoming.received > incoming.expected {
                    return self.fail(id, "more data than announced");
                }
                incoming.hasher.update(&chunk.data);
                match incoming.file.write_all(&chunk.data) {
                    Ok(()) => None,
                    Err(e) => self.fail(id, format!("write failed: {e}")),
                }
            }
            Body::FileEnd(end) => {
                let id = end.id;
                let incoming = self.incoming.remove(&id)?;
                let Incoming { final_path, part, mut file, expected, received, hasher, kind } = incoming;
                let flushed = file.flush().and_then(|()| file.sync_all());
                drop(file);
                let digest = hasher.finalize();
                let finished = if let Err(e) = flushed {
                    Err(format!("write failed: {e}"))
                } else if received != expected {
                    Err(format!("incomplete: {received} of {expected} bytes"))
                } else if digest.as_slice() != end.sha256.as_slice() {
                    Err("checksum mismatch".to_string())
                } else {
                    move_into_place(&part, &final_path).map_err(|e| format!("cannot finish the file: {e}"))
                };
                let sha256: [u8; 32] = digest.into();
                self.tell(Received {
                    bytes: received,
                    kind,
                    sha256: finished.is_ok().then_some(sha256),
                    failed: finished.as_ref().err().cloned(),
                });
                Some(Body::FileResult(match finished {
                    Err(detail) => {
                        let _ = std::fs::remove_file(&part);
                        log::warn!("transfer {id} failed: {detail}");
                        proto::FileResult { id, ok: false, detail }
                    }
                    Ok(saved) => {
                        log::info!("received {}", saved.display());
                        // The sender is told the name the file got, not where it is: the path
                        // would give away the user's name and folders to the other side.
                        let name = saved.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        proto::FileResult { id, ok: true, detail: name }
                    }
                }))
            }
            Body::FileCancel(cancel) => {
                self.fail(cancel.id, "cancelled");
                None
            }
            _ => None,
        }
    }
}

/// Routes one file-channel message for a side that may have receiving turned off. With no
/// receiver, an offer is refused with `reason` and everything else is dropped.
pub fn receive_or_refuse(receiver: Option<&mut FileReceiver>, body: Body, reason: &str) -> Option<Body> {
    match (receiver, body) {
        (Some(receiver), body) => receiver.handle(body),
        (None, Body::FileOffer(offer)) => {
            Some(Body::FileResult(proto::FileResult { id: offer.id, ok: false, detail: reason.to_string() }))
        }
        (None, _) => None,
    }
}

impl Drop for FileReceiver {
    /// A session that ends mid-transfer must not leave partial files behind.
    fn drop(&mut self) {
        let unfinished: Vec<Incoming> = self.incoming.drain().map(|(_, incoming)| incoming).collect();
        for incoming in unfinished {
            drop(incoming.file);
            let _ = std::fs::remove_file(&incoming.part);
            let failed = Some("the session ended before the file was whole".to_string());
            self.tell(Received { bytes: incoming.received, kind: incoming.kind, sha256: None, failed });
        }
    }
}

/// Reads a file for sending: the offer, then chunks, then the end marker with the checksum.
pub struct FileReader {
    id: u64,
    file: File,
    hasher: Sha256,
    remaining: u64,
    done: bool,
}

impl FileReader {
    /// Opens `path` and returns the reader together with the offer to send first.
    pub fn open(path: &Path, id: u64) -> Result<(Self, Body)> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            bail!("{} is not a regular file", path.display());
        }
        let size = metadata.len();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
        let offer = Body::FileOffer(proto::FileOffer { id, name, size });
        Ok((Self { id, file, hasher: Sha256::new(), remaining: size, done: false }, offer))
    }

    /// The next message to send, or `None` once the end marker has been produced.
    pub fn next_message(&mut self) -> Result<Option<Body>> {
        if self.done {
            return Ok(None);
        }
        if self.remaining == 0 {
            self.done = true;
            let sha256 = self.hasher.clone().finalize().to_vec();
            return Ok(Some(Body::FileEnd(proto::FileEnd { id: self.id, sha256 })));
        }
        let mut data = vec![0u8; CHUNK_BYTES.min(self.remaining as usize)];
        self.file.read_exact(&mut data).context("the file changed while it was being sent")?;
        self.hasher.update(&data);
        self.remaining -= data.len() as u64;
        Ok(Some(Body::FileChunk(proto::FileChunk { id: self.id, data })))
    }
}

/// A file the receiver took whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivered {
    /// The name the receiver gave the file.
    pub stored: String,
    /// The SHA-256 of what was sent, which the receiver checked.
    pub sha256: [u8; 32],
}

/// Sends a file: `offer`, then what `reader` reads, then waits for the receiver's word. `replies` brings the receiver's answers about this
/// transfer; `sent` is told the running total after every chunk. The data channel's bounded
/// send buffer paces the reads, so memory use stays flat however large the file is.
pub async fn send(
    channel: &Arc<dyn DataChannel>,
    mut reader: FileReader,
    offer: Body,
    replies: &mut mpsc::UnboundedReceiver<Body>,
    cancel: &AtomicBool,
    sent: &mut (dyn FnMut(u64) + Send),
) -> Result<Delivered> {
    const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
    const RESULT_TIMEOUT: Duration = Duration::from_secs(120);

    let id = reader.id;
    peer::send(channel, offer).await?;
    match tokio::time::timeout(ACCEPT_TIMEOUT, replies.recv()).await {
        Ok(Some(Body::FileAccept(_))) => {}
        Ok(Some(Body::FileResult(refusal))) => bail!("{}", refusal.detail),
        Ok(_) => bail!("the session ended"),
        Err(_) => bail!("the other side did not answer"),
    }
    let mut total = 0u64;
    loop {
        let message = match reader.next_message() {
            Ok(Some(message)) => message,
            Ok(None) => break,
            // The receiver has the file open for writing; tell it the rest is not coming.
            Err(e) => {
                let _ = peer::send(channel, Body::FileCancel(proto::FileCancel { id, reason: "the file could not be read".into() })).await;
                return Err(e);
            }
        };
        // The receiver reports a failure as soon as it sees one; stop sending if it has.
        if let Ok(Body::FileResult(early)) = replies.try_recv() {
            bail!("{}", early.detail);
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = peer::send(channel, Body::FileCancel(proto::FileCancel { id, reason: "cancelled".into() })).await;
            bail!("cancelled");
        }
        let chunk = match &message {
            Body::FileChunk(chunk) => chunk.data.len() as u64,
            _ => 0,
        };
        if let Err(e) = peer::send(channel, message).await {
            let _ = peer::send(channel, Body::FileCancel(proto::FileCancel { id, reason: "send failed".into() })).await;
            return Err(e);
        }
        if chunk > 0 {
            total += chunk;
            sent(total);
        }
    }
    match tokio::time::timeout(RESULT_TIMEOUT, replies.recv()).await {
        Ok(Some(Body::FileResult(result))) if result.ok => {
            Ok(Delivered { stored: result.detail, sha256: reader.hasher.finalize().into() })
        }
        Ok(Some(Body::FileResult(result))) => bail!("{}", result.detail),
        Ok(_) => bail!("the session ended"),
        Err(_) => bail!("the other side did not confirm the transfer"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lampodesk-transfer-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_sent_file_is_recorded_by_its_kind_and_contents_and_never_its_name() {
        let delivered = Ok(Delivered { stored: "Report (1).pdf".into(), sha256: [7; 32] });
        let whole = Received::sent("Quarterly Report.PDF", 3, &delivered);
        assert_eq!(whole, Received { bytes: 3, kind: "pdf".into(), sha256: Some([7; 32]), failed: None });
        let refused = Received::sent("보고서", 0, &Err(anyhow::anyhow!("cancelled")));
        assert_eq!(refused, Received { bytes: 0, kind: String::new(), sha256: None, failed: Some("cancelled".into()) });
    }

    #[test]
    fn a_receiver_tells_what_became_of_each_file_and_never_its_name() {
        use std::sync::{Arc, Mutex};
        let dir = temp_dir("record");
        let told: Arc<Mutex<Vec<Received>>> = Arc::default();
        let sink = told.clone();
        let mut receiver = FileReceiver::recording(dir.clone(), move |received| sink.lock().unwrap().push(received));
        let offer = |id, name: &str, size| Body::FileOffer(proto::FileOffer { id, name: name.to_string(), size });
        let chunk = |id, data: &[u8]| Body::FileChunk(proto::FileChunk { id, data: data.to_vec() });

        // One that arrives whole.
        receiver.handle(offer(1, "Quarterly Report.PDF", 3));
        receiver.handle(chunk(1, b"abc"));
        receiver.handle(Body::FileEnd(proto::FileEnd { id: 1, sha256: Sha256::digest(b"abc").to_vec() }));
        // One that is cancelled part of the way, and one whose contents are not what was promised.
        receiver.handle(offer(2, "notes", 10));
        receiver.handle(chunk(2, b"abcd"));
        receiver.handle(Body::FileCancel(proto::FileCancel { id: 2, reason: String::new() }));
        receiver.handle(offer(3, "archive.tar.gz", 3));
        receiver.handle(chunk(3, b"abc"));
        receiver.handle(Body::FileEnd(proto::FileEnd { id: 3, sha256: vec![0; 32] }));
        // One that is turned away before anything of it is kept.
        receiver.handle(offer(4, "huge.iso", MAX_FILE_BYTES + 1));
        // And one still on its way when the session ends.
        receiver.handle(offer(5, "half.bin", 100));
        receiver.handle(chunk(5, b"12345"));
        drop(receiver);

        let told = told.lock().unwrap().clone();
        let digest: [u8; 32] = Sha256::digest(b"abc").into();
        assert_eq!(told.len(), 5);
        assert_eq!(told[0], Received { bytes: 3, kind: "pdf".into(), sha256: Some(digest), failed: None });
        assert_eq!(told[1], Received { bytes: 4, kind: String::new(), sha256: None, failed: Some("cancelled".into()) });
        assert_eq!(told[2], Received { bytes: 3, kind: "gz".into(), sha256: None, failed: Some("checksum mismatch".into()) });
        assert_eq!(told[3], Received { bytes: 0, kind: "iso".into(), sha256: None, failed: Some("file is too large".into()) });
        assert_eq!((told[4].bytes, told[4].kind.as_str(), told[4].sha256), (5, "bin", None));
        assert!(told[4].failed.as_deref().unwrap().contains("session ended"));
        // Nothing of a name, whatever it was.
        let all = format!("{told:?}");
        for part in ["Quarterly", "Report", "notes", "archive", "huge", "half"] {
            assert!(!all.contains(part), "{part} is in {all}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_kind_of_a_file_is_a_plain_short_extension_or_nothing() {
        for (name, kind) in [
            ("report.pdf", "pdf"),
            ("REPORT.PDF", "pdf"),
            ("archive.tar.gz", "gz"),
            ("한글 문서.hwp", "hwp"),
            ("no extension", ""),
            (".hidden", ""),
            ("a.secret-project-name", ""),
            ("a.한글", ""),
            ("a.averyveryverylongextension", ""),
        ] {
            assert_eq!(kind_of(name), kind, "{name}");
        }
    }

    #[test]
    fn hostile_names_are_confined_to_the_download_directory() {
        assert_eq!(sanitize_file_name("report.pdf"), "report.pdf");
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("C:\\Windows\\System32\\evil.dll"), "evil.dll");
        assert_eq!(sanitize_file_name("..\\..\\startup.bat"), "startup.bat");
        assert_eq!(sanitize_file_name(".."), "file");
        assert_eq!(sanitize_file_name(""), "file");
        assert_eq!(sanitize_file_name("dir/"), "file");
        assert_eq!(sanitize_file_name("a<b>c:d|e?.txt"), "a_b_c_d_e_.txt");
        assert_eq!(sanitize_file_name("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_file_name("COM1"), "_COM1");
        assert_eq!(sanitize_file_name("trailing. . "), "trailing");
        assert_eq!(sanitize_file_name("한글 문서.hwp"), "한글 문서.hwp");
        assert!(sanitize_file_name(&"가".repeat(300)).len() <= 200);
    }

    #[test]
    fn a_decomposed_name_from_macos_is_composed() {
        // "한글.pdf" as macOS gives it: each syllable as its letters.
        let decomposed = "\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}.pdf";
        assert_eq!(sanitize_file_name(decomposed), "한글.pdf");
        assert_eq!(sanitize_file_name("café.txt".replace('é', "e\u{301}").as_str()), "café.txt");
    }

    #[test]
    fn names_that_windows_or_a_shell_would_read_differently_are_defused() {
        // Device names, however Windows would still recognise them.
        for device in ["NUL .txt", "com1 .log", "COM\u{b9}", "lpt\u{b2}.txt", "aux", "PRN.tar.gz"] {
            assert!(sanitize_file_name(device).starts_with('_'), "{device:?}");
        }
        // Not devices, though they begin like one.
        for plain in ["console.txt", "nullable.rs", "COM10", "communication.doc", "com.txt"] {
            assert_eq!(sanitize_file_name(plain), plain);
        }
        // Hidden files, and files a shell reads when it starts.
        assert_eq!(sanitize_file_name(".zshenv"), "_.zshenv");
        assert_eq!(sanitize_file_name("  .bashrc"), "_.bashrc");
        // Text direction marks, which can show an executable under another ending.
        assert_eq!(sanitize_file_name("photo\u{202e}gpj.exe"), "photo_gpj.exe");
        // Cutting a long name must not bring back an ending that Windows strips.
        let cut = sanitize_file_name(&format!("{}. .x", "a".repeat(198)));
        assert!(!cut.ends_with(['.', ' ']) && cut.len() <= 200, "{cut:?}");
    }

    fn receive(receiver: &mut FileReceiver, id: u64, name: &str, data: &[u8]) -> proto::FileResult {
        let offer = proto::FileOffer { id, name: name.into(), size: data.len() as u64 };
        assert!(matches!(receiver.handle(Body::FileOffer(offer)), Some(Body::FileAccept(_))));
        assert!(receiver.handle(Body::FileChunk(proto::FileChunk { id, data: data.to_vec() })).is_none());
        let sha256 = Sha256::digest(data).to_vec();
        match receiver.handle(Body::FileEnd(proto::FileEnd { id, sha256 })) {
            Some(Body::FileResult(result)) => result,
            other => panic!("no result: {other:?}"),
        }
    }

    #[test]
    fn receiving_an_existing_name_preserves_it_and_reports_the_new_name() {
        let dir = temp_dir("existing");
        std::fs::write(dir.join("notes.txt"), b"old").unwrap();
        let mut receiver = FileReceiver::new(dir.clone());
        let result = receive(&mut receiver, 1, "notes.txt", b"new");
        assert!(result.ok, "{}", result.detail);
        assert_eq!(result.detail, "notes (1).txt");
        assert_eq!(std::fs::read(dir.join("notes.txt")).unwrap(), b"old");
        assert_eq!(std::fs::read(dir.join(result.detail)).unwrap(), b"new");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn publishing_without_a_hard_link_refuses_an_existing_name() {
        let dir = temp_dir("no-hard-link");
        let part = dir.join("한글.txt.part");
        let target = dir.join("한글.txt");
        std::fs::write(&part, b"new").unwrap();
        std::fs::write(&target, b"old").unwrap();
        assert_eq!(move_without_link(&part, &target).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        let other = dir.join("한글 (1).txt");
        move_without_link(&part, &other).unwrap();
        assert_eq!(std::fs::read(&other).unwrap(), b"new");
        assert!(!part.exists());
        // exFAT on macOS can enumerate Hangul in a different normalization from
        // the names used to create the files. Clean up by their original paths.
        std::fs::remove_file(other).unwrap();
        std::fs::remove_file(target).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_volume_preserves_files_across_case_and_hangul_spellings() {
        let dir = temp_dir("hangul");
        let original = dir.join("한글-Report.txt");
        std::fs::write(&original, b"original").unwrap();
        let mut receiver = FileReceiver::new(dir.clone());
        // The second name spells the same two syllables with separate Hangul jamo.
        for name in ["한글-report.txt", "한글-Report.txt"] {
            let aliases_original = dir.join(name).exists();
            let result = receive(&mut receiver, 1, name, b"received");
            assert!(result.ok, "{}", result.detail);
            assert_eq!(result.detail != name, aliases_original);
            let stored = dir.join(result.detail);
            assert_eq!(std::fs::read(&original).unwrap(), b"original");
            assert_eq!(std::fs::read(&stored).unwrap(), b"received");
            std::fs::remove_file(stored).unwrap();
        }
        std::fs::remove_file(original).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_that_appears_under_the_chosen_name_meanwhile_is_not_replaced() {
        let dir = temp_dir("meanwhile");
        let mut receiver = FileReceiver::new(dir.clone());
        // The name is free when the transfer begins...
        let offer = proto::FileOffer { id: 1, name: "notes.txt".into(), size: 3 };
        assert!(matches!(receiver.handle(Body::FileOffer(offer)), Some(Body::FileAccept(_))));
        // ...and taken by the time it ends.
        std::fs::write(dir.join("notes.txt"), b"mine").unwrap();
        receiver.handle(Body::FileChunk(proto::FileChunk { id: 1, data: b"new".to_vec() }));
        let result = match receiver.handle(Body::FileEnd(proto::FileEnd { id: 1, sha256: Sha256::digest(b"new").to_vec() })) {
            Some(Body::FileResult(result)) => result,
            other => panic!("no result: {other:?}"),
        };
        assert!(result.ok, "{}", result.detail);
        assert_eq!(std::fs::read(dir.join("notes.txt")).unwrap(), b"mine", "what was there is untouched");
        assert_eq!(result.detail, "notes (1).txt", "the sender learns the name, not the folder");
        assert_eq!(std::fs::read(dir.join("notes (1).txt")).unwrap(), b"new");
        assert!(!dir.join("notes.txt.part").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_lying_in_wait_is_neither_followed_nor_replaced() {
        let dir = temp_dir("link");
        let outside = temp_dir("link-outside").join("target.txt");
        // Links that lead nowhere yet: one where the file would go, one where it is written first.
        std::os::unix::fs::symlink(&outside, dir.join("a.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("b.txt.part")).unwrap();
        let mut receiver = FileReceiver::new(dir.clone());
        for (id, name) in [(1, "a.txt"), (2, "b.txt")] {
            let result = receive(&mut receiver, id, name, b"data");
            assert!(result.ok, "{}", result.detail);
            assert_ne!(result.detail, name, "the name with a link on it is passed over");
            assert_eq!(std::fs::read(dir.join(&result.detail)).unwrap(), b"data");
        }
        assert!(!outside.exists(), "nothing was written through the links");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn round_trip_through_reader_and_receiver() {
        let src_dir = temp_dir("src");
        let dst_dir = temp_dir("dst");
        // Not a multiple of the chunk size, so the last chunk is short.
        let content: Vec<u8> = (0..CHUNK_BYTES * 3 + 123).map(|i| (i * 31 % 251) as u8).collect();
        let src = src_dir.join("data.bin");
        std::fs::write(&src, &content).unwrap();

        let mut receiver = FileReceiver::new(dst_dir.clone());
        let (mut reader, offer) = FileReader::open(&src, 7).unwrap();
        assert!(matches!(receiver.handle(offer), Some(Body::FileAccept(a)) if a.id == 7));
        let mut result = None;
        let mut chunks = 0;
        while let Some(message) = reader.next_message().unwrap() {
            chunks += matches!(message, Body::FileChunk(_)) as usize;
            result = receiver.handle(message);
        }
        assert_eq!(chunks, 4);
        let Some(Body::FileResult(result)) = result else { panic!("no result") };
        assert!(result.ok, "{}", result.detail);
        assert_eq!(std::fs::read(dst_dir.join("data.bin")).unwrap(), content);
        assert!(!dst_dir.join("data.bin.part").exists());

        // A second transfer of the same name must not overwrite the first.
        let (mut reader, offer) = FileReader::open(&src, 8).unwrap();
        receiver.handle(offer);
        while let Some(message) = reader.next_message().unwrap() {
            receiver.handle(message);
        }
        assert!(dst_dir.join("data (1).bin").exists());
        let _ = std::fs::remove_dir_all(src_dir);
        let _ = std::fs::remove_dir_all(dst_dir);
    }

    #[test]
    fn corrupted_or_oversized_transfers_leave_nothing_behind() {
        let dir = temp_dir("bad");
        let mut receiver = FileReceiver::new(dir.clone());
        let offer = |id, size| Body::FileOffer(proto::FileOffer { id, name: "x.bin".into(), size });
        let chunk = |id, data: &[u8]| Body::FileChunk(proto::FileChunk { id, data: data.to_vec() });

        // Wrong checksum.
        receiver.handle(offer(1, 3));
        receiver.handle(chunk(1, b"abc"));
        let result = receiver.handle(Body::FileEnd(proto::FileEnd { id: 1, sha256: vec![0; 32] }));
        assert!(matches!(result, Some(Body::FileResult(r)) if !r.ok && r.detail.contains("checksum")));

        // More data than announced.
        receiver.handle(offer(2, 2));
        let result = receiver.handle(chunk(2, b"abc"));
        assert!(matches!(result, Some(Body::FileResult(r)) if !r.ok));

        // Ended early.
        receiver.handle(offer(3, 10));
        receiver.handle(chunk(3, b"abc"));
        let result = receiver.handle(Body::FileEnd(proto::FileEnd { id: 3, sha256: Sha256::digest(b"abc").to_vec() }));
        assert!(matches!(result, Some(Body::FileResult(r)) if !r.ok && r.detail.contains("incomplete")));

        // Abandoned mid-transfer.
        receiver.handle(offer(4, 10));
        receiver.handle(chunk(4, b"abc"));
        drop(receiver);

        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "no partial files may remain");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_side_that_does_not_accept_files_refuses_offers_and_writes_nothing() {
        let dir = temp_dir("refuse");
        let offer = Body::FileOffer(proto::FileOffer { id: 9, name: "invoice.pdf.exe".into(), size: 3 });
        let reply = receive_or_refuse(None, offer.clone(), "not accepted here");
        assert!(matches!(reply, Some(Body::FileResult(r)) if r.id == 9 && !r.ok && r.detail == "not accepted here"));
        // Data for a transfer that was never accepted is ignored, not answered.
        let chunk = Body::FileChunk(proto::FileChunk { id: 9, data: b"abc".to_vec() });
        assert!(receive_or_refuse(None, chunk, "not accepted here").is_none());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        // With a receiver the same offer goes through.
        let mut receiver = FileReceiver::new(dir.clone());
        assert!(matches!(receive_or_refuse(Some(&mut receiver), offer, "unused"), Some(Body::FileAccept(a)) if a.id == 9));
        drop(receiver);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_file_transfers() {
        let src_dir = temp_dir("empty-src");
        let dst_dir = temp_dir("empty-dst");
        let src = src_dir.join("empty.txt");
        std::fs::write(&src, b"").unwrap();
        let mut receiver = FileReceiver::new(dst_dir.clone());
        let (mut reader, offer) = FileReader::open(&src, 1).unwrap();
        receiver.handle(offer);
        let end = reader.next_message().unwrap().unwrap();
        assert!(matches!(end, Body::FileEnd(_)));
        assert!(matches!(receiver.handle(end), Some(Body::FileResult(r)) if r.ok));
        assert!(reader.next_message().unwrap().is_none());
        assert_eq!(std::fs::read(dst_dir.join("empty.txt")).unwrap(), b"");
        let _ = std::fs::remove_dir_all(src_dir);
        let _ = std::fs::remove_dir_all(dst_dir);
    }
}
