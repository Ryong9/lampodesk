//! Logging, and the record a program keeps of what went wrong.
//!
//! A build for developing logs what it does, as it always has: to the console, or to a file it
//! was given. A release build says nothing of what it does. What it keeps is a small file of
//! its own, `<program>.log` in [`dir`], with only this in it:
//!
//! - why it died: a panic with its message, where it was (a module and a line, never a path)
//!   and the functions that led there;
//! - the error a program that runs until it is stopped ended with;
//! - what did not work while it went on: every line it logs as a warning or an error;
//! - what was changed about who may connect ([`note`]).
//!
//! No key, no pointer movement, no picture, no clipboard and no file's name or contents is
//! logged at any level. Who connected and which files came in is the agent's own record, shown
//! in the controller, and is not kept here.
//!
//! `LAMPODESK_LOG` turns ordinary logging on in any build, with the level it names: that is
//! asked for by whoever starts the program, for as long as it runs.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// The size a log file may reach before it is set aside and a new one started. One earlier file
/// is kept, so the two together stay under twice this. Without a limit the file only ever grew,
/// and what goes into it can be driven from outside: every connection attempt writes a line.
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

/// The same for the record of a release build, which holds little: two megabytes at the most.
const MAX_RECORD_BYTES: u64 = 1024 * 1024;

/// The library logs every send attempt on an unroutable interface (virtual adapters such as WSL or
/// VPN tunnels are normal on developer machines) at error level; that module is silenced.
///
/// It also warns once for every packet a transport handler rejects. A duplicate is the usual
/// reason, and after an interruption retransmissions arrive on top of packets that were only
/// delayed, which is hundreds of lines for nothing; those warnings are left to `debug`.
///
/// And at every connection it warns that it was given no server name and uses a default. That
/// is how it is used here, and in a release build it would be a line in the record each time
/// (seen in the viewer's after one connection).
const LIBRARIES: &str = concat!(
    "rtc=warn,rtc::peer_connection::handler=error,rtc_ice=error,rtc_interceptor=error,rtc_dtls::config=error,",
    "webrtc=warn,webrtc::peer_connection::driver=off,wgpu_hal=error,wgpu_core=warn,naga=warn"
);

/// The variable that turns ordinary logging on, and names its level.
const VARIABLE: &str = "LAMPODESK_LOG";

/// Longest message of a death kept, in characters: an error's text can be as long as its cause
/// cares to make it.
const MAX_MESSAGE_CHARS: usize = 600;
/// Most functions of a panic's way kept.
const MAX_CALLS: usize = 24;

/// Where the records of this user's programs are kept.
pub fn dir() -> PathBuf {
    dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".")).join("lampodesk").join("logs")
}

/// Whether a program says nothing of what it does and keeps only its record: a release build
/// that was not asked for more.
fn keeps_quiet(release: bool, asked: bool) -> bool {
    release && !asked
}

/// What this program keeps its record in.
struct Record {
    program: &'static str,
    path: PathBuf,
    /// Opened when first written to: most runs write nothing.
    file: Mutex<Option<CappedLog>>,
}

static RECORD: OnceLock<Record> = OnceLock::new();

/// Initialises logging for `program`, and from here on keeps its record: see the module.
///
/// With `file` set, ordinary log lines go there in any build (the host has no console when it
/// runs in the background); otherwise they go to stderr, and in a release build that was not
/// asked for more there are none.
pub fn init(program: &'static str, file: Option<&Path>) {
    init_in(program, file, &dir());
}

/// [`init`] for a program whose record is kept in `records` rather than in its user's folder:
/// the Windows service's agent, whose user is SYSTEM.
pub fn init_with_records(program: &'static str, file: Option<&Path>, records: &Path) {
    init_in(program, file, records);
}

