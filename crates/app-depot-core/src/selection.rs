//! Platform direction is independent of publication order and display version.
use crate::{
    installation,
    models::{DeclarationSnapshot, Release},
};
pub const PLATFORMS: [&str; 9] = [
    "linux/x86_64",
    "linux/x86",
    "linux/aarch64",
    "linux/ppc64le",
    "windows/x86_64",
    "windows/x86",
    "windows/aarch64",
    "macos/x86_64",
    "macos/aarch64",
];

#[cfg(windows)]
fn windows_x86_supported() -> bool {
    use windows_sys::Win32::System::SystemInformation::{
        IMAGE_FILE_MACHINE_I386, IsWow64GuestMachineSupported,
    };
    let mut supported = 0;
    // The API initializes its output on a successful HRESULT.
    unsafe {
        IsWow64GuestMachineSupported(IMAGE_FILE_MACHINE_I386, &mut supported) >= 0 && supported != 0
    }
}

#[derive(Clone, Copy)]
pub struct Host {
    native: Option<&'static str>,
    secondary: Option<&'static str>,
}

impl Host {
    pub fn detect() -> Self {
        static HOST: std::sync::OnceLock<Host> = std::sync::OnceLock::new();
        *HOST.get_or_init(|| {
            let native = crate::launch::host();
            let secondary = match native {
                #[cfg(windows)]
                Some("windows/x86_64") if windows_x86_supported() => Some("windows/x86"),
                #[cfg(target_os = "linux")]
                Some("linux/x86_64")
                    if ["/lib/ld-linux.so.2", "/usr/lib32/ld-linux.so.2"]
                        .iter()
                        .any(|path| {
                            std::process::Command::new(path)
                                .arg("--help")
                                .env_clear()
                                .output()
                                .is_ok_and(|o| o.status.success())
                        }) =>
                {
                    Some("linux/x86")
                }
                _ => None,
            };
            Host { native, secondary }
        })
    }

