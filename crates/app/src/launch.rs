//! Starting the programs the controller drives: the viewer for a connection, and the agent when
//! none is running.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;

use anyhow::{Context, Result};
use lampodesk_control::viewer_progress::{ViewerProgress, REPORT_ENV};

/// A program installed next to this one.
pub fn sibling(name: &str) -> PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    match std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) {
        Some(dir) => dir.join(file),
        None => PathBuf::from(file),
    }
}

/// Windows' `CREATE_NO_WINDOW`: a console program started with it gets no console window.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A console program this window starts, set to run out of sight. On Windows the agent and the
/// viewer are console programs (the agent's `ctl` commands print to one), and this window has no
/// console to share with them, so each would open a console window of its own. Closing that
/// window would end the program, and the agent with it.
fn in_background(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// The arguments for a connection. The password is deliberately not among them: arguments show
/// up in the process list.
pub fn viewer_args(device_id: &str, view_only: bool) -> Vec<String> {
    let mut args = vec!["connect".to_string(), device_id.to_string()];
    if view_only {
        args.push("--view-only".to_string());
    }
    args
}

/// Child progress, followed by the exit result after all progress has been delivered.
pub enum ViewerEvent {
    Progress(ViewerProgress),
    Ended(Option<String>),
}

/// Starts the viewer for one connection and hands it the password on its standard input.
/// The channel reports progress and ends after both output pipes have drained.
pub fn start_viewer(device_id: &str, password: &str, view_only: bool) -> Result<mpsc::Receiver<ViewerEvent>> {
    let program = sibling("lampodesk-viewer");
    let mut child = in_background(&mut Command::new(&program))
        .args(viewer_args(device_id, view_only))
        // The viewer prefers this variable over its input; it must not pick up a stale one.
        .env_remove("LAMPODESK_PASSWORD")
        .env(REPORT_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", program.display()))?;

    if let Some(mut stdin) = child.stdin.take() {
        // A viewer that has already gone will say why on its way out; nothing to do here.
        let _ = writeln!(stdin, "{password}");
    }
    let stderr = child.stderr.take();
    let (done, ended) = mpsc::channel();
    let stdout = child.stdout.take().expect("piped viewer stdout");
    let progress = done.clone();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(event) = ViewerProgress::parse(&line) {
                let _ = progress.send(ViewerEvent::Progress(event));
            }
        }
    });
    std::thread::Builder::new()
        .name("viewer-watch".into())
        .spawn(move || {
            let mut problem = None;
            if let Some(stderr) = stderr {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if let Some(message) = error_line(&line) {
                        problem = Some(message.to_string());
                    }
                }
            }
            let failed = child.wait().map(|status| !status.success()).unwrap_or(true);
            let _ = reader.join();
            let _ = done.send(ViewerEvent::Ended(if failed || problem.is_some() {
                Some(problem.unwrap_or_else(|| "the viewer stopped unexpectedly".to_string()))
            } else {
                None
            }));
        })
        .context("watching the viewer")?;
    Ok(ended)
}

/// The message of a line the viewer printed to report why it gave up.
fn error_line(line: &str) -> Option<&str> {
    line.trim().strip_prefix("Error: ").map(str::trim).filter(|message| !message.is_empty())
}

/// Arguments for the agent this window starts, when it is not to be started as it is.
static AGENT_ARGS: std::sync::OnceLock<Vec<std::ffi::OsString>> = std::sync::OnceLock::new();

pub fn set_agent_args(args: Vec<std::ffi::OsString>) {
    let _ = AGENT_ARGS.set(args);
}

/// Starts the agent in the background. It keeps running after the controller closes.
pub fn start_agent() -> Result<()> {
    let program = sibling("lampodesk-agent");
    in_background(&mut Command::new(&program))
        .args(AGENT_ARGS.get().map(Vec::as_slice).unwrap_or_default())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("starting {}", program.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_is_never_an_argument() {
        assert_eq!(viewer_args("123456789", false), ["connect", "123456789"]);
        assert_eq!(viewer_args("123456789", true), ["connect", "123456789", "--view-only"]);
    }

    #[test]
    fn the_viewers_last_words_are_picked_out_of_its_log() {
        assert_eq!(
            error_line("Error: wrong password, or the connection is being intercepted"),
            Some("wrong password, or the connection is being intercepted")
        );
        assert_eq!(error_line("14:17:46.920Z INFO  lampodesk_viewer::session: connection connected"), None);
        assert_eq!(error_line("Error: "), None);
    }

    #[test]
    fn siblings_sit_next_to_this_program() {
        let viewer = sibling("lampodesk-viewer");
        assert_eq!(viewer.parent(), std::env::current_exe().unwrap().parent());
        assert!(viewer.file_name().unwrap().to_string_lossy().starts_with("lampodesk-viewer"));
    }
}