/// [`init`], with the record kept in `records`.
fn init_in(program: &'static str, file: Option<&Path>, records: &Path) {
    let asked = std::env::var_os(VARIABLE).is_some_and(|level| !level.is_empty());
    let quiet = keeps_quiet(!cfg!(debug_assertions), asked) && file.is_none();
    let _ = RECORD.set(Record { program, path: records.join(format!("{program}.log")), file: Mutex::new(None) });
    record_panics();

    let level = if quiet { "warn" } else { "info" };
    let env = env_logger::Env::default().filter_or(VARIABLE, format!("{level},{LIBRARIES}"));
    let mut builder = env_logger::Builder::from_env(env);
    // At its most talkative the WebSocket library prints each request with its headers, and an
    // enrolled app's headers carry its key. Whatever level was asked for, that part of the
    // library only warns. (A level given for a module is that module's level, not a ceiling:
    // "debug" here would turn its debug lines on for everybody.)
    builder.filter_module("tungstenite::handshake", log::LevelFilter::Warn);
    if quiet {
        // Into the record, each line with its day: the file outlives the run.
        builder.format(|buf, record| writeln!(buf, "{} {:5} {}: {}", stamp(now_secs()), record.level(), record.target(), record.args()));
        builder.target(env_logger::Target::Pipe(Box::new(IntoRecord)));
    } else {
        builder.format(|buf, record| {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0);
            let (secs, micros) = (now / 1_000_000, now % 1_000_000);
            let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
            writeln!(buf, "{h:02}:{m:02}:{s:02}.{:03}Z {:5} {}: {}", micros / 1000, record.level(), record.target(), record.args())
        });
        if let Some(path) = file {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            match CappedLog::open(path, MAX_LOG_BYTES) {
                Ok(log) => {
                    builder.target(env_logger::Target::Pipe(Box::new(log)));
                }
                Err(e) => eprintln!("cannot open log file {}: {e}", path.display()),
            }
        }
    }
    if program == "lampodesk-viewer" {
        let logger = builder.build();
        let level = logger.filter().max(log::LevelFilter::Warn);
        if log::set_boxed_logger(Box::new(ViewerLogger(logger))).is_ok() {
            log::set_max_level(level);
        }
    } else {
        let _ = builder.try_init();
    }
}

// rtc 0.21.1 consumes SRTP errors before returning from handle_read. Its only
// signal is a warning. Count those warnings before normal log filtering, without
// enabling per-packet logs or retaining the SSRC, packet number or error text.
// Each viewer process owns exactly one peer.
struct ViewerLogger(env_logger::Logger);
static REPLAY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static OTHER_SRTP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn handler_warning(meta: &log::Metadata<'_>) -> bool {
    meta.level() == log::Level::Warn && meta.target() == "rtc::peer_connection::handler"
}

impl log::Log for ViewerLogger {
    fn enabled(&self, meta: &log::Metadata<'_>) -> bool {
        handler_warning(meta) || self.0.enabled(meta)
    }

    fn log(&self, record: &log::Record<'_>) {
        if handler_warning(record.metadata()) {
            let message = record.args().to_string();
            if let Some(reason) = message.strip_prefix("SrtpHandler.handle_read got error: ") {
                // The SRTP library uses the same error for stale and duplicate packets.
                let counter = if reason.starts_with("srtp ssrc=") && reason.ends_with(": duplicated") {
                    &REPLAY
                } else {
                    &OTHER_SRTP
                };
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return;
            }
        }
        self.0.log(record);
    }

    fn flush(&self) {
        self.0.flush();
    }
}

/// Viewer-only deltas for rejected duplicate/old RTP and other SRTP handler errors.
pub fn take_srtp_errors() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (REPLAY.swap(0, Relaxed), OTHER_SRTP.swap(0, Relaxed))
}

/// Keeps in the record that the program ended with an error, and hands the result on. For the
/// `main` of a program that runs until it is stopped: a command that could not be carried out
/// is not a death.
pub fn ended<T, E: std::fmt::Display>(result: Result<T, E>) -> Result<T, E> {
    if let Err(error) = &result {
        // The alternate form of an error with causes names them all on one line.
        write_record(&ending("ENDED", "with an error", None, &format!("{error:#}"), &[]));
    }
    result
}

