//! One controller for each user. Starting the controller while one is up asks that one's window
//! back and ends, where every start used to add a window and a tray icon.
//!
//! Made of files only, so that it is the same on every system: the controller that is up holds
//! a lock on one file for as long as it runs (the system lets go of it however the program
//! ends), and a later start leaves a second file beside it, which the first looks for a few
//! times a second.
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

const LOCK: &str = "controller.lock";
const SHOW: &str = "controller.show";
/// How often the controller that is up looks for a later start's request.
const LOOK: Duration = Duration::from_millis(300);

static ASKED: AtomicBool = AtomicBool::new(false);
/// The lock, held until the process ends, and where the request file is looked for.
static HELD: OnceLock<(File, PathBuf)> = OnceLock::new();

/// Beside the agent's control channel: a place of this user's own.
fn place() -> PathBuf {
    lampodesk_control::default_endpoint().parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
}

/// Remember the first-run decision per Windows user, independently of the service profile.
pub fn service_choice_path() -> PathBuf {
    place().join("service-choice-seen")
}

pub fn remember_service_choice(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    match File::options().create_new(true).write(true).open(path) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

/// True when a controller of this user's is already up: it has been asked to show its window,
/// and this one is to end. False for the first, and where the files cannot be made, in which
/// case this controller simply opens as before.
pub fn hand_over() -> bool {
    hand_over_in(&place())
}

fn hand_over_in(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let Ok(lock) = File::options().read(true).write(true).create(true).truncate(false).open(dir.join(LOCK)) else { return false };
    match lock.try_lock() {
        Ok(()) => {
            // A request nobody was there to see is not for this one.
            let _ = fs::remove_file(dir.join(SHOW));
            let _ = HELD.set((lock, dir.to_path_buf()));
            false
        }
        Err(TryLockError::WouldBlock) => {
            allow_front();
            File::create(dir.join(SHOW)).is_ok()
        }
        Err(TryLockError::Error(_)) => false,
    }
}

/// Windows lets a program come to the front only on the say of the one that is in front, and
/// that is this one, just started by the person.
#[cfg(windows)]
fn allow_front() {
    use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
    // SAFETY: a plain call.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
}

#[cfg(not(windows))]
fn allow_front() {}

/// Starts looking for later starts. `wake` is called each time one asks for the window;
/// [`take_request`] then says so once. Does nothing in a controller that does not hold the
/// lock (one opened beside another on purpose).
pub fn watch(wake: impl Fn() + Send + Sync + 'static) {
    let Some((_, dir)) = HELD.get() else { return };
    let show = dir.join(SHOW);
    std::thread::spawn(move || loop {
        std::thread::sleep(LOOK);
        if fs::remove_file(&show).is_ok() {
            ASKED.store(true, Ordering::Release);
            wake();
        }
    });
}

/// Whether the window was asked back since this was last asked.
pub fn take_request() -> bool {
    ASKED.swap(false, Ordering::AcqRel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_run_choice_survives_another_launch() {
        let dir = std::env::temp_dir().join(format!("lampodesk-service-choice-{}", std::process::id()));
        let file = dir.join("service-choice-seen");
        assert!(!file.exists());
        remember_service_choice(&file).unwrap();
        assert!(file.exists());
        remember_service_choice(&file).unwrap();
        fs::remove_file(file).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn a_second_start_finds_the_first_and_leaves_its_request() {
        let dir = std::env::temp_dir().join(format!("lampodesk-once-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // A request left over from before is cleared by the first.
        fs::create_dir_all(&dir).unwrap();
        File::create(dir.join(SHOW)).unwrap();
        assert!(!hand_over_in(&dir), "the first holds the lock and opens");
        assert!(!dir.join(SHOW).exists());
        assert!(hand_over_in(&dir), "the second is told one is up");
        assert!(dir.join(SHOW).exists(), "and leaves the request for it");
        let _ = fs::remove_dir_all(&dir);
    }
}
