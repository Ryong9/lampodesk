//! One opt-in per macOS user. The LaunchAgent is the source of truth for the actual setting.
use super::*;
use std::{fs, path::PathBuf};

pub(super) struct Prompt {
    marker: PathBuf,
    icon: egui::TextureHandle,
    error: bool,
    first: bool,
}

impl Controller {
    pub fn offer_login_start(&mut self, ctx: &egui::Context) {
        let marker = lampodesk_control::default_endpoint().with_file_name("login-start-answered");
        if marker.exists() {
            return;
        }
        if self.autostart {
            // An existing opt-in also counts if the user later turns it off in Settings.
            remember(&marker);
            return;
        }
        let image = egui::ColorImage::from_rgba_unmultiplied([164, 164], &crate::app_icon(164));
        self.login_prompt = Some(Prompt {
            marker,
            icon: ctx.load_texture("login-app-icon", image, egui::TextureOptions::LINEAR),
            error: false,
            first: true,
        });
    }

    pub(super) fn show_login_prompt(&mut self, ctx: &egui::Context) {
        let Some(prompt) = &mut self.login_prompt else {
            return;
        };
        let Some(enable) = prompt.draw(ctx, self.lang) else {
            return;
        };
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
        if enable {
            self.toast(self.t(
                "다음 로그인부터 에이전트가 자동으로 시작됩니다.",
                "The agent will start at the next login.",
            ));
        }
    }
}

fn remember(path: &std::path::Path) {
    if let Err(error) =
        fs::create_dir_all(path.parent().unwrap()).and_then(|()| fs::write(path, b""))
    {
        log::warn!("could not remember the login prompt choice: {error}");
    }
}

impl Prompt {
    fn draw(&mut self, ctx: &egui::Context, lang: Lang) -> Option<bool> {
        let colors = appearance::for_dark(ctx.theme() == egui::Theme::Dark);
        let frame = Frame::new()
            .fill(colors.surface)
            .stroke(Stroke::new(1.0, colors.line))
            .corner_radius(18)
            .inner_margin(Margin::symmetric(26, 22));
        egui::Modal::new(egui::Id::unique("login-start")).frame(frame).show(ctx, |ui| {
            ui.set_width(384.0);
            ui.vertical_centered(|ui| {
                ui.image((self.icon.id(), Vec2::splat(82.0)));
                ui.label(RichText::new(lang.pick("로그인할 때 자동으로 시작할까요?", "Start automatically at login?")).size(21.0).strong());
                ui.add(egui::Label::new(RichText::new(lang.pick(
                    "Mac에 로그인하면 에이전트가 자동으로 실행돼요.\nlampodesk 창을 열지 않아도 이 Mac으로\n원격 접속을 받을 수 있어요.",
                    "Start the agent when you log in to your Mac so it can accept connections without opening lampodesk.",
                )).color(colors.muted)).wrap().halign(egui::Align::Center));
                muted(ui, lang.pick("나중에 설정 › 에이전트에서 바꿀 수 있어요.", "You can change this in Settings › Agent."));
                if self.error {
                    ui.colored_label(colors.bad, lang.pick("자동 시작을 설정하지 못했습니다. 다시 시도해 주세요.", "Could not enable login start. Please try again."));
                }
            });
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let size = Vec2::new((ui.available_width() - ui.spacing().item_spacing.x) / 2.0, 40.0);
                let later = ui.add_sized(size, quiet(ui, lang.pick("나중에", "Not now")).fill(colors.quiet_tint).stroke(Stroke::NONE));
                let yes = ui.add_sized(size, primary(ui, lang.pick("자동 시작 켜기", "Start at login")));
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

#[cfg(test)]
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

        fs::remove_file(&marker).unwrap();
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
        assert!(c.autostart && autostart::enabled() && marker.exists());
        assert!(c.login_prompt.is_none());
        let plist = fs::read_to_string(agents.join("com.lampodesk.agent.plist")).unwrap();
        assert!(
            plist.contains("lampodesk-agent</string>") && plist.contains("<key>RunAtLoad</key>")
        );

        // Existing login items suppress the prompt, even after a manual opt-out.
        fs::remove_file(&marker).unwrap();
        c.offer_login_start(&ctx);
        assert!(c.login_prompt.is_none());
        autostart::set(false).unwrap();
        c.autostart = autostart::enabled();
        c.offer_login_start(&ctx);
        assert!(c.login_prompt.is_none());
    }
}
