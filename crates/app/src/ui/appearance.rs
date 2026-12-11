//! Controller colors follow the active egui style, including OS theme changes.
use super::*;
use egui::ThemePreference;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(crate) struct Palette {
    pub(super) ground: Color32,
    pub(crate) surface: Color32,
    pub(super) line: Color32,
    pub(super) field_line: Color32,
    pub(super) ink: Color32,
    pub(super) muted: Color32,
    pub(super) accent: Color32,
    pub(super) accent_tint: Color32,
    pub(super) accent_deep: Color32,
    pub(super) good: Color32,
    pub(super) good_tint: Color32,
    pub(crate) bad: Color32,
    pub(crate) bad_tint: Color32,
    pub(super) quiet_tint: Color32,
    pub(super) track_off: Color32,
    pub(super) warn: Color32,
    pub(super) warn_tint: Color32,
    pub(super) warn_line: Color32,
    pub(super) field: Color32,
    pub(super) selected: Color32,
    pub(super) action: Color32,
    pub(super) action_hover: Color32,
    pub(super) track_on: Color32,
}

const fn rgb(value: u32) -> Color32 {
    Color32::from_rgb((value >> 16) as u8, (value >> 8) as u8, value as u8)
}

const LIGHT: Palette = Palette {
    ground: rgb(0xF3F4F6),
    surface: rgb(0xFFFFFF),
    line: rgb(0xD9DCE3),
    field_line: rgb(0x8B93A4),
    ink: rgb(0x14171C),
    muted: rgb(0x4B5261),
    accent: rgb(0x3340B8),
    accent_tint: rgb(0xEEF0FB),
    accent_deep: rgb(0x232C85),
    good: rgb(0x0B6B4F),
    good_tint: rgb(0xE6F4EE),
    bad: rgb(0xB3261E),
    bad_tint: rgb(0xFBEAE8),
    quiet_tint: rgb(0xECEEF2),
    track_off: rgb(0x6B7283),
    warn: rgb(0x6B4200),
    warn_tint: rgb(0xFFF1D6),
    warn_line: rgb(0xE2C27A),
    field: rgb(0xFFFFFF),
    selected: rgb(0xFFFFFF),
    action: rgb(0x3340B8),
    action_hover: rgb(0x232C85),
    track_on: rgb(0x0B6B4F),
};

const DARK: Palette = Palette {
    ground: rgb(0x16181E),
    surface: rgb(0x20232B),
    line: rgb(0x363B47),
    field_line: rgb(0x737C90),
    ink: rgb(0xF3F4FA),
    muted: rgb(0xB2B9CA),
    accent: rgb(0xA9B3FF),
    accent_tint: rgb(0x323B65),
    accent_deep: rgb(0xC5CCFF),
    good: rgb(0x7ADDB3),
    good_tint: rgb(0x193F37),
    bad: rgb(0xFFA69C),
    bad_tint: rgb(0x4C292F),
    quiet_tint: rgb(0x2D313C),
    track_off: rgb(0x697387),
    warn: rgb(0xFFD18B),
    warn_tint: rgb(0x48351F),
    warn_line: rgb(0x977548),
    field: rgb(0x1A1D24),
    selected: rgb(0x434A60),
    action: rgb(0x525ECD),
    action_hover: rgb(0x454FB5),
    track_on: rgb(0x198563),
};

pub(super) fn for_dark(dark: bool) -> &'static Palette {
    if dark {
        &DARK
    } else {
        &LIGHT
    }
}

pub(crate) fn palette(ui: &Ui) -> &'static Palette {
    for_dark(ui.visuals().dark_mode)
}

// Always per user, including when the agent is running as a Windows service.
fn path() -> PathBuf {
    lampodesk_control::default_endpoint().with_file_name("appearance")
}

fn load(file: &Path) -> ThemePreference {
    #[cfg(target_os = "macos")]
    let value = if file == path() {
        preferences::load_or_migrate(preferences::APPEARANCE, file)
    } else {
        fs::read_to_string(file).ok()
    };
    #[cfg(not(target_os = "macos"))]
    let value = fs::read_to_string(file).ok();
    match value.as_deref().map(str::trim) {
        Some("dark") => ThemePreference::Dark,
        Some("light") => ThemePreference::Light,
        _ => ThemePreference::System,
    }
}

