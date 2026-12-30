//! lampodesk-host: shares this machine's screen with authenticated viewers.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use lampodesk_core::config::{format_device_id, Config, MIN_PASSWORD_LEN};
use lampodesk_host::video::{self, VideoControl, VideoEvent, VideoSettings};
// Only the Windows-only `test-input` command injects input from here.
#[cfg(windows)]
use lampodesk_host::input;
use lampodesk_host::{Host, HostOptions};

#[derive(Parser)]
#[command(name = "lampodesk-host", version = lampodesk_buildinfo::VERSION, about = "lampodesk remote desktop host")]
struct Cli {
    /// Configuration file. Defaults to the per-user config directory.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Write the log to this file instead of the console.
    #[arg(long, global = true)]
    log_file: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Share this machine (the default when no command is given).
    Run {
        /// Which display to share; 0 is the primary display.
        #[arg(long, default_value_t = 0)]
        display: usize,
    },
    /// Print this host's ID and access password.
    Info,
    /// Replace the access password with a new random one, or with the one given.
    SetPassword { password: Option<String> },
    /// Move the pointer to a normalised position on a display through the injection path, report
    /// where it actually landed, then put it back. Checks the coordinate mapping.
    #[command(hide = true)]
    TestInput {
        x: f32,
        y: f32,
        #[arg(long, default_value_t = 0)]
        display: usize,
    },
    /// Capture and encode the screen into a raw .h264 file, without any networking. For testing
    /// the capture pipeline and measuring encoder latency.
    Dump {
        /// Output file (Annex B H.264).
        #[arg(long)]
        out: PathBuf,
        /// Stop after this many seconds.
        #[arg(long, default_value_t = 5.0)]
        seconds: f64,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 8000)]
        bitrate_kbps: u32,
        #[arg(long, default_value_t = 0)]
        display: usize,
        /// Every display in one picture, where this platform's capture can do that.
        #[arg(long)]
        all_displays: bool,
        /// Encode every frame interval even if the screen did not change.
        #[arg(long)]
        constant_rate: bool,
    },
}

fn main() -> Result<()> {
    lampodesk_buildinfo::mark_executable();
    // The host's file dialog, in a process of its own: before anything else, logging included.
    if std::env::args_os().nth(1).is_some_and(|first| first == lampodesk_host::pick::HELPER) {
        std::process::exit(lampodesk_host::pick::helper_main());
    }
    let cli = Cli::parse();
    lampodesk_core::logging::init("lampodesk-host", cli.log_file.as_deref());
    lampodesk_host::init_process();
    let config_path = cli.config.clone().unwrap_or_else(Config::default_path);

    match cli.command.unwrap_or(Command::Run { display: 0 }) {
        Command::Run { display } => {
            anyhow::ensure!(!cfg!(all(windows, not(debug_assertions))),
                "open lampodesk and install the Windows service to share this PC");
            lampodesk_guard::watch("lampodesk-host", 3072);
            lampodesk_core::logging::ended(run(config_path, display))
        }
        Command::Info => {
            let config = load_config(&config_path)?;
            print_identity(&config, true);
            Ok(())
        }
        Command::SetPassword { password } => {
            // Not `load_config`: this is the way out when the stored password is too short.
            let mut config = Config::load(&config_path)?;
            config.ensure_host_identity();
            config.host.password = match password {
                Some(p) if p.trim().chars().count() >= MIN_PASSWORD_LEN => p.trim().to_string(),
                Some(_) => anyhow::bail!("the password must be at least {MIN_PASSWORD_LEN} characters"),
                None => lampodesk_core::config::random_password(),
            };
            config.save(&config_path)?;
            print_identity(&config, true);
            Ok(())
        }
        Command::TestInput { x, y, display } => test_input(x, y, display),
        Command::Dump { out, seconds, fps, bitrate_kbps, display, all_displays, constant_rate } => {
            dump(out, seconds, VideoSettings { fps, display, all: all_displays, constant_rate }, bitrate_kbps)
        }
    }
}

/// Loads the configuration, creating this host's identity on first use.
fn load_config(path: &std::path::Path) -> Result<Config> {
    let mut config = Config::load(path)?;
    config.check_host_password()?;
    if config.ensure_host_identity() {
        config.save(path)?;
        log::info!("created a new host identity in {}", path.display());
    }
    Ok(config)
}

/// The password is only shown on request (`info`, `set-password`). Sharing prints the ID alone,
/// because that output routinely ends up in log files and other tools' transcripts.
fn print_identity(config: &Config, show_password: bool) {
    println!("ID:       {}", format_device_id(&config.host.device_id));
    if show_password {
        println!("Password: {}", config.host.password);
    }
    println!("Server:   {}", config.signal_url);
    if !show_password {
        println!("Run `lampodesk-host info` to see the access password.");
    }
}

