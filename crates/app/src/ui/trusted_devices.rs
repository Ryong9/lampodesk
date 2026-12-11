use super::*;

impl Controller {
    pub(super) fn trusted_pcs(&mut self, ui: &mut Ui) {
        use lampodesk_trust::pc::Change;
        let mut change = None;
        let lang = self.lang;
        match &self.pcs {
            Err(e) => {
                ui.colored_label(BAD, e);
            }
            Ok(list) if !list.entries.is_empty() => {
                ui.label(lang.pick("신뢰하는 PC", "Trusted PCs"));
                for pc in &list.entries {
                    ui.push_id(&pc.device.key, |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .button(format!(
                                    "{} · {}",
                                    pc.name(),
                                    model::format_device_id(&pc.id)
                                ))
                                .clicked()
                            {
                                self.peer_id = model::format_device_id(&pc.id);
                                self.peer_password.clear();
                                self.trust_pc = false;
                            }
                            ui.menu_button("⋯", |ui| {
                                if ui.button(lang.pick("이름 변경", "Rename")).clicked() {
                                    self.rename_pc =
                                        Some((pc.device.key.clone(), pc.name().into()));
                                    ui.close();
                                }
                                if ui.button(lang.pick("신뢰 해제", "Remove trust")).clicked() {
                                    change = Some(Change::Edit {
                                        key: pc.device.key.clone(),
                                        name: None,
                                    });
                                    ui.close();
                                }
                            });
                        })
                    });
                }
            }
            _ => {}
        }
        if let Some((key, mut name)) = self.rename_pc.take() {
            let mut close = false;
            egui::Modal::new(egui::Id::unique("pc_alias")).show(ui.ctx(), |ui| {
                ui.heading(self.t("PC 이름 변경", "Rename PC"));
                ui.text_edit_singleline(&mut name);
                ui.horizontal(|ui| {
                    if ui.button(self.t("취소", "Cancel")).clicked() {
                        close = true;
                    }
                    if ui
                        .add_enabled(
                            !name.trim().is_empty() && name.len() <= 128,
                            primary(self.t("저장", "Save")),
                        )
                        .clicked()
                    {
                        change = Some(Change::Edit {
                            key: key.clone(),
                            name: Some(name.clone()),
                        });
                        close = true;
                    }
                });
            });
            if !close {
                self.rename_pc = Some((key, name));
            }
        }
        if let Some(change) = change {
            if let Err(e) = launch::edit_pc(change) {
                self.connect_note = Some(Note::bad(e.to_string()));
            }
            self.pcs =
                lampodesk_trust::pc::list(&launch::viewer_profile()).map_err(|e| e.to_string());
        }
    }

    pub(super) fn trusted_devices(&mut self, ui: &mut Ui, snapshot: &Snapshot, saved: &Settings) {
        use lampodesk_control::TrustChange;
        let Some((own_code, entries)) = &snapshot.devices else {
            card(ui, |ui| {
                ui.label(self.t("신뢰하는 기기", "Trusted devices"));
                muted(
                    ui,
                    snapshot
                        .devices_error
                        .as_deref()
                        .unwrap_or(self.t("목록을 불러오는 중입니다.", "Loading devices.")),
                );
            });
            return;
        };
        let candidates: Vec<_> = entries.iter().filter(|e| !e.trusted).collect();
        card(ui, |ui| {
            ui.label(
                RichText::new(self.t("신뢰하는 기기", "Trusted devices"))
                    .strong()
                    .size(17.0),
            );
            if ui
                .radio(
                    !saved.require_consent,
                    self.t(
                        "비밀번호가 맞으면 모르는 기기도 접속",
                        "Allow unknown devices with the password",
                    ),
                )
                .clicked()
                && saved.require_consent
            {
                self.link
                    .send(Command::ChangeTrust(TrustChange::SetConsent {
                        required: false,
                    }));
            }
            if ui
                .radio(
                    saved.require_consent,
                    self.t(
                        "모르는 기기는 이 PC에서 허용해야 접속",
                        "Ask on this PC before admitting unknown devices",
                    ),
                )
                .clicked()
                && !saved.require_consent
            {
                if candidates.is_empty() {
                    self.link
                        .send(Command::ChangeTrust(TrustChange::SetConsent {
                            required: true,
                        }));
                } else {
                    self.device_picker = Some((true, HashSet::new()));
                }
            }
            ui.separator();
            for entry in entries.iter().filter(|e| e.trusted) {
                ui.push_id(&entry.device.key, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(entry.name());
                        ui.label(&entry.device.os);
                        if ui.small_button(self.t("이름 변경", "Rename")).clicked() {
                            self.rename_device =
                                Some((entry.device.key.clone(), entry.name().into()));
                        }
                        if ui
                            .small_button(self.t("신뢰 해제", "Remove trust"))
                            .clicked()
                        {
                            self.link.send(Command::ChangeTrust(TrustChange::Edit {
                                key: entry.device.key.clone(),
                                name: None,
                            }));
                        }
                    });
                    self.device_details(ui, entry);
                });
            }
            if !candidates.is_empty() {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "{}  {}",
                        self.t("접속했던 미신뢰 기기", "Previously connected, untrusted"),
                        candidates.len()
                    ));
                    if ui.button(self.t("기기 추가", "Add devices")).clicked() {
                        self.device_picker = Some((false, HashSet::new()));
                    }
                });
            }
            ui.label(format!(
                "{}  {own_code}",
                self.t("이 기기의 코드", "This device’s code")
            ));
        });
        if let Some((enable, mut selected)) = self.device_picker.take() {
            selected.retain(|k| candidates.iter().any(|e| &e.device.key == k));
            let mut close = false;
            egui::Modal::new(egui::Id::unique("trust_picker")).show(ui.ctx(), |ui| {
                ui.heading(self.t("신뢰할 기기 선택", "Select devices to trust"));
                egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                    for e in &candidates {
                        let mut picked = selected.contains(&e.device.key);
                        if ui.checkbox(&mut picked, format!("{} · {}", e.name(), e.device.os)).changed() {
                            if picked { selected.insert(e.device.key.clone()); } else { selected.remove(&e.device.key); }
                        }
                        self.device_details(ui, e);
                    }
                });
                if enable {
                    let remaining = candidates.len() - selected.len();
                    ui.label(match self.lang {
                        Lang::Ko => format!("선택하지 않은 {remaining}대는 다음 접속에 허용이 필요합니다. 이미 신뢰하는 기기는 그대로입니다."),
                        Lang::En => format!("{remaining} unselected devices will need consent. Already trusted devices keep their access."),
                    });
                }
                ui.horizontal(|ui| {
                    if ui.button(self.t("취소", "Cancel")).clicked() { close = true; }
                    let label = if enable { self.t("신뢰하고 켜기", "Trust and enable") } else { self.t("신뢰", "Trust") };
                    if ui.add_enabled(enable || !selected.is_empty(), primary(format!("{} ({})", label, selected.len()).as_str())).clicked() {
                        self.link.send(Command::ChangeTrust(TrustChange::Select { keys: selected.iter().cloned().collect(), enable_consent: enable }));
                        close = true;
                    }
                });
            });
            if !close {
                self.device_picker = Some((enable, selected));
            }
        }
        if let Some((key, mut name)) = self.rename_device.take() {
            let mut close = false;
            egui::Modal::new(egui::Id::unique("trust_alias")).show(ui.ctx(), |ui| {
                ui.heading(self.t("기기 이름 변경", "Rename device"));
                ui.text_edit_singleline(&mut name);
                ui.horizontal(|ui| {
                    if ui.button(self.t("취소", "Cancel")).clicked() {
                        close = true;
                    }
                    if ui
                        .add_enabled(
                            !name.trim().is_empty() && name.len() <= 128,
                            primary(self.t("저장", "Save")),
                        )
                        .clicked()
                    {
                        self.link.send(Command::ChangeTrust(TrustChange::Edit {
                            key: key.clone(),
                            name: Some(name.clone()),
                        }));
                        close = true;
                    }
                });
            });
            if !close {
                self.rename_device = Some((key, name));
            }
        }
    }

    fn device_details(&self, ui: &mut Ui, e: &lampodesk_trust::Seen) {
        use chrono::{Local, TimeZone};
        let when = i64::try_from(e.last_seen)
            .ok()
            .and_then(|t| Local.timestamp_opt(t, 0).single())
            .map(|dt| model::format_when(&dt, &Local::now(), self.lang))
            .unwrap_or_default();
        let code = lampodesk_trust::device_code(&e.device.key).unwrap_or_default();
        muted(
            ui,
            &format!(
                "{code} · {when} · {} {}",
                e.connections,
                self.t("회 접속", "connections")
            ),
        );
    }
}
