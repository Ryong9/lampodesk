//! lampodesk-viewer: shows and controls a remote lampodesk host.

mod app;
mod cursor;
mod decode;
mod displays;
mod icon;
mod input;
mod input_source;
mod nack;
mod overlay;
mod pipeline;
mod prefs;
mod render;
mod rtp;
mod session;
mod shortcuts;
mod system_keys;
mod words;
mod trust;
#[cfg(windows)]
mod service_signal;
mod video_stats;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use pipeline::{AccessUnit, Shared};

#[derive(Parser)]
#[command(name = "lampodesk-viewer", version = lampodesk_buildinfo::VERSION, about = "lampodesk remote desktop viewer")]
struct Cli {
    /// Configuration file. Defaults to the per-user config directory.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Use the portable software decoder instead of the platform's.
    #[arg(long, global = true)]
    software_decoder: bool,
    /// Save the Nth displayed picture as a PNG, e.g. `--snapshot shot.png:30`.
    #[arg(long, global = true, value_parser = parse_snapshot)]
    snapshot: Option<(PathBuf, u64)>,
    /// Close after displaying this many pictures.
    #[arg(long, global = true)]
    exit_after: Option<u64>,
    /// Test hook: minimise the window once this many pictures have been displayed. A window
    /// that is not showing must not cost memory for the pictures that keep arriving.
    #[arg(long, global = true, hide = true)]
    test_minimize_after: Option<u64>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print the public signing key for enrolling this viewer with a signaling administrator.
    DevicePublicKey,
    /// Show this viewer’s device code for comparison with the host consent prompt.
    DeviceCode,
    /// Connect to a host by its ID.
    Connect {
        /// The host's ID, e.g. 123-456-789.
        id: String,
        /// Test hook: send this file to the host once the picture is up.
        #[arg(long, hide = true)]
        test_send_file: Option<PathBuf>,
        /// Test hook: ask the host for a file chosen at its screen once the picture is up.
        #[arg(long, hide = true)]
        test_pick: bool,
        /// Test hook: move the remote pointer to X,Y (each 0..1) once the picture is up.
        #[arg(long, hide = true, value_parser = parse_point)]
        test_pointer: Option<(f32, f32)>,
        /// Test hook: once the picture is up, show these remote displays one after another,
        /// e.g. `2,all,1`, each when the one before is on screen. `all` is every display in
        /// one picture.
        #[arg(long, hide = true, value_delimiter = ',', value_parser = parse_display)]
        test_displays: Vec<u32>,
        /// Watch only: do not send mouse or keyboard input.
        #[arg(long)]
        view_only: bool,
        /// Trust the verified host after this connection succeeds.
        #[arg(long)]
        trust_pc: bool,
    },
    /// Play a raw .h264 file in a loop. Exercises the decoder and renderer without a network.
    Play {
        file: PathBuf,
        #[arg(long, default_value_t = 60)]
        fps: u32,
    },
    /// Decode a raw .h264 file as fast as possible, without a window, and report timings.
    Bench { file: PathBuf },
}

fn parse_point(value: &str) -> Result<(f32, f32), String> {
    let (x, y) = value.split_once(',').ok_or("expected X,Y")?;
    let parse = |v: &str| v.trim().parse::<f32>().map_err(|e| e.to_string());
    Ok((parse(x)?, parse(y)?))
}

/// A remote display by its number, or `all` for every display in one picture.
fn parse_display(value: &str) -> Result<u32, String> {
    match value.trim() {
        "all" => Ok(displays::ALL),
        number => number.parse::<u32>().map_err(|e| e.to_string()),
    }
}

