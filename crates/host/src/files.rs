//! The viewer's files coming in, and the host's going out.
//!
//! A host that runs as SYSTEM (the Windows service) does both with the rights of the user signed
//! in at the console: received files go into that user's Downloads, and a viewer takes only a file
//! that user chose and may read. While nobody is signed in it does neither: see [`crate::user`].
//! Any other host does both as itself, as it always has.

use std::path::Path;
#[cfg(windows)]
use std::sync::Arc;

use anyhow::Result;
use lampodesk_core::transfer::{FileReader, FileReceiver, Received};
use lampodesk_proto::{self as proto, Body};

use crate::pick::Picking;

pub struct Files {
    /// Taken when the session ends, to be dropped with the right rights.
    receiver: Option<FileReceiver>,
    /// The host's own files, when the viewer may take them.
    shelf: Option<Shelf>,
    #[cfg(windows)]
    user: Option<Arc<crate::user::User>>,
}

impl Files {
    /// Files for one session. `configured` is the configuration's download directory, empty for
    /// Downloads. `give` says whether the viewer may ask for the host's files. The error is what
    /// an offered file is refused with.
    pub fn open(configured: &str, give: bool, record: impl FnMut(Received) + Send + 'static) -> Result<Self, String> {
        #[cfg(windows)]
        {
            // When it cannot be told, files are handled only with a signed-in user's rights.
            let system = crate::user::is_system().unwrap_or_else(|e| {
                log::warn!("could not tell whether this host runs as SYSTEM: {e:#}");
                true
            });
            if system {
                let user = crate::user::User::signed_in().map_err(|e| {
                    log::info!("files are refused: {e:#}");
                    "nobody is signed in at this host".to_string()
                })?;
                let dir = if configured.is_empty() {
                    user.downloads().map_err(|e| {
                        log::warn!("files are refused: {e:#}");
                        "the host could not find the Downloads folder".to_string()
                    })?
                } else {
                    configured.into()
                };
                let user = Arc::new(user);
                return Ok(Self {
                    receiver: Some(FileReceiver::recording(dir, record)),
                    shelf: give.then(|| Shelf { user: Some(user.clone()) }),
                    user: Some(user),
                });
            }
        }
        let dir = lampodesk_core::config::Config::download_dir(configured);
        Ok(Self {
            receiver: Some(FileReceiver::recording(dir, record)),
            shelf: give.then(|| Shelf {
                #[cfg(windows)]
                user: None,
            }),
            #[cfg(windows)]
            user: None,
        })
    }

    /// Handles one message of the file channel about a file coming in; see
    /// [`FileReceiver::handle`].
    pub fn handle(&mut self, body: Body) -> Option<Body> {
        let receiver = self.receiver.as_mut()?;
        #[cfg(windows)]
        if let Some(user) = &self.user {
            let offer = match &body {
                Body::FileOffer(offer) => Some(offer.id),
                _ => None,
            };
            return match user.act_as(|| receiver.handle(body)) {
                Ok(reply) => reply,
                Err(e) => {
                    log::warn!("a file message was not handled: {e:#}");
                    offer.map(|id| {
                        Body::FileResult(proto::FileResult {
                            id,
                            ok: false,
                            detail: "the host could not write as the signed-in user".to_string(),
                        })
                    })
                }
            };
        }
        receiver.handle(body)
    }

    /// The host's own files, if the viewer may take them.
    pub fn shelf(&self) -> Option<Shelf> {
        self.shelf.clone()
    }
}

impl Drop for Files {
    /// Unfinished files are removed as they were written: as the user.
    fn drop(&mut self) {
        let Some(receiver) = self.receiver.take() else { return };
        #[cfg(windows)]
        if let Some(user) = &self.user {
            let mut left = Some(receiver);
            if let Err(e) = user.act_as(|| drop(left.take())) {
                // Partial files left behind beat SYSTEM deleting in a folder the user controls.
                log::warn!("unfinished files were left in place: {e:#}");
                std::mem::forget(left);
            }
            return;
        }
        drop(receiver);
    }
}

/// The host's files as a viewer may take them: one at a time, each chosen at the host's screen.
#[derive(Clone)]
pub struct Shelf {
    #[cfg(windows)]
    user: Option<Arc<crate::user::User>>,
}

impl Shelf {
    /// Shows the dialog to choose a file on the host's screen; see [`Picking`]. It starts a
    /// process: run it off the session's thread.
    pub fn pick(&self) -> Result<Picking, String> {
        Picking::start(
            #[cfg(windows)]
            self.user.as_deref(),
        )
    }

    /// Opens the file chosen at the host to be sent as transfer `id`: the reader and the offer
    /// to send. It reads the disk: run it off the session's thread.
    pub fn open(&self, path: &Path, id: u64) -> Result<(FileReader, Body), String> {
        // The file is opened with the user's rights; reading what is open needs none.
        let opened = self.as_user(|| FileReader::open(path, id));
        opened.map_err(|e| {
            log::info!("a file was not given: {e:#}");
            reason(&e)
        })
    }

    fn as_user<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        #[cfg(windows)]
        if let Some(user) = &self.user {
            return user.act_as(work)?;
        }
        work()
    }
}

/// A failure as the viewer is told it: the cause, not the path, which could give away more of
/// the host than the viewer was shown. The system's own words for an error name no path; any
/// other error may, and is told as a fixed sentence.
fn reason(e: &anyhow::Error) -> String {
    let Some(io) = e.root_cause().downcast_ref::<std::io::Error>() else {
        return "the host could not open the file".to_string();
    };
    match io.kind() {
        std::io::ErrorKind::NotFound => "it is not there any more".to_string(),
        std::io::ErrorKind::PermissionDenied => "access is denied".to_string(),
        _ => io.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chosen_file_is_offered_by_its_name_alone() {
        let dir = std::env::temp_dir().join(format!("lampodesk-shelf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("보낼 문서.txt");
        std::fs::write(&path, b"12345").unwrap();
        let shelf = Shelf {
            #[cfg(windows)]
            user: None,
        };
        let (_reader, offer) = shelf.open(&path, 7).unwrap();
        let Body::FileOffer(offer) = offer else { panic!("{offer:?}") };
        assert_eq!((offer.id, offer.name.as_str(), offer.size), (7, "보낼 문서.txt", 5));
        assert_eq!(shelf.open(&dir.join("gone.txt"), 8).err().as_deref(), Some("it is not there any more"));
        // Whatever goes wrong, the viewer is not told where the file was.
        let refused = shelf.open(&dir, 9).err().unwrap();
        assert!(!refused.contains("lampodesk-shelf"), "{refused}");
        assert!(!reason(&anyhow::anyhow!("{} is not a regular file", dir.display())).contains("lampodesk-shelf"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