/// Keeps in the record that something was changed about who may connect to this machine, or
/// what they may do: `what` says what, never the new value. A build that logs says it there too.
pub fn note(what: &str) {
    log::info!("{what}");
    if let Some(record) = RECORD.get() {
        write_record(&format!("{} NOTE  {}: {}\n", stamp(now_secs()), record.program, one_line(what, MAX_MESSAGE_CHARS)));
    }
}

/// Has every panic kept in the record, whichever thread it is on and whether or not the program
/// goes on after it, before whatever was done with panics until now.
fn record_panics() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let earlier = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let payload = info.payload();
            let message = payload
                .downcast_ref::<&str>()
                .map(|text| text.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "(no message)".to_string());
            let at = info.location().map(|location| place(location.file(), location.line()));
            let thread = std::thread::current();
            let what = format!("panicked in thread '{}'", thread.name().unwrap_or("unnamed"));
            let way = calls(&std::backtrace::Backtrace::force_capture().to_string());
            write_record(&ending("DIED ", &what, at.as_deref(), &message, &way));
            earlier(info);
        }));
    });
}

/// The lines of the record for a program that died (`DIED`, a panic) or ended with an error
/// (`ENDED`, which may be as plain as a wrong password): what it was, where, the message, and
/// the way there.
fn ending(kind: &str, what: &str, at: Option<&str>, message: &str, way: &[String]) -> String {
    let program = RECORD.get().map_or("lampodesk", |record| record.program);
    let mut text = format!(
        "{} {kind} {program} {} ({} {}): {what}",
        stamp(now_secs()),
        lampodesk_buildinfo::VERSION,
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    if let Some(at) = at {
        text.push_str(&format!(" at {at}"));
    }
    text.push_str(&format!("\n    message: {}\n", one_line(message, MAX_MESSAGE_CHARS)));
    if !way.is_empty() {
        text.push_str(&format!("    calls: {}\n", way.join(" < ")));
    }
    text
}

/// `text` on one line and no longer than `most` characters.
fn one_line(text: &str, most: usize) -> String {
    let flat: String = text.split(['\n', '\r']).map(str::trim).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" | ");
    match flat.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", &flat[..end]),
        None => flat,
    }
}

/// Where in the program a source file's line is, without the file's path: the crate, the
/// modules and the line, as in `host::video::mac:514`. A path says who built the program and
/// where; this says as much about the place and nothing else.
fn place(file: &str, line: u32) -> String {
    let file = file.replace('\\', "/");
    let file = file.strip_suffix(".rs").unwrap_or(&file);
    let module = if let Some(rest) = after(file, "crates/") {
        modules(rest)
    } else if let Some(rest) = after(file, "/registry/src/") {
        // The index's own directory, then `name-version/src/...`.
        modules(rest.split_once('/').map_or(rest, |(_, rest)| rest))
    } else if let Some(rest) = after(file, "/library/") {
        modules(rest)
    } else {
        file.rsplit('/').next().unwrap_or(file).to_string()
    };
    format!("{module}:{line}")
}

/// What follows the last `marker` in `text`.
fn after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    text.rfind(marker).map(|at| &text[at + marker.len()..])
}

/// `name/src/a/b/mod` as `name::a::b`.
fn modules(path: &str) -> String {
    let mut parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.get(1) == Some(&"src") {
        parts.remove(1);
    }
    if parts.len() > 1 && matches!(parts.last(), Some(&"mod") | Some(&"lib") | Some(&"main")) {
        parts.pop();
    }
    parts.join("::")
}

/// The functions of this program on the way to a panic, innermost first, each with its line
/// where the build knows it: read off a backtrace as the standard library prints it, with the
/// paths left out. Empty where the build has no names to give (a Windows build without its
/// symbol file).
fn calls(backtrace: &str) -> Vec<String> {
    let mut frames: Vec<(String, Option<u32>)> = Vec::new();
    for line in backtrace.lines().map(str::trim) {
        if let Some(path) = line.strip_prefix("at ") {
            // `path:line:column`, or `path:line` on Windows.
            let numbers: Vec<u32> = path.rsplit(':').take(2).map_while(|number| number.parse().ok()).collect();
            if let Some(frame) = frames.last_mut() {
                frame.1 = numbers.last().copied();
            }
        } else if let Some((index, name)) = line.split_once(": ") {
            if !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()) {
                frames.push((name.trim().to_string(), None));
            }
        }
    }
    frames
        .into_iter()
        // This program's own functions, less the one that is only writing this down.
        .filter(|(name, _)| ours(name) && !name.contains("record_panics"))
        .take(MAX_CALLS)
        .map(|(name, line)| {
            // The hash a symbol's name ends with says nothing a reader can use.
            let name = match name.rsplit_once("::h") {
                Some((plain, hash)) if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => plain.to_string(),
                _ => name,
            };
            match line {
                Some(line) => format!("{name}:{line}"),
                None => name,
            }
        })
        .collect()
}

