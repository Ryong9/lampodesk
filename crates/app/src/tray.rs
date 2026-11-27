//! The tray icon: what this machine is doing at a glance, and the few things worth doing without
//! opening the window.
//!
//! The controller keeps running behind the icon when its window is closed, which is what lets it
//! ask about a viewer that wants in.

use chrono::{DateTime, TimeZone, Timelike};
use lampodesk_control::AgentState;

use crate::link::Snapshot;
use crate::model::{self, Lang};

/// What the icon's colour says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mood {
    NoAgent,
    Off,
    Connecting,
    Waiting,
    InSession,
    Error,
    /// A viewer waits to be let in.
    Asking,
}

/// Everything the icon and its menu show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayModel {
    pub mood: Mood,
    pub headline: String,
    /// Who is connected, or why sharing does not work.
    pub detail: Option<String>,
    /// This machine's ID as shown and copied, when an agent is there to say it.
    pub device_id: Option<String>,
    pub sharing: bool,
    /// Whether the sharing switch can be used at all.
    pub can_share: bool,
    /// The sessions "disconnect all" would end.
    pub sessions: Vec<String>,
}

pub fn model_of<Tz: TimeZone>(snapshot: &Snapshot, now: &DateTime<Tz>, lang: Lang) -> TrayModel {
    let Some(status) = &snapshot.status else {
        return TrayModel {
            mood: Mood::NoAgent,
            headline: lang.pick("에이전트 없음", "No agent").to_string(),
            detail: None,
            device_id: None,
            sharing: false,
            can_share: false,
            sessions: Vec::new(),
        };
    };
    let (label, explanation) = model::describe_state(status, lang);
    let asking = status.consent_requests.len();
    let viewers = status.sessions.len();
    let (mood, headline, detail) = if asking > 0 {
        let headline = match lang {
            Lang::Ko => format!("접속 요청 {asking}건 대기 중"),
            Lang::En => format!("{asking} waiting to be let in"),
        };
        (Mood::Asking, headline, Some(status.consent_requests[0].address.clone()))
    } else {
        match status.state {
            AgentState::Off => (Mood::Off, label.to_string(), None),
            AgentState::Connecting => (Mood::Connecting, label.to_string(), None),
            AgentState::Waiting => (Mood::Waiting, label.to_string(), None),
            AgentState::Error => (Mood::Error, label.to_string(), Some(explanation)),
            AgentState::InSession => {
                let headline = match lang {
                    Lang::Ko => format!("{label} · 뷰어 {viewers}명"),
                    Lang::En => format!("{label} · {viewers} viewer(s)"),
                };
                let detail = status.sessions.first().map(|first| {
                    let since = i64::try_from(first.started_unix)
                        .ok()
                        .and_then(|at| now.timezone().timestamp_opt(at, 0).single())
                        .map(|at| format!("{:02}:{:02}", at.hour(), at.minute()));
                    match (since, lang) {
                        (Some(since), Lang::Ko) => format!("{} · {since}부터", first.address),
                        (Some(since), Lang::En) => format!("{} · since {since}", first.address),
                        (None, _) => first.address.clone(),
                    }
                });
                (Mood::InSession, headline, detail)
            }
        }
    };
    TrayModel {
        mood,
        headline,
        detail,
        device_id: Some(model::format_device_id(&status.device_id)),
        sharing: status.sharing,
        can_share: status.host_supported,
        sessions: status.sessions.iter().map(|s| s.session.clone()).collect(),
    }
}

/// What was chosen from the tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Open,
    DisconnectAll,
    /// Sharing was switched to this: what the menu's tick said once it was clicked.
    SetSharing(bool),
    CopyId,
    Quit,
}

fn colour(mood: Mood) -> [u8; 3] {
    match mood {
        Mood::NoAgent => [0xA0, 0xA6, 0xB2],
        Mood::Off | Mood::Connecting => [0x6B, 0x72, 0x83],
        Mood::Waiting => [0x0B, 0x6B, 0x4F],
        Mood::InSession => [0x33, 0x40, 0xB8],
        Mood::Error => [0xB3, 0x26, 0x1E],
        Mood::Asking => [0xB2, 0x6A, 0x00],
    }
}