pub(crate) fn sync_appearance(ctx: &egui::Context) {
    ctx.set_theme(load(&path()));
}

fn save(path: &Path, preference: ThemePreference) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    if path == self::path() {
        return preferences::write(preferences::APPEARANCE, preference.name());
    }
    fs::create_dir_all(path.parent().unwrap())?;
    // The separate device verification window may be reading the same file.
    let temp = path.with_extension("tmp");
    fs::write(&temp, preference.name())?;
    fs::rename(temp, path)
}

pub(super) fn settings_header(ui: &mut Ui, lang: Lang, failed: &mut bool) {
    header(ui, lang, failed, &path());
}

fn header(ui: &mut Ui, lang: Lang, failed: &mut bool, file: &Path) {
    let colors = palette(ui);
    ui.horizontal(|ui| {
        ui.heading(lang.pick("설정", "Settings"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let (bar, _) = ui.allocate_exact_size(Vec2::new(276., 40.), Sense::hover());
            ui.painter().rect_filled(bar, 10., colors.quiet_tint);
            let current = ui.ctx().options(|o| o.theme_preference);
            let options = [
                (ThemePreference::System, lang.pick("시스템", "System")),
                (ThemePreference::Light, lang.pick("라이트", "Light")),
                (ThemePreference::Dark, lang.pick("다크", "Dark")),
            ];
            for (index, (mode, label)) in options.into_iter().enumerate() {
                let rect = egui::Rect::from_min_size(bar.min + Vec2::new(4. + index as f32 * 90., 4.), Vec2::new(88., 32.));
                let response = ui.interact(rect, ui.scope_id().with(mode.name()), Sense::click());
                let selected = current == mode;
                response.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, label));
                let bg = if selected { colors.selected } else { colors.quiet_tint };
                let fg = if selected || response.hovered() {
                    colors.ink
                } else {
                    colors.muted
                };
                ui.painter().rect_filled(rect, 7., bg);
                if response.has_focus() {
                    ui.painter()
                        .rect_stroke(rect, 7., Stroke::new(1.5, colors.accent), egui::StrokeKind::Inside);
                }
                let text = ui.painter().layout_no_wrap(label.into(), FontId::proportional(14.), fg);
                let left = rect.center().x - (text.size().x + 22.) / 2.;
                let center = egui::pos2(left + 8., rect.center().y);
                icon(ui.painter(), center, mode, fg, bg);
                ui.painter()
                    .galley(egui::pos2(left + 22., center.y - text.size().y / 2.), text, fg);
                if response.clicked() && (!selected || *failed) {
                    ui.ctx().set_theme(mode);
                    ui.ctx().request_discard("apply appearance to the entire window");
                    *failed = match save(file, mode) {
                        Ok(()) => false,
                        Err(e) => {
                            log::warn!("could not save appearance: {e}");
                            true
                        }
                    };
                }
            }
            if ui.available_width() >= 90. {
                ui.label(
                    RichText::new(lang.pick("화면 모드", "Appearance"))
                        .size(14.)
                        .color(colors.muted),
                );
            }
        });
    });
    if *failed {
        ui.colored_label(
            colors.bad,
            lang.pick(
                "화면 모드를 저장하지 못했습니다. 다시 선택해 주세요.",
                "Could not save appearance. Select it again to retry.",
            ),
        );
    }
}

