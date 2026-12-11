//! The controller's window.

mod trusted_devices;

use std::collections::HashSet;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;

use eframe::egui::{
    self, Button, CentralPanel, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame, Margin,
    Panel, RichText, ScrollArea, Sense, Stroke, TextEdit, TextStyle, Ui, Vec2,
};
use lampodesk_control::{AgentState, ConsentInfo, Mode, Settings, Status};

use crate::connection::{host_retrying, Connection, Remote, Server};
use crate::autostart;
use crate::launch::{self, ViewerEvent};
use lampodesk_control::viewer_progress::server_authority;
use crate::link::{Command, Done, Link, Outcome, Snapshot};
use crate::model::{self, Lang, LogFilter, SettingsDraft, Tone};
use crate::notify;
use crate::tray::{self, Tray};

pub(crate) const GROUND: Color32 = Color32::from_rgb(0xF3, 0xF4, 0xF6);
pub(crate) const SURFACE: Color32 = Color32::WHITE;
pub(crate) const LINE: Color32 = Color32::from_rgb(0xD9, 0xDC, 0xE3);
/// The outline of a field that can be typed into: dark enough to be seen on white (3:1).
const FIELD_LINE: Color32 = Color32::from_rgb(0x8B, 0x93, 0xA4);
pub(crate) const INK: Color32 = Color32::from_rgb(0x14, 0x17, 0x1C);
pub(crate) const MUTED: Color32 = Color32::from_rgb(0x4B, 0x52, 0x61);
pub(crate) const ACCENT: Color32 = Color32::from_rgb(0x33, 0x40, 0xB8);
const ACCENT_TINT: Color32 = Color32::from_rgb(0xEE, 0xF0, 0xFB);
const ACCENT_DEEP: Color32 = Color32::from_rgb(0x23, 0x2C, 0x85);
const GOOD: Color32 = Color32::from_rgb(0x0B, 0x6B, 0x4F);
const GOOD_TINT: Color32 = Color32::from_rgb(0xE6, 0xF4, 0xEE);
pub(crate) const BAD: Color32 = Color32::from_rgb(0xB3, 0x26, 0x1E);
pub(crate) const BAD_TINT: Color32 = Color32::from_rgb(0xFB, 0xEA, 0xE8);
const QUIET_TINT: Color32 = Color32::from_rgb(0xEC, 0xEE, 0xF2);
const TRACK_OFF: Color32 = Color32::from_rgb(0x6B, 0x72, 0x83);
const WARN: Color32 = Color32::from_rgb(0x6B, 0x42, 0x00);
const WARN_TINT: Color32 = Color32::from_rgb(0xFF, 0xF1, 0xD6);
const WARN_LINE: Color32 = Color32::from_rgb(0xE2, 0xC2, 0x7A);

/// Loads a system font that has Korean glyphs and decides the language.
///
/// The bundled fonts cover Latin only. Without a Korean font the window speaks English rather
/// than show boxes. `LAMPODESK_LANG=en` or `ko` overrides the choice.
pub fn install_fonts(ctx: &egui::Context) -> Lang {
    const CANDIDATES: &[&str] = &[
        "/System/Library/Fonts/AppleSDGothicNeo.ttc",
        "/System/Library/Fonts/Supplemental/AppleGothic.ttf",
        "C:\\Windows\\Fonts\\malgun.ttf",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/nanum/NanumGothic.ttf",
    ];
    let korean = CANDIDATES.iter().find_map(|path| std::fs::read(path).ok());
    let has_korean = korean.is_some();
    if let Some(bytes) = korean {
        let mut fonts = FontDefinitions::default();
        fonts.font_data.insert("korean".to_owned(), Arc::new(FontData::from_owned(bytes)));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts.families.entry(family).or_default().push("korean".to_owned());
        }
        ctx.set_fonts(fonts);
    }
    match std::env::var("LAMPODESK_LANG").ok().as_deref() {
        Some("en") => Lang::En,
        Some("ko") if has_korean => Lang::Ko,
        _ if has_korean => Lang::Ko,
        _ => Lang::En,
    }
}

pub fn apply_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Light);
    ctx.all_styles_mut(|style| {
        style.text_styles.insert(TextStyle::Heading, FontId::proportional(24.0));
        style.text_styles.insert(TextStyle::Body, FontId::proportional(15.0));
        style.text_styles.insert(TextStyle::Button, FontId::proportional(15.0));
        style.text_styles.insert(TextStyle::Monospace, FontId::monospace(14.0));
        style.text_styles.insert(TextStyle::Small, FontId::proportional(13.0));
        style.spacing.item_spacing = Vec2::new(10.0, 10.0);
        style.spacing.button_padding = Vec2::new(14.0, 9.0);
        style.spacing.interact_size.y = 36.0;
        style.visuals.panel_fill = GROUND;
        style.visuals.override_text_color = Some(INK);
        style.visuals.selection.bg_fill = ACCENT_TINT;
        // egui's light theme outlines a text field only while it has focus, on a white that is
        // the cards' white too, so a field nobody had clicked could not be seen on a card. Every
        // field is outlined now, darker under the pointer and in the accent while typed into.
        // Checkboxes and radio buttons take the same outline. Buttons set their own.
        style.visuals.text_edit_bg_color = Some(SURFACE);
        // A hand over what can be clicked, as on a web page: buttons, switches, checkboxes and
        // the menu. Text fields keep their I-beam.
        style.visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
        // egui counts a pointer within 5 points of a widget as on it, for touch screens. With
        // a mouse that made the gap between two buttons a button too, hand and all.
        style.interaction.interact_radius = 0.0;
        style.visuals.selection.stroke = Stroke::new(2.0, ACCENT);
        style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, FIELD_LINE);
        style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, MUTED);
        for widget in [
            &mut style.visuals.widgets.inactive,
            &mut style.visuals.widgets.hovered,
            &mut style.visuals.widgets.active,
            &mut style.visuals.widgets.open,
        ] {
            widget.corner_radius = CornerRadius::same(8);
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Settings,
    Log,
}

/// A line of feedback under a form: why something was not done. That it was is a toast.
#[derive(Clone)]
struct Note {
    good: bool,
    text: String,
}

impl Note {
    fn bad(text: impl Into<String>) -> Self {
        Self { good: false, text: text.into() }
    }
}

pub struct Controller {
    link: Link,
    lang: Lang,
    page: Page,
    // Connecting to another machine.
    peer_id: String,
    peer_password: String,
    pcs: Result<lampodesk_trust::ViewerPcs, String>,
    pcs_loaded: std::time::Instant,
    trust_pc: bool,
    rename_pc: Option<(String, String)>,
    view_only: bool,
    viewer: Option<Receiver<ViewerEvent>>,
    connection: Connection,
    connect_note: Option<Note>,
    // Settings.
    draft: Option<SettingsDraft>,
    settings_note: Option<Note>,
    device_picker: Option<(bool, HashSet<String>)>,
    rename_device: Option<(String, String)>,
    new_password: String,
    new_password_again: String,
    /// A connection code being entered. Kept out of sight like a password: whoever reads it
    /// off the screen can use the server.
    connection_code: String,
    /// A password the agent generated, on show until dismissed.
    generated: Option<String>,
    password_note: Option<Note>,
    // Anything else worth saying on the home screen.
    home_note: Option<Note>,
    // The connection log.
    log_filter: LogFilter,
    log_note: Option<Note>,
    // A viewer waiting to be let in.
    /// The request the window last drew attention to, so that it does so once per request.
    consent_seen: Option<String>,
    /// The request an answer was sent for and has not been confirmed yet.
    consent_answered: Option<String>,
    /// The request on screen and since when, to keep its buttons from taking a click at once.
    consent_showing: Option<(String, std::time::Instant)>,
    consent_note: Option<Note>,
    trust_asking: bool,
    /// Who was connected at the last look, to tell when somebody new is. `None` until the agent
    /// has been heard from.
    known_sessions: Option<HashSet<String>>,
    /// The tray icon, where there is one. With it, closing the window only hides it.
    tray: Option<Tray>,
    /// Set once the user has chosen to quit, so that the window may really close.
    quitting: bool,
    /// What was last copied with a button, and when: the button says so for a moment.
    copied: Option<(Copied, std::time::Instant)>,
    /// A short message that something worked, shown over the window for a moment.
    toast: Option<(String, std::time::Instant)>,
    /// Whether the agent was looked for and started once, when this window opened.
    agent_started_once: bool,
    /// The agent was asked to end so that it could be started again.
    restart_agent: bool,
    agent_note: Option<Note>,
    /// Whether the agent starts at login, as last read or set.
    autostart: bool,
    /// An agent being started, why, with which rights, and then whether it was (false when the
    /// user said no to Windows' prompt) or why not.
    restart: Option<(Start, launch::Rights, Receiver<Result<bool, String>>)>,
    rights_note: Option<Note>,
    /// The switch for running the agent as administrator (Windows).
    want_admin: bool,
    /// Set once the agent has been looked at after the window opened, to bring an agent with
    /// normal rights up to the switch then and only then.
    opened_checked: bool,
    /// The Windows service being installed or removed, and then whether it was (false when the
    /// user said no to Windows' prompt) or why not.
    service_change: Option<(launch::ServiceChange, Receiver<Result<bool, String>>)>,
    service_note: Option<Note>,
    offer_service: bool,
    offer_icon: Option<egui::TextureHandle>,
}

/// What an agent is started for. A no to Windows' prompt for administrator rights means
/// something different for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Start {
    /// The switch was flipped; the running agent is replaced to match it. A no turns it back off.
    Switch,
    /// Asking Windows again, with the switch on and an agent with normal rights running.
    Retry,
    /// The button that starts the agent when none runs. A no starts it with normal rights.
    Button,
    /// The window opened with the switch on and found an agent with normal rights.
    Opened,
}

/// How long a toast stays, and how much of that it takes to fade out.
const TOAST_FOR: std::time::Duration = std::time::Duration::from_millis(3000);
const TOAST_FADE: std::time::Duration = std::time::Duration::from_millis(400);

/// Things a button copies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Copied {
    Id,
    Password,
}

/// How long a copy button says it copied.
const COPIED_FOR: std::time::Duration = std::time::Duration::from_secs(2);

impl Controller {
    pub fn new(link: Link, lang: Lang) -> Self {
        let offer_service = launch::SERVICE_ONLY && link.follows_service
            && !link.snapshot().service.installed && !crate::once::service_choice_path().exists();
        Self {
            link,
            lang,
            page: Page::Home,
            peer_id: String::new(),
            peer_password: String::new(),
            pcs: lampodesk_trust::pc::list(&launch::viewer_profile()).map_err(|e| e.to_string()),
            pcs_loaded: std::time::Instant::now(),
            trust_pc: false,
            rename_pc: None,
            view_only: false,
            viewer: None,
            connection: Connection::default(),
            connect_note: None,
            draft: None,
            settings_note: None,
            device_picker: None,
            rename_device: None,
            new_password: String::new(),
            new_password_again: String::new(),
            connection_code: String::new(),
            generated: None,
            password_note: None,
            home_note: None,
            log_filter: LogFilter::All,
            log_note: None,
            consent_seen: None,
            consent_answered: None,
            consent_showing: None,
            consent_note: None,
            trust_asking: false,
            known_sessions: None,
            tray: None,
            quitting: false,
            copied: None,
            toast: None,
            agent_started_once: false,
            restart_agent: false,
            agent_note: None,
            autostart: autostart::enabled(),
            restart: None,
            rights_note: None,
            want_admin: launch::user_mode() && launch::wants_administrator(),
            opened_checked: false,
            service_change: None,
            service_note: None,
            offer_service,
            offer_icon: None,
        }
    }

    /// The rights the switch asks for.
    fn wanted_rights(&self) -> launch::Rights {
        if self.want_admin {
            launch::Rights::Administrator
        } else {
            launch::Rights::Normal
        }
    }

    /// Where to say how starting an agent went: under the switch, or on the home screen.
    fn start_note(&mut self, why: Start) -> &mut Option<Note> {
        match why {
            Start::Switch | Start::Retry => &mut self.rights_note,
            Start::Button | Start::Opened => &mut self.home_note,
        }
    }

    /// Starts an agent with `rights`, in place of the running one unless it is for the start
    /// button. Windows' prompt for administrator rights holds the call until it is answered, so
    /// it runs off this thread.
    fn begin_restart(&mut self, why: Start, rights: launch::Rights, ctx: &egui::Context) {
        let (done, outcome) = std::sync::mpsc::channel();
        let wake = ctx.clone();
        let started = std::thread::Builder::new().name("agent-start".into()).spawn(move || {
            let result = if why == Start::Button { launch::start_agent(rights) } else { launch::restart_agent(rights) };
            let _ = done.send(result.map_err(|e| format!("{e:#}")));
            wake.request_repaint();
        });
        match started {
            Ok(_) => {
                *self.start_note(why) = None;
                self.restart = Some((why, rights, outcome));
            }
            Err(e) => *self.start_note(why) = Some(Note::bad(format!("{e}"))),
        }
    }