/// The icon as `size` × `size` RGBA pixels: a rounded square in the mood's colour with a white
/// screen on a stand.
pub fn icon_rgba(mood: Mood, size: u32) -> Vec<u8> {
    const SAMPLES: u32 = 4;
    let [r, g, b] = colour(mood);
    // Everything below is in units of the icon's side, so it scales with `size`.
    let inside_tile = |x: f32, y: f32| {
        let radius = 0.22;
        let (dx, dy) = ((x - 0.5).abs() - (0.5 - radius), (y - 0.5).abs() - (0.5 - radius));
        dx.max(0.0).hypot(dy.max(0.0)) <= radius
    };
    let inside_glyph = |x: f32, y: f32| {
        let within = |x0: f32, y0: f32, x1: f32, y1: f32| (x0..=x1).contains(&x) && (y0..=y1).contains(&y);
        let screen = within(0.20, 0.24, 0.80, 0.62) && !within(0.28, 0.32, 0.72, 0.54);
        screen || within(0.46, 0.62, 0.54, 0.72) || within(0.34, 0.72, 0.66, 0.79)
    };
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let (mut tile, mut glyph) = (0u32, 0u32);
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let x = (px as f32 + (sx as f32 + 0.5) / SAMPLES as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / SAMPLES as f32) / size as f32;
                    if inside_tile(x, y) {
                        tile += 1;
                        glyph += inside_glyph(x, y) as u32;
                    }
                }
            }
            let total = (SAMPLES * SAMPLES) as f32;
            let white = if tile == 0 { 0.0 } else { glyph as f32 / tile as f32 };
            let mix = |c: u8| (c as f32 + (255.0 - c as f32) * white).round() as u8;
            pixels.extend_from_slice(&[mix(r), mix(g), mix(b), (tile as f32 / total * 255.0).round() as u8]);
        }
    }
    pixels
}

/// Makes the controller the active application, so that its window can come to the front.
///
/// macOS only lets the active application put a window in front of another application's, and
/// choosing something from the menu bar icon does not make this one active. Asking the window
/// for focus is not enough either: showing it makes it the key window of an application that is
/// still in the background, after which the toolkit sees a focused window and does nothing more.
#[cfg(target_os = "macos")]
pub fn activate_app() {
    // Only the main thread may talk to AppKit; the app's logic runs there.
    if let Some(main_thread) = objc2::MainThreadMarker::new() {
        let app = objc2_app_kit::NSApplication::sharedApplication(main_thread);
        // The replacement, `activate`, only asks, and the system may leave the other
        // application in front. A window that was asked for must come.
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
    }
}

/// Elsewhere, asking the window for focus is all it takes.
#[cfg(not(target_os = "macos"))]
pub fn activate_app() {}

#[cfg(any(windows, target_os = "macos"))]
pub use native::Tray;

#[cfg(any(windows, target_os = "macos"))]
mod native {
    use std::sync::mpsc::{channel, Receiver};

    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

    use super::{icon_rgba, Action, Mood, TrayModel};
    use crate::model::Lang;

    const ICON_SIZE: u32 = 32;

    pub struct Tray {
        icon: TrayIcon,
        lang: Lang,
        headline: MenuItem,
        detail: MenuItem,
        id_line: MenuItem,
        open: MenuItem,
        disconnect: MenuItem,
        sharing: CheckMenuItem,
        copy_id: MenuItem,
        quit: MenuItem,
        chosen: Receiver<Chosen>,
        /// What the icon and menu currently say, so that they are only touched when it changes.
        shown: Option<TrayModel>,
    }

    enum Chosen {
        Item(MenuId),
        /// The icon itself was clicked.
        Icon,
    }

