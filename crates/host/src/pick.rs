//! A file of the host, chosen at the host's own screen: the system's "Open" dialog, shown when a
//! viewer asks for one of the host's files (see [`lampodesk_proto::FilePick`]). The viewer sees the
//! dialog in the picture and works it like anything else on the screen; what it gets is the one
//! file chosen there.
//!
//! The dialog is shown by a process of its own, this program run with [`HELPER`], which prints the
//! chosen file and ends. Ending that process closes the dialog, whatever it is doing. A host that
//! runs as SYSTEM starts it as the user signed in at the console, on that user's desktop: the
//! dialog then shows the user's files, and only what the user may open.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::time::Duration;

/// The hidden subcommand that shows the dialog. Each program that runs a host handles it first,
/// before anything else, with [`helper_main`].
pub const HELPER: &str = "pick-file";

/// How long the dialog stays open before it is closed for nobody choosing.
#[cfg(windows)]
const PICK_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Whether a dialog is open: one at a time on a host, whoever asked for it.
static OPEN: AtomicBool = AtomicBool::new(false);

/// What [`helper_main`] prints before the chosen file's path, or before what went wrong. The path
/// is printed as its UTF-16 units in hex, four digits each: a Windows name need not be valid
/// Unicode, and one that is not would come out changed as text.
#[cfg(windows)]
const CHOSEN: &str = "chosen:";
#[cfg(windows)]
const FAILED: &str = "failed:";

/// The helper process: shows the dialog, prints the file chosen, if any, and returns the exit code.
pub fn helper_main() -> i32 {
    #[cfg(windows)]
    {
        crate::init_process();
        keep_output();
        let line = match dialog::choose() {
            Ok(Some(path)) => format!("{CHOSEN}{}", encode(&path)),
            Ok(None) => String::new(),
            Err(e) => format!("{FAILED}{e:#}"),
        };
        use std::io::Write;
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
        0
    }
    #[cfg(not(windows))]
    {
        eprintln!("this system has no file dialog for lampodesk yet");
        2
    }
}

/// A dialog open on the host's screen. Dropping it closes the dialog.
pub struct Picking {
    way: Way,
}

enum Way {
    #[cfg(windows)]
    Dialog {
        process: std::os::windows::io::OwnedHandle,
        /// The job the helper and whatever it starts are in, which ends them all, also when the
        /// host dies. `None` when there was none to be had.
        job: Option<std::os::windows::io::OwnedHandle>,
        out: Option<std::fs::File>,
    },
    /// A file named for tests instead of a dialog; see [`Picking::start`].
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    Given(PathBuf),
}

/// How a dialog ended, when not with a file.
#[derive(Debug, PartialEq, Eq)]
pub enum NotPicked {
    /// The viewer gave up waiting. It needs no answer.
    GaveUp,
    /// Nothing came of it, for this reason, which the viewer is told.
    Because(String),
}

impl Picking {
    /// Shows the dialog, as `user` when the host runs as SYSTEM. The error is what the viewer is
    /// told.
    ///
    /// A debug build given `LAMPODESK_TEST_PICK` shows nothing and picks that file, so that the
    /// whole exchange can be tried without anyone at the host's screen.
    pub fn start(#[cfg(windows)] user: Option<&crate::user::User>) -> Result<Self, String> {
        if OPEN.swap(true, Ordering::SeqCst) {
            return Err("a file dialog is already open on the host".into());
        }
        // From here on, dropping what is made gives the dialog back, failure or not.
        let opened = Self::open(
            #[cfg(windows)]
            user,
        );
        if opened.is_err() {
            OPEN.store(false, Ordering::SeqCst);
        }
        opened
    }

    fn open(#[cfg(windows)] user: Option<&crate::user::User>) -> Result<Self, String> {
        #[cfg(debug_assertions)]
        if let Some(path) = std::env::var_os("LAMPODESK_TEST_PICK") {
            log::warn!("a file is picked for the test, not at the host's screen");
            return Ok(Self { way: Way::Given(path.into()) });
        }
        #[cfg(windows)]
        {
            // The lock or sign-in screen, or a UAC prompt, would hide the dialog, and no user's
            // files belong there.
            if !crate::desktop::input_is_ordinary() {
                return Err("the host cannot show a file dialog now".into());
            }
            let job = job()
                .inspect_err(|e| log::warn!("the file dialog is shown without a job to end it with this host: {e:#}"))
                .ok();
            let started = std::env::current_exe().map_err(anyhow::Error::from).and_then(|exe| match user {
                Some(user) => user.spawn(&exe, HELPER, job.as_ref()),
                None => spawn(&exe, job.as_ref()),
            });
            match started {
                Ok((process, out)) => Ok(Self { way: Way::Dialog { process, job, out: Some(out) } }),
                Err(e) => {
                    log::warn!("the file dialog was not shown: {e:#}");
                    Err("the host cannot show a file dialog now".into())
                }
            }
        }
        #[cfg(not(windows))]
        Err("this host cannot pick files yet".into())
    }

