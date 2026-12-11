//! One startup choice per user. The OS remains the source of truth for the current setting.
use super::*;
use std::path::PathBuf;
#[cfg(any(windows, test))]
use std::fs;

pub(super) struct Prompt {
    marker: PathBuf,
    icon: egui::TextureHandle,
    error: bool,
    first: bool,
}

impl Controller {
    pub fn offer_login_start(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        if !launch::SERVICE_ONLY || !self.link.follows_service {
            return;
        }
        #[cfg(windows)]
        let marker = lampodesk_control::default_endpoint().with_file_name("service-choice-seen");
        #[cfg(target_os = "macos")]
        let marker = lampodesk_control::default_endpoint().with_file_name("login-start-answered");
        #[cfg(target_os = "macos")]
        let answered = preferences::load_or_migrate(preferences::LOGIN_ANSWERED, &marker).as_deref() == Some("1");
        #[cfg(windows)]
        let answered = marker.exists();
        if answered {
            return;
        }
        #[cfg(windows)]
        let enabled = {
            let service = self.link.snapshot().service;
            if service.installed && service.automatic.is_none() {
                return;
            }
            service.automatic == Some(true)
        };
        #[cfg(target_os = "macos")]
        let enabled = self.autostart;
        if enabled {
            // An existing opt-in also counts if the user later turns it off in Settings.
            remember(&marker);
            return;
        }
        self.login_prompt = Some(Prompt::new(ctx, marker));
    }

    pub(super) fn show_login_prompt(&mut self, ctx: &egui::Context) {
        let Some(prompt) = &mut self.login_prompt else {
            return;
        };
        let Some(enable) = prompt.draw(ctx, self.lang) else {
            return;
        };
        #[cfg(target_os = "macos")]
        if enable {
            if let Err(error) = autostart::set(true) {
                log::warn!("could not enable login start: {error:#}");
                prompt.error = true;
                return;
            }
            self.autostart = true;
        }
        remember(&prompt.marker);
        self.login_prompt = None;
        #[cfg(windows)]
        if enable {
            if let Some(change) = startup_change(self.link.snapshot().service) {
                self.begin_service_change(change, ctx);
            }
        } else {
            self.deferred_service();
        }
        #[cfg(target_os = "macos")]
        if enable {
            self.toast(self.t(
                "다음 로그인부터 에이전트가 자동으로 시작됩니다.",
                "The agent will start at the next login.",
            ));
        }
    }
}

