use super::*;

/// How tall a list of devices or PCs grows before it scrolls instead of pushing the rest of
/// its card away. Given as the least height too: inside the page, which scrolls itself, a
/// list is otherwise offered only what is left of the window and shrinks to one row.
const LIST_HEIGHT: f32 = 256.0;

/// The room kept at the right of a row for its two buttons.
const ROW_BUTTONS: f32 = 110.0;

/// A dialog over the window, drawn like the request to let a viewer in: room between the
/// text and the edge, and as wide as `width`.
fn dialog<R>(ctx: &egui::Context, id: &'static str, width: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    let colors = appearance::for_dark(ctx.theme() == egui::Theme::Dark);
    let frame = Frame::new()
        .fill(colors.surface)
        .stroke(Stroke::new(1.0, colors.line))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(24));
    egui::Modal::new(egui::Id::unique(id))
        .frame(frame)
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.spacing_mut().item_spacing.y = 8.0;
            add(ui)
        })
        .inner
}

/// The title of a dialog, with air under it.
fn dialog_title(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).strong().size(18.0));
    ui.add_space(4.0);
}

/// A dialog's buttons, at its right edge: the one that goes ahead last, the one that backs
/// out before it. Returns (went ahead, backed out).
fn dialog_buttons(ui: &mut Ui, go: &str, go_enabled: bool, cancel: &str) -> (bool, bool) {
    ui.add_space(12.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let went = ui.add_enabled(go_enabled, primary(ui, go).min_size(Vec2::new(96.0, 40.0))).clicked();
        let back = ui.add(quiet(ui, cancel).min_size(Vec2::new(80.0, 40.0))).clicked();
        (went, back)
    })
    .inner
}

/// A list that scrolls by itself once it is taller than `height`. Its bar stays in sight while
/// there is more to scroll to: one that shows only under the pointer hides that there is more.
fn list_scroll(ui: &mut Ui, id: &'static str, height: f32) -> ScrollArea {
    ui.spacing_mut().scroll.dormant_handle_opacity = 0.5;
    ScrollArea::vertical().id_salt(id).max_height(height).min_scrolled_height(height).auto_shrink([false, true])
}

/// A small picture of a PC at the start of a row: a screen and its foot.
fn pc_icon(ui: &mut Ui) {
    let colors = palette(ui);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(24.0, 24.0), Sense::hover());
    let screen = egui::Rect::from_center_size(rect.center() - Vec2::new(0.0, 2.0), Vec2::new(22.0, 15.0));
    ui.painter().rect_stroke(screen, 3.0, Stroke::new(1.8, colors.muted), egui::StrokeKind::Inside);
    ui.painter().hline((rect.center().x - 6.0)..=(rect.center().x + 6.0), screen.bottom() + 4.0, Stroke::new(1.8, colors.muted));
}

/// What an icon at the end of a row does.
#[derive(Clone, Copy)]
enum RowIcon {
    Rename,
    Remove,
}

/// An icon at the end of a row, drawn here and not taken from a font: a sign the font lacks is
/// shown as an empty box. `tip` says what it does, to the pointer resting on it and to a screen
/// reader. Its tint appears under the pointer and with the keyboard on it.
fn row_icon(ui: &mut Ui, icon: RowIcon, tip: &str) -> egui::Response {
    let colors = palette(ui);
    let (ink, tint) = match icon {
        RowIcon::Rename => (colors.accent, colors.accent_tint),
        RowIcon::Remove => (colors.bad, colors.bad_tint),
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tip));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if response.hovered() || response.has_focus() {
            painter.rect_filled(rect, 8.0, tint);
        }
        if response.has_focus() {
            painter.rect_stroke(rect, 8.0, Stroke::new(1.5, ink), egui::StrokeKind::Inside);
        }
        let at = |x: f32, y: f32| rect.center() + Vec2::new(x, y);
        let pen = Stroke::new(1.7, ink);
        match icon {
            // A pencil leaning to the right, its point at the lower left.
            RowIcon::Rename => {
                let body = vec![at(-7.0, 7.0), at(-5.5, 2.5), at(2.5, -5.5), at(5.5, -2.5), at(-2.5, 5.5)];
                painter.add(egui::Shape::closed_line(body, pen));
                painter.line_segment([at(0.3, -3.3), at(3.3, -0.3)], pen);
            }
            // A bin: lid with its handle, body, two ribs.
            RowIcon::Remove => {
                painter.line_segment([at(-6.5, -4.0), at(6.5, -4.0)], pen);
                painter.add(egui::Shape::line(vec![at(-2.5, -4.0), at(-2.5, -6.5), at(2.5, -6.5), at(2.5, -4.0)], pen));
                painter.add(egui::Shape::line(vec![at(-4.8, -4.0), at(-4.0, 7.0), at(4.0, 7.0), at(4.8, -4.0)], pen));
                painter.line_segment([at(-1.6, -1.0), at(-1.6, 4.0)], pen);
                painter.line_segment([at(1.6, -1.0), at(1.6, 4.0)], pen);
            }
        }
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tip)
}