    fn watch_restart(&mut self) {
        let Some((why, rights, outcome)) = &self.restart else { return };
        let (why, rights) = (*why, *rights);
        let result = match outcome.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("starting the agent stopped unexpectedly".to_string()),
        };
        self.restart = None;
        let declined = match result {
            // The window finds the new agent by itself.
            Ok(true) if why == Start::Button => return,
            Ok(true) => {
                return self.toast(self.t(
                    "에이전트를 다시 시작합니다. 잠시 뒤 이 창이 다시 연결됩니다.",
                    "The agent is restarting. This window reconnects in a moment.",
                ))
            }
            Ok(false) => true,
            Err(e) => {
                log::warn!("starting the agent: {e}");
                *self.start_note(why) = Some(Note::bad(e));
                false
            }
        };
        // Administrator rights were not had; what that leaves depends on what they were for.
        if rights != launch::Rights::Administrator {
            return;
        }
        let note = match why {
            Start::Switch => {
                // The switch says what runs: it goes back off.
                self.want_admin = false;
                if let Err(e) = launch::set_wants_administrator(false) {
                    log::warn!("could not turn the switch back off: {e:#}");
                }
                self.t(
                    "관리자 권한으로 시작하지 못해 스위치를 껐습니다. 에이전트는 일반 권한으로 그대로 실행 중입니다.",
                    "The agent could not start as administrator, so the switch is off again. It runs on with normal rights.",
                )
            }
            Start::Button => match launch::start_agent(launch::Rights::Normal) {
                Ok(_) => self.t(
                    "관리자 권한으로 시작하지 못해 일반 권한으로 시작했습니다. 관리자 권한으로 열린 창은 조작할 수 없습니다.",
                    "The agent could not start as administrator and started with normal rights. Windows opened as administrator cannot be used.",
                ),
                Err(e) => {
                    self.home_note = Some(Note::bad(format!("{e:#}")));
                    return;
                }
            },
            Start::Retry | Start::Opened => self.t(
                "관리자 권한으로 시작하지 못해 에이전트는 일반 권한으로 실행 중입니다. 관리자 권한으로 열린 창은 조작할 수 없습니다. 설정에서 다시 요청할 수 있습니다.",
                "The agent could not start as administrator and runs with normal rights. Windows opened as administrator cannot be used. Settings can ask again.",
            ),
        };
        // A failure already said why; a no to Windows gets the line above.
        if declined || why == Start::Button {
            *self.start_note(why) = Some(Note::bad(note));
        }
    }

    /// With the switch on, brings an agent found running with normal rights when the window
    /// opened up to it. Once: a no to Windows is not asked again until the user asks.
    fn check_opened(&mut self, ctx: &egui::Context, snapshot: &Snapshot) {
        if self.opened_checked {
            return;
        }
        match &snapshot.status {
            Some(status) => {
                self.opened_checked = true;
                if self.want_admin && status.host_supported && !status.elevated && self.restart.is_none() {
                    self.begin_restart(Start::Opened, launch::Rights::Administrator, ctx);
                }
            }
            // No agent: the start button follows the switch.
            None if snapshot.agent.is_none() && snapshot.problem.is_some() => self.opened_checked = true,
            None => {}
        }
    }

    /// Puts the tray icon up. Without one (it could not be created, or this platform has none)
    /// the controller is its window, and closing that quits.
    pub fn install_tray(&mut self, ctx: &egui::Context) {
        let wake = ctx.clone();
        match Tray::new(self.lang, move || wake.request_repaint()) {
            Ok(tray) => self.tray = Some(tray),
            Err(e) => log::warn!("running without a tray icon: {e}"),
        }
        // Starting the controller again asks the window back.
        let wake = ctx.clone();
        crate::once::watch(move || wake.request_repaint());
        // On macOS the Dock icon asks the window back too.
        let wake = ctx.clone();
        if cfg!(target_os = "macos") && !tray::dock::watch(move || wake.request_repaint()) {
            log::warn!("clicks on the Dock icon cannot be listened for; the window comes back from the menu bar icon");
        }
    }

    fn bring_to_front(ctx: &egui::Context) {
        tray::activate_app();
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    /// Comes to the front once for each new viewer that waits to be let in: somebody is waiting
    /// on a clock. Runs whether or not the window is showing.
    fn attend_to_consent(&mut self, ctx: &egui::Context, snapshot: &Snapshot) {
        let first = snapshot.status.as_ref().and_then(|s| s.consent_requests.first());
        let Some(request) = first else {
            self.consent_seen = None;
            return;
        };
        if self.consent_seen.as_deref() != Some(request.session.as_str()) {
            self.consent_seen = Some(request.session.clone());
            self.consent_note = None;
            Self::bring_to_front(ctx);
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Critical));
        }
    }

    /// Says, outside the window, that a viewer has connected: the window may be hidden.
    /// Runs whether or not the window is showing, and before the request it may have answered
    /// is forgotten.
    fn announce_sessions(&mut self, snapshot: &Snapshot) {
        for session in model::newly_connected(&mut self.known_sessions, snapshot.status.as_ref()) {
            // A viewer that had to be let in was asked about with the window in front; whoever
            // answered knows it is here.
            if self.consent_seen.as_deref() == Some(session.session.as_str()) {
                continue;
            }
            let (title, body) = model::session_notice(&session, self.lang);
            notify::show(title, &body);
        }
    }

    /// Keeps the tray icon current and carries out what was chosen from it.
    fn tend_tray(&mut self, ctx: &egui::Context, snapshot: &Snapshot) {
        // The Dock icon was clicked: the window is wanted, whether it was closed or is behind
        // another application's.
        if tray::dock::take_click() | crate::once::take_request() {
            Self::bring_to_front(ctx);
        }
        let Some(tray) = self.tray.as_mut() else { return };
        let model = tray::model_of(snapshot, &chrono::Local::now(), self.lang);
        // Before the menu is made current: what was clicked is read off the menu as it was.
        let actions = tray.actions();
        tray.show_remote(self.connection.remote);
        tray.show(&model);
        for action in actions {
            match action {
                tray::Action::Open => Self::bring_to_front(ctx),
                tray::Action::DisconnectAll => {
                    for session in &model.sessions {
                        self.link.send(Command::Disconnect(session.clone()));
                    }
                }
                tray::Action::SetSharing(on) => self.link.send(Command::SetSharing(on)),
                tray::Action::CopyId => {
                    if let Some(id) = &model.device_id {
                        ctx.copy_text(id.clone());
                        self.copied = Some((Copied::Id, std::time::Instant::now()));
                        // The menu has closed and the window may be hidden: say so out loud.
                        let body = match self.lang {
                            Lang::Ko => format!("이 PC의 ID {id}를 복사했습니다."),
                            Lang::En => format!("Copied this machine's ID, {id}."),
                        };
                        notify::show("lampodesk", &body);
                    }
                }
                tray::Action::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        // Closing the window leaves the controller behind its icon, where it can still ask
        // about a viewer that wants in. Quitting is in the icon's menu.
        if !self.quitting && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }

    fn t(&self, ko: &'static str, en: &'static str) -> &'static str {
        self.lang.pick(ko, en)
    }

    /// A button that copies `text`, and says for a moment that it did, in place of its label.
    fn copy_button(&mut self, ui: &mut Ui, what: Copied, label: &str, text: &str) {
        let left = match self.copied {
            Some((copied, at)) if copied == what => COPIED_FOR.saturating_sub(at.elapsed()),
            _ => std::time::Duration::ZERO,
        };
        let button = if left.is_zero() {
            quiet(label)
        } else {
            // Drawn again when the moment is over, to put the label back.
            ui.ctx().request_repaint_after(left);
            Button::new(RichText::new(self.t("복사됨", "Copied")).color(GOOD).strong())
                .fill(GOOD_TINT)
                .stroke(Stroke::new(1.0, GOOD))
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(0.0, 40.0))
        };
        if ui.add(button).clicked() {
            ui.ctx().copy_text(text.to_owned());
            self.copied = Some((what, std::time::Instant::now()));
        }
    }

    /// Says that something worked, over the window for a moment. What went wrong stays under
    /// its form instead, until it is dealt with.
    fn toast(&mut self, text: &str) {
        self.toast = Some((text.to_owned(), std::time::Instant::now()));
    }

    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some((text, at)) = &self.toast else { return };
        let shown = at.elapsed();
        if shown >= TOAST_FOR {
            self.toast = None;
            return;
        }
        let left = TOAST_FOR - shown;
        let opacity = (left.as_secs_f32() / TOAST_FADE.as_secs_f32()).min(1.0);
        egui::Area::new(egui::Id::unique("toast"))
            .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -28.0))
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                ui.set_opacity(opacity);
                Frame::new().fill(INK).corner_radius(CornerRadius::same(10)).inner_margin(Margin::symmetric(18, 12)).show(ui, |ui| {
                    // The check is drawn: as a sign in the text it was an empty box on Windows.
                    ui.horizontal(|ui| {
                        let (mark, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                        paint_check(ui.painter(), mark, Stroke::new(2.0, Color32::WHITE));
                        ui.label(RichText::new(text).color(Color32::WHITE));
                    });
                });
            });
        // Drawn again to fade it, and to take it away.
        if left <= TOAST_FADE {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(left - TOAST_FADE);
        }
    }

    /// Starts the agent when the window opens and finds none, and again after it was asked to
    /// end for a restart. An agent ended on purpose is left ended. It starts with the rights the
    /// switch asks for.
    fn keep_agent(&mut self, ctx: &egui::Context, snapshot: &Snapshot) {
        if snapshot.agent.is_some() {
            self.agent_started_once = true;
            return;
        }
        // The service starts its own; one of this user's would be a second. Nor while the
        // service is being installed or removed, nor on Windows unless asked for (`--user-mode`).
        if !launch::user_mode() || (self.link.follows_service && snapshot.service.installed) || self.service_change.is_some() {
            return;
        }
        // Not known yet: the first attempt to reach it has not come back. Or one is being
        // started already, with Windows perhaps still asking.
        if snapshot.problem.is_none() || self.restart.is_some() {
            return;
        }
        if !self.agent_started_once || self.restart_agent {
            self.agent_started_once = true;
            self.restart_agent = false;
            self.start_agent(ctx);
        }
    }

    /// Starts an agent with the rights the switch asks for. With normal rights at once; as
    /// administrator off this thread, since Windows asks first. A no then starts it with normal
    /// rights, as the start button does.
    fn start_agent(&mut self, ctx: &egui::Context) {
        match self.wanted_rights() {
            launch::Rights::Normal => {
                if let Err(e) = launch::start_agent(launch::Rights::Normal) {
                    self.agent_note = Some(Note::bad(format!("{e:#}")));
                }
            }
            rights => self.begin_restart(Start::Button, rights, ctx),
        }
    }

    /// Starting, ending and restarting the agent, and whether it starts at login. Shown with or
    /// without an agent: this is where one is started.
    fn agent_card(&mut self, ui: &mut Ui, snapshot: &Snapshot) {
        if cfg!(windows) && self.link.follows_service && (!launch::user_mode() || snapshot.service.installed) {
            self.service_card(ui, snapshot);
            return;
        }
        card(ui, |ui| {
            ui.label(RichText::new(self.t("에이전트", "Agent")).strong().size(17.0));
            muted(ui, self.t(
                "에이전트는 이 PC의 화면을 공유하고 설정을 보관하는 백그라운드 프로그램입니다. 이 창을 닫아도 계속 실행됩니다.",
                "The agent shares this machine's screen and keeps the settings, in the background. It keeps running when this window closes.",
            ));
            match &snapshot.agent {
                Some(agent) if agent.mode == Mode::Service => {
                    ui.label(RichText::new(self.t("서비스로 실행 중", "Running as a service")).color(GOOD).strong());
                    muted(ui, self.t("서비스는 이 창에서 끄거나 다시 시작하지 않습니다.", "A service is not ended or restarted from this window."));
                }
                Some(agent) => {
                    ui.label(RichText::new(format!("{} · {}", self.t("실행 중", "Running"), agent.agent_version)).color(GOOD).strong());
                    let busy = self.restart_agent || self.restart.is_some();
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!busy, quiet(self.t("다시 시작", "Restart"))).clicked() {
                            self.agent_note = None;
                            self.restart_agent = true;
                            self.link.send(Command::StopAgent);
                        }
                        if ui.add_enabled(!busy, quiet(self.t("끄기", "End"))).clicked() {
                            self.agent_note = None;
                            self.link.send(Command::StopAgent);
                        }
                    });
                    muted(ui, self.t(
                        "끄면 원격 접속을 받지 않고 설정을 바꿀 수 없습니다. 접속 중인 뷰어는 끊깁니다.",
                        "Ended, it takes no connections and settings cannot be changed. A connected viewer is disconnected.",
                    ));
                }
                None if self.restart_agent || self.restart.is_some() => {
                    ui.label(RichText::new(self.t("다시 시작하는 중…", "Restarting…")).color(MUTED));
                }
                None if !launch::user_mode() && !self.link.follows_service => {
                    muted(ui, self.t("지정한 에이전트에 연결하는 중입니다.", "Connecting to the selected agent."));
                }
                None if snapshot.service.installed && self.link.follows_service => {
                    muted(ui, self.t("서비스 에이전트에 연결하는 중입니다.", "Connecting to the service agent."));
                }
                None if !launch::user_mode() => {
                    ui.label(RichText::new(self.t("꺼짐", "Not running")).color(MUTED).strong());
                    muted(ui, self.t(
                        "이 PC는 Windows 서비스가 공유합니다. 아래에서 서비스로 설치하면 에이전트가 시작됩니다.",
                        "The Windows service shares this machine. Install it below and the agent starts.",
                    ));
                }
                None => {
                    ui.label(RichText::new(self.t("꺼짐", "Not running")).color(MUTED).strong());
                    if ui.add(primary(self.t("에이전트 시작", "Start the agent"))).clicked() {
                        self.agent_note = None;
                        self.start_agent(ui.ctx());
                    }
                }
            }
            let manages_login = !cfg!(windows) || self.link.follows_service;
            if autostart::supported() && launch::user_mode() && manages_login && !snapshot.service.installed {
                ui.add_space(6.0);
                let mut on = self.autostart;
                if check(ui, &mut on, self.t("로그인할 때 에이전트 자동 시작", "Start the agent at login")).changed() {
                    match autostart::set(on) {
                        Ok(()) => {
                            self.autostart = on;
                            self.agent_note = None;
                            self.toast(if on {
                                self.t("다음 로그인부터 에이전트가 자동으로 시작됩니다.", "The agent will start at the next login.")
                            } else {
                                self.t("로그인할 때 에이전트를 시작하지 않습니다.", "The agent will not start at login.")
                            });
                        }
                        Err(e) => self.agent_note = Some(Note::bad(format!("{e:#}"))),
                    }
                }
                muted(ui, self.t(
                    "켜 두면 재부팅한 뒤 이 창을 열지 않아도 원격 접속을 받습니다.",
                    "With this on, the machine takes connections after a restart without this window being opened.",
                ));
            }
            show_note(ui, &self.agent_note);
        });
    }

    /// Files the result of the latest command under the form it belongs to.
    fn take_outcome(&mut self) {
        let Some(outcome) = self.link.take_outcome() else { return };
        if self.viewer.is_none() && matches!(outcome, Outcome::Done(Done::Enrolled | Done::SettingsSaved | Done::Sharing)) {
            self.connection = Connection::default();
            self.connect_note = None;
        }
        match outcome {
            Outcome::Done(Done::Sharing | Done::Disconnected) => {
                self.home_note = None;
                self.log_note = None;
            }
            Outcome::Done(Done::ConsentAnswered) => self.consent_note = None,
            // The answer did not get through; the request may still be waiting.
            Outcome::Failed(message) if self.consent_answered.is_some() => {
                self.consent_answered = None;
                self.consent_note = Some(Note::bad(message));
            }
            Outcome::Done(Done::TrustChanged) => {
                self.settings_note = None;
                self.toast(self.t("저장했습니다.", "Saved."));
            }
            Outcome::Done(Done::SettingsSaved) => {
                self.draft = None;
                self.settings_note = None;
                self.toast(self.t("저장했습니다.", "Saved."));
            }
            Outcome::Done(Done::Enrolled) => {
                self.connection_code.clear();
                // The server's address changed with it; the form starts again from what is saved.
                self.draft = None;
                self.settings_note = None;
                self.toast(self.t(
                    "연결 코드를 등록했습니다. 이제 이 서버를 씁니다.",
                    "The connection code was taken. This app now uses that server.",
                ));
            }
            Outcome::Done(Done::PasswordChanged) => {
                self.new_password.clear();
                self.new_password_again.clear();
                self.password_note = None;
                self.toast(self.t(
                    "비밀번호를 바꿨습니다. 접속 중이던 뷰어는 끊겼습니다.",
                    "The password was changed. Connected viewers were disconnected.",
                ));
            }
            Outcome::Done(Done::PasswordGenerated(password)) => {
                self.generated = Some(password);
                self.password_note = None;
            }
            Outcome::Done(Done::AgentStopped) => {
                self.agent_note = None;
                if self.restart_agent {
                    self.toast(self.t("에이전트를 다시 시작합니다.", "Restarting the agent."));
                } else {
                    self.toast(self.t("에이전트를 껐습니다. 원격 접속을 받지 않습니다.", "The agent was ended. This machine takes no connections."));
                }
            }
            Outcome::Failed(message) if self.restart_agent => {
                self.restart_agent = false;
                self.agent_note = Some(Note::bad(message));
            }
            Outcome::Failed(message) => {
                let note = Some(Note::bad(message));
                match self.page {
                    Page::Home => self.home_note = note,
                    Page::Settings => self.settings_note = note,
                    Page::Log => self.log_note = note,
                }
            }
        }
    }

    fn watch_viewer(&mut self) {
        let Some(viewer) = &self.viewer else { return };
        loop {
            match viewer.try_recv() {
                Ok(ViewerEvent::Progress(lampodesk_control::viewer_progress::ViewerProgress::HostIdChanged { previous, current })) => {
                    let title = self.t("신뢰하는 PC의 ID 변경", "Trusted PC ID changed");
                    let text = format!("{} → {}", model::format_device_id(&previous), model::format_device_id(&current));
                    notify::show(title, &text);
                    self.connect_note = Some(Note { good: true, text });
                }
                Ok(ViewerEvent::Progress(event)) => self.connection.progress(event),
                Ok(ViewerEvent::Ended(end)) => {
                    if end.is_none() {
                        self.trust_pc = false;
                    }
                    self.connection.ended(end.is_some());
                    self.connect_note = end.map(Note::bad);
                    break;
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.connection.ended(true);
                    self.connect_note = Some(Note::bad(self.t("뷰어가 종료되었습니다.", "The viewer stopped unexpectedly.")));
                    break;
                }
            }
        }
        self.viewer = None;
    }
}