    pub fn native_rank(self, target: &str) -> Option<u8> {
        if self.native == Some(target) {
            Some(0)
        } else if self.secondary == Some(target) {
            Some(1)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Direction {
    pub platform: &'static str,
    pub rank: u8,
}

/// A Standard manifest can pin an association revision older than the current snapshot.
pub(crate) fn historical_launch(snapshot: &DeclarationSnapshot) -> Option<(&str, &str)> {
    let launch = snapshot
        .release
        .app_depot()?
        .pointer("/installation/launch")?;
    let association = launch["associationId"].as_str()?;
    let revision = launch["revisionId"].as_str()?;
    if uuid::Uuid::parse_str(revision).is_err() || uuid::Uuid::parse_str(association).is_err() {
        return None;
    }
    snapshot
        .associations
        .iter()
        .any(|a| a.association_id == association && a.declaration.revision_id != revision)
        .then_some((association, revision))
}

fn recommend_direction(
    release: &Release,
    snapshot: &DeclarationSnapshot,
    host: Host,
    windows_runtime: bool,
    preferred: Option<&str>,
) -> Result<Direction, &'static str> {
    if release.state != "Published" || snapshot.release_id != release.id {
        return Err("Release is unavailable");
    }
    if release
        .unknown
        .get("buildPlatform")
        .is_some_and(|p| !p.is_null() && !p.is_string())
    {
        return Err("Malformed build platform");
    }
    let doc = snapshot.release.app_depot();
    let manifest = installation::manifest(&snapshot.release)
        .map_err(|_| "Unsupported installation manifest")?;
    if manifest.as_ref().is_some_and(|m| m.recipe_payload) {
        return Err("Unsupported recipe installation");
    }
    let platforms = doc.and_then(|v| v.get("platforms"));
    let launch = manifest.as_ref().and_then(|m| m.launch.as_ref());
    PLATFORMS
        .into_iter()
        .filter_map(|p| {
            if release.build_platform().is_some_and(|b| b != p)
                || platforms.is_some_and(|v| {
                    !v.as_array()
                        .is_some_and(|a| a.is_empty() || a.iter().any(|t| t == p))
                })
            {
                return None;
            }
            if manifest.as_ref().is_some_and(|m| {
                !m.payload
                    .iter()
                    .chain(
                        m.options
                            .iter()
                            .flat_map(|g| g.choices.iter().flat_map(|c| &c.payload)),
                    )
                    .any(|copy| copy.platforms.is_empty() || copy.platforms.iter().any(|t| t == p))
            }) {
                return None;
            }
            let rank = host.native_rank(p).or_else(|| {
                (host.native == Some("linux/x86_64")
                    && p == "windows/x86_64"
                    && windows_runtime
                    && manifest
                        .as_ref()
                        .is_some_and(|m| !m.recipe_payload && m.launch.is_some()))
                .then_some(2)
            })?;
            if rank < 2
                && p.starts_with("linux/")
                && manifest.as_ref().is_some_and(|m| {
                    m.prerequisites
                        .iter()
                        .any(|r| !r.optional && r.platforms.iter().any(|t| t == p))
                })
            {
                return None;
            }
            if manifest.is_none() || launch.is_some() {
                let valid = snapshot.associations.iter().any(|a| {
                    if launch.is_some_and(|l| {
                        l.association_id != a.association_id
                            || l.revision_id != a.declaration.revision_id
                    }) {
                        return false;
                    }
                    a.declaration
                        .app_depot()
                        .and_then(|v| v["entryPoints"].as_array())
                        .is_some_and(|entries| {
                            entries.iter().any(|e| {
                                launch.is_none_or(|l| e["id"] == l.entry_point_id)
                                    && match e["target"]["type"].as_str() {
                                        Some("ArtifactFile") => true,
                                        Some("TreeFile") => e["target"]["path"]
                                            .as_str()
                                            .is_some_and(crate::launch::path_valid),
                                        _ => false,
                                    }
                                    && crate::launch::arguments(e["launch"].get("arguments"))
                                        .is_some()
                                    && e["launch"]["method"] == "NativePortableV1"
                                    && e["platforms"]
                                        .as_array()
                                        .is_some_and(|ts| ts.iter().any(|t| t == p))
                            })
                        })
                });
                if !valid {
                    return None;
                }
            }
            Some(Direction { platform: p, rank })
        })
        .min_by_key(|d| (preferred.is_some_and(|p| p != d.platform), d.rank))
        .ok_or("No declared build with supported installation and execution capabilities")
}

pub struct Build {
    pub pending: Option<crate::release_install::Generation>,
    pub release: Release,
    pub snapshot: Option<DeclarationSnapshot>,
    pub direction: Result<Direction, &'static str>,
    pub installed: bool,
    pub update: bool,
}

impl crate::library::Library {
    #[cfg(any(windows, target_os = "linux"))]
    pub fn prefer_install_plan(
        &self,
        profile: &crate::ServerProfileId,
        plan_id: &str,
    ) -> Result<(), crate::library::LibraryError> {
        let plan = self.load_install_plan(profile, plan_id)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO library_meta(key,value) VALUES(?1,?2)",
            rusqlite::params![
                format!("release-choice/{}/{}", profile.0, plan.app_id),
                plan.release_id
            ],
        )?;
        Ok(())
    }

    /// Cache traversal starts in Server publication order. Stable sorting preserves
    /// that order among builds with the same platform suitability.
    pub fn application_builds(
        &self,
        profile: &crate::ServerProfileId,
        app: &str,
        windows_runtime: bool,
    ) -> Result<Vec<Build>, crate::library::LibraryError> {
        use rusqlite::OptionalExtension;
        let preference: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM library_meta WHERE key=?1",
                [format!("platform/{}/{app}", profile.0)],
                |r| r.get(0),
            )
            .optional()?;
        let release_choice: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM library_meta WHERE key=?1",
                [format!("release-choice/{}/{app}", profile.0)],
                |r| r.get(0),
            )
            .optional()?;
        // Saved plans are authoritative for an existing installation, including
        // libraries created before platform preferences were recorded.
        let active: Option<(String,String)> = self.conn.query_row(
            "SELECT i.release_id,json_extract(p.plan_json,'$.platform') FROM release_installations i
             JOIN installation_generations g ON g.installation_id=i.id AND (g.id=i.active_generation OR g.state IN ('Preparing','PrerequisitesPending'))
             JOIN installation_plans p ON p.id=g.plan_id WHERE i.profile_id=?1 AND i.app_id=?2 ORDER BY g.rowid DESC LIMIT 1",
            rusqlite::params![profile.0,app],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        let preference = active.as_ref().map(|(_, p)| p).or(preference.as_ref());
        let legacy = self.conn.prepare("SELECT release_id FROM installations WHERE profile_id=?1 AND app_id=?2 AND state<>'Removed'")?
            .query_map(rusqlite::params![profile.0,app],|r|r.get::<_,String>(0))?.collect::<Result<std::collections::HashSet<_>,_>>()?;
        let mut builds = Vec::new();
        for row in self.cached_releases(profile, app)? {
            let state = self.release_installation(profile, &row.value.id)?;
            let installed = legacy.contains(&row.value.id)
                || state
                    .as_ref()
                    .is_some_and(|s| s.generations.iter().any(|g| g.state != "Retired"));
            let pending = state.and_then(|s| {
                s.generations
                    .into_iter()
                    .rev()
                    .find(|g| matches!(g.state.as_str(), "Preparing" | "PrerequisitesPending"))
            });
            let snapshot = self
                .cached_snapshot(profile, &row.value.id)?
                .map(|s| s.value);
            let pinned = active
                .as_ref()
                .filter(|(release, _)| *release == row.value.id)
                .map(|(_, p)| p.as_str());
            let direction = if let Some(platform) = pinned {
                PLATFORMS
                    .into_iter()
                    .find(|p| *p == platform)
                    .and_then(|platform| {
                        let host = Host::detect();
                        host.native_rank(platform)
                            .or_else(|| {
                                (host.native == Some("linux/x86_64")
                                    && platform == "windows/x86_64"
                                    && windows_runtime)
                                    .then_some(2)
                            })
                            .map(|rank| Direction { platform, rank })
                    })
                    .ok_or("Installed plan requires an unavailable execution platform or runtime")
            } else if row.stale && !installed {
                Err("Release is missing from the current catalog")
            } else {
                let mut historical = None;
                if let Some(s) = &snapshot
                    && let Some((association, revision)) = historical_launch(s)
                {
                    let data: Option<String> = self
                        .conn
                        .query_row(
                            "SELECT value FROM library_meta WHERE key=?1",
                            [format!(
                                "launch-revision/{}/{association}/{revision}",
                                profile.0
                            )],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if let Some(data) = data {
                        let mut projected = s.clone();
                        if let Some(entry) = projected
                            .associations
                            .iter_mut()
                            .find(|a| a.association_id == association)
                        {
                            revision.clone_into(&mut entry.declaration.revision_id);
                            entry.declaration.data = serde_json::from_str(&data)?;
                            historical = Some(projected);
                        }
                    }
                }
                historical
                    .as_ref()
                    .or(snapshot.as_ref())
                    .ok_or("Declaration snapshot unavailable")
                    .and_then(|s| {
                        recommend_direction(
                            &row.value,
                            s,
                            Host::detect(),
                            windows_runtime,
                            preference.map(String::as_str),
                        )
                    })
            };
            builds.push(Build {
                pending,
                release: row.value,
                snapshot,
                direction,
                installed,
                update: false,
            });
        }
        if let Some((release, platform)) = &active {
            if let Some(position) = builds.iter().position(|b| &b.release.id == release)
                && let Some(update) = builds[..position]
                    .iter_mut()
                    .find(|b| !b.installed && b.direction.is_ok_and(|d| d.platform == platform))
            {
                update.update = true;
            }
            for build in &mut builds {
                if !build.installed && build.direction.is_ok_and(|d| d.platform != platform) {
                    build.direction = Err("Remove the installed build before changing platform");
                }
            }
        }
        builds.sort_by_key(|b| {
            (
                !b.installed,
                b.direction.is_err(),
                release_choice
                    .as_ref()
                    .is_some_and(|id| id != &b.release.id),
                preference.is_some_and(|p| b.direction.is_ok_and(|d| d.platform != p)),
                b.direction.map_or(u8::MAX, |d| d.rank),
            )
        });
        Ok(builds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture(scope: Option<&str>, platform: &str) -> (Release, DeclarationSnapshot) {
        let association = "c63fd0f0-9ada-4aa4-9b99-080c3b7bfe08";
        let revision = "6c182216-5e9a-48b0-8147-992b258e1fe3";
        let release = serde_json::from_value(
            json!({"id":"release","appId":"app","state":"Published","buildPlatform":scope}),
        )
        .unwrap();
        let snapshot = serde_json::from_value(json!({"releaseId":"release","app":{"revisionId":"app","data":{}},
            "release":{"revisionId":"revision","data":{"appDepot":{"platforms":[platform],"installation":{"version":1,
            "payload":[{"associationId":association,"destination":"","platforms":[platform]}],"launch":{"associationId":association,"revisionId":revision,"entryPointId":"play","destination":"System64/game"}}}}},
            "associations":[{"associationId":association,"declaration":{"revisionId":revision,"data":{"appDepot":{"entryPoints":[{"id":"play","target":{"type":"TreeFile","path":"System64/game"},"platforms":[platform],"launch":{"method":"NativePortableV1"}}]}}}}]})).unwrap();
        (release, snapshot)
    }

    #[test]
    fn native_secondary_and_external_runtime_are_distinct_capabilities() {
        for (host, scope, platform, runtime, rank) in [
            (
                "linux/x86_64",
                Some("linux/x86_64"),
                "linux/x86_64",
                true,
                Some(0),
            ),
            (
                "windows/x86_64",
                Some("windows/x86"),
                "windows/x86",
                false,
                Some(1),
            ),
            ("linux/x86_64", None, "windows/x86_64", true, Some(2)),
            ("linux/x86_64", None, "windows/x86_64", false, None),
            (
                "linux/x86_64",
                Some("linux/ppc64le"),
                "linux/ppc64le",
                true,
                None,
            ),
            ("linux/x86_64", Some("linux/x86"), "linux/x86", true, None),
            (
                "linux/x86_64",
                Some("future/arch"),
                "linux/x86_64",
                true,
                None,
            ),
            (
                "linux/x86_64",
                Some("linux/x86_64"),
                "windows/x86_64",
                true,
                None,
            ),
        ] {
            let (r, s) = fixture(scope, platform);
            assert_eq!(
                recommend_direction(
                    &r,
                    &s,
                    Host {
                        native: Some(host),
                        secondary: (host == "windows/x86_64").then_some("windows/x86")
                    },
                    runtime,
                    None
                )
                .ok()
                .map(|d| d.rank),
                rank,
                "{host} / {scope:?} / {platform}"
            );
        }
    }

    #[test]
    fn release_and_pinned_entry_identity_must_match() {
        let (mut r, mut s) = fixture(None, "linux/x86_64");
        s.associations[0].declaration.revision_id = "different".into();
        assert!(
            recommend_direction(
                &r,
                &s,
                Host {
                    native: Some("linux/x86_64"),
                    secondary: None
                },
                true,
                None
            )
            .is_err()
        );
        r.state = "Draft".into();
        assert!(
            recommend_direction(
                &r,
                &s,
                Host {
                    native: Some("linux/x86_64"),
                    secondary: None
                },
                true,
                None
            )
            .is_err()
        );
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn publication_order_preference_and_pre_migration_update_direction() {
        use crate::library::{Library, LibraryPaths};
        use rusqlite::params;
        let temp = tempfile::tempdir().unwrap();
        let mut lib = Library::open(LibraryPaths {
            metadata: temp.path().join("metadata"),
            content: temp.path().join("content"),
        })
        .unwrap();
        let profile = lib
            .add_profile("test", "http://localhost:8787", false)
            .unwrap()
            .id;
        lib.conn
            .execute("UPDATE profiles SET last_sync=1 WHERE id=?1", [&profile.0])
            .unwrap();
        lib.conn
            .execute("INSERT INTO apps VALUES(?1,'app','{}',1)", [&profile.0])
            .unwrap();
        let host = crate::launch::host().unwrap();
        let alternate = if cfg!(windows) {
            "windows/x86"
        } else {
            "windows/x86_64"
        };
        for (position, (id, platform)) in [
            ("0-new-alternative", alternate),
            ("z-new-native", host),
            ("a-old-native", host),
            ("1-old-alternative", alternate),
        ]
        .into_iter()
        .enumerate()
        {
            let (mut release, mut snapshot) = fixture(Some(platform), platform);
            id.clone_into(&mut release.id);
            id.clone_into(&mut snapshot.release_id);
            lib.conn
                .execute(
                    "INSERT INTO releases VALUES(?1,?2,'app',?3,1)",
                    params![profile.0, id, serde_json::to_string(&release).unwrap()],
                )
                .unwrap();
            lib.conn
                .execute(
                    "INSERT INTO release_history_order VALUES(?1,?2,?3)",
                    params![profile.0, id, position],
                )
                .unwrap();
            lib.conn
                .execute(
                    "INSERT INTO snapshots VALUES(?1,?2,?3,'app','revision',NULL,1)",
                    params![profile.0, id, serde_json::to_string(&snapshot).unwrap()],
                )
                .unwrap();
        }
        let builds = lib.application_builds(&profile, "app", true).unwrap();
        assert_eq!(builds[0].release.id, "z-new-native");
        lib.conn
            .execute(
                "INSERT INTO library_meta VALUES(?1,?2)",
                params![format!("platform/{}/app", profile.0), alternate],
            )
            .unwrap();
        assert_eq!(
            lib.application_builds(&profile, "app", true).unwrap()[0]
                .release
                .id,
            "0-new-alternative"
        );
        lib.conn.execute("INSERT INTO installation_plans(id,profile_id,plan_json,fingerprint) VALUES('plan',?1,?2,'fixture')",params![profile.0,json!({"platform":host}).to_string()]).unwrap();
        lib.conn.execute("INSERT INTO release_installations VALUES('installation',?1,'app','a-old-native','generation')",[&profile.0]).unwrap();
        lib.conn.execute("INSERT INTO installation_generations(id,installation_id,plan_id,state) VALUES('generation','installation','plan','Ready')",[]).unwrap();
        let builds = lib.application_builds(&profile, "app", true).unwrap();
        assert_eq!(builds[0].release.id, "a-old-native");
        assert_eq!(
            builds
                .iter()
                .filter(|b| b.update)
                .map(|b| b.release.id.as_str())
                .collect::<Vec<_>>(),
            ["z-new-native"]
        );
        assert!(
            builds
                .iter()
                .filter(|b| b.release.build_platform() == Some(alternate))
                .all(|b| b.direction.is_err())
        );
    }
    #[test]
    fn unscoped_updates_keep_a_compatible_preferred_direction() {
        let (r, mut s) = fixture(None, "linux/x86_64");
        let release = &mut s.release.data["appDepot"];
        release["platforms"] = json!(["linux/x86_64", "windows/x86_64"]);
        release["installation"]["payload"][0]["platforms"] = release["platforms"].clone();
        s.associations[0].declaration.data["appDepot"]["entryPoints"][0]["platforms"] =
            release["platforms"].clone();
        let host = Host {
            native: Some("linux/x86_64"),
            secondary: None,
        };
        assert_eq!(
            recommend_direction(&r, &s, host, true, None)
                .unwrap()
                .platform,
            "linux/x86_64"
        );
        assert_eq!(
            recommend_direction(&r, &s, host, true, Some("windows/x86_64"))
                .unwrap()
                .platform,
            "windows/x86_64"
        );
        let revision = s.associations[0].declaration.revision_id.clone();
        s.associations[0].declaration.revision_id = uuid::Uuid::new_v4().to_string();
        assert_eq!(historical_launch(&s).unwrap().1, revision);
    }
}