    #[cfg(all(test, windows))]
    #[test]
    #[ignore = "requires a Windows desktop with a notification area"]
    fn a_rejected_sharing_toggle_restores_the_native_menu_check() {
        use super::model_of;
        use super::tests::snapshot;
        use crate::link::Snapshot;
        use lampodesk_control::AgentState;

        let mut tray = Tray::new(Lang::Ko, || {}).unwrap();
        let now = chrono::Local::now();
        let model = model_of(&Snapshot::default(), &now, Lang::Ko);
        tray.show(&model);
        assert_eq!(tray.headline.text(), "에이전트 없음");
        assert!(!tray.sharing.is_enabled());
        assert!(!tray.disconnect.is_enabled());

        let (tx, rx) = channel();
        tray.chosen = rx;
        for state in [AgentState::Off, AgentState::Waiting] {
            let model = model_of(&snapshot(state), &now, Lang::Ko);
            tray.show(&model);
            assert_eq!(tray.id_line.text(), "이 PC의 ID 123-456-789");
            assert!(tray.sharing.is_enabled());
            assert_eq!(tray.sharing.is_checked(), model.sharing);

            // Windows toggles the native menu before dispatching the action.
            tray.sharing.set_checked(!model.sharing);
            tx.send(Chosen::Item(tray.sharing.id().clone())).unwrap();
            assert_eq!(tray.actions(), vec![Action::SetSharing(!model.sharing)]);
            // A rejected command leaves the agent snapshot identical to the previous one.
            tray.show(&model);
            assert_eq!(tray.sharing.is_checked(), model.sharing);
        }
    }

    fn image(mood: Mood) -> Option<Icon> {
        Icon::from_rgba(icon_rgba(mood, ICON_SIZE), ICON_SIZE, ICON_SIZE).ok()
    }