impl eframe::App for Controller {
    /// Runs before every frame, and also while the window is hidden.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.watch_viewer();
        if self.viewer.is_some() {
            // The viewer's exit arrives on a plain channel that cannot wake the window.
            ctx.request_repaint_after(std::time::Duration::from_millis(300));
        }
        let snapshot = self.link.snapshot();
        // Here rather than in `ui`: the window may sit hidden behind the tray icon.
        self.watch_restart();
        self.watch_service_change(ctx);
        self.check_opened(ctx, &snapshot);
        self.keep_agent(ctx, &snapshot);
        self.announce_sessions(&snapshot);
        self.attend_to_consent(ctx, &snapshot);
        self.tend_tray(ctx, &snapshot);
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.take_outcome();
        if self.link.take_update_required() {
            self.toast(self.t("접속 버전이 다릅니다. 양쪽 앱을 업데이트하세요.", "Incompatible connection version. Update both apps."));
        }
        let snapshot = self.link.snapshot();

        Panel::left("nav")
            .exact_size(168.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new().fill(SURFACE).inner_margin(Margin::same(16)).stroke(Stroke::new(1.0, LINE)))
            .show(ui, |ui| self.nav(ui, &snapshot));

        Panel::top("connection-status")
            .resizable(false)
            .frame(Frame::new().fill(SURFACE).inner_margin(Margin::symmetric(18, 8)).stroke(Stroke::new(1.0, LINE)))
            .show(ui, |ui| self.connection_header(ui, &snapshot));

        CentralPanel::default().frame(Frame::new().fill(GROUND).inner_margin(Margin::same(28))).show(ui, |ui| {
            ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.set_max_width(ui.available_width().min(900.0));
                match self.page {
                    Page::Home => self.home(ui, &snapshot),
                    Page::Settings => self.settings(ui, &snapshot),
                    Page::Log => self.log(ui, &snapshot),
                }
            });
        });

        self.consent(ui.ctx(), &snapshot);
        if self.offer_service {
            if snapshot.service.installed || self.service_change.is_some() {
                self.offer_service = false;
            } else if let Some(choice) = service_offer(ui.ctx(), self.lang, &mut self.offer_icon) {
                self.offer_service = false;
                self.offer_icon = None;
                if let Err(e) = crate::once::remember_service_choice(&crate::once::service_choice_path()) {
                    log::warn!("could not remember the first-run choice: {e}");
                }
                match choice {
                    ServiceChoice::Enable => self.begin_service_change(launch::ServiceChange::Install, ui.ctx()),
                    ServiceChoice::Later => self.deferred_service(),
                }
                ui.ctx().request_repaint();
            }
        }
        self.show_toast(ui.ctx());
    }
}

// ───────────────────────────── pieces ─────────────────────────────

fn status_column(ui: &mut Ui, title: &str, color: Color32, value: &str, detail: &str) {
    ui.spacing_mut().interact_size.y = 22.0;
    ui.spacing_mut().item_spacing.y = 3.0;
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(title).strong());
        let (dot, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
        ui.painter().circle_filled(dot.center(), 4.0, color);
        ui.label(value);
    });
    ui.add(egui::Label::new(RichText::new(detail).small().color(MUTED)).truncate()).on_hover_text(detail);
}

fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(22))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

fn pill(ui: &mut Ui, text: &str, fill: Color32, ink: Color32) {
    Frame::new().fill(fill).corner_radius(CornerRadius::same(255)).inner_margin(Margin::symmetric(12, 5)).show(ui, |ui| {
        ui.label(RichText::new(text).color(ink).strong());
    });
}

pub(crate) fn primary(text: &str) -> Button<'_> {
    Button::new(RichText::new(text).color(Color32::WHITE).strong())
        .fill(ACCENT)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(8))
        .min_size(Vec2::new(0.0, 40.0))
}

pub(crate) fn quiet(text: &str) -> Button<'_> {
    Button::new(text).fill(SURFACE).stroke(Stroke::new(1.0, LINE)).corner_radius(CornerRadius::same(8)).min_size(Vec2::new(0.0, 40.0))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceChoice {
    Later,
    Enable,
}

fn service_offer(ctx: &egui::Context, lang: Lang, icon: &mut Option<egui::TextureHandle>) -> Option<ServiceChoice> {
    let icon = icon.get_or_insert_with(|| {
        let image = egui::ColorImage::from_rgba_unmultiplied([160, 160], &crate::app_icon(160));
        ctx.load_texture("lampodesk-first-run", image, egui::TextureOptions::LINEAR)
    });
    let frame = Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, LINE))
        .inner_margin(Margin::same(28))
        .corner_radius(CornerRadius::same(14));
    let result = egui::Modal::new(egui::Id::unique("service-first-run"))
        .backdrop_color(Color32::from_rgba_unmultiplied(239, 242, 248, 244))
        .frame(frame)
        .show(ctx, |ui| {
            ui.set_width(412.0);
            ui.vertical_centered(|ui| {
                ui.image((icon.id(), Vec2::splat(72.0)));
                ui.add_space(8.0);
                ui.label(RichText::new(lang.pick("Windows와 함께 자동 시작", "Start with Windows")).strong().size(21.0));
                ui.add_space(5.0);
                ui.label(lang.pick(
                    "PC를 켤 때마다 에이전트가 자동으로 실행됩니다.",
                    "Install the Windows service to start the agent whenever this PC starts.",
                ));
                ui.label(lang.pick(
                    "lampodesk 창을 열지 않아도 로그인 전부터\n이 PC로 원격 접속을 받을 수 있습니다.",
                    "This PC can receive remote connections before sign-in, even when the lampodesk window is closed.",
                ));
                ui.add_space(6.0);
                muted(ui, lang.pick(
                    "Windows 서비스 설치 시 관리자 승인이 필요합니다.\n나중에 설정 › 에이전트에서 바꿀 수 있습니다.",
                    "Windows will ask for administrator approval.\nYou can change this later in Settings › Agent.",
                ));
            });
            ui.add_space(15.0);
            ui.horizontal(|ui| {
                let size = Vec2::new((ui.available_width() - ui.spacing().item_spacing.x) * 0.5, 44.0);
                let later = ui.add_sized(size, quiet(lang.pick("나중에", "Later")).fill(QUIET_TINT));
                let enable = ui.add_sized(size, primary(lang.pick("자동 시작 켜기", "Enable auto-start")));
                if later.clicked() {
                    Some(ServiceChoice::Later)
                } else if enable.clicked() {
                    Some(ServiceChoice::Enable)
                } else {
                    None
                }
            }).inner
        });
    result.inner.or_else(|| result.should_close().then_some(ServiceChoice::Later))
}

fn show_note(ui: &mut Ui, note: &Option<Note>) {
    if let Some(note) = note {
        let (fill, ink) = if note.good { (GOOD_TINT, GOOD) } else { (BAD_TINT, BAD) };
        Frame::new().fill(fill).corner_radius(CornerRadius::same(8)).inner_margin(Margin::symmetric(12, 8)).show(ui, |ui| {
            ui.label(RichText::new(&note.text).color(ink));
        });
    }
}

pub(crate) fn muted(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).color(MUTED).small());
}

/// The side of a checkbox's box and the width of a radio button's circle.
const TOGGLE_SIDE: f32 = 18.0;

/// A check mark drawn as two strokes inside `rect`. Painted, not typed: the check signs are
/// in neither the bundled font nor Windows' Korean font, and came out as an empty box there.
fn paint_check(painter: &egui::Painter, rect: egui::Rect, stroke: Stroke) {
    let at = |x: f32, y: f32| rect.min + Vec2::new(rect.width() * x, rect.height() * y);
    painter.line(vec![at(0.24, 0.53), at(0.43, 0.71), at(0.77, 0.31)], stroke);
}

/// Paints the box of a checkbox or the circle of a radio button. On is the accent filling it
/// with a white mark inside, a check or a dot; off is an empty outline. The marks are drawn
/// here and not taken from a font, so they look the same on every system.
fn paint_toggle(ui: &Ui, rect: egui::Rect, on: bool, round: bool, response: &egui::Response) {
    let radius = if round { rect.width() / 2.0 } else { 4.0 };
    let (fill, line) = match (on, ui.is_enabled()) {
        (true, true) if response.hovered() => (ACCENT_DEEP, ACCENT_DEEP),
        (true, true) => (ACCENT, ACCENT),
        (true, false) => (FIELD_LINE, FIELD_LINE),
        (false, true) if response.hovered() => (SURFACE, MUTED),
        (false, true) => (SURFACE, FIELD_LINE),
        (false, false) => (GROUND, LINE),
    };
    ui.painter().rect(rect, radius, fill, Stroke::new(1.5, line), egui::StrokeKind::Inside);
    if on && round {
        ui.painter().circle_filled(rect.center(), rect.width() * 0.2, Color32::WHITE);
    } else if on {
        paint_check(ui.painter(), rect, Stroke::new(2.0, Color32::WHITE));
    }
    if response.has_focus() {
        // Reached with the keyboard: a ring around it, as the fields have.
        ui.painter().rect_stroke(rect.expand(3.0), radius + 3.0, Stroke::new(2.0, ACCENT.gamma_multiply(0.45)), egui::StrokeKind::Inside);
    }
}

/// A checkbox or a radio button with its label. The whole row takes the click, and Space or
/// Enter while it has the keyboard.
fn toggle(ui: &mut Ui, on: bool, round: bool, label: &str) -> egui::Response {
    let gap = 8.0;
    let enabled = ui.is_enabled();
    let ink = if enabled { INK } else { MUTED };
    let wrap = (ui.available_width() - TOGGLE_SIDE - gap).max(40.0);
    let galley = egui::WidgetText::from(label).into_galley(ui, Some(egui::TextWrapMode::Wrap), wrap, TextStyle::Body);
    let line = ui.text_style_height(&TextStyle::Body);
    let size = Vec2::new(TOGGLE_SIDE + gap + galley.size().x, galley.size().y.max(26.0));
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let role = if round { egui::Role::RadioButton } else { egui::Role::CheckBox };
    response.widget_info(|| egui::WidgetInfo::selected(role, enabled, on, label));
    if ui.is_rect_visible(rect) {
        let top = rect.top() + (size.y - galley.size().y) / 2.0;
        let mark = egui::Rect::from_min_size(egui::pos2(rect.left(), top + (line - TOGGLE_SIDE) / 2.0), Vec2::splat(TOGGLE_SIDE));
        paint_toggle(ui, mark, on, round, &response);
        ui.painter().galley(egui::pos2(rect.left() + TOGGLE_SIDE + gap, top), galley, ink);
    }
    response
}

/// A checkbox: the accent with a white check when on. `changed()` on the response says it was
/// toggled.
pub(crate) fn check(ui: &mut Ui, on: &mut bool, label: &str) -> egui::Response {
    let mut response = toggle(ui, *on, false, label);
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response
}

/// One of a set of radio buttons: the accent with a white dot when it is the one chosen.
/// `clicked()` on the response says it was picked.
fn radio(ui: &mut Ui, selected: bool, label: &str) -> egui::Response {
    toggle(ui, selected, true, label)
}

/// A thin line across, between the rows of a list.
fn rule(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0, LINE));
}

/// How a device's own word for its system is shown.
fn os_name(os: &str) -> &str {
    match os {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    }
}

/// What is known of a device, in three lines: its name, what it says of itself, and the code
/// that tells its key from every other. `room` is left free at the right for the row's buttons.
fn device_block(ui: &mut Ui, name: &str, detail: &str, code: &str, room: f32) {
    ui.vertical(|ui| {
        ui.set_max_width((ui.available_width() - room).max(120.0));
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.add(egui::Label::new(RichText::new(name).strong()).truncate());
        ui.add(egui::Label::new(RichText::new(detail).color(MUTED).small()).truncate());
        ui.label(RichText::new(code).monospace().size(12.5).color(MUTED));
    });
}