#[cfg(windows)]
fn startup_change(service: lampodesk_control::ServiceInfo) -> Option<launch::ServiceChange> {
    if !service.installed {
        Some(launch::ServiceChange::Install)
    } else if service.automatic == Some(false) {
        Some(launch::ServiceChange::AutoStart(true))
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn remember(_path: &std::path::Path) {
    if let Err(error) = preferences::write(preferences::LOGIN_ANSWERED, "1") {
        log::warn!("could not remember the login prompt choice: {error}");
    }
}

#[cfg(windows)]
fn remember(path: &std::path::Path) {
    let written = fs::create_dir_all(path.parent().unwrap())
        .and_then(|()| fs::File::options().write(true).create_new(true).open(path));
    if let Err(error) = written {
        if error.kind() == std::io::ErrorKind::AlreadyExists { return; }
        log::warn!("could not remember the login prompt choice: {error}");
    }
}

impl Prompt {
    fn new(ctx: &egui::Context, marker: PathBuf) -> Self {
        let image = egui::ColorImage::from_rgba_unmultiplied([164, 164], &crate::app_icon(164));
        Self {
            marker,
            icon: ctx.load_texture("login-app-icon", image, egui::TextureOptions::LINEAR),
            error: false,
            first: true,
        }
    }

    fn draw(&mut self, ctx: &egui::Context, lang: Lang) -> Option<bool> {
        let colors = appearance::for_dark(ctx.theme() == egui::Theme::Dark);
        let frame = Frame::new()
            .fill(colors.surface)
            .stroke(Stroke::new(1.0, colors.line))
            .corner_radius(18)
            .inner_margin(Margin::symmetric(26, 22));
        let backdrop = if ctx.theme() == egui::Theme::Dark {
            Color32::from_black_alpha(100)
        } else {
            Color32::from_rgba_unmultiplied(229, 234, 244, 225)
        };
        egui::Modal::new(egui::Id::unique("login-start")).backdrop_color(backdrop).frame(frame).show(ctx, |ui| {
            ui.set_width(384.0);
            ui.vertical_centered(|ui| {
                ui.image((self.icon.id(), Vec2::splat(82.0)));
                #[cfg(windows)]
                let title = lang.pick("Windows와 함께 자동 시작", "Start with Windows");
                #[cfg(target_os = "macos")]
                let title = lang.pick("로그인할 때 자동으로 시작할까요?", "Start automatically at login?");
                ui.label(RichText::new(title).size(21.0).strong());
                #[cfg(windows)]
                let body = lang.pick(
                    "PC를 켜면 로그인 전부터 에이전트가 실행돼요.\n자동 시작을 켤 때 관리자 승인이 필요해요.\n\n새 설정에서는 ‘원격 접속 받기’가 켜져 있어요.\n홈에서 언제든 끌 수 있어요.",
                    "The agent starts before sign-in. Enabling auto-start requires administrator approval.\n\nNew profiles accept connections by default. You can turn this off on Home at any time.",
                );
                #[cfg(target_os = "macos")]
                let body = lang.pick(
                    "Mac에 로그인하면 에이전트가 자동으로 실행돼요.\nlampodesk 창을 열지 않아도 이 Mac으로\n원격 접속을 받을 수 있어요.",
                    "Start the agent when you log in to your Mac so it can accept connections without opening lampodesk.",
                );
                ui.add(egui::Label::new(RichText::new(body).color(colors.muted)).wrap().halign(egui::Align::Center));
                muted(ui, lang.pick("나중에 설정 › 에이전트에서 바꿀 수 있어요.", "You can change this in Settings › Agent."));
                if self.error {
                    ui.colored_label(colors.bad, lang.pick("자동 시작을 설정하지 못했습니다. 다시 시도해 주세요.", "Could not enable login start. Please try again."));
                }
            });
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let size = Vec2::new((ui.available_width() - ui.spacing().item_spacing.x) / 2.0, 40.0);
                let later = ui.add_sized(size, quiet(ui, lang.pick("나중에", "Not now")).fill(colors.quiet_tint).stroke(Stroke::NONE));
                let enable_label = if cfg!(windows) { "Enable auto-start" } else { "Start at login" };
                let yes = ui.add_sized(size, primary(ui, lang.pick("자동 시작 켜기", enable_label)));
                if self.first {
                    later.request_focus();
                    self.first = false;
                }
                if later.clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    Some(false)
                } else if yes.clicked() {
                    Some(true)
                } else {
                    None
                }
            }).inner
        }).inner
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use lampodesk_control::ServiceInfo;

    #[test]
    fn setup_and_auto_start_are_distinct_choices() {
        let service = ServiceInfo { installed: true, running: Some(true), automatic: Some(false) };
        assert_eq!(startup_change(ServiceInfo::default()), Some(launch::ServiceChange::Install));
        assert_eq!(startup_change(service), Some(launch::ServiceChange::AutoStart(true)));
        assert_eq!(startup_change(ServiceInfo { automatic: Some(true), ..service }), None);
        assert_eq!(startup_change(ServiceInfo { automatic: None, ..service }), None);
    }

    #[test]
    fn canceling_windows_approval_and_failed_service_changes_give_feedback() {
        let path = std::env::temp_dir().join(format!("ldk-start-cancel-{}", std::process::id()));
        let link = Link::start(crate::link::Endpoint::Fixed(path), || {});
        let mut controller = Controller::new(link, Lang::Ko);
        for change in [launch::ServiceChange::Install, launch::ServiceChange::AutoStart(true)] {
            for outcome in [Ok(false), Err("test failure".to_owned())] {
                let (submit, result) = std::sync::mpsc::channel();
                submit.send(outcome).unwrap();
                controller.service_change = Some((change, result));
                controller.toast = None;
                controller.watch_service_change();
                assert!(controller.service_change.is_none());
                assert!(controller.toast.is_some());
                assert!(controller.service_note.as_ref().is_some_and(|note| !note.good));
            }
        }
    }

    #[test]
    fn windows_prompt_buttons_work_in_both_languages_and_themes() {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            for (lang, label, enable) in [
                (Lang::Ko, "나중에", false), (Lang::Ko, "자동 시작 켜기", true),
                (Lang::En, "Not now", false), (Lang::En, "Enable auto-start", true),
            ] {
                let ctx = egui::Context::default();
                install_fonts(&ctx);
                apply_style(&ctx);
                ctx.set_theme(theme);
                let mut prompt = Prompt::new(&ctx, PathBuf::new());
                let mut answer = None;
                test_frame::click(&ctx, label, |ui| {
                    if let Some(choice) = prompt.draw(ui.ctx(), lang) {
                        assert!(answer.replace(choice).is_none());
                    }
                });
                assert_eq!(answer, Some(enable));
            }
        }
    }

    #[test]
    fn declining_does_not_change_the_service_and_is_remembered() {
        let dir = std::env::temp_dir().join(format!("lampodesk-login-prompt-{}", std::process::id()));
        let marker = dir.join("answered");
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        apply_style(&ctx);
        let link = Link::start(crate::link::Endpoint::Fixed(dir.join("unused.sock")), || {});
        let mut controller = Controller::new(link, Lang::Ko);
        controller.login_prompt = Some(Prompt::new(&ctx, marker.clone()));
        test_frame::click(&ctx, "나중에", |ui| controller.show_login_prompt(ui.ctx()));
        assert!(controller.login_prompt.is_none() && controller.service_change.is_none());
        assert!(marker.exists());
        assert!(controller.toast.is_some());
        fs::remove_file(marker).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn login_choices_and_retry() {
        // Isolate the actual LaunchAgent writer from the developer and parallel tests.
        const CHILD: &str = "LAMPODESK_LOGIN_TEST_HOME";
        let Some(home) = std::env::var_os(CHILD) else {
            let dir = std::env::temp_dir().join(format!("ldk-login-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, &dir)
                .env("HOME", &dir)
                .env("CFFIXED_USER_HOME", &dir)
                .status()
                .unwrap();
            fs::remove_dir_all(dir).unwrap();
            assert!(status.success());
            return;
        };
        let home = PathBuf::from(home);
        assert_eq!(home, PathBuf::from(std::env::var_os("HOME").unwrap()));
        assert!(home.starts_with(std::env::temp_dir()));
        let marker = lampodesk_control::default_endpoint().with_file_name("login-start-answered");
        assert!(marker.starts_with(&home));
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        apply_style(&ctx);
        assert_eq!(ctx.options(|o| o.theme_preference), egui::ThemePreference::System);
        ctx.set_theme(egui::Theme::Light);
        let mut c = Controller::new(
            Link::start(
                crate::link::Endpoint::Fixed(home.join("unused.sock")),
                || {},
            ),
            Lang::Ko,
        );
        c.offer_login_start(&ctx);
        test_frame::click(&ctx, "나중에", |ui| c.show_login_prompt(ui.ctx()));
        assert!(!autostart::enabled());
        c.offer_login_start(&ctx);
        assert!(c.login_prompt.is_none());

        let clear_answer = || {
            let domain = home.join("Library/Preferences/com.lampodesk.app");
            assert!(std::process::Command::new("/usr/bin/defaults").arg("delete").arg(domain)
                .arg(preferences::LOGIN_ANSWERED).status().unwrap().success());
        };
        clear_answer();
        c.offer_login_start(&ctx);
        ctx.set_theme(egui::Theme::Dark);
        let agents = home.join("Library/LaunchAgents");
        fs::write(&agents, b"blocked").unwrap();
        test_frame::click(&ctx, "자동 시작 켜기", |ui| {
            c.show_login_prompt(ui.ctx())
        });
        assert!(c.login_prompt.as_ref().unwrap().error);
        assert!(!marker.exists());
        fs::remove_file(&agents).unwrap();
        test_frame::click(&ctx, "자동 시작 켜기", |ui| {
            c.show_login_prompt(ui.ctx())
        });
        assert!(c.autostart && autostart::enabled());
        assert_eq!(preferences::read(preferences::LOGIN_ANSWERED).as_deref(), Some("1"));
        assert!(!marker.exists());
        assert!(c.login_prompt.is_none());
        let plist = fs::read_to_string(agents.join("com.lampodesk.agent.plist")).unwrap();
        assert!(
            plist.contains("lampodesk-agent</string>") && plist.contains("<key>RunAtLoad</key>")
        );

        // Existing login items suppress the prompt, even after a manual opt-out.
        clear_answer();
        c.offer_login_start(&ctx);
        assert!(c.login_prompt.is_none());
        autostart::set(false).unwrap();
        c.autostart = autostart::enabled();
        c.offer_login_start(&ctx);
        assert!(c.login_prompt.is_none());

        // Upgrading preserves the previous choice and the appearance in one plist.
        clear_answer();
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, b"").unwrap();
        let appearance = marker.with_file_name("appearance");
        fs::write(&appearance, b"dark").unwrap();
        c.offer_login_start(&ctx);
        assert!(c.login_prompt.is_none());
        sync_appearance(&ctx);
        assert_eq!(ctx.options(|o| o.theme_preference), egui::ThemePreference::Dark);
        assert!(!marker.exists() && !appearance.exists());
        assert!(home.join("Library/Preferences/com.lampodesk.app.plist").is_file());
        assert_eq!(preferences::read(preferences::LOGIN_ANSWERED).as_deref(), Some("1"));
        assert_eq!(preferences::read(preferences::APPEARANCE).as_deref(), Some("dark"));
    }
}