    impl Tray {
        /// Puts the icon up. Must be called on the main thread once the event loop runs. `wake`
        /// is called, possibly from another thread, whenever something was chosen: the window
        /// may be hidden and not running at all.
        pub fn new(lang: Lang, wake: impl Fn() + Send + Sync + 'static) -> Result<Self, String> {
            let t = |ko: &'static str, en: &'static str| lang.pick(ko, en);
            let headline = MenuItem::new("lampodesk", false, None);
            let detail = MenuItem::new(" ", false, None);
            let id_line = MenuItem::new(" ", false, None);
            let open = MenuItem::new(t("lampodesk 열기", "Open lampodesk"), true, None);
            let disconnect = MenuItem::new(t("모든 세션 끊기", "Disconnect everyone"), false, None);
            let sharing = CheckMenuItem::new(t("원격 접속 받기", "Accept connections"), false, false, None);
            let copy_id = MenuItem::new(t("ID 복사", "Copy ID"), false, None);
            let quit = MenuItem::new(
                t("컨트롤러 종료 (에이전트는 계속 실행)", "Quit the controller (the agent keeps running)"),
                true,
                None,
            );
            let menu = Menu::new();
            menu.append_items(&[
                &headline,
                &detail,
                &id_line,
                &PredefinedMenuItem::separator(),
                &open,
                &disconnect,
                &sharing,
                &copy_id,
                &PredefinedMenuItem::separator(),
                &quit,
            ])
            .map_err(|e| format!("building the tray menu: {e}"))?;

            let (tx, chosen) = channel();
            let wake = std::sync::Arc::new(wake);
            let (menu_tx, menu_wake) = (tx.clone(), wake.clone());
            let on_menu: std::sync::Arc<dyn Fn(MenuEvent) + Send + Sync> = std::sync::Arc::new(move |event: MenuEvent| {
                let _ = menu_tx.send(Chosen::Item(event.id));
                menu_wake();
            });
            MenuEvent::set_event_handler(Some(on_menu));
            TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
                // On Windows the menu is on the right button and the left one opens the window,
                // as tray icons there do. On macOS a click shows the menu and nothing else.
                let opens = cfg!(windows)
                    && matches!(
                        event,
                        TrayIconEvent::Click {
                            button: tray_icon::MouseButton::Left,
                            button_state: tray_icon::MouseButtonState::Up,
                            ..
                        } | TrayIconEvent::DoubleClick { button: tray_icon::MouseButton::Left, .. }
                    );
                if opens {
                    let _ = tx.send(Chosen::Icon);
                    wake();
                }
            }));

            let mut builder = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip("lampodesk")
                .with_menu_on_left_click(cfg!(target_os = "macos"));
            if let Some(icon) = image(Mood::NoAgent) {
                builder = builder.with_icon(icon);
            }
            let icon = builder.build().map_err(|e| format!("creating the tray icon: {e}"))?;
            Ok(Self { icon, lang, headline, detail, id_line, open, disconnect, sharing, copy_id, quit, chosen, shown: None })
        }

        /// Makes the icon and the menu say `model`.
        pub fn show(&mut self, model: &TrayModel) {
            if self.shown.as_ref() == Some(model) {
                return;
            }
            if self.shown.as_ref().map(|shown| shown.mood) != Some(model.mood) {
                if let Err(e) = self.icon.set_icon(image(model.mood)) {
                    log::warn!("could not change the tray icon: {e}");
                }
            }
            let _ = self.icon.set_tooltip(Some(format!("lampodesk — {}", model.headline)));
            self.headline.set_text(&model.headline);
            // An empty title is not a menu line everywhere; a space is.
            self.detail.set_text(model.detail.as_deref().unwrap_or(" "));
            self.id_line.set_text(match (&model.device_id, self.lang) {
                (Some(id), Lang::Ko) => format!("이 PC의 ID {id}"),
                (Some(id), Lang::En) => format!("This machine's ID {id}"),
                (None, _) => " ".to_string(),
            });
            self.disconnect.set_enabled(!model.sessions.is_empty());
            self.sharing.set_enabled(model.can_share);
            self.sharing.set_checked(model.sharing);
            self.copy_id.set_enabled(model.device_id.is_some());
            self.shown = Some(model.clone());
        }

        /// What was chosen since the last call. Ask before the next `show`, which puts the
        /// tick back to what the agent says.
        pub fn actions(&mut self) -> Vec<Action> {
            let mut actions = Vec::new();
            while let Ok(chosen) = self.chosen.try_recv() {
                let action = match chosen {
                    Chosen::Icon => Some(Action::Open),
                    Chosen::Item(id) if id == *self.open.id() => Some(Action::Open),
                    Chosen::Item(id) if id == *self.disconnect.id() => Some(Action::DisconnectAll),
                    Chosen::Item(id) if id == *self.copy_id.id() => Some(Action::CopyId),
                    Chosen::Item(id) if id == *self.quit.id() => Some(Action::Quit),
                    Chosen::Item(id) if id == *self.sharing.id() => {
                        // Clicking flips the tick by itself, so the tick now says what was
                        // asked for. That is not always the opposite of what the agent is
                        // doing: a menu held open goes stale, since nothing here runs while it
                        // is up. From here on the tick should say what the agent says, so put
                        // that back at the next `show`.
                        self.shown = None;
                        Some(Action::SetSharing(self.sharing.is_checked()))
                    }
                    Chosen::Item(_) => None,
                };
                actions.extend(action);
            }
            actions
        }
    }
}

/// Where there is no tray, the controller is its window and nothing more.
#[cfg(not(any(windows, target_os = "macos")))]
pub struct Tray;

#[cfg(not(any(windows, target_os = "macos")))]
impl Tray {
    pub fn new(_lang: Lang, _wake: impl Fn() + Send + Sync + 'static) -> Result<Self, String> {
        Err("no tray icon on this platform".into())
    }

    pub fn show(&mut self, _model: &TrayModel) {}

    pub fn actions(&mut self) -> Vec<Action> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;
    use lampodesk_control::{ConsentInfo, Mode, SessionInfo, Status};

    use super::*;

    fn now() -> DateTime<FixedOffset> {
        FixedOffset::east_opt(9 * 3600).unwrap().with_ymd_and_hms(2026, 11, 26, 14, 40, 0).unwrap()
    }

    pub(super) fn snapshot(state: AgentState) -> Snapshot {
        Snapshot {
            status: Some(Status {
                state,
                detail: None,
                device_id: "123456789".into(),
                signal_url: "wss://signal.example.com".into(),
                sharing: state != AgentState::Off,
                host_supported: true,
                sessions: Vec::new(),
                consent_requests: Vec::new(),
                agent_version: "0.1.0".into(),
                mode: Mode::User,
            }),
            ..Snapshot::default()
        }
    }