/// Whether a function is this program's: its path, or the type it is implemented for, is in a
/// `lampodesk` crate. Not one of the standard library's that only takes this program's types as
/// arguments, which Windows names with them (`core::ops::function::FnOnce::call_once<lampodesk_…>`).
fn ours(name: &str) -> bool {
    let path = name.strip_prefix('<').unwrap_or(name);
    path.split('<').next().unwrap_or(path).starts_with("lampodesk")
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `secs` since the Unix epoch as `2026-12-07 06:33:11Z`.
fn stamp(secs: u64) -> String {
    let (days, of_day) = (secs / 86_400, secs % 86_400);
    // The civil calendar from a count of days, by Howard Hinnant's method.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}Z", of_day / 3600, (of_day / 60) % 60, of_day % 60)
}

/// Appends `text` to this program's record. Nothing a program does may fail over its record:
/// what cannot be written is dropped.
fn write_record(text: &str) {
    let Some(record) = RECORD.get() else { return };
    write_to(&record.path, &record.file, text.as_bytes());
}

fn write_to(path: &Path, file: &Mutex<Option<CappedLog>>, bytes: &[u8]) {
    // A panic while this was held leaves the file as good as it was.
    let mut file = file.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if file.is_none() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        *file = CappedLog::open(path, MAX_RECORD_BYTES).ok();
    }
    if let Some(log) = file.as_mut() {
        let _ = log.write_all(bytes);
        let _ = log.flush();
    }
}

/// Where a release build's logger writes: the record.
struct IntoRecord;

