//! lampodesk: the controller.
//!
//! The window a person uses to see what the agent is doing, switch sharing on and off, change
//! its settings and password, and connect to another machine. It talks to the agent over the
//! local control channel and starts the viewer for each connection; it never opens the
//! configuration itself.

// A release build on Windows is a windowed program: no console window behind it.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod autostart;
mod connection;
mod launch;
mod link;
mod model;
mod notify;
mod tray;
mod ui;

use eframe::egui;

/// The app's icon, with the room around it that macOS gives every app's and Windows gives none.
fn app_icon(size: u32) -> Vec<u8> {
    let share = if cfg!(target_os = "macos") { lampodesk_icon::MACOS_SHARE } else { 1.0 };
    lampodesk_icon::rgba_in(&lampodesk_icon::Look::APP, size, share)
}

fn main() -> eframe::Result {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    // `--start-agent` (what Windows runs at login, see `autostart`) starts the agent out of sight
    // and ends without opening a window.
    if std::env::args().skip(1).any(|arg| arg == autostart::START_AGENT) {
        if let Err(e) = launch::start_agent() {
            log::error!("{e:#}");
            std::process::exit(1);
        }
        return Ok(());
    }
    // `--endpoint PATH` points the controller at an agent somewhere other than the default place.
    // `--agent-config PATH`, for tests, has the agent this window starts use that configuration
    // and that endpoint; without it the agent beside this program is started as it is.
    let mut args = std::env::args().skip(1);
    let mut endpoint = lampodesk_control::default_endpoint();
    // Finder starts the controller directly. A bundle using a separate agent profile
    // can supply its socket in Info.plist's LSEnvironment without a launcher script.
    #[cfg(target_os = "macos")]
    if let Some(path) = std::env::var_os("LAMPODESK_CONTROLLER_ENDPOINT").filter(|p| !p.is_empty()) {
        endpoint = path.into();
    }
    let mut agent_config = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--endpoint" => {
                if let Some(path) = args.next() {
                    endpoint = path.into();
                }
            }
            "--agent-config" => agent_config = args.next(),
            _ => {}
        }
    }
    if let Some(config) = agent_config {
        launch::set_agent_args(vec!["--config".into(), config.into(), "--endpoint".into(), endpoint.clone().into_os_string()]);
    }
    autostart::refresh();
    // The controller is a window and an icon; it stays up for weeks.
    lampodesk_guard::watch("lampodesk", 1536);
    notify::prepare();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("lampodesk")
            // The window's and the taskbar's on Windows, the Dock's on macOS.
            .with_icon(std::sync::Arc::new(egui::IconData { rgba: app_icon(256), width: 256, height: 256 }))
            .with_inner_size([980.0, 700.0])
            .with_min_inner_size([760.0, 540.0]),
        ..Default::default()
    };
    eframe::run_native(
        "lampodesk",
        options,
        Box::new(move |cc| {
            let lang = ui::install_fonts(&cc.egui_ctx);
            ui::apply_style(&cc.egui_ctx);
            let ctx = cc.egui_ctx.clone();
            let link = link::Link::start(endpoint, move || ctx.request_repaint());
            let mut controller = ui::Controller::new(link, lang);
            controller.install_tray(&cc.egui_ctx);
            Ok(Box::new(controller))
        }),
    )
}
