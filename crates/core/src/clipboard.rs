//! Text clipboard synchronisation.
//!
//! Each end watches its own clipboard and tells the other when it changes; each end applies what
//! the other tells it. The watcher remembers the last text it saw or was given, which is what
//! stops a received clip from being echoed straight back.
//!
//! Only changes made *during* the session travel. Whatever was on the clipboard before the
//! session started stays private.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

/// Larger clips are not synchronised. A megabyte of text is already far beyond normal use, and
/// an unbounded clip would stall the control channel that input shares.
/// One data channel message has to hold it ([`crate::peer::MAX_MESSAGE_BYTES`]); longer text
/// is not synchronised. It used to be a megabyte, which no message could carry, and copying
/// that much ended the session.
pub const MAX_CLIP_BYTES: usize = 56 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(400);

/// Decides what to send and what to ignore. Separate from the OS clipboard so it can be tested.
#[derive(Default)]
pub struct ClipState {
    last: String,
}

impl ClipState {
    pub fn new(initial: String) -> Self {
        Self { last: initial }
    }

    /// Called with the clipboard's current text. Returns the text to send to the peer, if it is
    /// new and eligible.
    pub fn observe_local(&mut self, current: &str) -> Option<String> {
        if current == self.last {
            return None;
        }
        self.last = current.to_string();
        (!current.is_empty() && current.len() <= MAX_CLIP_BYTES).then(|| current.to_string())
    }

    /// Called with text received from the peer. Returns it if it should be placed on the local
    /// clipboard.
    pub fn accept_remote(&mut self, text: &str) -> Option<String> {
        if text.is_empty() || text.len() > MAX_CLIP_BYTES || text == self.last {
            return None;
        }
        self.last = text.to_string();
        Some(text.to_string())
    }
}

/// Handle to the clipboard watcher thread. Dropping it stops the thread.
pub struct ClipboardSync {
    to_thread: mpsc::Sender<String>,
}

impl ClipboardSync {
    /// Starts watching the local clipboard. `on_local_change` runs on the watcher thread whenever
    /// the user copies new text.
    pub fn start(on_local_change: impl Fn(String) + Send + 'static) -> anyhow::Result<Self> {
        Self::start_while(on_local_change, || true)
    }

    /// Like [`Self::start`], but the clipboard is read and set only while `open` says so. What
    /// arrives from the peer meanwhile is dropped, not kept for later.
    pub fn start_while(
        on_local_change: impl Fn(String) + Send + 'static,
        open: impl Fn() -> bool + Send + 'static,
    ) -> anyhow::Result<Self> {
        let (to_thread, from_owner) = mpsc::channel::<String>();
        // Open the clipboard here so a failure is reported to the caller, then hand it over.
        let mut clipboard = arboard::Clipboard::new().map_err(|e| anyhow::anyhow!("opening the clipboard: {e}"))?;
        std::thread::Builder::new().name("clipboard".into()).spawn(move || {
            let mut state = ClipState::new(clipboard.get_text().unwrap_or_default());
            loop {
                match from_owner.recv_timeout(POLL_INTERVAL) {
                    Ok(mut remote) => {
                        // Only the newest of what has arrived is worth setting; a peer that
                        // sends faster than the clipboard can be set would otherwise have all
                        // of it wait here.
                        while let Ok(newer) = from_owner.try_recv() {
                            remote = newer;
                        }
                        if !open() {
                            log::debug!("a clip from the peer was dropped: the clipboard is closed now");
                            continue;
                        }
                        if let Some(text) = state.accept_remote(&remote) {
                            if let Err(e) = clipboard.set_text(text) {
                                log::debug!("could not set the clipboard: {e}");
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if !open() {
                            continue;
                        }
                        // Non-text content (images, files) reads as an error; nothing to sync.
                        if let Ok(current) = clipboard.get_text() {
                            if let Some(text) = state.observe_local(&current) {
                                on_local_change(text);
                            }
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        })?;
        Ok(Self { to_thread })
    }

    /// Puts text received from the peer on the local clipboard.
    pub fn set_remote(&self, text: String) {
        let _ = self.to_thread.send(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_existing_clipboard_content_is_not_sent() {
        let mut state = ClipState::new("secret from before".into());
        assert_eq!(state.observe_local("secret from before"), None);
        assert_eq!(state.observe_local("copied during the session").as_deref(), Some("copied during the session"));
        assert_eq!(state.observe_local("copied during the session"), None);
    }

    #[test]
    fn received_text_is_applied_once_and_never_echoed() {
        let mut state = ClipState::default();
        assert_eq!(state.accept_remote("from peer").as_deref(), Some("from peer"));
        // The watcher now sees that same text on the local clipboard: not a local change.
        assert_eq!(state.observe_local("from peer"), None);
        // The peer repeating itself is a no-op too.
        assert_eq!(state.accept_remote("from peer"), None);
    }

    #[test]
    fn oversized_and_empty_clips_are_dropped_in_both_directions() {
        let mut state = ClipState::default();
        let huge = "x".repeat(MAX_CLIP_BYTES + 1);
        assert_eq!(state.observe_local(&huge), None);
        assert_eq!(state.accept_remote(&huge), None);
        assert_eq!(state.accept_remote(""), None);
        // Clearing the clipboard is noticed (so a later identical copy is seen as new) but not sent.
        let mut state = ClipState::new("a".into());
        assert_eq!(state.observe_local(""), None);
        assert_eq!(state.observe_local("a").as_deref(), Some("a"));
    }
}