impl Write for IntoRecord {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(record) = RECORD.get() {
            write_to(&record.path, &record.file, buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A log file that is set aside as `<name>.1`, replacing the one set aside before, when it would
/// grow past its limit.
struct CappedLog {
    path: PathBuf,
    /// `None` after a failure to open a new file; lines are dropped until one can be opened.
    file: Option<File>,
    size: u64,
    limit: u64,
}

impl CappedLog {
    fn open(path: &Path, limit: u64) -> std::io::Result<Self> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        // A log says who connected from where, and a debugging run says more. It is its owner's.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            options.mode(0o600);
            if let Ok(meta) = std::fs::metadata(path) {
                if meta.permissions().mode() & 0o077 != 0 {
                    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        let file = options.open(path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self { path: path.to_path_buf(), file: Some(file), size, limit })
    }

    fn set_aside(&mut self) {
        // Closed first: a file that is open cannot be renamed everywhere.
        self.file = None;
        let mut earlier = self.path.clone().into_os_string();
        earlier.push(".1");
        let _ = std::fs::remove_file(&earlier);
        let renamed = std::fs::rename(&self.path, &earlier).is_ok();
        // If it could not be moved out of the way, starting it over still keeps the limit.
        let mut options = OpenOptions::new();
        options.create(true).write(true);
        if renamed {
            options.append(true);
        } else {
            options.truncate(true);
        }
        self.file = options.open(&self.path).ok();
        self.size = 0;
    }
}

impl Write for CappedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.file.is_none() {
            // It could not be opened earlier. Try again, without setting anything aside: doing
            // that for every line would throw the earlier file away for nothing.
            self.file = OpenOptions::new().create(true).append(true).open(&self.path).ok();
            self.size = self.file.as_ref().and_then(|file| file.metadata().ok()).map_or(0, |meta| meta.len());
        }
        if self.file.is_some() && self.size + buf.len() as u64 > self.limit {
            self.set_aside();
        }
        // A log that cannot be written must not take the program down with it.
        if let Some(file) = self.file.as_mut() {
            if file.write_all(buf).is_ok() {
                self.size += buf.len() as u64;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_counts_transport_warnings_without_logging_each_packet() {
        use log::{Level, Log, Record};
        let logger = ViewerLogger(env_logger::Builder::new().filter_level(log::LevelFilter::Off).build());
        for reason in ["srtp ssrc=123 index=4: duplicated", "authentication failed"] {
            logger.log(&Record::builder()
                .level(Level::Warn)
                .target("rtc::peer_connection::handler")
                .args(format_args!("SrtpHandler.handle_read got error: {reason}"))
                .build());
        }
        logger.log(&Record::builder()
            .level(Level::Warn)
            .target("rtc::peer_connection::handler")
            .args(format_args!("IceHandler.handle_read got error: unrelated"))
            .build());
        assert_eq!(take_srtp_errors(), (1, 1));
        assert_eq!(take_srtp_errors(), (0, 0));
    }

    #[test]
    fn only_a_release_build_that_was_not_asked_for_more_keeps_quiet() {
        assert!(keeps_quiet(true, false));
        assert!(!keeps_quiet(true, true), "LAMPODESK_LOG turns logging on in a release build too");
        assert!(!keeps_quiet(false, false), "a build for developing logs");
        assert!(!keeps_quiet(false, true));
    }

    #[test]
    fn a_place_is_a_module_and_a_line_and_never_a_path() {
        for (file, place_of) in [
            ("crates/host/src/video/mac/mod.rs", "host::video::mac:514"),
            ("crates/host/src/session.rs", "host::session:514"),
            ("crates/agent/src/main.rs", "agent:514"),
            ("crates/core/src/lib.rs", "core:514"),
            // As a build elsewhere writes them, and as Windows does.
            ("/Users/someone/dev/lampodesk/crates/viewer/src/app.rs", "viewer::app:514"),
            ("C:\\Users\\someone\\lampodesk\\crates\\viewer\\src\\input.rs", "viewer::input:514"),
            // Another crate's file, and the standard library's.
            ("/Users/someone/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.40.0/src/runtime/park.rs", "tokio-1.40.0::runtime::park:514"),
            ("/rustc/0ef1bc386/library/core/src/option.rs", "core::option:514"),
            // Anything else: the file's own name and no more of its path.
            ("/somewhere/else/thing.rs", "thing:514"),
            ("thing.rs", "thing:514"),
        ] {
            let place = place(file, 514);
            assert_eq!(place, place_of, "{file}");
            assert!(!place.contains('/') && !place.contains('\\') && !place.contains("someone"), "{place}");
        }
    }

    #[test]
    fn the_way_to_a_panic_is_this_programs_functions_without_their_paths() {
        let backtrace = "   0: std::backtrace_rs::backtrace::libunwind::trace
             at /rustc/0ef1bc386/library/std/src/../../backtrace/src/backtrace/libunwind.rs:117:9
   1: lampodesk_logging::record_panics::{{closure}}
             at ./crates/logging/src/lib.rs:140:23
   2: core::panicking::panic_fmt
             at /rustc/0ef1bc386/library/core/src/panicking.rs:75:14
   3: lampodesk_host::video::mac::Pipeline::step::h0123456789abcdef
             at /Users/someone/dev/lampodesk/crates/host/src/video/mac/mod.rs:514:13
   4: <lampodesk_host::session::Session as core::ops::drop::Drop>::drop
   5: lampodesk_host::video::run::{{closure}}
             at C:\\Users\\someone\\lampodesk\\crates\\host\\src\\video\\mod.rs:210:9
   6: std::sys::backtrace::__rust_begin_short_backtrace
   7: lampodesk_agent::main
             at ./crates/agent/src/main.rs:95:5
";
        let way = calls(backtrace);
        assert_eq!(
            way,
            [
                "lampodesk_host::video::mac::Pipeline::step:514",
                "<lampodesk_host::session::Session as core::ops::drop::Drop>::drop",
                "lampodesk_host::video::run::{{closure}}:210",
                "lampodesk_agent::main:95",
            ]
        );
        assert!(way.iter().all(|call| !call.contains('/') && !call.contains('\\') && !call.contains("someone")));
        // As a Windows build gives it: a line and no column, and the standard library's functions
        // named with this program's types.
        let windows = r"   0: std::panicking::panic_handler
             at /rustc/59807616e/library\std\src\panicking.rs:689
   1: core::panicking::panic_fmt
             at /rustc/59807616e/library\core\src\panicking.rs:80
   2: lampodesk_logging::tests::dies_here
             at .\crates\logging\src\lib.rs:505
   3: lampodesk_logging::tests::on_the_way::closure$0
             at C:\Users\someone\lampodesk\crates\logging\src\lib.rs:510
   4: core::ops::function::FnOnce::call_once<lampodesk_logging::tests::on_the_way::closure_env$0,tuple$<> >
             at /rustc/59807616e/library\core\src\ops\function.rs:250
   5: lampodesk_agent::main
";
        assert_eq!(
            calls(windows),
            ["lampodesk_logging::tests::dies_here:505", "lampodesk_logging::tests::on_the_way::closure$0:510", "lampodesk_agent::main"]
        );
        // A build with no names to give, and one with a great many.
        assert!(calls("   0: <unknown>\n   1: <unknown>\n").is_empty());
        let deep: String = (0..200).map(|n| format!("  {n}: lampodesk_host::again\n")).collect();
        assert_eq!(calls(&deep).len(), MAX_CALLS);
    }

    #[test]
    fn a_death_is_written_with_its_day_its_place_and_its_message_on_one_line() {
        let way = ["lampodesk_host::video::run:210".to_string(), "lampodesk_agent::main:95".to_string()];
        let text = ending("DIED ", "panicked in thread 'video'", Some("host::video:210"), "index out of bounds\nthe len is 3", &way);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].contains(" DIED  ") && lines[0].ends_with("panicked in thread 'video' at host::video:210"), "{}", lines[0]);
        assert!(lines[0].contains(lampodesk_buildinfo::VERSION) && lines[0].contains(std::env::consts::OS));
        assert_eq!(lines[1], "    message: index out of bounds | the len is 3");
        assert_eq!(lines[2], "    calls: lampodesk_host::video::run:210 < lampodesk_agent::main:95");
        // An error the program ended with has no place and no way.
        let text = ending("ENDED", "with an error", None, "the endpoint is in use", &[]);
        assert_eq!(text.lines().count(), 2);
        assert!(text.lines().next().unwrap().contains(" ENDED ") && !text.contains("DIED"), "{text}");
        // However long the message, the record does not grow with it.
        let long = ending("ENDED", "with an error", None, &"x".repeat(100_000), &[]);
        assert!(long.chars().count() < MAX_MESSAGE_CHARS + 200);
    }

    /// Where the test below has a program die, two calls deep, so that there is a way to it.
    #[inline(never)]
    fn dies_here(what: &str) {
        panic!("the test asked for it: {what}");
    }

    #[inline(never)]
    fn on_the_way(what: &str) {
        dies_here(what);
        // Something after the call, so that it is not turned into a jump.
        std::hint::black_box(what);
    }

    /// A program that dies leaves why and where in its record. The program is this test
    /// again, started with a variable set: it sets itself up as a program does and panics.
    #[test]
    fn a_program_that_panics_leaves_why_and_where_in_its_record() {
        const DIE_IN: &str = "LAMPODESK_TEST_DIE_IN";
        if let Some(records) = std::env::var_os(DIE_IN) {
            init_in("dying-program", None, Path::new(&records));
            log::warn!("something did not work");
            log::info!("an ordinary line");
            note("the access password was changed");
            on_the_way("a message\nof two lines");
            unreachable!();
        }
        let records = std::env::temp_dir().join(format!("ldk-dying-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&records);
        let died = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::a_program_that_panics_leaves_why_and_where_in_its_record", "--nocapture"])
            .env(DIE_IN, &records)
            .env_remove(VARIABLE)
            .output()
            .unwrap();
        assert!(!died.status.success(), "the program was to die");
        let record = std::fs::read_to_string(records.join("dying-program.log")).expect("a record was left");
        let _ = std::fs::remove_dir_all(&records);

        let death: Vec<&str> = record.lines().skip_while(|line| !line.contains(" DIED  ")).collect();
        assert!(death[0].contains("dying-program") && death[0].contains("panicked in thread"), "{record}");
        // The place is this file's module and a line, and no path.
        assert!(death[0].contains(" at logging:"), "{record}");
        assert_eq!(death[1], "    message: the test asked for it: a message | of two lines", "{record}");
        assert!(!record.contains(env!("CARGO_MANIFEST_DIR")) && !record.contains(".rs"), "a path is in the record: {record}");
        // The way there, where the build has names to give.
        if let Some(calls) = death.get(2).and_then(|line| line.strip_prefix("    calls: ")) {
            let (here, way) = (calls.find("dies_here").expect(calls), calls.find("on_the_way").expect(calls));
            assert!(here < way, "innermost first: {calls}");
        }
        // What was changed about access is kept in any build.
        assert!(record.contains(" NOTE  dying-program: the access password was changed"), "{record}");
        // A release build keeps what did not work and says nothing else; a build for
        // developing says both on the console, and keeps neither here.
        let quiet = !cfg!(debug_assertions);
        assert_eq!(record.contains("something did not work"), quiet, "{record}");
        assert!(!record.contains("an ordinary line"), "{record}");
        let console = String::from_utf8_lossy(&died.stderr);
        assert_eq!(console.contains("an ordinary line"), !quiet, "{console}");
    }

    #[test]
    fn a_stamp_is_the_day_and_the_time() {
        assert_eq!(stamp(0), "1970-01-01 00:00:00Z");
        assert_eq!(stamp(951_782_400), "2000-02-29 00:00:00Z");
        assert_eq!(stamp(1_796_625_191), "2026-12-07 06:33:11Z");
        assert_eq!(stamp(4_102_444_799), "2099-12-31 23:59:59Z");
    }

    #[test]
    fn the_record_is_written_where_it_is_kept_and_stays_small() {
        let dir = std::env::temp_dir().join(format!("ldk-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("logs").join("program.log");
        let file = Mutex::new(None);
        write_to(&path, &file, b"first\n");
        write_to(&path, &file, b"second\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\nsecond\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600, "its owner's only");
        }
        let line = [b'x'; 1024];
        for _ in 0..3_000 {
            write_to(&path, &file, &line);
        }
        let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let earlier = dir.join("logs").join("program.log.1");
        assert!(size(&path) <= MAX_RECORD_BYTES && size(&earlier) <= MAX_RECORD_BYTES);
        // A place that cannot be written to is not a reason to fail.
        write_to(Path::new("/nonexistent-volume/no/such/dir/x.log"), &Mutex::new(None), b"dropped\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_file_never_grows_past_its_limit() {
        let dir = std::env::temp_dir().join(format!("ldk-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.log");
        let earlier = dir.join("host.log.1");
        let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);

        let line = [b'x'; 100];
        let mut log = CappedLog::open(&path, 1_000).unwrap();
        for _ in 0..10 {
            log.write_all(&line).unwrap();
        }
        assert_eq!((size(&path), earlier.exists()), (1_000, false), "exactly the limit still fits");
        log.write_all(&line).unwrap();
        assert_eq!((size(&path), size(&earlier)), (100, 1_000), "the full file is set aside");

        // Whatever is written, the two files together stay under twice the limit.
        for _ in 0..1_000 {
            log.write_all(&line).unwrap();
            assert!(size(&path) <= 1_000 && size(&earlier) <= 1_000);
        }
        drop(log);

        // A file left by an earlier run counts from the size it already has.
        let before = size(&path);
        let mut log = CappedLog::open(&path, 1_000).unwrap();
        log.write_all(&[b'y'; 1_000]).unwrap();
        assert!(before > 0 && size(&path) == 1_000 && size(&earlier) == before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