fn icon(painter: &egui::Painter, center: egui::Pos2, mode: ThemePreference, ink: Color32, bg: Color32) {
    let stroke = Stroke::new(1.5, ink);
    match mode {
        ThemePreference::System => {
            let screen = egui::Rect::from_center_size(center - Vec2::new(0., 1.5), Vec2::new(15., 11.));
            painter.rect_stroke(screen, 2., stroke, egui::StrokeKind::Inside);
            painter.vline(center.x, center.y + 4. ..=center.y + 6., stroke);
            painter.hline(center.x - 4. ..=center.x + 4., center.y + 6., stroke);
        }
        ThemePreference::Light => {
            painter.circle_stroke(center, 3.5, stroke);
            for n in 0..8 {
                let ray = Vec2::angled(n as f32 * std::f32::consts::FRAC_PI_4);
                painter.line_segment([center + ray * 5.5, center + ray * 7.5], stroke);
            }
        }
        ThemePreference::Dark => {
            painter.circle_filled(center, 6.8, ink);
            painter.circle_filled(center + Vec2::new(3., -2.5), 6., bg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Theme, ThemePreference::*};

    #[test]
    fn system_follows_the_os_and_manual_modes_override_it() {
        let ctx = egui::Context::default();
        apply_style(&ctx);
        let path = std::env::temp_dir().join(format!("ldk-theme-{}", std::process::id()));
        assert_eq!(load(&path), System);
        fs::write(&path, "invalid").unwrap();
        assert_eq!(load(&path), System);
        fs::remove_file(path).unwrap();
        for mode in [System, Light, Dark, System] {
            ctx.set_theme(mode);
            for os in [Theme::Light, Theme::Dark, Theme::Light] {
                let expected = match mode {
                    System => os,
                    Light => Theme::Light,
                    Dark => Theme::Dark,
                };
                let input = egui::RawInput {
                    system_theme: Some(os),
                    ..Default::default()
                };
                ctx.run_ui(input, |ui| {
                    assert_eq!(ui.ctx().theme(), expected);
                    let colors = for_dark(expected == Theme::Dark);
                    assert_eq!(ui.visuals().panel_fill, colors.ground);
                    assert_eq!(ui.visuals().text_edit_bg_color, Some(colors.field));
                    assert_eq!(palette(ui).ink, colors.ink);
                })
                .textures_delta
                .clear();
            }
        }
    }

    #[test]
    fn buttons_apply_immediately_and_save_without_an_agent() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        apply_style(&ctx);
        let dir = std::env::temp_dir().join(format!("ldk-picker-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let file = dir.join("appearance");
        ctx.set_theme(load(&file));
        let mut failed = false;
        for (lang, label, mode) in [
            (Lang::Ko, "다크", Dark),
            (Lang::En, "Light", Light),
            (Lang::Ko, "시스템", System),
        ] {
            test_frame::click(&ctx, label, |ui| {
                ui.set_width(520.);
                header(ui, lang, &mut failed, &file);
            });
            assert!(!failed);
            assert_eq!(ctx.options(|o| o.theme_preference), mode);
            assert_eq!(load(&file), mode);
            assert_eq!(ctx.global_style().visuals.dark_mode, ctx.theme() == Theme::Dark);
        }
        // A failed save keeps the live choice and allows clicking the same segment to retry.
        fs::create_dir(file.with_extension("tmp")).unwrap();
        test_frame::click(&ctx, "Dark", |ui| header(ui, Lang::En, &mut failed, &file));
        assert!(failed);
        assert_eq!(ctx.theme(), Theme::Dark);
        assert_eq!(load(&file), System);
        fs::remove_dir(file.with_extension("tmp")).unwrap();
        test_frame::click(&ctx, "Dark", |ui| header(ui, Lang::En, &mut failed, &file));
        assert!(!failed);
        assert_eq!(load(&file), Dark);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn text_and_controls_have_contrast_in_both_modes() {
        fn luminance(c: Color32) -> f32 {
            let [r, g, b, _] = egui::Rgba::from(c).to_array();
            0.2126 * r + 0.7152 * g + 0.0722 * b
        }
        for p in [&LIGHT, &DARK] {
            for (fg, bg, minimum) in [
                (p.ink, p.surface, 4.5),
                (p.ink, p.field, 4.5),
                (p.muted, p.ground, 4.5),
                (p.muted, p.quiet_tint, 4.5),
                (p.accent_deep, p.accent_tint, 4.5),
                (p.good, p.good_tint, 4.5),
                (p.bad, p.bad_tint, 4.5),
                (p.warn, p.warn_tint, 4.5),
                (Color32::WHITE, p.action, 4.5),
                (p.field_line, p.field, 3.0),
            ] {
                let (a, b) = (luminance(fg), luminance(bg));
                let contrast = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(contrast >= minimum, "{fg:?} on {bg:?}: {contrast}");
            }
        }
    }
}