fn run(config_path: PathBuf, display: usize) -> Result<()> {
    let mut config = load_config(&config_path)?;
    print_identity(&config, false);
    if config.signal_url_is_unprotected() {
        log::warn!(
            "{} is not encrypted: this host's signaling token is sent in the clear. Use wss:// for a server on another machine.",
            config.signal_url
        );
    }
    if config.host.require_consent {
        // Refusing is the safe reading of a setting this program cannot honour.
        log::warn!(
            "unknown devices need consent, and lampodesk-host has nobody to ask: unknown viewers \
             will be refused. Run the agent and its controller instead, or switch the setting off."
        );
    }
    // Found out now, and not when the first viewer has already proved the password and waits.
    lampodesk_host::permissions::require_screen_recording()?;
    if config.host.allow_input {
        if let Err(help) = lampodesk_host::permissions::check_accessibility() {
            log::warn!("viewers will see the screen and not be able to use it: {help}");
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().context("starting the runtime")?;
    runtime.block_on(async move {
        loop {
            // Everything worth knowing is already in the log; the events are for the agent.
            // But for the two that change what this machine is known by.
            let news = std::sync::Arc::new(std::sync::Mutex::new((None::<String>, false)));
            let heard = news.clone();
            let mut host = Host::start(config.clone(), HostOptions { display, ..Default::default() }, move |event| match event {
                lampodesk_host::HostEvent::IdAssigned(id) => heard.lock().unwrap().0 = Some(id),
                lampodesk_host::HostEvent::Registered => heard.lock().unwrap().1 = true,
                _ => {}
            });
            let mut noted = false;
            let result = loop {
                tokio::select! {
                    result = host.finished() => break result,
                    // The server took the id: noted once.
                    () = registered(&news), if !noted => {
                        noted = true;
                        if config.note_registered() {
                            save_identity(&config, &config_path);
                        }
                    }
                    // Returning drops the host, and with it every session: what a viewer was
                    // holding down on this machine is let go of.
                    _ = lampodesk_core::shutdown::requested() => {
                        log::info!("stopping");
                        return Ok(());
                    }
                }
            };
            // The server gave this machine another id: written down, said, and started again.
            let given = news.lock().unwrap().0.take();
            let Some(given) = given else { return result };
            drop(host);
            let Some(known) = config.take_assigned_id(&given) else {
                return result;
            };
            save_identity(&config, &config_path);
            if known {
                log::warn!("this machine's id changed: whoever connects to it needs the new one");
            }
            print_identity(&config, false);
        }
    })
}

/// Waits until the host has said that the signaling server took its id.
async fn registered(news: &std::sync::Mutex<(Option<String>, bool)>) {
    loop {
        if news.lock().unwrap().1 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// Writes down what the signaling server has made of this machine's id. A file that cannot be
/// written is said and lived with: the server is asked the same again next time.
fn save_identity(config: &Config, path: &std::path::Path) {
    if let Err(e) = config.save(path) {
        log::warn!("could not write {}: {e:#}", path.display());
    }
}

fn test_input(x: f32, y: f32, display: usize) -> Result<()> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

        let rect = video::display_rect(display)?;
        let expected = (
            rect.left + (x.clamp(0.0, 1.0) as f64 * (rect.width - 1) as f64).round() as i32,
            rect.top + (y.clamp(0.0, 1.0) as f64 * (rect.height - 1) as f64).round() as i32,
        );
        let mut before = POINT::default();
        unsafe { GetCursorPos(&mut before) }.context("GetCursorPos")?;

        let mut injector = input::create()?;
        injector.mouse_move(rect, x, y);
        // Injected input is queued; give the system a moment to apply it.
        std::thread::sleep(Duration::from_millis(60));
        let mut after = POINT::default();
        unsafe { GetCursorPos(&mut after) }.context("GetCursorPos")?;
        unsafe { SetCursorPos(before.x, before.y) }.context("SetCursorPos")?;

        println!(
            "display {display}: {rect:?}\nexpected ({}, {}), pointer landed at ({}, {})",
            expected.0, expected.1, after.x, after.y
        );
        anyhow::ensure!(
            (after.x - expected.0).abs() <= 1 && (after.y - expected.1).abs() <= 1,
            "the pointer did not land where it was sent"
        );
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (x, y, display);
        anyhow::bail!("not implemented for this platform yet")
    }
}

fn dump(out: PathBuf, seconds: f64, settings: VideoSettings, bitrate_kbps: u32) -> Result<()> {
    lampodesk_host::permissions::require_screen_recording()?;
    let mut file = std::fs::File::create(&out).with_context(|| format!("creating {}", out.display()))?;
    let control = VideoControl::new(Arc::new(AtomicU64::new(bitrate_kbps as u64 * 1000)));
    let stopper = control.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs_f64(seconds));
        stopper.stop();
    });

    let started = Instant::now();
    let (mut frames, mut keyframes, mut bytes, mut cursors) = (0u64, 0u64, 0u64, 0u64);
    let mut latencies_us: Vec<u64> = Vec::new();
    let mut write_error = None;
    video::run(settings, control, |event| match event {
        VideoEvent::Config { width, height, fps, encoder } => {
            println!("stream: {width}x{height} @ {fps} fps, encoder: {encoder}");
        }
        VideoEvent::Frame(frame) => {
            frames += 1;
            keyframes += frame.keyframe as u64;
            bytes += frame.data.len() as u64;
            latencies_us.push(lampodesk_core::clock::now_us().saturating_sub(frame.capture_us));
            if let Err(e) = file.write_all(&frame.data) {
                write_error.get_or_insert(e);
            }
        }
        VideoEvent::Cursor(_) => cursors += 1,
        VideoEvent::DisplayChanged { .. } => {}
    })?;
    if let Some(e) = write_error {
        return Err(e).context("writing the dump file");
    }

    let elapsed = started.elapsed().as_secs_f64();
    latencies_us.sort_unstable();
    let pct = |p: f64| latencies_us.get(((latencies_us.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(0);
    println!(
        "{frames} frames ({keyframes} key) in {elapsed:.2}s = {:.1} fps, {:.0} kbit/s, {cursors} cursor updates",
        frames as f64 / elapsed,
        bytes as f64 * 8.0 / elapsed / 1000.0
    );
    println!(
        "capture→encoded latency: median {:.1} ms, p95 {:.1} ms, max {:.1} ms",
        pct(0.5) as f64 / 1000.0,
        pct(0.95) as f64 / 1000.0,
        pct(1.0) as f64 / 1000.0
    );
    Ok(())
}
