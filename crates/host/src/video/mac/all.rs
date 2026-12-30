//! Every display in one picture.
//!
//! The system captures one display to a stream, so there is a capture for each, already scaled
//! to its place in the picture, and the newest picture of each is copied into one that the
//! encoder is given. That copy goes through system memory, which no other picture on this host
//! does: a few megabytes a frame, for a view that is asked for to look over the whole desk.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use lampodesk_vt::{Canvases, PixelBuffer};

use super::capture::{Bell, Capture, Ended, Frame, Wake};
use crate::video::displays::Tile;

/// A display that gives no picture is waited for this long before the others are shown without
/// it. The system delivers the screen as it is right after a capture starts, so this is only
/// for one that is asleep or going away.
const PATIENCE: Duration = Duration::from_secs(1);

struct Member {
    capture: Capture,
    tile: Tile,
    newest: Option<PixelBuffer>,
}

/// Running captures of every display, read as one. Dropping it stops them.
pub struct All {
    // The captures are declared, and so dropped, first: once they have stopped, nothing rings
    // the bell or hands over a picture any more.
    members: Vec<Member>,
    bell: Arc<Bell>,
    canvases: Canvases,
    /// The displays leave none of the picture empty.
    covered: bool,
    /// The least time between two pictures: the displays change at their own times, and each
    /// change alone would otherwise make a picture.
    interval: Duration,
    /// A display has changed since the last picture was put together.
    dirty: bool,
    /// When the newest picture of any display arrived, microseconds since the Unix epoch.
    newest_us: u64,
    last: Option<Instant>,
    started: Instant,
}

impl All {
    /// Starts capturing the displays `ids`, each as a picture the size of its tile, to be put
    /// together into pictures of `width` by `height` pixels, at most `fps` of them a second.
    pub fn start(ids: &[u32], tiles: &[Tile], width: u32, height: u32, fps: u32, show_pointer: bool) -> Result<Self> {
        if ids.is_empty() || ids.len() != tiles.len() {
            bail!("{} displays do not go into {} places", ids.len(), tiles.len());
        }
        if tiles.iter().any(|tile| tile.x + tile.width > width || tile.y + tile.height > height) {
            bail!("a display's place is outside the {width}x{height} picture");
        }
        let canvases = Canvases::new(width, height)?;
        let bell = Arc::new(Bell::default());
        let mut members = Vec::with_capacity(ids.len());
        for (&id, &tile) in ids.iter().zip(tiles) {
            // One that does not start ends the ones before it as they are dropped.
            let capture = Capture::start_with(id, tile.width, tile.height, fps, show_pointer, Some(bell.clone()))?;
            members.push(Member { capture, tile, newest: None });
        }
        let area: u64 = tiles.iter().map(|tile| tile.width as u64 * tile.height as u64).sum();
        Ok(Self {
            members,
            bell,
            canvases,
            covered: area >= width as u64 * height as u64,
            interval: Duration::from_secs_f64(1.0 / fps.max(1) as f64),
            dirty: false,
            newest_us: 0,
            last: None,
            started: Instant::now(),
        })
    }

    /// Waits for the next picture of all displays, for a capture to end, or for `timeout` to
    /// pass.
    pub fn wait(&mut self, timeout: Duration) -> Wake {
        let deadline = Instant::now() + timeout;
        loop {
            for member in &mut self.members {
                match member.capture.poll() {
                    Wake::Frame(frame) => {
                        let size = (frame.picture.width(), frame.picture.height());
                        if size != (member.tile.width, member.tile.height) {
                            // The display changed its mode: its place is no longer its size.
                            return Wake::Ended(Ended {
                                reason: format!(
                                    "a display's pictures arrive as {}x{}, not {}x{}",
                                    size.0, size.1, member.tile.width, member.tile.height
                                ),
                                by_user: false,
                            });
                        }
                        member.newest = Some(frame.picture);
                        self.newest_us = self.newest_us.max(frame.capture_us);
                        self.dirty = true;
                    }
                    // One display's capture ending ends the picture of all of them: whoever
                    // stopped it, or whatever went wrong, the loop decides as for one display.
                    Wake::Ended(ended) => return Wake::Ended(ended),
                    Wake::Quiet => {}
                }
            }
            let now = Instant::now();
            let complete = self.members.iter().all(|member| member.newest.is_some());
            let mut until = deadline;
            if self.dirty && (complete || now.duration_since(self.started) >= PATIENCE) {
                let due = self.last.map_or(now, |last| last + self.interval);
                if now >= due {
                    return match self.compose() {
                        Ok(picture) => {
                            self.dirty = false;
                            self.last = Some(now);
                            Wake::Frame(Frame { picture, capture_us: self.newest_us })
                        }
                        Err(e) => Wake::Ended(Ended { reason: format!("the displays' pictures could not be put together: {e:#}"), by_user: false }),
                    };
                }
                until = until.min(due);
            } else if self.dirty {
                until = until.min(self.started + PATIENCE);
            }
            if now >= deadline {
                return Wake::Quiet;
            }
            self.bell.wait(until.saturating_duration_since(now));
        }
    }

    /// The newest picture of each display, each in its place.
    fn compose(&self) -> Result<PixelBuffer> {
        let canvas = self.canvases.take()?;
        // A picture handed out again holds what it held: where no display is, that would show.
        if !self.covered || self.members.iter().any(|member| member.newest.is_none()) {
            canvas.clear()?;
        }
        for member in &self.members {
            if let Some(picture) = &member.newest {
                canvas.paste(picture, member.tile.x, member.tile.y)?;
            }
        }
        Ok(canvas)
    }
}