/// An on/off switch. Returns true when it was clicked.
fn switch(ui: &mut Ui, on: bool, enabled: bool, label: &str) -> bool {
    let size = Vec2::new(56.0, 30.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, enabled, on, label));
    if ui.is_rect_visible(rect) {
        let how_on = ui.ctx().animate_bool(response.id, on);
        let track = if !enabled {
            LINE
        } else if on {
            GOOD
        } else {
            TRACK_OFF
        };
        let radius = rect.height() / 2.0;
        ui.painter().rect_filled(rect, radius, track);
        let x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
        ui.painter().circle_filled(egui::pos2(x, rect.center().y), radius - 3.0, Color32::WHITE);
    }
    response.clicked()
}

// ───────────────────────────── navigation ─────────────────────────────

impl Controller {
    fn nav(&mut self, ui: &mut Ui, snapshot: &Snapshot) {
        // The menu alone: the window's title already says which app this is.
        ui.add_space(4.0);
        for (page, label) in [
            (Page::Home, self.t("홈", "Home")),
            (Page::Settings, self.t("설정", "Settings")),
            (Page::Log, self.t("접속 기록", "Connection log")),
        ] {
            let selected = self.page == page;
            let text = if selected { RichText::new(label).color(ACCENT_DEEP).strong() } else { RichText::new(label) };
            let button = Button::new(text)
                .fill(if selected { ACCENT_TINT } else { SURFACE })
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(ui.available_width(), 40.0));
            if ui.add(button).clicked() {
                self.page = page;
            }
        }

        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            // At the very bottom and small: which build this is. Every program of a release
            // has the one version, so the agent's is said only when it is another, which is an
            // installation that got mixed: files replaced under an agent still running, or a
            // service left at an older build.
            let agent = snapshot.agent.as_ref().map(|agent| agent.agent_version.as_str());
            // In line with the words in the box above, and close under it: it belongs to it.
            ui.spacing_mut().item_spacing.y = 3.0;
            let inset = Frame::new().inner_margin(Margin { left: 10, ..Margin::ZERO });
            if let Some(other) = model::other_version(agent, lampodesk_buildinfo::VERSION) {
                let text = match self.lang {
                    Lang::Ko => format!("에이전트 {other} (버전 다름)"),
                    Lang::En => format!("Agent {other} (another version)"),
                };
                inset.show(ui, |ui| ui.add(egui::Label::new(RichText::new(text).size(12.0).color(BAD)).wrap()));
            }
            inset.show(ui, |ui| ui.label(RichText::new(lampodesk_buildinfo::VERSION).size(12.5).color(MUTED)));
            Frame::new().fill(GROUND).corner_radius(CornerRadius::same(8)).inner_margin(Margin::same(10)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                match &snapshot.agent {
                    Some(_) => {
                        ui.label(RichText::new(self.t("에이전트 연결됨", "Agent connected")).color(GOOD).strong());
                    }
                    None => {
                        ui.label(RichText::new(self.t("에이전트 없음", "No agent")).color(BAD).strong());
                    }
                }
            });
        });
    }
}

// ───────────────────────────── home ─────────────────────────────

struct PeerIdBuffer<'a>(&'a mut String);

impl egui::TextBuffer for PeerIdBuffer<'_> {
    fn is_mutable(&self) -> bool {
        true
    }

    fn as_str(&self) -> &str {
        self.0
    }

    fn type_id(&self) -> std::any::TypeId {
        std::any::TypeId::of::<PeerIdBuffer<'static>>()
    }

    fn insert_text(&mut self, text: &str, at: egui::text::CharIndex) -> usize {
        let used = self.0.bytes().filter(u8::is_ascii_digit).count();
        let available = model::DEVICE_ID_DIGITS.saturating_sub(used);
        let digits: String = text.chars().filter(char::is_ascii_digit).take(available).collect();
        self.0.insert_text(&digits, at)
    }

    fn delete_char_range(&mut self, range: std::ops::Range<egui::text::CharIndex>) {
        self.0.delete_char_range(range);
    }
}

/// Keep the keyboard in direct-entry mode while a password has focus. Some Korean
/// layouts still send Hangul text with a physical key event when composition is off.
fn password_input(ui: &mut Ui, password: &mut String, name: &str) -> egui::Response {
    let id = ui.make_persistent_id(name);
    let mut originals = Vec::new();
    if ui.memory(|memory| memory.has_focus(id)) {
        ui.input_mut(|input| {
            let mut letter = None;
            for (index, event) in input.events.iter_mut().enumerate() {
                match event {
                    egui::Event::Key { physical_key: Some(key), pressed: true, modifiers, .. } => {
                        let name = key.name().as_bytes();
                        letter = match name {
                            [c] if c.is_ascii_alphabetic() => Some(if modifiers.shift { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() }),
                            _ => None,
                        };
                    }
                    egui::Event::Text(text) => {
                        if let Some(key) = letter.take() {
                            if text.chars().all(|c| matches!(c, 'ᄀ'..='ᇿ' | 'ㄱ'..='ㆎ' | '가'..='힣')) {
                                originals.push((index, std::mem::replace(text, char::from(key).to_string())));
                            }
                        }
                    }
                    _ => letter = None,
                }
            }
        });
    }
    let response = ui.add(TextEdit::singleline(password).id(id).password(true).desired_width(ui.available_width().min(320.0)));
    if response.has_focus() {
        ui.output_mut(|output| output.ime = None);
    }
    // The event stream is shared with the other widgets in this frame.
    if !originals.is_empty() {
        ui.input_mut(|input| {
            for (index, original) in originals {
                if let Some(egui::Event::Text(text)) = input.events.get_mut(index) {
                    *text = original;
                }
            }
        });
    }
    response
}

/// Whether a one-line field was just left with Enter. Such a field gives up its focus on Enter,
/// which is how the key is told apart from leaving it with Tab or a click.
fn submitted(ui: &Ui, field: &egui::Response) -> bool {
    field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
}

fn peer_id_input(ui: &mut Ui, id: &mut String) -> egui::Response {
    let mut buffer = PeerIdBuffer(id);
    let mut edit = TextEdit::singleline(&mut buffer)
        .hint_text("123-456-789")
        .font(TextStyle::Monospace)
        .desired_width(ui.available_width().min(320.0))
        .show(ui);
    if edit.response.has_focus() {
        // A complete pasted ID replaces the field even if the buffer was already full.
        let pasted = ui.input(|i| {
            i.events.iter().find_map(|event| match event {
                egui::Event::Paste(text) => model::pasted_numeric_id(text),
                _ => None,
            })
        });
        if let Some(pasted) = pasted {
            let end = egui::text::CCursor::new(pasted.chars().count());
            edit.state.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
            edit.state.store(ui.ctx(), edit.response.id);
            *id = pasted;
            ui.ctx().request_repaint();
            return edit.response.response;
        }
    }
    if edit.response.changed() {
        let grouped = model::group_id_input(id);
        if grouped != *id {
            if let Some(mut range) = edit.cursor_range {
                // Keep each selection endpoint beside the same digit after regrouping.
                // Forward Delete can step past a restored separator, as Backspace steps back.
                let forward = ui.input(|i| i.key_pressed(egui::Key::Delete));
                for cursor in [&mut range.primary, &mut range.secondary] {
                    let digits = id.chars().take(cursor.index.0).filter(char::is_ascii_digit).count();
                    let mut index = digits + digits.saturating_sub(1) / 3;
                    if forward && grouped.as_bytes().get(index) == Some(&b'-') {
                        index += 1;
                    }
                    cursor.index = index.into();
                }
                edit.state.cursor.set_char_range(Some(range));
                edit.state.store(ui.ctx(), edit.response.id);
            }
            *id = grouped;
            ui.ctx().request_repaint();
        }
    }
    edit.response.response
}