fn parse_snapshot(value: &str) -> Result<(PathBuf, u64), String> {
    match value.rsplit_once(':') {
        Some((path, n)) if !path.is_empty() && n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty() => {
            Ok((PathBuf::from(path), n.parse().map_err(|e| format!("{e}"))?))
        }
        _ => Ok((PathBuf::from(value), 30)),
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    lampodesk_buildinfo::mark_executable();
    // Before a window makes this program an application in the system's eyes: a bare
    // executable's own icon is what the Dock draws on its minimized window.
    #[cfg(target_os = "macos")]
    lampodesk_icon::macos::mark_executable(&lampodesk_icon::Look::viewer(lampodesk_icon::Link::Connected));
    lampodesk_core::logging::init("lampodesk-viewer", None);
    // A viewer showing a 4K screen uses well under a gigabyte.
    lampodesk_guard::watch("lampodesk-viewer", 3072);
    match cli.command {
        Command::DevicePublicKey | Command::DeviceCode => {
            let profile = cli.config.unwrap_or_else(lampodesk_core::config::Config::default_path);
            let key = lampodesk_core::device::public_key(&profile)?;
            if matches!(cli.command, Command::DeviceCode) {
                println!("{}", lampodesk_trust::device_code(&key)?);
            } else {
                println!("{key}");
            }
            Ok(())
        }
        Command::Connect { id, view_only, trust_pc, test_pointer, test_displays, test_send_file, test_pick } => {
            let use_service = cli.config.is_none() && lampodesk_control::service_installed();
            let config_path = cli.config.unwrap_or_else(lampodesk_core::config::Config::default_path);
            lampodesk_core::logging::ended(connect(
                config_path,
                use_service,
                id,
                view_only,
                trust_pc,
                test_pointer,
                test_displays,
                test_send_file,
                test_pick,
                cli.software_decoder,
                cli.snapshot,
                cli.exit_after,
                cli.test_minimize_after,
            ))
        }
        Command::Play { file, fps } => {
            play(file, fps, cli.software_decoder, cli.snapshot, cli.exit_after, cli.test_minimize_after)
        }
        Command::Bench { file } => bench(file, cli.software_decoder),
    }
}

/// Closes the window if the thread holding it dies by panicking. Such a thread says nothing on
/// its way out, and the window would stay as it was: a picture that no longer moves, with the
/// keyboard and mouse still going to the host.
struct QuitIfPanicking(winit::event_loop::EventLoopProxy<app::UiEvent>, &'static str);

impl Drop for QuitIfPanicking {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = self.0.send_event(app::UiEvent::Quit(format!("the {} stopped unexpectedly", self.1)));
        }
    }
}

/// The host's access password: from the LAMPODESK_PASSWORD environment variable (for scripts),
/// otherwise typed at a prompt that does not echo. There is deliberately no command-line option;
/// arguments show up in shell history and in the process list.
fn read_password() -> Result<String> {
    use std::io::IsTerminal;
    if let Ok(password) = std::env::var("LAMPODESK_PASSWORD") {
        // Taken out of the environment at once: it has no business in what any program started
        // from here on would inherit, or in a listing of this process.
        // SAFETY: no other thread exists yet; this runs before any is started.
        unsafe { std::env::remove_var("LAMPODESK_PASSWORD") };
        anyhow::ensure!(!password.is_empty(), "a password is required");
        return Ok(password);
    }
    let line = if std::io::stdin().is_terminal() {
        rpassword::prompt_password("Password: ").context("reading the password")?
    } else {
        // Piped input: there is no terminal to silence.
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).context("reading the password")?;
        line
    };
    let password = line.trim().to_string();
    anyhow::ensure!(!password.is_empty(), "a password is required");
    Ok(password)
}

