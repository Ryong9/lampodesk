//! Receiving a viewer's files.
//!
//! A host that runs as SYSTEM (the Windows service) writes them with the rights of the user signed
//! in at the console, into that user's Downloads, and refuses them while nobody is signed in: see
//! [`crate::user`]. Any other host writes them as itself, as it always has.

use lampodesk_core::transfer::{FileReceiver, Received};
use lampodesk_proto::Body;

pub struct Files {
    /// Taken when the session ends, to be dropped with the right rights.
    receiver: Option<FileReceiver>,
    #[cfg(windows)]
    user: Option<crate::user::User>,
}

impl Files {
    /// A receiver for one session. `configured` is the configuration's download directory, empty
    /// for Downloads. The error is what an offered file is refused with.
    pub fn open(configured: &str, record: impl FnMut(Received) + Send + 'static) -> Result<Self, String> {
        #[cfg(windows)]
        {
            // When it cannot be told, files are taken only with a signed-in user's rights.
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
                return Ok(Self { receiver: Some(FileReceiver::recording(dir, record)), user: Some(user) });
            }
        }
        let dir = lampodesk_core::config::Config::download_dir(configured);
        Ok(Self {
            receiver: Some(FileReceiver::recording(dir, record)),
            #[cfg(windows)]
            user: None,
        })
    }

    /// Handles one message of the file channel; see [`FileReceiver::handle`].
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
                        Body::FileResult(lampodesk_proto::FileResult {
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
