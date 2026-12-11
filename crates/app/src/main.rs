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
mod once;
mod tray;
mod trust_dialog;
mod ui;

use eframe::egui;

/// The app's icon, with the room around it that macOS gives every app's and Windows gives none.
fn app_icon(size: u32) -> Vec<u8> {
    let share = if cfg!(target_os = "macos") { lampodesk_icon::MACOS_SHARE } else { 1.0 };
    lampodesk_icon::rgba_in(&lampodesk_icon::Look::APP, size, share)
}

/// Gives the window the title bar other macOS applications have, its buttons clear of the
/// corner. See `lampodesk_icon::macos::roomy_title_bar`.
#[cfg(target_os = "macos")]
fn roomy_title_bar(cc: &eframe::CreationContext<'_>) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = cc.window_handle() else { return };
    if let RawWindowHandle::AppKit(handle) = handle.as_raw() {
        // SAFETY: the handle is the window's own view, alive while the app is being set up,
        // and the app is set up on the main thread.
        unsafe { lampodesk_icon::macos::roomy_title_bar(handle.ns_view.as_ptr()) };
    }
}

fn main() -> eframe::Result {
    let args: Vec<_> = std::env::args().skip(1).collect();
    // Said and done before a window is thought of, as the other programs say theirs.
    if args.first().is_some_and(|a| a == "--version" || a == "-V") {
        println!("lampodesk {}", lampodesk_buildinfo::VERSION);
        return Ok(());
    }
    lampodesk_buildinfo::mark_executable();
    if args.first().is_some_and(|a| a == "--review-host") {
        std::process::exit(trust_dialog::review(&args[1..]));
    }
    #[cfg(windows)]
    if let [flag, payload] = args.as_slice() {
        if flag == "--save-reviewed-pc" {
            let result = serde_json::from_str(payload).map_err(anyhow::Error::from).and_then(launch::edit_pc);
            std::process::exit(if result.is_ok() { 0 } else { 1 });
        }
        if flag == "--apply-pc-trust" {
            if !lampodesk_control::elevated() { std::process::exit(1); }
            // Fixed, machine-owned destination. No caller-supplied filesystem path or executable.
            let result = serde_json::from_str(payload).map_err(anyhow::Error::from)
                .and_then(|change| lampodesk_trust::pc::apply(&lampodesk_trust::pc::default_profile(), change));
            std::process::exit(if result.is_ok() { 0 } else { 1 });
        }
    }
    // Before anything makes this program an application in the system's eyes: a bare
    // executable's own icon is what the Dock draws on its minimized window.
    #[cfg(target_os = "macos")]
    lampodesk_icon::macos::mark_executable(&lampodesk_icon::Look::APP);
    lampodesk_logging::init("lampodesk", None);

    // `--start-agent` (what Windows runs at login, see `autostart`) starts the agent out of sight
    // and ends without opening a window. With normal rights: nobody is there to answer Windows'
    // prompt for more, and with the switch on the controller asks for them when it is opened.
    // Windows release builds ignore obsolete login entries. A test profile must never fall
    // through to the real service when launched with the wrong build.
    if launch::SERVICE_ONLY {
        if args.iter().any(|arg| arg == autostart::START_AGENT) {
            return Ok(());
        }
        if args.iter().any(|arg| matches!(arg.as_str(), launch::USER_MODE | "--agent-config" | "--endpoint")) {
            log::error!("user-mode and custom agent options require a Windows debug build");
            std::process::exit(2);
        }
    }
    let user_mode = std::env::args().skip(1).any(|arg| arg == launch::USER_MODE || arg == "--agent-config");
    launch::set_user_mode(user_mode);
    if std::env::args().skip(1).any(|arg| arg == autostart::START_AGENT) {
        // The service's agent starts with Windows; one of this user's would be a second. A
        // login entry made before the service, without `--user-mode`, starts nothing either.
        if lampodesk_control::service_installed() || !launch::user_mode() {
            return Ok(());
        }
        if let Err(e) = launch::start_agent(launch::Rights::Normal) {
            log::error!("{e:#}");
            std::process::exit(1);
        }
        return Ok(());
    }
    // `--endpoint PATH` points the controller at an agent somewhere other than the default place.
    // The agents it starts are given that place too, so that it starts the one it talks to.
    // `--agent-config PATH`, for tests, has the agents this window starts use that configuration,
    // and the endpoint this window uses; without either the agent beside this program is started
    // as it is.
    let mut args = std::env::args().skip(1);
    // Where to look for the agent when no `--endpoint` says otherwise: the service's while it
    // is installed, this user's default place otherwise.
    #[allow(unused_mut)]
    let mut fallback = link::Endpoint::Auto { user: lampodesk_control::default_endpoint() };
    // Finder starts the controller directly. A bundle using a separate agent profile
    // can supply its socket in Info.plist's LSEnvironment without a launcher script.
    #[cfg(target_os = "macos")]
    if let Some(path) = std::env::var_os("LAMPODESK_CONTROLLER_ENDPOINT").filter(|p| !p.is_empty()) {
        fallback = link::Endpoint::Fixed(path.into());
    }
    let mut place = launch::AgentPlace::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--endpoint" => place.endpoint = args.next().map(Into::into),
            "--agent-config" => place.config = args.next().map(Into::into),
            _ => {}
        }
    }
    // One controller for this user. A controller pointed at an agent of its own (a test's, or
    // one named with `--endpoint`) is another thing and opens beside it.
    if place.endpoint.is_none() && place.config.is_none() && once::hand_over() {
        return Ok(());
    }
    let mut endpoint = place.endpoint.clone().map(link::Endpoint::Fixed).unwrap_or(fallback);
    if place.config.is_some() {
        // A test's own agent, wherever a service may be.
        let path = endpoint.user_path().to_path_buf();
        place.endpoint = Some(path.clone());
        endpoint = link::Endpoint::Fixed(path);
    }
    launch::set_agent_place(place);
    if launch::user_mode() && endpoint.follows_service() {
        autostart::refresh();
    }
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
    // Kept in the record if the window could not be opened or went down with an error.
    lampodesk_logging::ended(eframe::run_native(
        "lampodesk",
        options,
        Box::new(move |cc| {
            #[cfg(target_os = "macos")]
            roomy_title_bar(cc);
            let lang = ui::install_fonts(&cc.egui_ctx);
            ui::apply_style(&cc.egui_ctx);
            let ctx = cc.egui_ctx.clone();
            // An isolated controller must never change system startup settings.
            #[cfg(any(windows, target_os = "macos"))]
            let standard_profile = matches!(&endpoint, link::Endpoint::Auto { .. });
            let link = link::Link::start(endpoint, move || ctx.request_repaint());
            let mut controller = ui::Controller::new(link, lang);
            #[cfg(any(windows, target_os = "macos"))]
            if standard_profile {
                controller.offer_login_start(&cc.egui_ctx);
            }
            controller.install_tray(&cc.egui_ctx);
            Ok(Box::new(controller))
        }),
    ))
}