    /// The file chosen, once it is. `gave_up` finishes when the viewer stops waiting.
    pub async fn chosen(mut self, gave_up: impl std::future::Future<Output = ()>) -> Result<PathBuf, NotPicked> {
        match &mut self.way {
            Way::Given(path) => {
                drop(gave_up);
                Ok(path.clone())
            }
            #[cfg(windows)]
            Way::Dialog { out, .. } => match out.take() {
                Some(out) => read(out, gave_up).await,
                None => Err(NotPicked::Because("no file was chosen".into())),
            },
        }
    }
}

/// What the helper prints, once it ends: when the dialog closes, or when it is ended.
#[cfg(windows)]
async fn read(out: std::fs::File, gave_up: impl std::future::Future<Output = ()>) -> Result<PathBuf, NotPicked> {
    // The first line is the answer, whether or not the helper is quick to end after it. Without
    // one, this ends when the helper does: it holds the only other end of the pipe.
    let reading = tokio::task::spawn_blocking(move || {
        use std::io::BufRead;
        let mut line = String::new();
        std::io::BufReader::new(out).read_line(&mut line).map(|_| line)
    });
    tokio::select! {
        read = reading => match read {
            Ok(Ok(text)) => parse(&text),
            _ => Err(NotPicked::Because("the host cannot show a file dialog now".into())),
        },
        () = gave_up => Err(NotPicked::GaveUp),
        () = tokio::time::sleep(PICK_TIMEOUT) => Err(NotPicked::Because("no file was chosen in time".into())),
    }
}

impl Drop for Picking {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Way::Dialog { process, job, .. } = &self.way {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::Foundation::HANDLE;
            // The helper first, so that it is gone even when the job does not hold it. Then
            // anything it started, which may hold a copy of its output and keep the pipe open.
            // Either fails only when there is nothing left to end.
            let _ = unsafe { windows::Win32::System::Threading::TerminateProcess(HANDLE(process.as_raw_handle()), 1) };
            if let Some(job) = job {
                let _ = unsafe { windows::Win32::System::JobObjects::TerminateJobObject(HANDLE(job.as_raw_handle()), 1) };
            }
        }
        OPEN.store(false, Ordering::SeqCst);
    }
}

#[cfg(windows)]
fn parse(text: &str) -> Result<PathBuf, NotPicked> {
    let line = text.lines().next().unwrap_or_default();
    if let Some(hex) = line.strip_prefix(CHOSEN) {
        return decode(hex).ok_or_else(|| {
            log::warn!("the file dialog's answer could not be read");
            NotPicked::Because("the host cannot show a file dialog now".into())
        });
    }
    if let Some(failure) = line.strip_prefix(FAILED) {
        log::warn!("the file dialog failed: {failure}");
        return Err(NotPicked::Because("the host cannot show a file dialog now".into()));
    }
    Err(NotPicked::Because("no file was chosen".into()))
}

#[cfg(windows)]
fn encode(path: &std::path::Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().map(|unit| format!("{unit:04x}")).collect()
}

#[cfg(windows)]
fn decode(hex: &str) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    if hex.is_empty() || hex.len() % 4 != 0 || !hex.is_ascii() {
        return None;
    }
    let units = (0..hex.len()).step_by(4).map(|at| u16::from_str_radix(&hex[at..at + 4], 16).ok()).collect::<Option<Vec<u16>>>()?;
    Some(std::ffi::OsString::from_wide(&units).into())
}

/// A job whose processes all end when the last handle to it closes: when the dialog is done
/// with, or when the host dies however it dies, Windows closes the dialog with it.
#[cfg(windows)]
fn job() -> anyhow::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows::Win32::System::JobObjects::{
        CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    let job = unsafe { CreateJobObjectW(None, windows::core::PCWSTR::null()) }?;
    let job = unsafe { OwnedHandle::from_raw_handle(job.0) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    unsafe {
        SetInformationJobObject(
            windows::Win32::Foundation::HANDLE(std::os::windows::io::AsRawHandle::as_raw_handle(&job)),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }?;
    Ok(job)
}

/// Puts `process` in `job`. What it starts from then on is in the job too.
#[cfg(windows)]
pub(crate) fn contain(job: &std::os::windows::io::OwnedHandle, process: &std::os::windows::io::OwnedHandle) -> windows::core::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    unsafe { windows::Win32::System::JobObjects::AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(process.as_raw_handle())) }
}

/// Makes the helper's output its own: what the dialog starts (a shell extension may start
/// anything) does not get a copy, which would keep the pipe open after the helper ends.
#[cfg(windows)]
fn keep_output() {
    use windows::Win32::Foundation::{SetHandleInformation, HANDLE_FLAGS, HANDLE_FLAG_INHERIT};
    use windows::Win32::System::Console::{GetStdHandle, STD_OUTPUT_HANDLE};
    if let Ok(out) = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) } {
        if !out.is_invalid() {
            let _ = unsafe { SetHandleInformation(out, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) };
        }
    }
}