impl Controller {
    fn connection_header(&self, ui: &mut Ui, snapshot: &Snapshot) {
        let host = snapshot.status.as_ref();
        let agent_authority = host.map(|s| s.signal_url.as_str())
            .or_else(|| snapshot.settings.as_ref().map(|s| s.signal_url.as_str())).map(server_authority);
        let outgoing = &self.connection;
        let same_server = agent_authority.is_none_or(|a| a == outgoing.authority);
        let retrying = host_retrying(host);
        // A viewer's failed try at the agent's server stays shown, until the agent is trying
        // again. Where the agent is connected to that server, the server is plainly there: it
        // turned the viewer away, and that is a failed connection, told on the right.
        let viewer_failed = outgoing.server == Some(Server::Failed) && same_server && !retrying;
        let use_viewer = self.viewer.is_some() || (viewer_failed && Server::from_host(host) != Server::Online);
        let server = outgoing.server.filter(|_| use_viewer).unwrap_or_else(|| Server::from_host(host));
        let turned_away = viewer_failed && !use_viewer;
        let remote = if turned_away && outgoing.remote == Remote::Idle { Remote::Failed } else { outgoing.remote };
        let address = if use_viewer && !outgoing.authority.is_empty() { &outgoing.authority } else { agent_authority.unwrap_or("—") };
        let (server_text, server_color) = match server {
            Server::Online => (self.t("연결됨", "Connected"), GOOD),
            Server::Offline => (self.t("미연결", "Offline"), MUTED),
            Server::Connecting => (self.t("연결 중", "Connecting"), MUTED),
            Server::Failed => (self.t("연결 실패", "Failed"), BAD),
        };
        let (remote_text, remote_color) = match remote {
            Remote::Idle => (self.t("접속 대기", "Idle"), MUTED),
            Remote::Connecting => (self.t("연결 중", "Connecting"), ACCENT),
            Remote::Consent => (self.t("승인 대기", "Awaiting consent"), ACCENT),
            Remote::Active => (self.t("원격 제어 중", "Connected"), GOOD),
            Remote::ViewOnly => (self.t("보기 전용", "Viewing"), GOOD),
            Remote::Interrupted => (self.t("연결 끊김", "Interrupted"), BAD),
            Remote::AuthFailed => (self.t("인증 실패", "Authentication failed"), BAD),
            Remote::Failed => (self.t("접속 실패", "Failed"), BAD),
        };
        ui.columns(2, |cols| {
            status_column(&mut cols[0], self.t("시그널링 서버", "Signaling server"), server_color, server_text, address);
            let target = if outgoing.target.is_empty() { self.t("상대 PC 연결 전", "No remote PC") } else { &outgoing.target };
            status_column(&mut cols[1], self.t("다른 PC로 접속", "Remote connection"), remote_color, remote_text, target);
        });
        let message = self.connect_note.as_ref().filter(|_| same_server || outgoing.authority.is_empty() || self.viewer.is_some())
            .map(|note| note.text.as_str());
        let told;
        let reason = match (server, remote, message) {
            (_, Remote::AuthFailed, _) => Some(self.t("상대 PC의 비밀번호를 확인해 주세요.", "Check the remote PC’s password.")),
            (Server::Failed, _, Some(text)) if text.starts_with("timed out connecting to ") =>
                Some(self.t("서버 응답 시간이 초과되었습니다. 네트워크와 서버 주소를 확인해 주세요.", "The server timed out. Check the network and server address.")),
            (_, _, Some(text)) => {
                told = model::failure_text(text, self.lang);
                Some(told.as_str())
            }
            (Server::Failed, _, None) => Some(self.t("시그널링 서버 연결을 확인해 주세요.", "Check the signaling server connection.")),
            (Server::Connecting, _, None) if retrying => Some(self.t(
                "시그널링 서버에 연결하지 못해 다시 시도하는 중입니다.",
                "Could not reach the signaling server; trying again.",
            )),
            _ => None,
        };
        if let Some(reason) = reason {
            ui.add_space(4.0);
            Frame::new().fill(BAD_TINT).inner_margin(Margin::symmetric(10, 5)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                // Whole, on as many lines as it takes: what to do about it is at the end.
                ui.add(egui::Label::new(RichText::new(reason).color(BAD)).wrap());
            });
        }
    }

    fn home(&mut self, ui: &mut Ui, snapshot: &Snapshot) {
        ui.heading(self.t("홈", "Home"));
        ui.add_space(6.0);

        self.connect(ui);
        ui.add_space(6.0);
        match &snapshot.status {
            Some(status) => {
                self.this_machine(ui, status);
                ui.add_space(6.0);
                self.viewers(ui, status);
            }
            None => self.no_agent(ui, snapshot),
        }
    }

    fn no_agent(&mut self, ui: &mut Ui, snapshot: &Snapshot) {
        if !self.link.follows_service && !launch::user_mode() {
            self.agent_card(ui, snapshot);
            return;
        }
        if self.link.follows_service && snapshot.service.installed {
            if snapshot.service.running == Some(false) {
                self.service_card(ui, snapshot);
                return;
            }
            card(ui, |ui| {
                ui.label(RichText::new(self.t("서비스의 에이전트에 연결하지 못했습니다", "The service's agent cannot be reached")).strong());
                ui.label(self.t(
                    "서비스가 시작되면 자동으로 연결됩니다. 계속 연결되지 않으면 설정 › 에이전트에서 서비스 상태를 확인하세요.",
                    "This window connects when the service starts. If it stays disconnected, check Settings › Agent.",
                ));
                if let Some(problem) = &snapshot.problem {
                    muted(ui, problem);
                }
            });
            return;
        }
        if !launch::user_mode() {
            card(ui, |ui| {
                ui.label(RichText::new(self.t("이 PC는 아직 공유되지 않습니다", "This machine is not shared yet")).strong());
                ui.label(self.t(
                    "다른 PC로 접속할 수 있습니다. 이 PC로도 접속을 받으려면 설정 › 에이전트에서 자동 시작을 켜세요.",
                    "You can connect to other PCs. To receive connections here, enable auto-start in Settings › Agent.",
                ));
                let busy = self.service_change.is_some();
                if ui.add_enabled(!busy, primary(self.t("자동 시작 켜기", "Enable auto-start"))).clicked() {
                    self.begin_service_change(launch::ServiceChange::Install, ui.ctx());
                }
                if busy {
                    muted(ui, self.t("Windows의 확인과 설치를 기다리는 중입니다.", "Waiting for Windows to confirm, and for the change."));
                } else {
                    muted(ui, self.t("Windows가 관리자 권한을 한 번 묻습니다.", "Windows asks once for administrator rights."));
                }
                show_note(ui, &self.service_note);
            });
            return;
        }
        card(ui, |ui| {
            ui.label(RichText::new(self.t("에이전트가 실행되고 있지 않습니다", "The agent is not running")).strong());
            ui.label(self.t(
                "이 PC를 공유하거나 설정을 바꾸려면 에이전트가 필요합니다. 다른 PC로 접속하는 것은 에이전트 없이도 됩니다.",
                "The agent is needed to share this machine or change settings. Connecting to another machine works without it.",
            ));
            if let Some(problem) = &snapshot.problem {
                muted(ui, problem);
            }
            let pending = self.restart.is_some();
            let label = if self.want_admin {
                self.t("관리자 권한으로 에이전트 시작", "Start the agent as administrator")
            } else {
                self.t("에이전트 시작", "Start the agent")
            };
            if ui.add_enabled(!pending, primary(label)).clicked() {
                self.begin_restart(Start::Button, self.wanted_rights(), ui.ctx());
            }
            if pending && self.want_admin {
                muted(ui, self.t("Windows의 확인을 기다리는 중입니다.", "Waiting for Windows to confirm."));
            } else if self.want_admin {
                muted(ui, self.t(
                    "설정에서 관리자 권한 앱 조작을 허용해 두었습니다. Windows가 한 번 묻습니다.",
                    "Apps running as administrator are allowed in the settings. Windows asks once.",
                ));
            }
            show_note(ui, &self.home_note);
        });
    }

    fn this_machine(&mut self, ui: &mut Ui, status: &Status) {
        let (label, detail) = model::describe_state(status, self.lang);
        let (fill, ink) = match status.state {
            AgentState::Waiting => (GOOD_TINT, GOOD),
            AgentState::InSession | AgentState::Connecting => (ACCENT_TINT, ACCENT_DEEP),
            AgentState::Off => (QUIET_TINT, MUTED),
            AgentState::Error => (BAD_TINT, BAD),
        };
        card(ui, |ui| {
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    muted(ui, self.t("이 PC의 ID", "This machine's ID"));
                    // The agent tells the ID once the server has taken it. Until then there is
                    // none to show or to copy: one that is shown is one somebody writes down.
                    let id = (!status.device_id.is_empty()).then(|| model::format_device_id(&status.device_id));
                    match &id {
                        Some(id) => ui.label(RichText::new(id).monospace().size(34.0)),
                        None => ui.label(RichText::new(model::id_pending_note(status.sharing, self.lang)).size(17.0).color(MUTED)),
                    };
                    ui.horizontal(|ui| {
                        pill(ui, label, fill, ink);
                        if status.elevated {
                            pill(ui, self.t("관리자 권한", "Administrator"), ACCENT_TINT, ACCENT_DEEP);
                        }
                        if let Some(id) = &id {
                            self.copy_button(ui, Copied::Id, self.t("ID 복사", "Copy ID"), id);
                        }
                    });
                    ui.label(RichText::new(detail).color(MUTED));
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            let caption = self.t("원격 접속 받기", "Accept connections");
                            ui.label(RichText::new(caption).strong());
                            if switch(ui, status.sharing, status.host_supported, caption) {
                                self.link.send(Command::SetSharing(!status.sharing));
                            }
                        });
                        if !status.host_supported {
                            muted(ui, self.t("이 빌드에서는 화면을 공유할 수 없습니다.", "This build cannot share the screen."));
                        } else if status.sharing {
                            muted(ui, self.t("이 창을 닫아도 계속 접속을 받습니다.", "Stays on after this window closes."));
                        } else {
                            muted(ui, self.t("비밀번호가 맞아도 접속할 수 없습니다.", "Nobody can connect, even with the password."));
                        }
                    });
                });
            });
            show_note(ui, &self.home_note);
        });
    }

    fn viewers(&mut self, ui: &mut Ui, status: &Status) {
        card(ui, |ui| {
            ui.label(RichText::new(self.t("이 PC에 접속한 뷰어", "Viewers of this machine")).strong().size(17.0));
            if status.sessions.is_empty() {
                ui.label(RichText::new(self.t("접속 중인 뷰어가 없습니다.", "Nobody is connected.")).color(MUTED));
            }
            for session in &status.sessions {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&session.address).monospace().size(16.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let cut = Button::new(RichText::new(self.t("끊기", "Disconnect")).color(BAD).strong())
                            .fill(SURFACE)
                            .stroke(Stroke::new(1.0, BAD))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(0.0, 36.0));
                        if ui.add(cut).clicked() {
                            self.link.send(Command::Disconnect(session.session.clone()));
                        }
                    });
                });
            }
        });
    }

    fn connect(&mut self, ui: &mut Ui) {
        card(ui, |ui| {
            ui.label(RichText::new(self.t("다른 PC로 접속", "Connect to another machine")).strong().size(17.0));
            if self.pcs_loaded.elapsed() >= std::time::Duration::from_secs(2) {
                self.pcs = lampodesk_trust::pc::list(&launch::viewer_profile()).map_err(|e| e.to_string());
                self.pcs_loaded = std::time::Instant::now();
            }
            self.trusted_pcs(ui);
            let previous_id = self.peer_id.clone();
            let entered = ui.columns(2, |cols| {
                cols[0].label(self.t("상대 PC의 ID", "The other machine's ID"));
                peer_id_input(&mut cols[0], &mut self.peer_id);
                cols[1].label(self.t("접속 비밀번호", "Access password"));
                let password = password_input(&mut cols[1], &mut self.peer_password, "peer_password");
                // Enter in the password field connects, as the button would.
                submitted(&cols[1], &password)
            });
            muted(ui, self.t("저장되지 않으며 접속할 때마다 입력합니다.", "Never stored; typed for each connection."));
            if self.peer_id != previous_id { self.trust_pc = false; }
            // Always there, so that it is known to exist before an ID is typed: greyed until the ID
            // is whole, and shown as already on for a PC that is trusted.
            let trusted = self.pcs.as_ref().is_ok_and(|p| p.entries.iter().any(|pc| pc.id == model::normalize_device_id(&self.peer_id)));
            let can_trust = self.pcs.is_ok() && !trusted && model::plausible_device_id(&self.peer_id);
            if trusted {
                self.trust_pc = false;
            }
            let label = self.t(
                "이 PC를 신뢰 (다음에 다른 기기가 나오면 알려 줌)",
                "Trust this PC (and warn if another device answers later)",
            );
            ui.add_enabled_ui(can_trust, |ui| {
                let mut shown = if can_trust { self.trust_pc } else { trusted };
                if check(ui, &mut shown, label).changed() && can_trust {
                    self.trust_pc = shown;
                }
            });
            let view_only_label = self.t("보기 전용 (마우스와 키보드를 보내지 않음)", "View only (no mouse or keyboard)");
            check(ui, &mut self.view_only, view_only_label);

            let busy = self.viewer.is_some();
            let ready = self.pcs.is_ok() && !busy && model::plausible_device_id(&self.peer_id) && !self.peer_password.is_empty();
            let caption = if busy { self.t("접속 중…", "In progress…") } else { self.t("접속", "Connect") };
            let clicked = ui.add_enabled(ready, primary(caption)).clicked();
            if clicked || (entered && ready) {
                let id = model::normalize_device_id(&self.peer_id);
                self.connection = Connection::begin(model::format_device_id(&id));
                match launch::start_viewer(&id, &self.peer_password, self.view_only, self.trust_pc) {
                    Ok(viewer) => {
                        self.viewer = Some(viewer);
                        self.connect_note = None;
                    }
                    Err(e) => {
                        self.connection.ended(true);
                        self.connect_note = Some(Note::bad(format!("{e:#}")));
                    }
                }
                // The password has done its job; do not keep it in the window.
                // The choice to trust stays until a connection is made: a try that fails is
                // made again, and would otherwise go without it unnoticed.
                self.peer_password.clear();
            }
        });
    }
}

// ───────────────────────────── settings ─────────────────────────────

impl Controller {
    fn settings(&mut self, ui: &mut Ui, snapshot: &Snapshot) {
        ui.heading(self.t("설정", "Settings"));
        ui.add_space(6.0);
        let Some(saved) = &snapshot.settings else {
            card(ui, |ui| {
                ui.label(self.t("설정은 에이전트가 관리합니다. 에이전트를 먼저 시작하세요.", "The agent keeps the settings. Start it first."));
            });
            ui.add_space(6.0);
            self.agent_card(ui, snapshot);
            if cfg!(windows) && !self.link.follows_service {
                ui.add_space(6.0);
                self.service_card(ui, snapshot);
            }
            return;
        };
        let in_session = snapshot.status.as_ref().is_some_and(|s| !s.sessions.is_empty());
        let service = snapshot.agent.as_ref().is_some_and(|a| a.mode == Mode::Service);
        let mut draft = self.draft.take().unwrap_or_else(|| SettingsDraft::from_settings(saved));
        card(ui, |ui| {
            ui.label(RichText::new(self.t("연결", "Connection")).strong().size(17.0));
            ui.label(self.t("시그널링 서버 주소", "Signaling server address"));
            ui.add(TextEdit::singleline(&mut draft.signal_url).font(TextStyle::Monospace).desired_width(f32::INFINITY));
            if saved.enrolled {
                muted(ui, self.t(
                    "연결 코드로 등록한 서버입니다. 주소를 바꾸면 등록한 키는 새 주소로 보내지 않고, 원래 주소로 되돌리면 다시 씁니다.",
                    "This server was set by a connection code. At another address its key is not sent; back at this one it is used again.",
                ));
            } else {
                muted(ui, self.t(
                    "다른 PC에 있는 서버는 wss:// 주소를 씁니다. ws:// 주소는 이 PC 안의 서버에만 씁니다.",
                    "Use wss:// for a server on another machine; ws:// is for a server on this one only.",
                ));
            }
            ui.add_space(8.0);
            ui.label(self.t("연결 코드", "Connection code"));
            ui.add(TextEdit::singleline(&mut self.connection_code).password(true).char_limit(4096).desired_width(f32::INFINITY));
            muted(ui, self.t(
                "서버 관리자에게 받은 코드를 붙여 넣으세요. 서버 주소가 코드에 들어 있습니다.",
                "Paste the code the server's administrator gave you. It carries the server's address.",
            ));
            ui.horizontal(|ui| {
                let ready = model::looks_like_connection_code(&self.connection_code);
                if ui.add_enabled(ready, primary(self.t("코드 등록", "Enter code"))).clicked() {
                    self.settings_note = None;
                    // Taken out of the field as it is sent: it is not left behind in a window
                    // that may sit hidden for days, and the button cannot send it twice.
                    self.link.send(Command::Enroll(std::mem::take(&mut self.connection_code)));
                }
                if in_session {
                    muted(ui, self.t("등록하면 접속 중인 뷰어는 끊깁니다.", "Entering a code disconnects the connected viewer."));
                }
            });
        });
        ui.add_space(6.0);
        self.trusted_devices(ui, snapshot, saved);
        draft.require_consent = saved.require_consent;
        ui.add_space(6.0);
        card(ui, |ui| {
            ui.label(RichText::new(self.t("뷰어에게 허용할 것", "What viewers may do")).strong().size(17.0));
            check(ui, &mut draft.allow_input, self.t("마우스와 키보드 조작", "Use the mouse and keyboard"));
            check(ui, &mut draft.allow_clipboard, self.t("클립보드 공유", "Share the clipboard"));
            check(ui, &mut draft.allow_file_transfer, self.t("파일 받기 (다운로드 폴더에 저장)", "Receive files (into Downloads)"));
        });
        ui.add_space(6.0);
        card(ui, |ui| {
            ui.label(RichText::new(self.t("화면 전송", "Sending the screen")).strong().size(17.0));
            ui.label(self.t("초당 화면 수", "Pictures a second"));
            ui.horizontal(|ui| {
                for choice in lampodesk_control::FPS_CHOICES {
                    // A rate the display cannot show is not offered. One that was saved before
                    // the display changed stays selected, and the note below says what is sent.
                    let shown = lampodesk_control::display_shows(choice, saved.display_hz);
                    ui.add_enabled_ui(shown || draft.fps == choice, |ui| {
                        if radio(ui, draft.fps == choice, &choice.to_string()).clicked() {
                            draft.fps = choice;
                        }
                    });
                }
            });
            if !lampodesk_control::FPS_CHOICES.contains(&draft.fps) {
                muted(ui, &match self.lang {
                    Lang::Ko => format!("지금은 설정 파일에 적힌 값 {}을 씁니다.", draft.fps),
                    Lang::En => format!("The value in the configuration file, {}, is used now.", draft.fps),
                });
            }
            if let Some(note) = model::fps_note(draft.fps, saved.display_hz, self.lang) {
                ui.label(RichText::new(note).color(ACCENT_DEEP));
            } else if let Some(hz) = saved.display_hz {
                muted(ui, &match self.lang {
                    Lang::Ko => format!("이 PC의 화면은 초당 {hz}번 바뀝니다. 그보다 많이는 보낼 수 없습니다."),
                    Lang::En => format!("This display is refreshed {hz} times a second. No more than that can be sent."),
                });
            }
            muted(ui, self.t(
                "높을수록 움직임이 부드럽고, 이 PC의 그래픽 카드와 회선을 더 씁니다. 보는 쪽 화면도 그만큼 지원해야 차이가 보입니다. 그래픽 카드가 그 값을 받지 않으면 60으로 보냅니다.",
                "Higher is smoother and uses more of this machine's graphics card and of the line. The viewer's display has to show as many for it to tell. Where the graphics card does not take the rate, 60 are sent.",
            ));
        });
        ui.add_space(6.0);

        let changes = draft.changes_from(saved);
        ui.horizontal(|ui| {
            if ui.add_enabled(changes.is_some(), primary(self.t("저장", "Save"))).clicked() {
                if let Some(patch) = changes.clone() {
                    self.settings_note = None;
                    self.link.send(Command::SaveSettings(patch));
                }
            }
            if ui.add_enabled(changes.is_some(), quiet(self.t("되돌리기", "Revert"))).clicked() {
                draft = SettingsDraft::from_settings(saved);
            }
            if changes.is_some() && in_session {
                ui.label(RichText::new(self.t("저장하면 접속 중인 뷰어가 끊깁니다.", "Saving disconnects the connected viewer.")).color(BAD));
            }
        });
        show_note(ui, &self.settings_note);
        self.draft = Some(draft);

        ui.add_space(6.0);
        self.password(ui, in_session);
        ui.add_space(6.0);
        self.agent_card(ui, snapshot);

        if cfg!(windows) {
            if !self.link.follows_service {
                ui.add_space(6.0);
                self.service_card(ui, snapshot);
            }
            // The service's agent runs as SYSTEM: the switch has nothing to say about it.
            if let Some(status) = snapshot.status.as_ref().filter(|s| s.host_supported && !service && launch::user_mode()) {
                ui.add_space(6.0);
                self.rights(ui, status);
            }
        }
    }

