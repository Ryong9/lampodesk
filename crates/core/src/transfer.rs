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

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use lampodesk_proto::{self as proto, Body};
use sha2::{Digest, Sha256};

/// Payload bytes per chunk. Small enough for every SCTP implementation's message size limit.
pub const CHUNK_BYTES: usize = 16 * 1024;
/// Largest file accepted.
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_CONCURRENT: usize = 4;

/// Reduces a peer-supplied name to something safe to create inside the download directory.
pub fn sanitize_file_name(name: &str) -> String {
    // Only the last path component, whichever separator the sender's OS uses.
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut clean: String = base
        .chars()
        .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    // Windows silently strips trailing dots and spaces, which could turn one name into another.
    while clean.ends_with(['.', ' ']) {
        clean.pop();
    }
    let clean = clean.trim_start().to_string();
    let stem = clean.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes()[3].is_ascii_digit());
    let mut clean = if clean.is_empty() || clean == "." || clean == ".." {
        "file".to_string()
    } else if reserved {
        format!("_{clean}")
    } else {
        clean
    };
    if clean.len() > 200 {
        let mut cut = 200;
        while !clean.is_char_boundary(cut) {
            cut -= 1;
        }
        clean.truncate(cut);
    }
    clean
}

/// Picks a path in `dir` that does not exist yet: `name`, `name (1)`, `name (2)`, ...
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() && !part_path(&candidate).exists() {
        return candidate;
    }
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){extension}")))
        .find(|p| !p.exists() && !part_path(p).exists())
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
}

/// Receives files into a directory. Feed it every message from the file channel; it returns the
/// replies to send back.
pub struct FileReceiver {
    dir: PathBuf,
    incoming: HashMap<u64, Incoming>,
}

impl FileReceiver {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, incoming: HashMap::new() }
    }

    fn fail(&mut self, id: u64, detail: impl Into<String>) -> Option<Body> {
        if let Some(incoming) = self.incoming.remove(&id) {
            drop(incoming.file);
            let _ = std::fs::remove_file(&incoming.part);
        }
        Some(Body::FileResult(proto::FileResult { id, ok: false, detail: detail.into() }))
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
                    return self.fail(id, "too many transfers in progress");
                }
                if offer.size > MAX_FILE_BYTES {
                    return self.fail(id, "file is too large");
                }
                let name = sanitize_file_name(&offer.name);
                let opened = std::fs::create_dir_all(&self.dir).and_then(|()| {
                    let final_path = unique_path(&self.dir, &name);
                    let part = part_path(&final_path);
                    File::create(&part).map(|file| (final_path, part, file))
                });
                match opened {
                    Ok((final_path, part, file)) => {
                        log::info!("receiving '{}' ({} bytes) into {}", name, offer.size, final_path.display());
                        self.incoming.insert(
                            id,
                            Incoming { final_path, part, file, expected: offer.size, received: 0, hasher: Sha256::new() },
                        );
                        Some(Body::FileAccept(proto::FileAccept { id }))
                    }
                    Err(e) => self.fail(id, format!("cannot create the file: {e}")),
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
                let Incoming { final_path, part, mut file, expected, received, hasher } = incoming;
                let flushed = file.flush().and_then(|()| file.sync_all());
                drop(file);
                let digest = hasher.finalize();
                let problem = if let Err(e) = flushed {
                    Some(format!("write failed: {e}"))
                } else if received != expected {
                    Some(format!("incomplete: {received} of {expected} bytes"))
                } else if digest.as_slice() != end.sha256.as_slice() {
                    Some("checksum mismatch".to_string())
                } else {
                    std::fs::rename(&part, &final_path).err().map(|e| format!("cannot finish the file: {e}"))
                };
                Some(Body::FileResult(match problem {
                    Some(detail) => {
                        let _ = std::fs::remove_file(&part);
                        log::warn!("transfer {id} failed: {detail}");
                        proto::FileResult { id, ok: false, detail }
                    }
                    None => {
                        log::info!("received {}", final_path.display());
                        proto::FileResult { id, ok: true, detail: final_path.display().to_string() }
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
        for (_, incoming) in self.incoming.drain() {
            drop(incoming.file);
            let _ = std::fs::remove_file(&incoming.part);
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
