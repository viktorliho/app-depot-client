use super::*;
use app_depot_core::user_data::installed::CloudAction;
use serde_json::Value;

pub(super) struct Panel {
    profile: ServerProfileId,
    user: String,
    app: String,
    pub(super) report: Option<Result<Value, String>>,
    confirm: Option<(String, CloudAction)>,
}
impl Panel {
    pub(super) fn matches(&self, profile: &ServerProfileId, user: &str, app: &str) -> bool {
        &self.profile == profile && self.user == user && self.app == app
    }
}

impl Desktop {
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
            });
            action = Some(CloudAction::Inspect);
        }
        let Some(panel) = self
            .cloud
            .as_mut()
            .filter(|p| p.matches(profile, user, app))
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
                            offer(
                                ui,
                                if g["localStatus"] == "Review required" { "Review local ownership and import" } else { "Import local saves into this account" },
                                CloudAction::Import {
                                    group: group.clone(),
                                    scope: scope.clone(),
                                },
                            );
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
                                    ui.label(source);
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