fn connect(
    config_path: PathBuf,
    use_service: bool,
    id: String,
    view_only: bool,
    trust_pc: bool,
    test_pointer: Option<(f32, f32)>,
    test_displays: Vec<u32>,
    test_send_file: Option<PathBuf>,
    test_pick: bool,
    force_software: bool,
    snapshot: Option<(PathBuf, u64)>,
    exit_after: Option<u64>,
    test_minimize_after: Option<u64>,
) -> Result<()> {
    let config = lampodesk_core::config::Config::load(&config_path)?;
    let prefs_path = prefs::path(&config_path);
    let device_id = lampodesk_core::config::normalize_device_id(&id);
    anyhow::ensure!(!device_id.is_empty(), "the host ID is empty");
    if config.signal_url_is_unprotected() {
        log::warn!("{} is not encrypted; use wss:// for a server on another machine", config.signal_url);
    }
    let password = read_password()?;

    let shared = Shared::new();
    let event_loop = app::event_loop()?;
    let (units_tx, units_rx) = pipeline::unit_queue();
    let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel::<app::Outgoing>();

    let waker = app::frame_waker(event_loop.create_proxy(), shared.clone());
    let decoder_shared = shared.clone();
    let decoder_quit = event_loop.create_proxy();
    std::thread::Builder::new().name("decode".into()).spawn(move || {
        let _guard = QuitIfPanicking(decoder_quit.clone(), "decoder");
        if let Err(e) = pipeline::run_decoder(units_rx, decoder_shared, force_software, waker) {
            let _ = decoder_quit.send_event(app::UiEvent::Quit(format!("decoder failed: {e:#}")));
        }
    })?;

    let session_shared = shared.clone();
    let ui = event_loop.create_proxy();
    let network = std::thread::Builder::new().name("network".into()).spawn(move || -> Result<String> {
        let _guard = QuitIfPanicking(ui.clone(), "network session");
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let quit = ui.clone();
        let params = session::Params { config, device_id, password, view_only, trust_pc, use_service };
        let result = runtime.block_on(session::run(params, session_shared, ui, units_tx, input_rx));
        // Whatever the reason, the session is over: close the window.
        let _ = quit.send_event(app::UiEvent::Quit(String::new()));
        result
    })?;

    let options = app::Options {
        title: lampodesk_core::config::format_device_id(&lampodesk_core::config::normalize_device_id(&id)),
        input: Some(input_tx),
        view_only,
        test_pointer,
        test_displays,
        test_send_file,
        test_pick,
        snapshot,
        exit_after,
        test_minimize_after,
        prefs_path: Some(prefs_path),
    };
    let ui_exit = app::run(event_loop, options, shared)?;

    // Closing the window drops the input channel, which ends the session.
    let session_result = network.join().map_err(|_| anyhow::anyhow!("the network thread panicked"))?;
    if let Some(reason) = ui_exit.filter(|r| !r.is_empty()) {
        anyhow::bail!(reason);
    }
    let reason = session_result?;
    log::info!("session ended: {reason}");
    Ok(())
}