/// Starts the helper as this process's own user, in `job` if given. It runs a moment before it is
/// put there, too soon to have started anything of its own.
#[cfg(windows)]
fn spawn(
    exe: &std::path::Path,
    job: Option<&std::os::windows::io::OwnedHandle>,
) -> anyhow::Result<(std::os::windows::io::OwnedHandle, std::fs::File)> {
    use std::os::windows::io::{FromRawHandle, IntoRawHandle, OwnedHandle};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = Command::new(exe)
        .arg(HELPER)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let out = child.stdout.take().ok_or_else(|| anyhow::anyhow!("the helper has no output"))?;
    let out = std::fs::File::from(OwnedHandle::from(out));
    let process = unsafe { OwnedHandle::from_raw_handle(child.into_raw_handle()) };
    if let Some(job) = job {
        if let Err(e) = contain(job, &process) {
            // It still ends when the dialog is done with; only a host that dies leaves it.
            log::warn!("the file dialog's process is not tied to this one: {e}");
        }
    }
    Ok((process, out))
}

#[cfg(windows)]
mod dialog {
    use std::path::PathBuf;

    use anyhow::{Context, Result};
    use windows::core::{BOOL, HSTRING};
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND, LPARAM};
    use windows::Win32::Globalization::GetUserDefaultUILanguage;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR,
        FOS_PATHMUSTEXIST, SIGDN_FILESYSPATH,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsWindowVisible, SetForegroundWindow, SetWindowPos, HWND_TOPMOST,
        SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    };

    /// Shows the dialog and waits for it. `None` when it was closed without a file.
    pub fn choose() -> Result<Option<PathBuf>> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.ok().context("starting COM")?;
        let dialog: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }.context("making the file dialog")?;
        unsafe {
            let options = dialog.GetOptions()?;
            dialog.SetOptions(
                options | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR | FOS_DONTADDTORECENT,
            )?;
            // Says why the dialog came up, in the language of whoever sits at this screen.
            const LANG_KOREAN: u16 = 0x12;
            let (title, ok) = if GetUserDefaultUILanguage() & 0x3ff == LANG_KOREAN {
                ("lampodesk: 원격 뷰어로 보낼 파일 선택", "보내기")
            } else {
                ("lampodesk: choose a file to send to the remote viewer", "Send")
            };
            dialog.SetTitle(&HSTRING::from(title))?;
            dialog.SetOkButtonLabel(&HSTRING::from(ok))?;
        }
        raise_when_shown();
        match unsafe { dialog.Show(None) } {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
            Err(e) => return Err(e).context("showing the file dialog"),
        }
        let item = unsafe { dialog.GetResult() }.context("reading the choice")?;
        let name = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.context("reading the chosen file's path")?;
        let path = unsafe { name.to_string() };
        unsafe { CoTaskMemFree(Some(name.0 as *const _)) };
        Ok(Some(path.context("the chosen file's path")?.into()))
    }

    /// Puts the dialog above every other window once it is up, and in front if Windows lets
    /// this process: a dialog behind what is open on the host's screen would wait unseen. It
    /// stays above them until it closes, at most a few minutes.
    fn raise_when_shown() {
        std::thread::spawn(|| {
            for _ in 0..100 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                let mut found = HWND::default();
                let _ = unsafe { EnumWindows(Some(ours), LPARAM(&mut found as *mut HWND as isize)) };
                if !found.is_invalid() {
                    unsafe {
                        let _ = SetWindowPos(found, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
                        let _ = SetForegroundWindow(found);
                    }
                    return;
                }
            }
        });
    }

    /// Finds this process's dialog: a shown window of the dialog class.
    unsafe extern "system" fn ours(window: HWND, found: LPARAM) -> BOOL {
        let mut process = 0;
        unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
        if process != unsafe { GetCurrentProcessId() } || !unsafe { IsWindowVisible(window) }.as_bool() {
            return true.into();
        }
        let mut class = [0u16; 16];
        let length = unsafe { GetClassNameW(window, &mut class) } as usize;
        if class[..length] != *"#32770".encode_utf16().collect::<Vec<u16>>() {
            return true.into();
        }
        unsafe { *(found.0 as *mut HWND) = window };
        false.into()
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn the_helper_says_what_was_chosen() {
        let chosen = |path: &std::path::Path| format!("{CHOSEN}{}\r\n", encode(path));
        let plain = PathBuf::from("C:\\Users\\a\\보낼 b c.txt");
        assert_eq!(parse(&chosen(&plain)), Ok(plain));
        // A name Windows allows that is not valid Unicode comes through as it is.
        use std::os::windows::ffi::OsStringExt;
        let odd = PathBuf::from(std::ffi::OsString::from_wide(&[0x43, 0x3a, 0x5c, 0xd800, 0x2e, 0x74]));
        assert_eq!(parse(&chosen(&odd)), Ok(odd));
        assert_eq!(parse("chosen:12x4\r\n"), Err(NotPicked::Because("the host cannot show a file dialog now".into())));
        assert_eq!(parse("\r\n"), Err(NotPicked::Because("no file was chosen".into())));
        assert_eq!(parse(""), Err(NotPicked::Because("no file was chosen".into())));
        assert_eq!(parse("failed:no COM"), Err(NotPicked::Because("the host cannot show a file dialog now".into())));
    }
}
