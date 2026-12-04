use super::*;
use app_depot_core::user_data::installed::CloudAction;
use serde_json::Value;

pub(super) struct Panel {
    profile: ServerProfileId,
    user: String,
    app: String,
    pub(super) report: Option<Result<Value, String>>,
    play: Option<Box<app_depot_core::launch::LaunchCandidate>>,
    confirm: Option<(String, CloudAction)>,
}
impl Panel {
    pub(super) fn matches(&self, profile: &ServerProfileId, user: &str, app: &str) -> bool {
        &self.profile == profile && self.user == user && self.app == app
    }
}

impl Desktop {
    pub(super) fn open_play_conflict(
        &mut self,
        play: Box<app_depot_core::launch::LaunchCandidate>,
        user: String,
        app: String,
    ) {
        let profile = play.profile_id.clone();
        if self.active.as_ref() != Some(&profile) {
            return;
        }
        self.cloud = Some(Panel {
            profile: profile.clone(),
            user: user.clone(),
            app: app.clone(),
            play: Some(play),
            report: None,
            confirm: None,
        });
        self.send(Command::Cloud {
            profile,
            user,
            app,
            action: CloudAction::Inspect,
        });
    }

    pub(super) fn play_conflict_dialog(&mut self, ctx: &egui::Context) {
        let Some(panel) = self.cloud.as_mut().filter(|panel| panel.play.is_some()) else {
            return;
        };
        if self.active.as_ref() != Some(&panel.profile) {
            self.cloud = None;
            return;
        }
        let mut close = false;
        let mut launch = false;
        let mut action = None;
        egui::Modal::new(egui::Id::unique("save-conflict")).show(ctx, |ui| {
            ui.set_max_width(460.);
            ui.heading("Choose which saves to use");
            match &panel.report {
                None => {
                    ui.spinner();
                }
                Some(Err(error)) => {
                    ui.label(error);
                    if ui.button("Check again").clicked() {
                        action = Some(CloudAction::Inspect);
                    }
                }
                Some(Ok(report)) => {
                    if report["offline"] == true {
                        ui.label("Reconnect to compare these saves.");
                        if ui.button("Check again").clicked() {
                            action = Some(CloudAction::Inspect);
                        }
                    } else if let Some(g) = report["groups"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|g| g["localStatus"] == "Conflict")
                    {
                        ui.label(
                            g["title"]
                                .as_str()
                                .or(g["groupId"].as_str())
                                .unwrap_or("Save group"),
                        );
                        if let (Some(source), Some(head)) =
                            (g["alternative"].as_str(), g["head"]["id"].as_str())
                        {
                            if let Some(keys) = g["differences"].as_array() {
                                ui.label(format!(
                                    "Differing save entries: {}",
                                    keys.iter()
                                        .filter_map(|k| k.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                ));
                            }
                            let local = g["history"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .find(|r| r["id"] == source);
                            for (label, revision, decision) in [
                                ("Local saves", local, "useAlternative"),
                                ("Cloud saves", Some(&g["head"]), "keepHead"),
                            ] {
                                let selected = panel
                                    .confirm
                                    .as_ref()
                                    .is_some_and(|(name, _)| name == label);
                                if ui.selectable_label(selected, label).clicked() {
                                    panel.confirm = Some((
                                        label.into(),
                                        CloudAction::Decide {
                                            group: g["groupId"].as_str().unwrap_or_default().into(),
                                            scope: g["scopeDigest"]
                                                .as_str()
                                                .unwrap_or_default()
                                                .into(),
                                            head: head.into(),
                                            source: source.into(),
                                            decision: decision.into(),
                                            key: uuid::Uuid::new_v4().to_string(),
                                        },
                                    ));
                                }
                                if let Some(origin) = if decision == "useAlternative" {
                                    Some("This device")
                                } else {
                                    g["cloudSource"].as_str()
                                } {
                                    ui.small(origin);
                                }
                                if let Some(time) = revision.and_then(|r| r["createdAt"].as_i64()) {
                                    ui.small(format!(
                                        "Published {}",
                                        crate::views::format_time(Some(time.saturating_mul(1000)))
                                    ));
                                }
                            }
                            if ui
                                .add_enabled(
                                    panel.confirm.is_some(),
                                    egui::Button::new("Use selected saves and play"),
                                )
                                .clicked()
                            {
                                action = panel.confirm.take().map(|(_, a)| a);
                            }
                        }
                    } else {
                        launch = true;
                    }
                }
            }
            close = ui.button("Cancel").clicked();
        });
        if close {
            self.cloud = None;
        } else if launch {
            let candidate = panel.play.take().unwrap();
            self.cloud = None;
            self.start_candidate(&candidate);
        } else if let Some(action) = action {
            panel.report = None;
            let command = Command::Cloud {
                profile: panel.profile.clone(),
                user: panel.user.clone(),
                app: panel.app.clone(),
                action,
            };
            self.send(command);
        }
    }
    pub(super) fn cloud_controls(
        &mut self,
        ui: &mut egui::Ui,
        profile: &ServerProfileId,
        user: &str,
        app: &str,
    ) {
        let mut action = None;
        if ui.button("Cloud Saves").clicked() {
            self.cloud = Some(Panel {
                profile: profile.clone(),
                user: user.into(),
                app: app.into(),
                report: None,
                confirm: None,
                play: None,
            });
            action = Some(CloudAction::Inspect);
        }
        let Some(panel) = self
            .cloud
            .as_mut()
            .filter(|p| p.play.is_none() && p.matches(profile, user, app))
        else {
            return;
        };
        match &panel.report {
            None => {
                ui.spinner();
            }
            Some(Err(e)) => {
                ui.label(e);
            }
            Some(Ok(report)) => {
                if report["interrupted"] == true && ui.button("Undo interrupted restore").clicked()
                {
                    panel.confirm = Some((
                        "Restore the local files from before this operation".into(),
                        CloudAction::Rollback,
                    ));
                }
                if let Some(enabled) = report["personalAppEnabled"].as_bool() {
                    let label = if enabled {
                        "Disable Cloud Saves for this app"
                    } else {
                        "Re-enable Cloud Saves for this app"
                    };
                    if ui.button(label).clicked() {
                        panel.confirm =
                            Some((label.into(), CloudAction::AppPolicy { enabled: !enabled }));
                    }
                }
                let groups = report["groups"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if report["offline"] == true {
                    ui.label("Offline · Last known local status");
                } else if groups.is_empty() {
                    ui.label("No applicable save groups for this build.");
                }
                for g in groups {
                    let (Some(group), Some(scope)) =
                        (g["groupId"].as_str(), g["scopeDigest"].as_str())
                    else {
                        continue;
                    };
                    let group = group.to_string();
                    let scope = scope.to_string();
                    ui.group(|ui| {
                        ui.strong(g["title"].as_str().unwrap_or(&group));
                        if report["offline"] != true {
                            ui.label(if g["enabled"] == true { "Server policy enabled" } else { "Server policy disabled" });
                        }
                        ui.label(format!("This device · {}", g["localStatus"].as_str().unwrap_or_default()));
                        if report["offline"] != true && report["administrativelyEnabled"] != false && report["personalAppEnabled"] != false && g["head"].is_null() {
                            ui.label("No remote snapshot");
                        }
                        if g["pending"] == true {
                            ui.label("Upload pending");
                        }
                        if report["offline"]==true || report["administrativelyEnabled"]==false || report["personalAppEnabled"]==false{return;}
                        if g["binding"]["status"] != "approved" {
                            ui.label("Candidate binding");
                            return;
                        }
                        ui.collapsing("Declared files and properties", |ui| {
                            ui.monospace(
                                serde_json::to_string_pretty(&g["binding"]["sources"])
                                    .unwrap_or_default(),
                            );
                        });
                        let mut offer = |ui: &mut egui::Ui, label: &str, act: CloudAction| {
                            if ui.button(label).clicked() {
                                panel.confirm = Some((format!("{label} · {group}"), act));
                            }
                        };
                        if let (Some(source),Some(head))=(g["alternative"].as_str(),g["head"]["id"].as_str()) {
                            for (label,decision) in [("Local saves","useAlternative"),("Cloud saves","keepHead")] {
                                offer(ui,label,CloudAction::Decide{group:group.clone(),scope:scope.clone(),source:source.into(),head:head.into(),decision:decision.into(),key:uuid::Uuid::new_v4().to_string()});
                            }
                            return;
                        }
                        ui.collapsing("Save management and history",|ui|{
                        if g["enabled"] == true {
                            if g["pending"] == true {
                                offer(
                                    ui,
                                    "Retry pending upload",
                                    CloudAction::Retry {
                                        group: group.clone(),
                                        scope: scope.clone(),
                                    },
                                );
                            }
                            offer(
                                ui,
                                "Disable synchronization",
                                CloudAction::Disable {
                                    group: group.clone(),
                                    scope: scope.clone(),
                                },
                            );
                            if g["localStatus"] == "Review required" {
                            offer(
                                ui,
                                "Review local ownership and import",
                                CloudAction::Import {
                                    group: group.clone(),
                                    scope: scope.clone(),
                                },
                            );
                            }
                            if let Some(head) = g["head"]["id"].as_str() {
                                offer(
                                    ui,
                                    "Apply cloud saves to this installation",
                                    CloudAction::Pull {
                                        group: group.clone(),
                                        scope: scope.clone(),
                                    },
                                );
                                for revision in g["history"].as_array().into_iter().flatten() {
                                    let Some(source) = revision["id"].as_str() else {
                                        continue;
                                    };
                                    ui.label(crate::views::format_time(revision["createdAt"].as_i64().and_then(|v|v.checked_mul(1000))));
                                    if source == head {
                                        continue;
                                    }
                                    let decisions: &[(&str, &str)] = if revision["conflict"] == true
                                    {
                                        &[
                                            ("Use current cloud saves and remove alternative-only local entries", "keepHead"),
                                            ("Use alternative revision", "useAlternative"),
                                        ]
                                    } else {
                                        &[("Restore revision", "restore")]
                                    };
                                    for (label, decision) in decisions {
                                        ui.push_id(source, |ui| {
                                            offer(
                                                ui,
                                                label,
                                                CloudAction::Decide {
                                                    group: group.clone(),
                                                    scope: scope.clone(),
                                                    head: head.into(),
                                                    source: source.into(),
                                                    decision: (*decision).into(),
                                                    key: uuid::Uuid::new_v4().to_string(),
                                                },
                                            )
                                        });
                                    }
                                }
                            }
                        } else {
                            offer(
                                ui,
                                "Enable synchronization",
                                CloudAction::Enable {
                                    group: group.clone(),
                                    scope: scope.clone(),
                                },
                            );
                        }
                        });
                    });
                }
            }
        }
        if let Some((label, _)) = &panel.confirm {
            ui.label(label);
            if ui.button("Confirm").clicked() {
                action = panel.confirm.take().map(|(_, a)| a);
            }
            if ui.button("Cancel").clicked() {
                panel.confirm = None;
            }
        }
        if let Some(action) = action {
            panel.report = None;
            self.send(Command::Cloud {
                profile: profile.clone(),
                user: user.into(),
                app: app.into(),
                action,
            });
        }
    }
}