    /// Installing and removing the Windows service, which shares this PC from Windows' start on,
    /// the lock screen and sign-in included.
    fn service_card(&mut self, ui: &mut Ui, snapshot: &Snapshot) {
        use launch::ServiceChange;
        card(ui, |ui| {
            let busy = self.service_change.is_some();
            let service = snapshot.service;
            if !self.link.follows_service {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(self.t("Windows 서비스", "Windows service")).strong().size(17.0));
                    let state = if service.installed { self.t("설치됨", "Installed") } else { self.t("설치 안 됨", "Not installed") };
                    pill(ui, state, QUIET_TINT, MUTED);
                });
                muted(ui, self.t("이 창은 별도의 시험용 에이전트를 사용합니다.", "This window uses a separate test agent."));
                if ui.add(quiet(self.t("기본 창 열기", "Open main window"))).clicked() {
                    self.service_note = launch::open_default_controller().err().map(|e| Note::bad(format!("{e:#}")));
                }
                show_note(ui, &self.service_note);
                return;
            }

            ui.label(RichText::new(self.t("에이전트", "Agent")).strong().size(17.0));
            muted(ui, self.t(
                "에이전트는 이 PC의 화면을 공유하고 설정을 보관하는 백그라운드 프로그램입니다. 이 창을 닫아도 계속 실행됩니다.",
                "The agent shares this PC and keeps its settings. It runs in the background even when you close this window.",
            ));
            if let Some(agent) = snapshot.agent.as_ref().filter(|a| a.mode == Mode::Service) {
                ui.label(RichText::new(format!("{} · {}", self.t("실행 중", "Running"), agent.agent_version)).color(GOOD).strong());
            } else {
                let state = match (service.installed, service.running) {
                    (false, _) => self.t("설치 안 됨", "Not installed"),
                    (_, Some(false)) => self.t("꺼짐", "Stopped"),
                    (_, Some(true)) => self.t("서비스에 연결 중", "Connecting to the service"),
                    _ => self.t("서비스 상태 확인 중", "Checking service status"),
                };
                ui.label(RichText::new(state).color(MUTED).strong());
            }

            if service.running == Some(true) {
                ui.horizontal(|ui| {
                    if ui.add_enabled(!busy, quiet(self.t("다시 시작", "Restart"))).clicked() {
                        self.begin_service_change(ServiceChange::Restart, ui.ctx());
                    }
                    if ui.add_enabled(!busy, quiet(self.t("끄기", "Stop"))).clicked() {
                        self.begin_service_change(ServiceChange::Stop, ui.ctx());
                    }
                });
                muted(ui, self.t(
                    "끄거나 다시 시작하면 접속 중인 뷰어가 끊깁니다. 꺼진 동안에는 원격 접속을 받을 수 없습니다.",
                    "Stopping or restarting disconnects viewers. This PC cannot receive connections while the agent is stopped.",
                ));
            } else if service.running == Some(false) && ui.add_enabled(!busy, quiet(self.t("시작", "Start"))).clicked() {
                self.begin_service_change(ServiceChange::Start, ui.ctx());
            }

            let mut automatic = service.automatic.unwrap_or(false);
            let ready = !busy && (!service.installed || service.automatic.is_some());
            let label = self.t("Windows 시작 시 에이전트 자동 시작", "Start the agent with Windows");
            let changed = ui.add_enabled_ui(ready, |ui| check(ui, &mut automatic, label).changed()).inner;
            if ready && changed {
                let change = if service.installed { ServiceChange::AutoStart(automatic) } else { ServiceChange::Install };
                self.begin_service_change(change, ui.ctx());
            }
            muted(ui, if service.installed {
                self.t(
                    "켜 두면 다음 부팅부터 로그인 전에도 원격 접속을 받을 수 있습니다. 변경할 때 Windows가 관리자 권한을 요청합니다.",
                    "When enabled, the agent starts before sign-in on the next boot. Changes require administrator approval.",
                )
            } else {
                self.t(
                    "켜면 Windows 서비스를 설치합니다. 관리자 승인 후 로그인 화면과 관리자 권한 창에도 원격 접속할 수 있습니다.",
                    "Enable this to install the Windows service with administrator approval. Viewers can then access the sign-in screen and administrator windows.",
                )
            });
            if service.installed {
                ui.collapsing(self.t("Windows 서비스 관리", "Manage Windows service"), |ui| {
                    muted(ui, self.t(
                        "서비스를 제거하면 이 PC의 공유가 중단됩니다. ID와 설정은 이 사용자의 프로필에 보관됩니다.",
                        "Removing the service ends sharing. This PC’s ID and settings are kept in your user profile.",
                    ));
                    if ui.add_enabled(!busy, quiet(self.t("서비스 제거", "Remove service"))).clicked() {
                        self.begin_service_change(ServiceChange::Uninstall, ui.ctx());
                    }
                });
            }
            if busy {
                muted(ui, self.t("Windows에서 변경을 처리하고 있습니다.", "Waiting for Windows to apply the change."));
            }
            show_note(ui, &self.service_note);
        });
    }

    /// Installs or removes the service off this thread: Windows asks first, and the agent that
    /// does it is waited for.
    fn begin_service_change(&mut self, change: launch::ServiceChange, ctx: &egui::Context) {
        let (done, outcome) = std::sync::mpsc::channel();
        let wake = ctx.clone();
        let started = std::thread::Builder::new().name("service-change".into()).spawn(move || {
            let _ = done.send(launch::change_service(change).map_err(|e| format!("{e:#}")));
            wake.request_repaint();
        });
        match started {
            Ok(_) => {
                self.service_note = None;
                self.service_change = Some((change, outcome));
            }
            Err(e) => self.service_note = Some(Note::bad(format!("{e}"))),
        }
    }

    fn deferred_service(&mut self) {
        let text = self.t(
            "이 PC로 접속을 받으려면 설정 › 에이전트에서 자동 시작을 켜세요.",
            "To receive connections on this PC, enable auto-start in Settings › Agent.",
        );
        self.toast(text);
    }

    fn watch_service_change(&mut self, ctx: &egui::Context) {
        let Some((change, outcome)) = &self.service_change else { return };
        let change = *change;
        let result = match outcome.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("the change stopped unexpectedly".to_string()),
        };
        self.service_change = None;
        match (change, result) {
            (launch::ServiceChange::Install, Ok(false)) => {
                self.service_note = Some(Note::bad(self.t(
                    "설치를 취소했습니다. 설정 › 에이전트에서 다시 시도할 수 있습니다.",
                    "Installation canceled. Try again in Settings › Agent.",
                )));
                self.deferred_service();
            }
            (_, Ok(false)) => {
                self.service_note = Some(Note::bad(self.t(
                    "관리자 권한을 받지 못해 아무것도 바꾸지 않았습니다.",
                    "Administrator rights were not given; nothing changed.",
                )));
            }
            (launch::ServiceChange::Install, Ok(true)) => {
                let text = self.t("Windows 서비스 설치를 완료했습니다.", "Windows service installed.");
                self.service_note = Some(Note { good: true, text: text.into() });
                self.toast(text);
            }
            (launch::ServiceChange::Uninstall, Ok(true)) if launch::user_mode() => {
                self.toast(self.t("서비스를 제거했습니다. 이 사용자의 에이전트를 시작합니다.", "The service is removed. This user's agent starts."));
                self.start_agent(ctx);
            }
            (launch::ServiceChange::Uninstall, Ok(true)) => {
                self.toast(self.t("서비스를 제거했습니다. 이 PC는 더 이상 공유되지 않습니다.", "The service is removed. This machine is no longer shared."));
            }
            (change, Ok(true)) => {
                use launch::ServiceChange;
                let text = match change {
                    ServiceChange::Start => self.t("에이전트를 시작했습니다.", "Agent started."),
                    ServiceChange::Stop => self.t("에이전트를 껐습니다.", "Agent stopped."),
                    ServiceChange::Restart => self.t("에이전트를 다시 시작했습니다.", "Agent restarted."),
                    ServiceChange::AutoStart(true) => self.t("자동 시작을 켰습니다.", "Auto-start enabled."),
                    ServiceChange::AutoStart(false) => self.t("자동 시작을 껐습니다.", "Auto-start disabled."),
                    _ => unreachable!(),
                };
                self.service_note = None;
                self.toast(text);
            }
            (_, Err(e)) => {
                log::warn!("changing the service: {e}");
                self.service_note = Some(Note::bad(e));
            }
        }
    }

    /// The switch for running the agent with administrator rights, and what runs now.
    fn rights(&mut self, ui: &mut Ui, status: &Status) {
        card(ui, |ui| {
            let pending = self.restart.is_some();
            ui.horizontal(|ui| {
                let caption = self.t("관리자 권한 앱 조작 허용", "Allow apps running as administrator");
                ui.label(RichText::new(caption).strong().size(17.0));
                if switch(ui, self.want_admin, !pending, caption) {
                    self.flip_administrator(status, ui.ctx());
                }
                if status.elevated {
                    pill(ui, self.t("관리자 권한으로 실행 중", "Running as administrator"), ACCENT_TINT, ACCENT_DEEP);
                } else {
                    pill(ui, self.t("일반 권한으로 실행 중", "Running with normal rights"), QUIET_TINT, MUTED);
                }
            });
            if status.elevated {
                ui.label(self.t(
                    "작업 관리자처럼 관리자 권한으로 열린 창도 뷰어가 마우스와 키보드로 조작할 수 있습니다. 이 동안 파일 받기는 꺼집니다.",
                    "Viewers can use the mouse and keyboard in windows opened as administrator, such as Task Manager. Receiving files is off meanwhile.",
                ));
            } else {
                ui.label(self.t(
                    "지금은 작업 관리자처럼 관리자 권한으로 열린 창에 뷰어의 마우스와 키보드가 전달되지 않습니다.",
                    "Windows opened as administrator, such as Task Manager, do not take viewers' mouse and keyboard now.",
                ));
            }
            muted(ui, self.t(
                "켜면 Windows가 관리자 권한을 한 번 묻고 에이전트를 다시 시작합니다. 접속 중인 뷰어는 한 번 끊기고, 같은 ID와 비밀번호로 다시 접속할 수 있습니다. 켜 둔 동안에는 에이전트를 시작할 때마다 Windows가 한 번 묻습니다. 관리자 권한으로 실행하는 동안에는 이 PC에서 같은 사용자로 실행되는 다른 프로그램도 접속 비밀번호를 읽어 관리자 권한 창을 조작할 수 있으니, 믿을 수 있는 PC에서만 켜세요.",
                "Turning it on has Windows ask once for administrator rights and restarts the agent. The viewer is disconnected once and can reconnect with the same ID and password. While it is on, Windows asks each time the agent starts. Meanwhile, other programs running as this user can read the access password and use windows opened as administrator, so turn it on only on a machine you trust.",
            ));
            if pending {
                muted(ui, self.t("Windows의 확인을 기다리는 중입니다.", "Waiting for Windows to confirm."));
            } else if self.want_admin && !status.elevated && ui.add(quiet(self.t("Windows에 다시 요청", "Ask Windows again"))).clicked() {
                self.begin_restart(Start::Retry, launch::Rights::Administrator, ui.ctx());
            }
            show_note(ui, &self.rights_note);
        });
    }

    /// Flips the switch, remembers it, and restarts the agent when what runs no longer matches.
    fn flip_administrator(&mut self, status: &Status, ctx: &egui::Context) {
        let on = !self.want_admin;
        if let Err(e) = launch::set_wants_administrator(on) {
            self.rights_note = Some(Note::bad(format!("{e:#}")));
            return;
        }
        self.want_admin = on;
        self.rights_note = None;
        if on != status.elevated {
            self.begin_restart(Start::Switch, self.wanted_rights(), ctx);
        }
    }

    fn password(&mut self, ui: &mut Ui, in_session: bool) {
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(self.t("접속 비밀번호", "Access password")).strong().size(17.0));
            });
            ui.label(RichText::new(self.t(
                "비밀번호는 다시 표시되지 않습니다. 바꾸면 접속 중인 뷰어가 모두 끊깁니다.",
                "The password is never shown again. Changing it disconnects every viewer.",
            )).color(MUTED));

            if let Some(generated) = self.generated.clone() {
                Frame::new().fill(ACCENT_TINT).corner_radius(CornerRadius::same(8)).inner_margin(Margin::same(14)).show(ui, |ui| {
                    ui.label(self.t("새 비밀번호입니다. 지금만 볼 수 있습니다.", "The new password. This is the only time it is shown."));
                    ui.label(RichText::new(&generated).monospace().size(22.0));
                    ui.horizontal(|ui| {
                        self.copy_button(ui, Copied::Password, self.t("복사", "Copy"), &generated);
                        if ui.add(quiet(self.t("확인했습니다", "I have it"))).clicked() {
                            self.generated = None;
                        }
                    });
                });
                return;
            }

            ui.label(self.t("새 비밀번호 (8자 이상)", "New password (at least 8 characters)"));
            password_input(ui, &mut self.new_password, "new_password");
            ui.label(self.t("한 번 더", "Once more"));
            password_input(ui, &mut self.new_password_again, "new_password_again");

            let typed = !self.new_password.is_empty() || !self.new_password_again.is_empty();
            let problem = model::password_problem(&self.new_password, &self.new_password_again, self.lang);
            if let (true, Some(problem)) = (typed, problem) {
                muted(ui, problem);
            }
            ui.horizontal(|ui| {
                if ui.add_enabled(problem.is_none(), primary(self.t("비밀번호 변경", "Change password"))).clicked() {
                    self.password_note = None;
                    self.link.send(Command::SetPassword(Some(self.new_password.trim().to_string())));
                }
                if ui.add(quiet(self.t("무작위로 만들고 한 번 보기", "Generate one and show it once"))).clicked() {
                    self.password_note = None;
                    self.link.send(Command::SetPassword(None));
                }
            });
            if in_session {
                muted(ui, self.t("지금 접속 중인 뷰어가 있습니다.", "A viewer is connected right now."));
            }
            show_note(ui, &self.password_note);
        });
    }
}

// ───────────────────────────── connection log ─────────────────────────────

