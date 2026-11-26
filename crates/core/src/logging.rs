use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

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
        match OpenOptions::new().create(true).append(true).open(path) {
            Ok(f) => {
                builder.target(env_logger::Target::Pipe(Box::new(f)));
            }
            Err(e) => eprintln!("cannot open log file {}: {e}", path.display()),
        }
    }
    let _ = builder.try_init();
}