    #[test]
    fn without_an_agent_the_tray_offers_only_the_window() {
        let model = model_of(&Snapshot::default(), &now(), Lang::Ko);
        assert_eq!((model.mood, model.headline.as_str()), (Mood::NoAgent, "에이전트 없음"));
        assert!(!model.can_share && model.device_id.is_none() && model.sessions.is_empty());
    }

    #[test]
    fn each_state_has_its_own_mood_and_words() {
        for (state, mood) in [
            (AgentState::Off, Mood::Off),
            (AgentState::Connecting, Mood::Connecting),
            (AgentState::Waiting, Mood::Waiting),
            (AgentState::Error, Mood::Error),
        ] {
            let model = model_of(&snapshot(state), &now(), Lang::En);
            assert_eq!(model.mood, mood);
            assert!(!model.headline.is_empty());
            assert_eq!(model.device_id.as_deref(), Some("123-456-789"));
            assert_eq!(model.sharing, state != AgentState::Off);
        }
        let mut failed = snapshot(AgentState::Error);
        failed.status.as_mut().unwrap().detail = Some("device id is owned by another host".into());
        assert_eq!(model_of(&failed, &now(), Lang::Ko).detail.as_deref(), Some("device id is owned by another host"));
    }

    #[test]
    fn a_session_says_who_and_since_when() {
        let mut in_session = snapshot(AgentState::InSession);
        let started = (now().timestamp() - 14 * 60) as u64;
        in_session.status.as_mut().unwrap().sessions = vec![
            SessionInfo { session: "s1".into(), address: "203.0.113.24".into(), started_unix: started },
            SessionInfo { session: "s2".into(), address: "203.0.113.25".into(), started_unix: started + 60 },
        ];
        let model = model_of(&in_session, &now(), Lang::Ko);
        assert_eq!(model.mood, Mood::InSession);
        assert_eq!(model.headline, "세션 중 · 뷰어 2명");
        assert_eq!(model.detail.as_deref(), Some("203.0.113.24 · 14:26부터"));
        assert_eq!(model.sessions, vec!["s1", "s2"], "disconnect all ends every one of them");
    }

    #[test]
    fn someone_asking_to_be_let_in_comes_before_everything_else() {
        let mut asking = snapshot(AgentState::InSession);
        asking.status.as_mut().unwrap().consent_requests =
            vec![ConsentInfo { session: "s9".into(), address: "198.51.100.7".into(), expires_unix: 0 }];
        let model = model_of(&asking, &now(), Lang::Ko);
        assert_eq!((model.mood, model.headline.as_str()), (Mood::Asking, "접속 요청 1건 대기 중"));
        assert_eq!(model.detail.as_deref(), Some("198.51.100.7"));
    }

    #[test]
    fn the_icon_is_a_coloured_tile_with_a_white_screen() {
        let size = 32;
        let pixel = |pixels: &[u8], x: u32, y: u32| {
            let at = ((y * size + x) * 4) as usize;
            [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
        };
        let waiting = icon_rgba(Mood::Waiting, size);
        assert_eq!(waiting.len(), (size * size * 4) as usize);
        assert_eq!(pixel(&waiting, 0, 0)[3], 0, "the corners are cut off");
        assert_eq!(pixel(&waiting, 16, 3), [0x0B, 0x6B, 0x4F, 255], "the tile is the mood's colour");
        assert_eq!(pixel(&waiting, 16, 9), [255, 255, 255, 255], "the top edge of the screen is white");
        assert_eq!(pixel(&waiting, 16, 14), [0x0B, 0x6B, 0x4F, 255], "the screen is hollow");

        // Moods that mean different things do not look the same.
        let distinct = [Mood::NoAgent, Mood::Off, Mood::Waiting, Mood::InSession, Mood::Error, Mood::Asking];
        for (i, a) in distinct.iter().enumerate() {
            for b in &distinct[i + 1..] {
                assert_ne!(icon_rgba(*a, size), icon_rgba(*b, size), "{a:?} and {b:?}");
            }
        }
    }
}
