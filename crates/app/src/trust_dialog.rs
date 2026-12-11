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
}

impl eframe::App for Warning {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.draw(ui);
    }
}

impl Warning {
    fn draw(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            let l = self.lang;
            ui.heading(l.pick("기기 코드가 바뀌었습니다", "The device code has changed"));
            ui.label(format!("ID  {}", crate::model::format_device_id(&self.id)));
            ui.label(l.pick(
                "다른 PC일 수 있습니다. 상대에게 직접 기기 코드를 확인하세요.",
                "This could be another PC. Confirm the new device code with its owner.",
            ));
            ui.separator();
            ui.monospace(format!(
                "{}   {}",
                l.pick("이전 코드", "Previous code"),
                self.previous
            ));
            ui.monospace(format!(
                "{}   {}",
                l.pick("현재 코드", "Current code"),
                self.current
            ));
            ui.checkbox(
                &mut self.remember,
                l.pick("지금 기기를 새로 신뢰", "Trust the new device"),
            );
            ui.horizontal(|ui| {
                let stop = ui.button(l.pick("접속 중단", "Stop connecting"));
                if self.first {
                    stop.request_focus();
                    self.first = false;
                }
                if stop.clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                } else if ui.button(l.pick("그래도 접속", "Connect anyway")).clicked() {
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
            .with_inner_size([480., 252.])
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
            let mut warning = Warning {
                id: "123456789".into(),
                previous: "old".into(),
                current: "new".into(),
                remember: false,
                result: Arc::new(AtomicI32::new(0)),
                lang: Lang::En,
                first: true,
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
