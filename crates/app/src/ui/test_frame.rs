//! Drive real egui widgets without starting the controller or opening a window.
use super::*;

pub(super) fn click(ctx: &egui::Context, label: &str, mut draw: impl FnMut(&mut Ui)) {
    let mut frame = |events| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(760., 540.),
                )),
                events,
                ..Default::default()
            },
            &mut draw,
        );
        out.textures_delta.clear();
        out.shapes
    };
    // Floating windows need an initial sizing pass and positioning pass.
    frame(vec![]);
    frame(vec![]);
    let pos = frame(vec![])
        .iter()
        .find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == label => {
                Some(t.visual_bounding_rect().center())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("button missing: {label}"));
    frame(vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        frame(vec![egui::Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: Default::default(),
        }]);
    }
}
