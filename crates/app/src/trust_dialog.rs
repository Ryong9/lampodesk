//! A separate, local window, opened before the viewer releases any remote picture or input.
use crate::model::Lang;
use eframe::egui;
use std::sync::{
    atomic::{AtomicI32, Ordering},
    Arc,
};

struct Warning {
    id: String,
    previous: String,
    current: String,
    remember: bool,
    result: Arc<AtomicI32>,
    lang: Lang,
    first: bool,
    last_sync: std::time::Instant,
}

impl eframe::App for Warning {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        // This window runs in another process. Follow changes made while it is open.
        let interval = std::time::Duration::from_millis(400);
        if self.last_sync.elapsed() >= interval {
            crate::ui::sync_appearance(ctx);
            self.last_sync = std::time::Instant::now();
        }
        ctx.request_repaint_after(interval.saturating_sub(self.last_sync.elapsed()));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.draw(ui);
    }
}

impl Warning {
    fn draw(&mut self, ui: &mut egui::Ui) {
        use crate::ui::{check, muted, palette, primary, quiet};
        use egui::{CornerRadius, Frame, Margin, RichText, Vec2};
        let colors = palette(ui);
        let frame = Frame::new().fill(colors.surface).inner_margin(Margin::same(24));
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            let l = self.lang;
            if self.first {
                // The language is known only once the window is up; its title follows it.
                let title = l.pick("lampodesk · 기기 확인", "lampodesk · Device verification");
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Title(title.into()));
            }
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(
                RichText::new(l.pick("신뢰하는 PC와 다른 기기입니다", "This is not the device you trusted"))
                    .color(colors.bad)
                    .strong()
                    .size(18.0),
            );
            let id = crate::model::format_device_id(&self.id);
            ui.label(match l {
                Lang::Ko => format!(
                    "{id}의 기기 코드가 신뢰해 둔 것과 다릅니다. 상대 PC에서 앱을 다시 설치했다면 문제없습니다. 그렇지 않다면 다른 누군가가 이 ID를 쓰고 있을 수 있습니다."
                ),
                Lang::En => format!(
                    "The device code of {id} is not the one you trusted. That is expected if the app was installed again on that PC. If it was not, somebody else may be using this ID."
                ),
            });
            Frame::new().fill(colors.bad_tint).corner_radius(CornerRadius::same(6)).inner_margin(Margin::symmetric(12, 10)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                // In two columns, so that the codes stand one under the other to be compared.
                egui::Grid::new("codes").num_columns(2).spacing([14.0, 6.0]).show(ui, |ui| {
                    for (what, code) in [
                        (l.pick("신뢰한 코드", "Trusted code"), &self.previous),
                        (l.pick("지금 코드", "Code now"), &self.current),
                    ] {
                        ui.label(RichText::new(what).color(colors.bad).small());
                        ui.label(RichText::new(code).color(colors.bad).monospace());
                        ui.end_row();
                    }
                });
            });
            check(
                ui,
                &mut self.remember,
                l.pick("지금 기기를 새로 신뢰 (신뢰한 코드를 바꿈)", "Trust the device there now (replaces the trusted code)"),
            );
            muted(ui, l.pick("확실하지 않으면 접속을 중단하고 상대에게 기기 코드를 확인하세요.", "When unsure, stop and ask the other side for its device code."));
            ui.add_space(4.0);
            // Stopping is the button at the end and the one Enter presses: going on takes a
            // deliberate click.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let stop = ui.add(primary(ui, l.pick("접속 중단", "Stop connecting")).min_size(Vec2::new(110.0, 40.0)));
                if self.first {
                    stop.request_focus();
                    self.first = false;
                }
                let go = ui.add(quiet(ui, l.pick("그래도 접속", "Connect anyway")).min_size(Vec2::new(110.0, 40.0)));
                if stop.clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                } else if go.clicked() {
                    self.result.store(
                        if self.remember {
                            lampodesk_trust::pc::TRUST_AND_CONTINUE
                        } else {
                            lampodesk_trust::pc::CONTINUE_ONCE
                        },
                        Ordering::Relaxed,
                    );
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
    }
}

pub fn review(args: &[String]) -> i32 {
    let [id, previous, current] = args else {
        return 1;
    };
    let valid_code = |s: &str| {
        s.len() == 19
            && s.as_bytes().iter().enumerate().all(|(i, b)| {
                if i % 5 == 4 {
                    *b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
    };
    if !lampodesk_trust::valid_pc_id(id) || !valid_code(previous) || !valid_code(current) {
        return 1;
    }
    let result = Arc::new(AtomicI32::new(0));
    let decision = result.clone();
    let (id, previous, current) = (id.clone(), previous.clone(), current.clone());
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            // The app's own icon, as the controller's window has.
            .with_icon(Arc::new(egui::IconData { rgba: crate::app_icon(256), width: 256, height: 256 }))
            // Tall enough to leave room under the buttons.
            .with_inner_size([520., 356.])
            .with_resizable(false)
            .with_always_on_top(),
        ..Default::default()
    };
    if eframe::run_native(
        "lampodesk · Device verification",
        options,
        Box::new(move |cc| {
            let lang = crate::ui::install_fonts(&cc.egui_ctx);
            crate::ui::apply_style(&cc.egui_ctx);
            Ok(Box::new(Warning {
                id,
                previous,
                current,
                remember: false,
                result: decision,
                lang,
                first: true,
                last_sync: std::time::Instant::now(),
            }))
        }),
    )
    .is_err()
    {
        return 1;
    }
    result.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_and_the_initial_enter_close_without_consent() {
        for key in [egui::Key::Escape, egui::Key::Enter] {
            let ctx = egui::Context::default();
            crate::ui::apply_style(&ctx);
            ctx.set_theme(if key == egui::Key::Enter { egui::Theme::Light } else { egui::Theme::Dark });
            let mut warning = Warning {
                id: "123456789".into(),
                previous: "old".into(),
                current: "new".into(),
                remember: false,
                result: Arc::new(AtomicI32::new(0)),
                lang: Lang::En,
                first: true,
                last_sync: std::time::Instant::now(),
            };
            ctx.run_ui(Default::default(), |ui| warning.draw(ui))
                .textures_delta
                .clear();
            let mut input = egui::RawInput::default();
            input.events.push(egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            });
            let mut output = ctx.run_ui(input, |ui| warning.draw(ui));
            output.textures_delta.clear();
            assert!(
                output
                    .viewport_output
                    .values()
                    .any(|v| v.commands.contains(&egui::ViewportCommand::Close)),
                "{key:?} should abort"
            );
            assert_eq!(warning.result.load(Ordering::Relaxed), 0);
        }
    }
}