impl Controller {
    fn log(&mut self, ui: &mut Ui, snapshot: &Snapshot) {
        ui.horizontal(|ui| {
            ui.heading(self.t("접속 기록", "Connection log"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Laid out from the right, so the last one listed ends up first.
                for (filter, label) in [
                    (LogFilter::Files, self.t("파일", "Files")),
                    (LogFilter::Refused, self.t("실패·거부", "Refused")),
                    (LogFilter::Connected, self.t("성공", "Connected")),
                    (LogFilter::All, self.t("전체", "All")),
                ] {
                    let selected = self.log_filter == filter;
                    let text = if selected { RichText::new(label).color(ACCENT_DEEP).strong() } else { RichText::new(label) };
                    let button = Button::new(text)
                        .fill(if selected { ACCENT_TINT } else { SURFACE })
                        .stroke(Stroke::new(1.0, if selected { ACCENT_DEEP } else { LINE }))
                        .corner_radius(CornerRadius::same(255))
                        .selected(selected)
                        .min_size(Vec2::new(0.0, 36.0));
                    if ui.add(button).clicked() {
                        self.log_filter = filter;
                    }
                }
            });
        });
        ui.label(RichText::new(self.t(
            "이 PC로 들어온 접속 시도입니다. 성공하지 못한 시도도 남습니다.",
            "Attempts to connect to this machine, including the ones that did not get in.",
        )).color(MUTED));
        ui.add_space(6.0);

        let Some(status) = &snapshot.status else {
            card(ui, |ui| {
                ui.label(self.t("기록은 에이전트가 보관합니다. 에이전트를 먼저 시작하세요.", "The agent keeps the log. Start it first."));
            });
            return;
        };
        let Some(log) = &snapshot.log else {
            card(ui, |ui| {
                ui.label(self.t(
                    "실행 중인 에이전트가 접속 기록을 보관하지 않는 버전입니다. 에이전트를 새 버전으로 다시 시작하세요.",
                    "The running agent is a version that keeps no connection log. Restart it with a newer one.",
                ));
            });
            return;
        };

        let now = chrono::Local::now();
        let now_unix = u64::try_from(now.timestamp()).unwrap_or(0);
        if let Some((count, addresses)) = model::recent_failures(&log.entries, now_unix) {
            self.failure_warning(ui, status, count, addresses);
            ui.add_space(6.0);
            // The warning goes away by the clock, not by anything the agent says.
            ui.ctx().request_repaint_after(std::time::Duration::from_secs(30));
        }
        show_note(ui, &self.log_note);

        let rows: Vec<_> = log.entries.iter().filter(|e| self.log_filter.admits(e)).collect();
        if rows.iter().any(|e| e.ongoing) {
            // Keeps "still on (12 min)" moving.
            ui.ctx().request_repaint_after(std::time::Duration::from_secs(20));
        }
        card(ui, |ui| {
            if rows.is_empty() {
                let nothing = if log.entries.is_empty() && !status.host_supported {
                    self.t(
                        "이 빌드에서는 화면을 공유할 수 없어 기록이 쌓이지 않습니다.",
                        "This build cannot share the screen, so nothing is logged.",
                    )
                } else if log.entries.is_empty() {
                    self.t("아직 기록이 없습니다.", "Nothing has been logged yet.")
                } else {
                    self.t("조건에 맞는 기록이 없습니다.", "Nothing matches this filter.")
                };
                ui.label(RichText::new(nothing).color(MUTED));
                return;
            }
            const GAP: f32 = 28.0;
            let column = ((ui.available_width() - GAP * 3.0) / 4.0).max(110.0);
            ScrollArea::horizontal().id_salt("log-table").show(ui, |ui| {
                egui::Grid::new("log").num_columns(4).striped(true).min_col_width(column).spacing(Vec2::new(GAP, 14.0)).show(ui, |ui| {
                    for title in [
                        self.t("시각", "When"),
                        self.t("주소", "Address"),
                        self.t("결과", "Result"),
                        self.t("시간·크기", "Duration · size"),
                    ] {
                        muted(ui, title);
                    }
                    ui.end_row();
                    for entry in rows {
                        let row = model::log_row(entry, &now, self.lang);
                        ui.label(&row.when);
                        ui.label(RichText::new(&row.address).monospace());
                        let (fill, ink) = match row.tone {
                            Tone::Good => (GOOD_TINT, GOOD),
                            Tone::Bad => (BAD_TINT, BAD),
                            Tone::Quiet => (QUIET_TINT, MUTED),
                        };
                        ui.horizontal(|ui| pill(ui, &row.result, fill, ink));
                        let duration = ui.label(RichText::new(&row.duration).color(MUTED));
                        if let Some(note) = &row.note {
                            duration.on_hover_text(note);
                        }
                        ui.end_row();
                    }
                });
            });
        });

        ui.add_space(2.0);
        muted(ui, self.t(
            "기록은 이 PC에만 저장되고 30일이 지나면 자동으로 지워집니다. 주소는 뷰어가 쓰는 공유기나 중계 서버의 주소일 수 있습니다. 받은 파일은 이름을 남기지 않고 크기와 종류, 내용의 SHA-256만 남깁니다.",
            "The log is kept on this machine only and entries are removed automatically after 30 days. An address may be that of the viewer's router or of a relay. Of a file that came in, its size, its kind and the SHA-256 of its contents are kept, and never its name.",
        ));
        if log.older > 0 {
            muted(ui, &match self.lang {
                Lang::Ko => format!("더 오래된 기록 {}건은 표시하지 않았습니다.", log.older),
                Lang::En => format!("{} older entries are not shown.", log.older),
            });
        }
    }

    fn failure_warning(&mut self, ui: &mut Ui, status: &Status, count: usize, addresses: usize) {
        Frame::new()
            .fill(WARN_TINT)
            .stroke(Stroke::new(1.0, WARN_LINE))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let text = match self.lang {
                        Lang::Ko => format!("최근 10분 동안 주소 {addresses}곳에서 비밀번호가 {count}번 틀렸습니다."),
                        Lang::En => format!("{count} wrong passwords from {addresses} address(es) in the last 10 minutes."),
                    };
                    ui.label(RichText::new(text).color(WARN).strong());
                    if status.sharing {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let off = Button::new(RichText::new(self.t("원격 접속 끄기", "Stop accepting connections")).color(WARN).strong())
                                .fill(WARN_TINT)
                                .stroke(Stroke::new(1.0, WARN))
                                .corner_radius(CornerRadius::same(8))
                                .min_size(Vec2::new(0.0, 36.0));
                            if ui.add(off).clicked() {
                                self.log_note = None;
                                self.link.send(Command::SetSharing(false));
                            }
                        });
                    }
                });
            });
    }
}

// ───────────────────────────── consent ─────────────────────────────

impl Controller {
    /// Asks about the viewer that has waited longest, over whatever page is showing.
    fn consent(&mut self, ctx: &egui::Context, snapshot: &Snapshot) {
        let waiting: &[ConsentInfo] = snapshot.status.as_ref().map(|s| s.consent_requests.as_slice()).unwrap_or(&[]);
        let Some(request) = waiting.first() else {
            self.consent_answered = None;
            self.consent_showing = None;
            self.consent_note = None;
            return;
        };
        // Counted from when this request, not the window, came up: answering one brings the
        // next one up in its place.
        if self.consent_showing.as_ref().map(|(session, _)| session.as_str()) != Some(request.session.as_str()) {
            self.trust_asking = false;
            self.consent_showing = Some((request.session.clone(), std::time::Instant::now()));
        }
        let armed = self.consent_showing.as_ref().is_some_and(|(_, since)| model::consent_armed(since.elapsed()));
        // Keeps the countdown moving.
        ctx.request_repaint_after(std::time::Duration::from_millis(250));

        let now_unix = u64::try_from(chrono::Local::now().timestamp()).unwrap_or(0);
        let left = model::seconds_left(request, now_unix);
        // "Sent" is how the buttons are told not to take a click.
        let sent = !armed || self.consent_answered.as_deref() == Some(request.session.as_str());
        let frame = Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::same(26));
        let answer = egui::Modal::new(egui::Id::unique("consent"))
            .frame(frame)
            .show(ctx, |ui| self.consent_request(ui, request, snapshot.settings.as_ref(), waiting.len() - 1, left, sent))
            .inner;
        if let Some(allow) = answer {
            self.consent_answered = Some(request.session.clone());
            self.consent_note = None;
            if let Some(device) = request.device.as_ref().filter(|_| allow && self.trust_asking) {
                self.link.send(Command::ChangeTrust(lampodesk_control::TrustChange::TrustAndAllow {
                    session: request.session.clone(), key: device.key.clone(),
                }));
            } else {
                self.link.send(Command::AnswerConsent { session: request.session.clone(), allow });
            }
        }
    }

    /// Returns the answer when one of the buttons was pressed.
    fn consent_request(
        &mut self,
        ui: &mut Ui,
        request: &ConsentInfo,
        settings: Option<&Settings>,
        others: usize,
        left: u64,
        sent: bool,
    ) -> Option<bool> {
        ui.set_width(440.0);
        ui.label(RichText::new(self.t("원격 접속 요청", "Someone wants to connect")).size(20.0).strong());
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(RichText::new(&request.address).monospace().strong());
            ui.label(self.t(
                "에서 이 PC에 접속하려고 합니다. 비밀번호는 맞게 입력했습니다.",
                "wants to connect to this machine. It has the right password.",
            ));
        });

        if let Some(device) = &request.device {
            ui.add_space(2.0);
            let standing = if request.previously_connected {
                self.t("신뢰하지 않은 기기", "Untrusted device")
            } else {
                self.t("처음 접속하는 기기", "First connection from this device")
            };
            Frame::new()
                .fill(WARN_TINT)
                .stroke(Stroke::new(1.0, WARN_LINE))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(10, 3))
                .show(ui, |ui| ui.label(RichText::new(standing).color(WARN).small()));
            let detail = format!("{} · {}", os_name(&device.os), request.address);
            device_block(ui, &device.name, &detail, &lampodesk_trust::device_code(&device.key).unwrap_or_default(), 0.0);
            ui.add_space(2.0);
        }
        if let Some(settings) = settings {
            Frame::new().fill(GROUND).corner_radius(CornerRadius::same(10)).inner_margin(Margin::same(14)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                muted(ui, self.t("허용하면 상대가 할 수 있는 것", "If you allow it, the viewer can"));
                for line in model::granted(settings, self.lang) {
                    ui.label(format!("•  {line}"));
                }
            });
        }

        if request.device.is_some() {
            let label = self.t("이 기기를 신뢰 (다음부터 묻지 않음)", "Trust this device (and do not ask again)");
            check(ui, &mut self.trust_asking, label);
        }
        ui.label(RichText::new(match self.lang {
            Lang::Ko => format!("{left}초 안에 응답하지 않으면 거부합니다."),
            Lang::En => format!("Refused unless answered within {left} s."),
        }).color(MUTED));
        if others > 0 {
            muted(ui, &match self.lang {
                Lang::Ko => format!("이 요청 뒤에 {others}건이 더 기다리고 있습니다."),
                Lang::En => format!("{others} more waiting after this one."),
            });
        }
        show_note(ui, &self.consent_note);

        let mut answer = None;
        ui.add_space(6.0);
        ui.columns(2, |columns| {
            // A button places its words as the layout around it places things: in the middle,
            // then, of buttons this wide.
            let centred = egui::Layout::top_down(egui::Align::Center);
            let deny = Button::new(RichText::new(self.t("거부", "Refuse")).color(BAD).strong())
                .fill(SURFACE)
                .stroke(Stroke::new(1.0, BAD))
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(columns[0].available_width(), 46.0));
            if columns[0].with_layout(centred, |ui| ui.add_enabled(!sent, deny)).inner.clicked() {
                answer = Some(false);
            }
            let allow = primary(self.t("허용", "Allow")).min_size(Vec2::new(columns[1].available_width(), 46.0));
            if columns[1].with_layout(centred, |ui| ui.add_enabled(!sent, allow)).inner.clicked() {
                answer = Some(true);
            }
        });
        answer
    }
}

#[cfg(test)]
mod tests {
    use lampodesk_control::{HelloReply, LogEntry, LogKind, LogReply};

    use super::*;

    #[test]
    fn password_field_uses_english_keys_and_preserves_paste() {
        use egui::{Event, Key, Modifiers};
        let ctx = egui::Context::default();
        let mut value = String::new();
        let mut edit = |events| {
            let input = egui::RawInput { events, ..Default::default() };
            let mut output = ctx.run_ui(input, |ui| password_input(ui, &mut value, "test").request_focus());
            output.textures_delta.clear();
            output.platform_output
        };
        let key = |physical_key, modifiers| Event::Key {
            key: physical_key, physical_key: Some(physical_key), pressed: true, repeat: false, modifiers,
        };
        let _ = edit(vec![]);
        let output = edit(vec![
            key(Key::A, Modifiers::NONE), Event::Text("ㅁ".into()),
            key(Key::R, Modifiers::SHIFT), Event::Text("ㄲ".into()),
            Event::Text("1!".into()), Event::Paste("한글".into()),
        ]);
        assert!(output.ime.is_none());
        assert_eq!(value, "aR1!한글");
    }

    #[test]
    fn enter_in_a_field_submits_and_tab_does_not() {
        let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        // A plain field, and the password field that types English letters.
        for (leave_with, expected, english) in [
            (egui::Key::Enter, true, false),
            (egui::Key::Tab, false, false),
            (egui::Key::Enter, true, true),
            (egui::Key::Tab, false, true),
        ] {
            let ctx = egui::Context::default();
            let mut text = String::new();
            let mut frame = |events: Vec<egui::Event>| {
                let mut seen = false;
                let input = egui::RawInput { events, ..Default::default() };
                ctx.run_ui(input, |ui| {
                    let field = if english {
                        password_input(ui, &mut text, "test")
                    } else {
                        ui.add(TextEdit::singleline(&mut text).password(true))
                    };
                    if text.is_empty() {
                        field.request_focus();
                    }
                    seen = submitted(ui, &field);
                })
                .textures_delta
                .clear();
                seen
            };
            frame(vec![]);
            assert!(!frame(vec![egui::Event::Text("secret".into())]), "typing is not submitting");
            assert_eq!(frame(vec![key(leave_with)]), expected, "{leave_with:?}");
            assert_eq!(text, "secret", "{leave_with:?} adds nothing to a one-line field");
        }
    }