/// A button of a row in a list: lower than the ones that end a form.
fn row_button<'a>(ui: &Ui, text: &'a str) -> Button<'a> {
    quiet(ui, text).min_size(Vec2::new(0.0, 32.0))
}

impl Controller {
    pub(super) fn trusted_pcs(&mut self, ui: &mut Ui) {
        let colors = palette(ui);
        use lampodesk_trust::pc::Change;
        let mut change = None;
        let lang = self.lang;
        match &self.pcs {
            Err(e) => {
                ui.colored_label(colors.bad, e);
            }
            Ok(list) if !list.entries.is_empty() => {
                muted(ui, lang.pick("신뢰하는 PC", "Trusted PCs"));
                let chosen = model::normalize_device_id(&self.peer_id);
                let mut picked = None;
                list_scroll(ui, "trusted-pcs", LIST_HEIGHT)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        for pc in &list.entries {
                            let selected = pc.id == chosen;
                            ui.push_id(&pc.device.key, |ui| {
                                // The one whose ID is in the field below is outlined in the accent.
                                let frame = Frame::new()
                                    .fill(if selected { colors.accent_tint } else { colors.surface })
                                    .stroke(if selected { Stroke::new(2.0, colors.accent) } else { Stroke::new(1.0, colors.line) })
                                    .corner_radius(CornerRadius::same(8))
                                    .inner_margin(Margin::symmetric(12, 8))
                                    // Clear of the list's scroll bar.
                                    .outer_margin(Margin { right: 12, ..Margin::ZERO });
                                let row = frame.show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        pc_icon(ui);
                                        ui.vertical(|ui| {
                                            // Room for the two icons at the end of the row.
                                            ui.set_max_width((ui.available_width() - 110.0).max(120.0));
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            ui.add(egui::Label::new(RichText::new(pc.name()).strong()).truncate().selectable(false));
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(model::format_device_id(&pc.id)).monospace().size(12.5).color(colors.muted),
                                                )
                                                .selectable(false),
                                            );
                                        });
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            // The two things done to an entry, as icons at the end of
                                            // its row: with only two, a menu would hide them behind one
                                            // more click. What each does is said when the pointer rests
                                            // on it.
                                            ui.spacing_mut().item_spacing.x = 4.0;
                                            let remove = row_icon(ui, RowIcon::Remove, lang.pick("신뢰 해제", "Remove trust"));
                                            if remove.clicked() {
                                                change = Some(Change::Edit { key: pc.device.key.clone(), name: None });
                                            }
                                            let rename = row_icon(ui, RowIcon::Rename, lang.pick("이름 변경", "Rename"));
                                            if rename.clicked() {
                                                self.rename_pc = Some((pc.device.key.clone(), pc.name().into()));
                                            }
                                            let menu = rename.rect.union(remove.rect);
                                            if selected {
                                                let (mark, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
                                                paint_check(ui.painter(), mark, Stroke::new(2.0, colors.accent));
                                            }
                                            menu
                                        })
                                        .inner
                                    })
                                    .inner
                                });
                                // The row takes the click, all of it but the menu at its end.
                                let mut area = row.response.rect;
                                area.max.x = row.inner.left() - 6.0;
                                let label = format!("{} {}", pc.name(), model::format_device_id(&pc.id));
                                let response = ui.interact(area, ui.scope_id().with("pick"), Sense::click());
                                response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, &label));
                                if response.clicked() {
                                    picked = Some(pc.id.clone());
                                }
                            });
                        }
                    });
                if let Some(id) = picked {
                    self.peer_id = model::format_device_id(&id);
                    self.peer_password.clear();
                    self.trust_pc = false;
                }
                ui.add_space(4.0);
                rule(ui);
                ui.add_space(4.0);
            }
            _ => {}
        }
        if let Some((key, mut name)) = self.rename_pc.take() {
            let mut close = false;
            dialog(ui.ctx(), "pc_alias", 340.0, |ui| {
                dialog_title(ui, self.t("PC 이름 변경", "Rename PC"));
                muted(ui, self.t("내 목록에서만 바뀝니다.", "Changes the name in this list only."));
                ui.add(TextEdit::singleline(&mut name).desired_width(f32::INFINITY));
                let valid = !name.trim().is_empty() && name.len() <= 128;
                let (save, cancel) = dialog_buttons(ui, self.t("저장", "Save"), valid, self.t("취소", "Cancel"));
                if save {
                    change = Some(Change::Edit { key: key.clone(), name: Some(name.clone()) });
                }
                close = save || cancel;
            });
            if !close {
                self.rename_pc = Some((key, name));
            }
        }
        if let Some(change) = change {
            if let Err(e) = launch::edit_pc(change) {
                self.connect_note = Some(Note::bad(e.to_string()));
            }
            self.pcs = lampodesk_trust::pc::list(&launch::viewer_profile()).map_err(|e| e.to_string());
        }
    }

    pub(super) fn trusted_devices(&mut self, ui: &mut Ui, snapshot: &Snapshot, saved: &Settings) {
        let colors = palette(ui);
        use lampodesk_control::TrustChange;
        let Some((own_code, entries)) = &snapshot.devices else {
            card(ui, |ui| {
                ui.label(RichText::new(self.t("신뢰하는 기기", "Trusted devices")).strong().size(17.0));
                muted(
                    ui,
                    snapshot.devices_error.as_deref().unwrap_or(self.t("목록을 불러오는 중입니다.", "Loading devices.")),
                );
            });
            return;
        };
        let candidates: Vec<_> = entries.iter().filter(|e| !e.trusted).collect();
        let trusted: Vec<_> = entries.iter().filter(|e| e.trusted).collect();
        let mut copied = false;
        card(ui, |ui| {
            ui.label(RichText::new(self.t("신뢰하는 기기", "Trusted devices")).strong().size(17.0));
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                if radio(
                    ui,
                    !saved.require_consent,
                    self.t("비밀번호가 맞으면 모르는 기기도 접속", "Allow unknown devices with the password"),
                )
                .clicked()
                    && saved.require_consent
                {
                    self.link.send(Command::ChangeTrust(TrustChange::SetConsent { required: false }));
                }
                if radio(
                    ui,
                    saved.require_consent,
                    self.t("모르는 기기는 이 PC에서 허용해야 접속", "Ask on this PC before admitting unknown devices"),
                )
                .clicked()
                    && !saved.require_consent
                {
                    if candidates.is_empty() {
                        self.link.send(Command::ChangeTrust(TrustChange::SetConsent { required: true }));
                    } else {
                        self.device_picker = Some((true, HashSet::new()));
                    }
                }
                ui.horizontal(|ui| {
                    ui.add_space(TOGGLE_SIDE + 8.0 - ui.spacing().item_spacing.x);
                    muted(
                        ui,
                        self.t(
                            "신뢰하는 기기는 바로 접속됩니다. 허용 창에 응답이 없으면 거절됩니다.",
                            "Trusted devices connect at once. A request nobody answers is refused.",
                        ),
                    );
                });
            });
            ui.add_space(2.0);
            if trusted.is_empty() {
                rule(ui);
                muted(ui, self.t("신뢰하는 기기가 없습니다.", "No trusted devices."));
            } else {
                list_scroll(ui, "trusted-devices", LIST_HEIGHT)
                    .show(ui, |ui| {
                        for entry in &trusted {
                            rule(ui);
                            ui.push_id(&entry.device.key, |ui| {
                                ui.horizontal(|ui| {
                                    self.device_row(ui, entry, ROW_BUTTONS);
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        // Clear of the scroll bar, where the list has one.
                                        ui.add_space(12.0);
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        if row_icon(ui, RowIcon::Remove, self.t("신뢰 해제", "Remove trust")).clicked() {
                                            self.link.send(Command::ChangeTrust(TrustChange::Edit {
                                                key: entry.device.key.clone(),
                                                name: None,
                                            }));
                                        }
                                        if row_icon(ui, RowIcon::Rename, self.t("이름 변경", "Rename")).clicked() {
                                            self.rename_device = Some((entry.device.key.clone(), entry.name().into()));
                                        }
                                    });
                                });
                            });
                        }
                    });
            }
            if !candidates.is_empty() {
                rule(ui);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(match self.lang {
                            Lang::Ko => format!("신뢰하지 않은 기기 {}대", candidates.len()),
                            Lang::En => format!("{} untrusted devices", candidates.len()),
                        });
                        muted(ui, self.t("이 PC에 접속한 적이 있는 기기입니다.", "Devices that have connected to this PC."));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(12.0);
                        if ui.add(row_button(ui, self.t("기기 추가", "Add devices"))).clicked() {
                            self.device_picker = Some((false, HashSet::new()));
                        }
                    });
                });
            }
            rule(ui);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.horizontal(|ui| {
                        ui.label(self.t("이 기기의 코드", "This device’s code"));
                        ui.label(RichText::new(own_code).monospace());
                    });
                    muted(
                        ui,
                        self.t(
                            "상대 화면에 보이는 코드와 같은지 확인할 때 씁니다.",
                            "For checking against the code shown on the other screen.",
                        ),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(12.0);
                    if ui.add(row_button(ui, self.t("복사", "Copy"))).clicked() {
                        ui.ctx().copy_text(own_code.clone());
                        copied = true;
                    }
                });
            });
        });
        if copied {
            self.toast(self.t("기기 코드를 복사했습니다.", "The device code was copied."));
        }
        if let Some((enable, mut selected)) = self.device_picker.take() {
            selected.retain(|k| candidates.iter().any(|e| &e.device.key == k));
            let mut close = false;
            dialog(ui.ctx(), "trust_picker", 460.0, |ui| {
                if enable {
                    dialog_title(ui, self.t("모르는 기기는 이 PC에서 허용해야 접속", "Ask on this PC before admitting unknown devices"));
                    ui.label(self.t(
                        "켜면 신뢰하지 않은 기기는 접속할 때마다 이 PC에서 허용해야 합니다. 아래는 접속한 적이 있지만 신뢰하지 않은 기기입니다. 허용 창 없이 받을 기기를 선택하세요.",
                        "Once on, an untrusted device has to be allowed at this PC every time it connects. Below are the devices that have connected and are not trusted. Pick the ones to let in without asking.",
                    ));
                } else {
                    dialog_title(ui, self.t("신뢰할 기기 선택", "Select devices to trust"));
                    muted(
                        ui,
                        self.t(
                            "이 PC에 접속한 적이 있는 기기입니다. 신뢰한 기기는 허용 창 없이 접속됩니다.",
                            "Devices that have connected to this PC. A trusted device connects without being asked about.",
                        ),
                    );
                }
                // The list scrolls by itself, so that the buttons stay in sight however many
                // devices have connected.
                list_scroll(ui, "trust-picker-list", 280.0)
                    .show(ui, |ui| {
                        for e in &candidates {
                            rule(ui);
                            let picked = selected.contains(&e.device.key);
                            if self.pick_row(ui, e, picked) {
                                if picked {
                                    selected.remove(&e.device.key);
                                } else {
                                    selected.insert(e.device.key.clone());
                                }
                            }
                        }
                    });
                rule(ui);
                if enable {
                    let remaining = candidates.len() - selected.len();
                    Frame::new().fill(colors.warn_tint).corner_radius(CornerRadius::same(6)).inner_margin(Margin::symmetric(12, 10)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(match self.lang {
                                Lang::Ko => format!("선택하지 않은 {remaining}대는 접속할 때마다 허용 창이 뜹니다. 응답이 없으면 거절됩니다."),
                                Lang::En => format!("The {remaining} not picked are asked about each time they connect, and refused when nobody answers."),
                            })
                            .color(colors.warn),
                        );
                    });
                    if !trusted.is_empty() {
                        let names = trusted.iter().take(3).map(|e| e.name()).collect::<Vec<_>>().join(", ");
                        let more = if trusted.len() > 3 { ", …" } else { "" };
                        muted(ui, &match self.lang {
                            Lang::Ko => format!("이미 신뢰하는 기기 {}대({names}{more})는 그대로 바로 접속됩니다.", trusted.len()),
                            Lang::En => format!("The {} devices already trusted ({names}{more}) keep connecting at once.", trusted.len()),
                        });
                    }
                }
                // The number only when something is picked: "(0)" on a button that still
                // switches the setting on read as if nothing would happen.
                let count = selected.len();
                let label = match (enable, count, self.lang) {
                    (true, 0, Lang::Ko) => "켜기".to_string(),
                    (true, 0, Lang::En) => "Switch on".to_string(),
                    (true, n, Lang::Ko) => format!("{n}대 신뢰하고 켜기"),
                    (true, n, Lang::En) => format!("Trust {n} and switch on"),
                    (false, 0, Lang::Ko) => "신뢰".to_string(),
                    (false, 0, Lang::En) => "Trust".to_string(),
                    (false, n, Lang::Ko) => format!("{n}대 신뢰"),
                    (false, n, Lang::En) => format!("Trust {n}"),
                };
                let (go, cancel) = dialog_buttons(ui, &label, enable || count > 0, self.t("취소", "Cancel"));
                if go {
                    self.link.send(Command::ChangeTrust(TrustChange::Select {
                        keys: selected.iter().cloned().collect(),
                        enable_consent: enable,
                    }));
                }
                close = go || cancel;
            });
            if !close {
                self.device_picker = Some((enable, selected));
            }
        }
        if let Some((key, mut name)) = self.rename_device.take() {
            let mut close = false;
            dialog(ui.ctx(), "trust_alias", 340.0, |ui| {
                dialog_title(ui, self.t("기기 이름 변경", "Rename device"));
                muted(ui, self.t("내 목록에서만 바뀝니다.", "Changes the name in this list only."));
                ui.add(TextEdit::singleline(&mut name).desired_width(f32::INFINITY));
                let valid = !name.trim().is_empty() && name.len() <= 128;
                let (save, cancel) = dialog_buttons(ui, self.t("저장", "Save"), valid, self.t("취소", "Cancel"));
                if save {
                    self.link.send(Command::ChangeTrust(TrustChange::Edit { key: key.clone(), name: Some(name.clone()) }));
                }
                close = save || cancel;
            });
            if !close {
                self.rename_device = Some((key, name));
            }
        }
    }

    /// A device as a row of a list: its name, then what it is and when it last connected, then
    /// its code.
    fn device_row(&self, ui: &mut Ui, e: &lampodesk_trust::Seen, room: f32) {
        use chrono::{Local, TimeZone};
        let when = i64::try_from(e.last_seen)
            .ok()
            .and_then(|t| Local.timestamp_opt(t, 0).single())
            .map(|dt| model::format_when(&dt, &Local::now(), self.lang))
            .unwrap_or_default();
        let detail = match self.lang {
            Lang::Ko => format!("{} · 마지막 접속 {when} · {}번 접속", os_name(&e.device.os), e.connections),
            Lang::En => format!("{} · last connected {when} · {} connections", os_name(&e.device.os), e.connections),
        };
        let code = lampodesk_trust::device_code(&e.device.key).unwrap_or_default();
        device_block(ui, e.name(), &detail, &code, room);
    }

    /// A device to pick in a dialog: a checkbox and the device, the whole row taking the click.
    /// Returns true when it was clicked.
    fn pick_row(&self, ui: &mut Ui, e: &lampodesk_trust::Seen, picked: bool) -> bool {
        let row = ui.horizontal(|ui| {
            let (mark, _) = ui.allocate_exact_size(Vec2::splat(TOGGLE_SIDE), Sense::hover());
            self.device_row(ui, e, 16.0);
            mark
        });
        let mut area = row.response.rect;
        area.max.x = area.max.x.max(ui.max_rect().right() - 12.0);
        let response = ui.interact(area, ui.scope_id().with(("pick", &e.device.key)), Sense::click());
        let name = e.name().to_string();
        response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, picked, &name));
        paint_toggle(ui, row.inner, picked, false, &response);
        response.clicked()
    }
}