fn bench(file: PathBuf, force_software: bool) -> Result<()> {
    let data = std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
    let units = split_access_units(&data);
    let mut decoder = decode::create_decoder(force_software)?;
    let mut out = Vec::new();
    let (mut frames, mut size) = (0u64, (0, 0));
    let mut times_us: Vec<u64> = Vec::with_capacity(units.len());
    let started = Instant::now();
    for (index, unit) in units.iter().enumerate() {
        let t = Instant::now();
        decoder.decode(unit, index as u64 + 1, &mut out)?;
        times_us.push(t.elapsed().as_micros() as u64);
        for frame in out.drain(..) {
            frames += 1;
            size = (frame.width, frame.height);
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    times_us.sort_unstable();
    let pct = |p: f64| times_us.get(((times_us.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(0) as f64 / 1000.0;
    println!(
        "{}: {} access units → {frames} pictures of {}x{} in {elapsed:.2}s ({:.0} fps)",
        decoder.name(),
        units.len(),
        size.0,
        size.1,
        frames as f64 / elapsed
    );
    println!("decode time per access unit: median {:.2} ms, p95 {:.2} ms, max {:.2} ms", pct(0.5), pct(0.95), pct(1.0));
    Ok(())
}

/// Splits an Annex B stream into access units at access unit delimiters, falling back to "every
/// slice starts a picture" for streams without them.
fn split_access_units(data: &[u8]) -> Vec<Vec<u8>> {
    use lampodesk_core::h264::{nal_units, NAL_AUD, NAL_IDR, NAL_SLICE};
    let has_aud = nal_units(data).any(|n| n.kind() == NAL_AUD);
    let mut starts = Vec::new();
    let mut unit_has_slice = false;
    let mut unit_start = 0usize;
    for nal in nal_units(data) {
        let kind = nal.kind();
        let boundary = if has_aud { kind == NAL_AUD } else { unit_has_slice };
        if boundary && nal.start > unit_start {
            starts.push(unit_start);
            unit_start = nal.start;
            unit_has_slice = false;
        }
        if kind == NAL_SLICE || kind == NAL_IDR {
            unit_has_slice = true;
        }
    }
    starts.push(unit_start);
    starts.push(data.len());
    starts.windows(2).filter(|w| w[1] > w[0]).map(|w| data[w[0]..w[1]].to_vec()).collect()
}

fn play(
    file: PathBuf,
    fps: u32,
    force_software: bool,
    snapshot: Option<(PathBuf, u64)>,
    exit_after: Option<u64>,
    test_minimize_after: Option<u64>,
) -> Result<()> {
    let data = std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
    let units = split_access_units(&data);
    anyhow::ensure!(!units.is_empty(), "{} contains no H.264 access units", file.display());
    log::info!("{}: {} access units", file.display(), units.len());

    let shared = Shared::new();
    let event_loop = app::event_loop()?;
    let (tx, rx) = pipeline::unit_queue();

    let waker = app::frame_waker(event_loop.create_proxy(), shared.clone());
    let decoder_shared = shared.clone();
    let quit = event_loop.create_proxy();
    std::thread::Builder::new().name("decode".into()).spawn(move || {
        if let Err(e) = pipeline::run_decoder(rx, decoder_shared, force_software, waker) {
            let _ = quit.send_event(app::UiEvent::Quit(format!("decoder failed: {e:#}")));
        }
    })?;

    std::thread::Builder::new().name("file-source".into()).spawn(move || {
        let interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
        let mut next = Instant::now();
        // The file is a single GOP starting with a keyframe, so looping it is a valid stream.
        for unit in units.iter().cycle() {
            if tx.send(AccessUnit { data: unit.clone(), received: Instant::now(), timing: None }).is_err() {
                break;
            }
            // After a stall, carry on from now: sending everything that was missed at once
            // would not be the stream it stands in for.
            next = (next + interval).max(Instant::now());
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
    })?;

    if test_minimize_after.is_some() {
        let watched = std::sync::Arc::downgrade(&shared);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(2));
            let Some(shared) = watched.upgrade() else { break };
            let sample = shared.video_stats.lock().unwrap().snapshot();
            eprintln!("{sample}");
        });
    }

    let title = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // A file plays as a session that is showing the other machine.
    let _ = event_loop.create_proxy().send_event(app::UiEvent::Status(title.clone(), lampodesk_icon::Link::Connected));
    let options = app::Options {
        title,
        input: None,
        view_only: true,
        test_pointer: None,
        test_displays: Vec::new(),
        test_send_file: None,
        test_pick: false,
        snapshot,
        exit_after,
        test_minimize_after,
        // Playing a file back belongs to no configuration.
        prefs_path: None,
    };
    if let Some(reason) = app::run(event_loop, options, shared.clone())? {
        anyhow::bail!(reason);
    }
    if test_minimize_after.is_some() {
        eprintln!("{}", shared.video_stats.lock().unwrap().snapshot());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_units_split_at_delimiters() {
        let mut stream = Vec::new();
        for slice in [0x65u8, 0x41, 0x41] {
            stream.extend_from_slice(&[0, 0, 0, 1, 0x09, 0x10]);
            stream.extend_from_slice(&[0, 0, 0, 1, slice, 0xaa, 0xbb]);
        }
        let units = split_access_units(&stream);
        assert_eq!(units.len(), 3);
        assert!(units.iter().all(|u| u.len() == 13));
        assert_eq!(units.concat(), stream);
    }

    #[test]
    fn access_units_split_without_delimiters() {
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 1, 2]); // SPS
        stream.extend_from_slice(&[0, 0, 0, 1, 0x68, 3]); // PPS
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 4, 5]); // IDR
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 6]); // P
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 7]); // P
        let units = split_access_units(&stream);
        assert_eq!(units.len(), 3);
        assert_eq!(units.concat(), stream);
        assert!(split_access_units(&[]).is_empty());
    }

    #[test]
    fn snapshot_argument_forms() {
        assert_eq!(parse_snapshot("a.png:5").unwrap(), (PathBuf::from("a.png"), 5));
        assert_eq!(parse_snapshot("a.png").unwrap(), (PathBuf::from("a.png"), 30));
        // A Windows drive letter is not a frame number.
        assert_eq!(parse_snapshot("C:\\x\\a.png").unwrap(), (PathBuf::from("C:\\x\\a.png"), 30));
        assert_eq!(parse_snapshot("C:\\x\\a.png:7").unwrap(), (PathBuf::from("C:\\x\\a.png"), 7));
    }
}