    #[test]
    fn peer_id_field_groups_typing_and_paste() {
        use egui::Event::{Paste, Text};

        fn edit(ctx: &egui::Context, id: &mut String, events: Vec<egui::Event>) {
            let input = egui::RawInput { events, ..Default::default() };
            ctx.run_ui(input, |ui| peer_id_input(ui, id).request_focus()).textures_delta.clear();
        }

        let ctx = egui::Context::default();
        let mut id = String::new();
        edit(&ctx, &mut id, vec![]);
        for (key, expected) in [
            ("1", "1"), ("2", "12"), ("3", "123"), ("4", "123-4"), ("5", "123-45"),
            ("6", "123-456"), ("7", "123-456-7"), ("8", "123-456-78"), ("9", "123-456-789"),
            ("0", "123-456-789"),
        ] {
            edit(&ctx, &mut id, vec![Text(key.into())]);
            assert_eq!(id, expected);
        }
        let key = |key| egui::Event::Key {
            key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE,
        };
        // Move just past the second separator and edit both sides of it.
        edit(&ctx, &mut id, vec![key(egui::Key::ArrowLeft); 3]);
        edit(&ctx, &mut id, vec![Paste("00".into())]);
        assert_eq!(id, "123-456-789", "inserting into a full ID must also keep its suffix");
        edit(&ctx, &mut id, vec![key(egui::Key::Backspace)]);
        edit(&ctx, &mut id, vec![key(egui::Key::Backspace)]);
        assert_eq!(id, "123-457-89");
        edit(&ctx, &mut id, vec![Text("6".into())]);
        assert_eq!(id, "123-456-789");
        edit(&ctx, &mut id, vec![key(egui::Key::Delete)]);
        edit(&ctx, &mut id, vec![key(egui::Key::Delete)]);
        assert_eq!(id, "123-456-89");
        // Select the first three digits; the extra pasted digits must not displace the suffix.
        edit(&ctx, &mut id, vec![key(egui::Key::Home)]);
        let select_right = egui::Event::Key {
            key: egui::Key::ArrowRight, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::SHIFT,
        };
        edit(&ctx, &mut id, vec![select_right; 3]);
        edit(&ctx, &mut id, vec![Paste("987654".into())]);
        assert_eq!(id, "987-645-689");
        for (pasted, expected) in [
            ("123-456-789", "123-456-789"), ("123456789", "123-456-789"),
            ("123 456 789", "123-456-789"), ("  123 456 789 000  ", "123-456-789"),
            ("한1a2-3 4", "123-4"), ("office-pc", ""),
        ] {
            let ctx = egui::Context::default();
            let mut id = String::new();
            edit(&ctx, &mut id, vec![]);
            edit(&ctx, &mut id, vec![Paste(pasted.into())]);
            assert_eq!(id, expected);
        }

        // Typing the separator by hand does not double it.
        let ctx = egui::Context::default();
        let mut id = String::new();
        edit(&ctx, &mut id, vec![]);
        for key in ["1", "2", "3", "-", "4", "5", "6", "-", "-", "7", "8", "9"] {
            edit(&ctx, &mut id, vec![Text(key.into())]);
        }
        assert_eq!(id, "123-456-789");

        // A whole ID pasted over part of one, or after a whole one, replaces it.
        for before in ["12", "123-4", "987-654-321"] {
            let ctx = egui::Context::default();
            let mut id = String::new();
            edit(&ctx, &mut id, vec![]);
            edit(&ctx, &mut id, vec![Text(before.into())]);
            edit(&ctx, &mut id, vec![Paste("123–123–123".into())]);
            assert_eq!(id, "123-123-123", "pasted after {before:?}");
            // The cursor is at the end: what is typed next goes after the ID.
            edit(&ctx, &mut id, vec![key(egui::Key::Backspace)]);
            assert_eq!(id, "123-123-12", "pasted after {before:?}");
        }
    }

    fn entry(kind: LogKind, seconds_ago: u64) -> LogEntry {
        let now = u64::try_from(chrono::Local::now().timestamp()).unwrap();
        LogEntry {
            device: None,
            kind,
            at_unix: now - seconds_ago,
            address: "203.0.113.24".into(),
            ongoing: false,
            ended_unix: None,
            reason: None,
            recent_failures: None,
            bytes: None,
            file_kind: None,
            sha256: None,
        }
    }

    fn snapshot(log: Option<LogReply>) -> Snapshot {
        Snapshot {
            agent: Some(HelloReply { protocol: 1, agent_version: "0.1.0".into(), mode: Mode::User }),
            problem: None,
            status: Some(Status {
                state: AgentState::InSession,
                detail: None,
                device_id: "123456789".into(),
                signal_url: "wss://signal.example.com".into(),
                sharing: true,
                host_supported: true,
                sessions: Vec::new(),
                consent_requests: Vec::new(),
                agent_version: "0.1.0".into(),
                mode: Mode::User,
                elevated: false,
            }),
            settings: None,
            devices: None,
            devices_error: None,
            update_required: false,
            log,
            outcome: None,
            service: Default::default(),
        }
    }

    /// Draws the page a few times without a window, as a real frame would.
    fn draw(controller: &mut Controller, snapshot: &Snapshot) {
        let ctx = egui::Context::default();
        for _ in 0..3 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| controller.log(ui, snapshot));
            // Nothing is painted here, so the font texture has nowhere to go.
            output.textures_delta.clear();
        }
    }

    #[test]
    fn the_first_run_buttons_return_the_selected_action() {
        use egui::{Event, Modifiers, PointerButton, RawInput};
        for (lang, text, choice) in [
            (Lang::Ko, "나중에", ServiceChoice::Later),
            (Lang::Ko, "자동 시작 켜기", ServiceChoice::Enable),
            (Lang::En, "Later", ServiceChoice::Later),
            (Lang::En, "Enable auto-start", ServiceChoice::Enable),
        ] {
            let ctx = egui::Context::default();
            apply_style(&ctx);
            let mut icon = None;
            let mut render = |events| {
                let mut result = None;
                let mut frame = ctx.run_ui(RawInput { events, ..Default::default() }, |ui| {
                    result = service_offer(ui.ctx(), lang, &mut icon);
                });
                frame.textures_delta.clear();
                (result, frame.shapes)
            };
            for _ in 0..3 {
                assert_eq!(render(vec![]).0, None);
            }
            let pos = render(vec![]).1.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.text() == text => Some(t.pos + t.galley.size() * 0.5),
                _ => None,
            }).expect("first-run button");
            let click = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
            render(vec![Event::PointerMoved(pos), click(true)]);
            assert_eq!(render(vec![click(false)]).0, Some(choice));
        }
    }

    #[test]
    fn a_fixed_profile_reports_the_service_but_leaves_changes_to_the_main_window() {
        let path = std::env::temp_dir().join(format!("ldk-service-card-{}", std::process::id()));
        let link = Link::start(crate::link::Endpoint::Fixed(path), || {});
        let mut controller = Controller::new(link, Lang::En);
        let ctx = egui::Context::default();
        for installed in [false, true] {
            let snapshot = Snapshot { service: lampodesk_control::ServiceInfo { installed, ..Default::default() }, ..Snapshot::default() };
            let mut frame = ctx.run_ui(egui::RawInput::default(), |ui| controller.service_card(ui, &snapshot));
            frame.textures_delta.clear();
            let labels: Vec<_> = frame.shapes.iter().filter_map(|shape| match &shape.shape {
                egui::Shape::Text(t) => Some(t.galley.text()),
                _ => None,
            }).collect();
            assert!(labels.contains(&if installed { "Installed" } else { "Not installed" }));
            assert!(labels.contains(&"Open main window"));
            assert!(!labels.contains(&"Install the service") && !labels.contains(&"Remove the service"));
        }
    }

    #[test]
    fn the_settings_page_draws_with_a_connection_code_and_without_one() {
        let nowhere = std::env::temp_dir().join(format!("ldk-ui-settings-{}", std::process::id()));
        for lang in [Lang::Ko, Lang::En] {
            for enrolled in [false, true] {
                let mut snapshot = snapshot(None);
                snapshot.settings = Some(Settings {
                    signal_url: "wss://signal.example.com".into(),
                    allow_input: true,
                    allow_clipboard: true,
                    allow_file_transfer: true,
                    require_consent: false,
                    enrolled,
                    // Saved for a display that showed more than this one does.
                    fps: 120,
                    display_hz: Some(60),
                });
                let mut controller = Controller::new(Link::start(crate::link::Endpoint::Fixed(nowhere.clone()), || {}), lang);
                if enrolled {
                    let viewer = lampodesk_trust::Device { key: "A".repeat(43), name: "Office".into(), os: "test".into() };
                    let mut history = lampodesk_trust::HostDevices::default();
                    history.connected(viewer.clone(), 1, false).unwrap();
                    snapshot.devices = Some(("6668-7AAD-F862-BD77".into(), history.entries));
                    controller.device_picker = Some((true, HashSet::from([viewer.key])));
                }
                // Half typed, and typed whole: the button is drawn disabled and enabled.
                for code in ["", "LD1.abc", &format!("LD1.{}", "a".repeat(80))] {
                    controller.connection_code = code.to_string();
                    let ctx = egui::Context::default();
                    for _ in 0..3 {
                        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| controller.settings(ui, &snapshot));
                        output.textures_delta.clear();
                    }
                }
                // Drawing sends nothing and keeps what was typed.
                assert_eq!(controller.connection_code.len(), 84);
                assert_eq!(controller.device_picker.is_some(), enrolled);
                assert!(!snapshot.settings.as_ref().unwrap().require_consent);
            }
        }
    }

    #[test]
    fn a_waiting_viewer_is_asked_about_until_the_agent_drops_it() {
        let nowhere = std::env::temp_dir().join(format!("ldk-ui-consent-{}", std::process::id()));
        let now = u64::try_from(chrono::Local::now().timestamp()).unwrap();
        let request = |session: &str, left: u64| ConsentInfo {
            previously_connected: false,
            device: Some(lampodesk_trust::Device { key: "A".repeat(43), name: "Test viewer".into(), os: "test".into() }),
            session: session.into(),
            address: "2001:db8:1f:3a:9abc:def0:1234:5678".into(),
            expires_unix: now + left,
        };
        let asking = |requests: Vec<ConsentInfo>| {
            let mut snapshot = snapshot(None);
            snapshot.status.as_mut().unwrap().consent_requests = requests;
            snapshot.settings = Some(Settings {
                signal_url: "wss://signal.example.com".into(),
                allow_input: true,
                allow_clipboard: true,
                allow_file_transfer: true,
                require_consent: true,
                enrolled: false,
                fps: 60,
                display_hz: None,
            });
            snapshot
        };
        let draw = |controller: &mut Controller, snapshot: &Snapshot| {
            let ctx = egui::Context::default();
            let first = snapshot.status.as_ref().unwrap().consent_requests.first();
            let new_request = first.is_some_and(|r| Some(r.session.as_str()) != controller.consent_seen.as_deref());
            for frame in 0..3 {
                let logic = ctx.run_logic(&egui::RawInput::default(), |ctx| controller.attend_to_consent(ctx, snapshot));
                let commands = logic.viewport_commands.get(&egui::ViewportId::ROOT).map(Vec::as_slice).unwrap_or_default();
                // A hidden window only runs logic. Restore and focus it once, without needing a paint.
                for command in [egui::ViewportCommand::Visible(true), egui::ViewportCommand::Minimized(false), egui::ViewportCommand::Focus] {
                    assert_eq!(commands.contains(&command), new_request && frame == 0);
                }
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| controller.consent(ui.ctx(), snapshot));
                output.textures_delta.clear();
            }
        };
        for lang in [Lang::Ko, Lang::En] {
            let mut controller = Controller::new(Link::start(crate::link::Endpoint::Fixed(nowhere.clone()), || {}), lang);
            draw(&mut controller, &asking(vec![request("s1", 30), request("s2", 12)]));
            assert_eq!(controller.consent_seen.as_deref(), Some("s1"), "the one that has waited longest comes first");
            // Past its time, and with the settings not loaded yet.
            let mut late = asking(vec![request("s2", 0)]);
            late.settings = None;
            draw(&mut controller, &late);
            assert_eq!(controller.consent_seen.as_deref(), Some("s2"));
            // The agent no longer lists anyone: the window forgets the request.
            controller.consent_answered = Some("s2".into());
            draw(&mut controller, &asking(Vec::new()));
            assert_eq!((controller.consent_seen.clone(), controller.consent_answered.clone()), (None, None));
        }
    }

    #[test]
    fn the_log_page_draws_whatever_the_agent_sends() {
        let nowhere = std::env::temp_dir().join(format!("ldk-ui-no-agent-{}", std::process::id()));
        let full = LogReply {
            entries: vec![
                LogEntry { recent_failures: Some(3), ..entry(LogKind::AuthFailed, 60) },
                LogEntry { recent_failures: Some(2), ..entry(LogKind::AuthFailed, 120) },
                LogEntry { recent_failures: Some(1), ..entry(LogKind::AuthFailed, 180) },
                LogEntry { ongoing: true, ..entry(LogKind::Session, 600) },
                LogEntry {
                    ended_unix: Some(1),
                    reason: Some("viewer disconnected".into()),
                    address: "2001:db8:1f:3a:9abc:def0:1234:5678".into(),
                    ..entry(LogKind::Session, 90_000)
                },
                entry(LogKind::Session, 400 * 86_400),
                entry(LogKind::Other, 5),
                LogEntry {
                    bytes: Some(3_565_158),
                    file_kind: Some("pdf".into()),
                    sha256: Some("ab".repeat(32)),
                    ..entry(LogKind::FileReceived, 30)
                },
                LogEntry { bytes: Some(u64::MAX), reason: Some("cancelled".into()), ..entry(LogKind::FileReceived, 20) },
                entry(LogKind::FileReceived, 10),
                LogEntry { at_unix: u64::MAX, ..entry(LogKind::AuthFailed, 0) },
            ],
            older: 12,
        };
        for lang in [Lang::Ko, Lang::En] {
            let mut controller = Controller::new(Link::start(crate::link::Endpoint::Fixed(nowhere.clone()), || {}), lang);
            for filter in [LogFilter::All, LogFilter::Connected, LogFilter::Refused, LogFilter::Files] {
                controller.log_filter = filter;
                draw(&mut controller, &snapshot(Some(full.clone())));
            }
            draw(&mut controller, &snapshot(Some(LogReply::default())));
            // An agent too old to keep a log, and no agent at all.
            draw(&mut controller, &snapshot(None));
            draw(&mut controller, &Snapshot::default());
        }
    }
}
