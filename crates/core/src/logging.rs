use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The size a log file may reach before it is set aside and a new one started. One earlier file
/// is kept, so the two together stay under twice this. Without a limit the file only ever grew,
/// and what goes into it can be driven from outside: every connection attempt writes a line.
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

/// The library logs every send attempt on an unroutable interface (virtual adapters such as WSL or
/// VPN tunnels are normal on developer machines) at error level; that module is silenced.
///
/// It also warns once for every packet a transport handler rejects. A duplicate is the usual
/// reason, and after an interruption retransmissions arrive on top of packets that were only
/// delayed, which is hundreds of lines for nothing; those warnings are left to `debug`.
const DEFAULT_FILTER: &str = concat!(
    "info,rtc=warn,rtc::peer_connection::handler=error,rtc_ice=error,rtc_interceptor=error,webrtc=warn,",
    "webrtc::peer_connection::driver=off,wgpu_hal=error,wgpu_core=warn,naga=warn"
);

/// Initialises logging. With `file` set, log lines go there (the host has no console when it runs
/// in the background); otherwise they go to stderr. `LAMPODESK_LOG` overrides the level filter.
pub fn init(file: Option<&Path>) {
    let env = env_logger::Env::default().filter_or("LAMPODESK_LOG", DEFAULT_FILTER);
    let mut builder = env_logger::Builder::from_env(env);
    // At its most talkative the WebSocket library prints each request with its headers, and an
    // enrolled app's headers carry its key. Whatever level was asked for, that part of the
    // library only warns. (A level given for a module is that module's level, not a ceiling:
    // "debug" here would turn its debug lines on for everybody.)
    builder.filter_module("tungstenite::handshake", log::LevelFilter::Warn);
    builder.format(|buf, record| {
        let now = crate::clock::now_us();
        let (secs, micros) = (now / 1_000_000, now % 1_000_000);
        let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
        writeln!(
            buf,
            "{h:02}:{m:02}:{s:02}.{:03}Z {:5} {}: {}",
            micros / 1000,
            record.level(),
            record.target(),
            record.args()
        )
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
    let _ = builder.try_init();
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
