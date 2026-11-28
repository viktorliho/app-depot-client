//! Steam-session dialogs around the shared Standard installation lifecycle.
use super::*;
use app_depot_core::{
    compatibility,
    installation::{self, Plan, ResolveRequest},
};

fn invalid(message: &str) -> CliError {
    LibraryError::Invalid(message.into()).into()
}

pub(super) fn runtimes() -> Vec<PathBuf> {
    compatibility::discover()
        .into_iter()
        .map(|r| r.executable().to_owned())
        .collect()
}

pub(super) fn default_runtime(lib: &Library) -> Result<Option<PathBuf>, CliError> {
    match fs::read(lib.paths.metadata.join("decky-windows-runtime.json")) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).map_err(LibraryError::Json)?,
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(LibraryError::Io(e).into()),
    }
}

pub(super) fn set_runtime(lib: &Library, path: &str) -> Result<(), CliError> {
    if !runtimes().contains(&PathBuf::from(path)) {
        return Err(invalid("Runtime is unavailable"));
    }
    let temp = lib
        .paths
        .metadata
        .join(format!(".decky-runtime-{}.tmp", std::process::id()));
    let mut file = fs::File::create_new(&temp).map_err(LibraryError::Io)?;
    let result = (|| -> io::Result<()> {
        serde_json::to_writer(&mut file, path)?;
        file.sync_all()?;
        fs::rename(&temp, lib.paths.metadata.join("decky-windows-runtime.json"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    Ok(result.map_err(LibraryError::Io)?)
}

pub(super) fn first_play(
    lib: &mut Library,
    profile: &ServerProfileId,
    app: &str,
    name: &str,
    choices: &mut Vec<LaunchCandidate>,
    session: &Session,
) -> Result<Option<LaunchCandidate>, CliError> {
    let selected = lib
        .selected_runtime(
            profile,
            app,
            default_runtime(lib)?.as_deref(),
            &compatibility::discover(),
        )?
        .map(|r| r.executable().to_owned());
    let builds = lib.application_builds(profile, app, selected.is_some())?;
    let installed = builds.iter().any(|b| b.installed);
    let mut releases = Vec::new();
    let mut reasons = Vec::new();
    for build in builds {
        if installed && !build.installed {
            continue;
        }
        let direction = match build.direction {
            Ok(d) => d,
            Err(e) => {
                reasons.push(format!(
                    "{}: {e}",
                    build.release.build_platform().unwrap_or("Unscoped")
                ));
                continue;
            }
        };
        if let Some(generation) = build.pending {
            releases.push((build.release, None, Some(generation), direction));
        } else if let Some(snapshot) = build.snapshot {
            let manifest = installation::manifest(&snapshot.release)?;
            let playable = manifest.as_ref().map_or_else(
                || choices.iter().any(|c| c.release_id == build.release.id),
                |m| m.launch.is_some(),
            );
            if playable {
                releases.push((
                    build.release,
                    manifest.map(|m| (snapshot.release.revision_id, m)),
                    None,
                    direction,
                ));
            }
        }
    }
    if releases.is_empty() {
        return Err(invalid(&format!(
            "No compatible playable release. {}",
            reasons.join("\n")
        )));
    }
    let label = |index: usize| {
        let (release, _, _, direction) = &releases[index];
        format!(
            "{} · {}",
            release.version.as_deref().unwrap_or(&release.id),
            direction.platform
        )
    };
    let index = if releases.len() > 1
        && session.choose(
            "Installation build",
            &label(0),
            vec![
                "Use recommended build".into(),
                "Other compatible builds".into(),
            ],
        )? == 1
    {
        session.choose(
            "Choose a build",
            "",
            (0..releases.len()).map(label).collect(),
        )?
    } else {
        0
    };
    let (release, manifest, pending, direction) = releases.swap_remove(index);
    if manifest.is_none() && pending.is_none() {
        choices.retain(|c| c.release_id == release.id);
        return Ok(None);
    }
    session.phase("Resolving installation plan");
    let api = profile_client(lib, profile)?;
    let saved = if let Some(g) = &pending {
        lib.prerequisite_requirements(profile, &g.plan_id)?
    } else {
        let (revision, manifest) =
            manifest.ok_or_else(|| invalid("Missing installation manifest"))?;
        let mut selections = installation::Selections::new();
        for group in manifest.options {
            let ids = session.options(&group)?;
            selections.insert(group.id, ids);
        }
        lib.resolve_plan(
            profile,
            &api,
            &release.id,
            &ResolveRequest {
                platform: direction.platform.into(),
                revision_id: Some(revision),
                selections,
            },
        )?
    };
    let plan: Plan = serde_json::from_value(saved.plan).map_err(LibraryError::Json)?;
    if plan.recipe.is_some()
        || plan.app_id != app
        || plan.platform != direction.platform
        || plan.release_id != release.id
        || plan.launch.is_none()
    {
        return Err(invalid("The reviewed plan cannot launch this application"));
    }
    let selected = selected.filter(|_| direction.rank == 2);
    let prerequisites = plan.prerequisites.unwrap_or_default();
    let mut consent = Vec::new();
    let mut sources: Vec<_> = plan
        .files
        .iter()
        .flat_map(|files| files.values())
        .map(|f| f.artifact_id.as_str())
        .collect();
    let mut components = Vec::new();
    for p in &prerequisites {
        if !p.optional
            || selected.is_some()
                && session.choose(
                    &p.name,
                    "Optional component",
                    vec!["Skip".into(), "Include".into()],
                )? == 1
        {
            consent.push(p.id.clone());
            sources.push(&p.file.artifact_id);
            components.push(format!("{} · {} {:?}", p.name, p.path, p.arguments));
        }
    }
    let mut review = format!(
        "{} · {}\n{}\nRuntime: {}\nComponents: {}",
        release.version.as_deref().unwrap_or(&release.id),
        direction.platform,
        download_summary(lib, profile, &sources)?,
        selected
            .as_ref()
            .map_or_else(|| "Native".into(), |p| p.display().to_string()),
        if components.is_empty() {
            "None".into()
        } else {
            components.join("\n")
        }
    );
    for note in plan.unresolved {
        review.push_str(&format!("\n{note}"));
    }
    let action = if pending.is_some() {
        "Resume and retry incomplete components"
    } else {
        "Approve installation and play"
    };
    session.choose(&format!("Install {name}"), &review, vec![action.into()])?;
    session.check()?;
    session.activity.lock().unwrap().release = Some(release.id.clone());
    if index != 0 {
        lib.prefer_install_plan(profile, &saved.id)?;
    }
    let mut runtime = selected
        .map(|p| lib.bind_application_runtime(profile, &saved.id, &p))
        .transpose()?;
    let mut progress = |phase: &str| session.phase(phase);
    let retry = pending.is_some();
    let generation = if let Some(g) = pending.filter(|g| g.state == "PrerequisitesPending") {
        Some(g)
    } else {
        lib.install_saved_plan_with_progress(profile, &saved.id, Some(&api), &mut progress)?
            .generations
            .into_iter()
            .rev()
            .find(|g| g.plan_id == saved.id && g.state == "PrerequisitesPending")
    };
    if let Some(g) = generation {
        session.check()?;
        let round =
            lib.confirm_prerequisites(profile, &g.id, &saved.fingerprint, &consent, retry)?;
        use app_depot_core::prerequisite::{
            PrerequisiteExecutor, PrerequisiteOutcome, PrerequisiteRequest,
        };
        struct Cancellable<'a> {
            runtime: Option<&'a mut compatibility::ApplicationRuntime>,
            session: &'a Session,
        }
        impl PrerequisiteExecutor for Cancellable<'_> {
            fn execute(&mut self, request: &PrerequisiteRequest<'_>) -> PrerequisiteOutcome {
                if self.session.check().is_err() {
                    PrerequisiteOutcome::Cancelled
                } else {
                    self.runtime.as_mut().map_or_else(
                        || {
                            PrerequisiteOutcome::Failed(
                                "Native Linux prerequisite execution is unavailable".into(),
                            )
                        },
                        |runtime| runtime.execute(request),
                    )
                }
            }
        }
        let result = lib.process_prerequisites_with_progress(
            profile,
            &g.id,
            &round,
            Some(&api),
            &mut Cancellable {
                runtime: runtime.as_mut(),
                session,
            },
            &mut progress,
        )?;
        if let Some(error) = result
            .generations
            .iter()
            .find(|value| value.id == g.id)
            .and_then(|g| g.last_error.as_deref())
        {
            return Err(invalid(error));
        }
    }
    session.check()?;
    let choice = lib
        .launch_candidates(profile, &release.id)?
        .into_iter()
        .find(|c| c.status == "Ready")
        .ok_or_else(|| {
            invalid("Installation is incomplete. Retry to review the pending components.")
        })?;
    Ok(Some(choice))
}
