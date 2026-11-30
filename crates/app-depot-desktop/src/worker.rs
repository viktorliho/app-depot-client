//! Desktop commands and snapshots. All network, SQLite, hashing and image work stays here.

use app_depot_core::{
    ServerProfileId,
    api::ApiClient,
    installation::{ResolveRequest, SavedPlan, Selections},
    launch::LaunchCandidate,
    library::{Library, LibraryPaths, LocalIssue, Profile},
    managed::{Installation, StorageUsage},
    models::{App, Artifact, Association, DeclarationSnapshot, Release},
    prerequisite::{PrerequisiteExecutor, PrerequisiteOutcome, PrerequisiteRequest},
    release_install::ReleaseInstallation,
    secrets::{NativeSecrets, SecretStore},
    transfer::{DownloadJob, TransferObservation, TransferPhase, VerifiedFile},
    tree_download::{TreeFileProgress, VerifiedTree},
};
use eframe::egui;
use image::ImageReader;
use std::{
    collections::{HashMap, HashSet},
    io::Cursor,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArtUse {
    Grid,
    Detail,
}

#[derive(Clone)]
pub struct AssociationView {
    pub association: Association,
    pub artifact: Option<Artifact>,
}

#[derive(Clone)]
pub struct ReleaseView {
    pub release: Release,
    pub associations: Vec<AssociationView>,
    pub runtime: Option<String>,
    pub runtime_path: Option<PathBuf>,
    pub runtime_bound: bool,
    pub update: bool,
    pub direction: Result<app_depot_core::selection::Direction, &'static str>,
    pub declaration: Option<DeclarationSnapshot>,
}

#[derive(Clone)]
pub struct AppView {
    pub preference: (bool, bool),
    pub user: Option<String>,
    pub app: App,
    pub releases: Vec<ReleaseView>,
    pub stale: bool,
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub selected: Option<ServerProfileId>,
    pub profiles: Vec<Profile>,
    pub apps: Vec<AppView>,
    pub jobs: Vec<DownloadJob>,
    pub job_context: HashMap<String, (String, String, String)>,
    pub files: Vec<VerifiedFile>,
    pub trees: Vec<VerifiedTree>,
    pub local_issues: Vec<LocalIssue>,
    pub installations: Vec<Installation>,
    pub cloud_groups: Vec<(String, String)>,
    pub standard: HashMap<String, Arc<ReleaseInstallation>>,
    pub plans: HashMap<String, Arc<SavedPlan>>,
    pub prerequisites: HashMap<String, serde_json::Value>,
    pub launches: Vec<LaunchCandidate>,
    #[cfg(windows)]
    pub update_occupancy_clear: Option<bool>,
    pub library_data: PathBuf,
    pub runtimes: Vec<PathBuf>,
    pub library_content: PathBuf,
}

#[derive(Clone)]
pub enum Command {
    #[cfg(any(target_os = "linux", windows))]
    Cloud {
        profile: ServerProfileId,
        user: String,
        app: String,
        action: app_depot_core::user_data::installed::CloudAction,
    },
    Preference {
        profile: ServerProfileId,
        user: String,
        app: String,
        favorite: bool,
        hidden: bool,
    },
    ResolveManifest {
        platform: String,
        request: u64,
        profile: ServerProfileId,
        release: String,
        revision: String,
        selections: Selections,
    },
    InstallManifest {
        remember_release: bool,
        #[cfg(target_os = "linux")]
        runtime: Option<PathBuf>,
        profile: ServerProfileId,
        release: String,
        plan: String,
        fingerprint: String,
        selected: Vec<String>,
        generation: Option<String>,
        retry: bool,
    },
    #[cfg(target_os = "linux")]
    CancelPrerequisite {
        profile: ServerProfileId,
        release: String,
    },
    StandardVerify {
        profile: ServerProfileId,
        release: String,
    },
    StandardUninstall {
        profile: ServerProfileId,
        release: String,
    },
    Refresh(Option<ServerProfileId>),
    Sync(ServerProfileId),
    Connect {
        existing: Option<ServerProfileId>,
        pair: bool,
        password: Option<(String, String)>,
        name: String,
        url: String,
        allow_http: bool,
        token: Option<String>,
        persist: bool,
        attempt: u64,
    },
    CancelConnect(u64),
    RenameProfile {
        id: ServerProfileId,
        name: String,
    },
    MoveProfile {
        id: ServerProfileId,
        url: String,
        allow_http: bool,
    },
    ArchiveProfile(ServerProfileId),
    SetToken {
        id: ServerProfileId,
        token: String,
        persist: bool,
    },
    RemoveToken(ServerProfileId),
    Download {
        profile: ServerProfileId,
        release: String,
        association: String,
        kind: String,
    },
    Pause(String),
    Resume(String),
    Retry(String),
    MoveToTop(String),
    Cancel(String),
    #[cfg(windows)]
    RemoveFailedDownload(String),
    TreeFiles(String),
    Artwork {
        profile: ServerProfileId,
        app: String,
        usage: ArtUse,
    },
    Reveal(PathBuf),
    StorageUsage,
    RemoveInstallation {
        id: String,
        complete: bool,
    },
    VerifyInstallation(String),
    #[cfg(windows)]
    InstallArtifact(String),
    RepairInstallation(String),
    RemoveArtifact {
        profile: ServerProfileId,
        association: String,
    },
    RemoveApp {
        profile: ServerProfileId,
        app: String,
        complete: bool,
    },
    RepairSource {
        profile: ServerProfileId,
        association: String,
    },
}

static MANIFEST_BUSY: AtomicBool = AtomicBool::new(false);
pub(crate) fn manifest_platform() -> Option<&'static str> {
    app_depot_core::launch::host()
}
fn native_prerequisite_executor() -> Option<Box<dyn PrerequisiteExecutor>> {
    cfg!(windows).then(|| {
        Box::new(app_depot_core::prerequisite::NativeExecutor) as Box<dyn PrerequisiteExecutor>
    })
}
pub(crate) fn native_prerequisites_available() -> bool {
    native_prerequisite_executor().is_some()
}
pub(crate) fn standard_operation_key(profile: &ServerProfileId, release: &str) -> String {
    format!("standard:{}:{release}", profile.0)
}
struct UnavailableExecutor;
impl PrerequisiteExecutor for UnavailableExecutor {
    fn execute(&mut self, _: &PrerequisiteRequest<'_>) -> PrerequisiteOutcome {
        PrerequisiteOutcome::Failed("Native prerequisite execution is unavailable".into())
    }
}
#[expect(
    clippy::too_many_arguments,
    reason = "bind the exact reviewed plan and consent"
)]
fn run_standard(
    lib: &mut Library,
    profile: &ServerProfileId,
    release: &str,
    plan: &str,
    fingerprint: &str,
    selected: &[String],
    generation: Option<&str>,
    retry: bool,
    api: Option<&ApiClient>,
    executor: Option<&mut dyn PrerequisiteExecutor>,
    progress: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let saved = lib
        .prerequisite_requirements(profile, plan)
        .map_err(|e| e.to_string())?;
    if saved.fingerprint != fingerprint || saved.plan["releaseId"] != release {
        return Err("Reviewed installation plan changed".into());
    }
    let generation = if let Some(g) = generation {
        let state = lib
            .release_installation(profile, release)
            .map_err(|e| e.to_string())?
            .ok_or("Installation no longer exists")?;
        if !state.generations.iter().any(|entry| {
            entry.id == g && entry.plan_id == plan && entry.state == "PrerequisitesPending"
        }) {
            return Err("Reviewed generation changed".into());
        }
        g.to_owned()
    } else {
        let state = lib
            .install_saved_plan_with_progress(profile, plan, api, progress)
            .map_err(|e| e.to_string())?;
        if let Some(g) = state
            .generations
            .iter()
            .rev()
            .find(|g| g.plan_id == plan && g.state == "PrerequisitesPending")
        {
            g.id.clone()
        } else {
            return Ok(());
        }
    };
    if !selected.is_empty() && executor.is_none() {
        return Ok(());
    }
    let consent = lib
        .confirm_prerequisites(profile, &generation, fingerprint, selected, retry)
        .map_err(|e| e.to_string())?;
    struct Adapter<'a>(&'a mut dyn PrerequisiteExecutor);
    impl PrerequisiteExecutor for Adapter<'_> {
        fn execute(&mut self, r: &PrerequisiteRequest<'_>) -> PrerequisiteOutcome {
            self.0.execute(r)
        }
    }
    let mut unavailable = UnavailableExecutor;
    let mut adapter = Adapter(executor.unwrap_or(&mut unavailable));
    lib.process_prerequisites_with_progress(
        profile,
        &generation,
        &consent,
        api,
        &mut adapter,
        progress,
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) const WINDOWS_INSTALL_ONLY: bool = cfg!(windows);
pub(crate) const WINDOWS_INSTALL_NOTICE: &str = "Windows supports File and Tree downloads. Retry resumes a failed transfer. Uninstall removes installation working copies and retains verified downloads.";

impl Command {
    fn blocked_on_windows(&self) -> bool {
        match self {
            Self::Download { kind, .. } => !matches!(kind.as_str(), "File" | "Tree"),
            Self::RemoveInstallation { complete, .. } => *complete,
            Self::Reveal(_)
            | Self::StorageUsage
            | Self::RepairInstallation(_)
            | Self::RemoveArtifact { .. }
            | Self::RemoveApp { .. }
            | Self::RepairSource { .. } => true,
            _ => false,
        }
    }
}

pub enum Event {
    #[cfg(any(target_os = "linux", windows))]
    SaveConflict(Box<LaunchCandidate>, String, String),
    #[cfg(any(target_os = "linux", windows))]
    Cloud(
        ServerProfileId,
        String,
        String,
        Result<serde_json::Value, String>,
    ),
    Snapshot(Box<Snapshot>),
    ManifestResolved {
        request: u64,
        result: Result<Arc<SavedPlan>, String>,
    },
    StorageUsage(StorageUsage),
    Jobs {
        profile: ServerProfileId,
        jobs: Vec<DownloadJob>,
        context: Option<HashMap<String, (String, String, String)>>,
    },
    JobChanged,
    CatalogChanged(ServerProfileId),
    TreeFiles {
        job: String,
        files: Vec<TreeFileProgress>,
    },
    Transfer {
        job: String,
        observation: TransferObservation,
        at: Instant,
    },
    Artwork {
        profile: ServerProfileId,
        user: Option<String>,
        app: String,
        usage: ArtUse,
        binding: String,
        image: egui::ColorImage,
    },
    ArtworkMissing {
        profile: ServerProfileId,
        app: String,
        usage: ArtUse,
    },
    Notice(String),
    Error(String),
    LocalOperation {
        id: String,
        phase: Option<String>,
    },
    #[cfg(not(windows))]
    Integrity(app_depot_core::managed::InstallationIntegrity),
    SelectProfile(ServerProfileId),
    Launch {
        profile: ServerProfileId,
        association: String,
        entry: String,
        state: String,
        message: String,
    },
    SyncState {
        profile: ServerProfileId,
        running: bool,
    },
    RefreshError {
        profile: ServerProfileId,
        message: String,
    },
    Pairing {
        attempt: u64,
        message: String,
    },
    ConnectionResult {
        connected: bool,
        needs_token: bool,
        message: String,
    },
}

enum Background {
    DownloadFinished {
        id: String,
        result: Result<(), String>,
    },
    Synced {
        profile: ServerProfileId,
        result: Result<(), String>,
        retryable: bool,
        rate_limited: bool,
    },
    Connected {
        existing: Option<ServerProfileId>,
        attempt: u64,
        name: String,
        url: String,
        allow_http: bool,
        token: Option<String>,
        persist: bool,
        result: Result<String, app_depot_core::api::ApiError>,
    },
}

const REFRESH_INTERVAL: Duration = Duration::from_secs(600);
struct RefreshState {
    running: bool,
    pending_force: bool,
    failures: u32,
    next: Instant,
    blocked: bool,
}
impl RefreshState {
    fn new() -> Self {
        Self {
            running: false,
            pending_force: false,
            failures: 0,
            next: Instant::now(),
            blocked: false,
        }
    }
    fn finish(&mut self, success: bool, retryable: bool, rate_limited: bool, jitter: u64) {
        self.running = false;
        if success {
            self.failures = 0;
            self.blocked = false;
            self.next = Instant::now() + REFRESH_INTERVAL;
        } else if retryable {
            self.failures = self.failures.saturating_add(1);
            let seconds = (5_u64 << self.failures.min(7))
                .min(600)
                .max(if rate_limited { 60 } else { 0 })
                + jitter;
            self.next = Instant::now() + Duration::from_secs(seconds);
        } else {
            self.blocked = true;
        }
    }
    fn credential_changed(&mut self) -> bool {
        if self.running {
            self.pending_force = true;
            false
        } else {
            self.blocked = false;
            self.failures = 0;
            true
        }
    }
}
fn refresh_due(
    state: &RefreshState,
    last_sync: Option<i64>,
    at: Instant,
    epoch: i64,
    force: bool,
) -> bool {
    !state.running
        && (force
            || (!state.blocked
                && at >= state.next
                && !last_sync.is_some_and(|last| {
                    state.failures == 0
                        && epoch.saturating_sub(last) < REFRESH_INTERVAL.as_millis() as i64
                })))
}

pub struct Worker {
    paths: LibraryPaths,
    event_sender: Sender<Event>,
    ctx: egui::Context,
    pub commands: Sender<Command>,
    pub events: Receiver<Event>,
    cancelled_connect: Arc<AtomicU64>,
}

struct ArtTask {
    profile: Profile,
    token: Option<String>,
    app: String,
    usage: ArtUse,
}

impl Worker {
    pub fn start(paths: LibraryPaths, ctx: egui::Context) -> Self {
        let (commands, rx) = mpsc::channel();
        let (tx, events) = mpsc::channel();
        let cancelled_connect = Arc::new(AtomicU64::new(0));
        let cancelled = cancelled_connect.clone();
        let worker = Self {
            paths: paths.clone(),
            event_sender: tx.clone(),
            ctx: ctx.clone(),
            commands,
            events,
            cancelled_connect,
        };
        thread::spawn(move || run(paths, rx, tx, ctx, cancelled));
        worker
    }
    // Play must not wait behind a multi-gigabyte offline integrity inspection.
    pub fn play(&self, candidate: &LaunchCandidate) -> Result<(), String> {
        let profile = candidate.profile_id.clone();
        let release = candidate.release_id.clone();
        let entry = candidate.entry_id.clone();
        let association = candidate.association_id.clone();
        let declaration_revision = candidate.selection_revision().to_owned();
        static ACTIVE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
        let active = ACTIVE.get_or_init(|| Mutex::new(HashSet::new()));
        let key = format!("{}:{association}:{entry}", profile.0);
        if !active
            .lock()
            .map_err(|_| "launch state unavailable")?
            .insert(key.clone())
        {
            return Ok(());
        }
        let paths = self.paths.clone();
        let tx = self.event_sender.clone();
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let announce = |state: &str, message: String| {
                send(
                    &tx,
                    &ctx,
                    Event::Launch {
                        profile: profile.clone(),
                        association: association.clone(),
                        entry: entry.clone(),
                        state: state.into(),
                        message,
                    },
                )
            };
            announce("Starting", "Checking local content before launch".into());
            let result = (|| -> Result<(), String> {
                let mut lib = Library::open(paths).map_err(|e| e.to_string())?;
                let candidate = lib
                    .launch_candidates(&profile, &release)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .find(|c| c.association_id == association && c.entry_id == entry)
                    .ok_or("selected launch declaration is no longer cached")?;
                if candidate.selection_revision() != declaration_revision {
                    return Err(
                        "Launch declaration changed; review the updated choice before playing"
                            .into(),
                    );
                }
                if candidate.status == "PreparationRequired" {
                    announce("Preparing", "Creating the writable application copy".into());
                    lib.prepare_portable(&profile, &association)
                        .map_err(|e| format!("Preparation failed: {e}"))?;
                    send(&tx, &ctx, Event::JobChanged);
                } else if candidate.status != "Ready" {
                    return Err(format!("{}: {}", candidate.status, candidate.reason));
                }
                #[cfg(any(windows, target_os = "linux"))]
                let cloud = match lib.cloud_before_play(&profile, &release) {
                    Err(app_depot_core::library::LibraryError::SaveConflict { user, app }) => {
                        announce("Conflict", "Choose which saves to use".into());
                        send(
                            &tx,
                            &ctx,
                            Event::SaveConflict(Box::new(candidate), user, app),
                        );
                        return Ok(());
                    }
                    result => result.map_err(|e| e.to_string())?,
                };
                let mut child = lib
                    .play_declared(
                        &profile,
                        &release,
                        &association,
                        &entry,
                        &declaration_revision,
                    )
                    .map_err(|e| e.to_string())?;
                let pid = child.id();
                if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                    #[cfg(any(windows, target_os = "linux"))]
                    if status.success()
                        && let Some(play) = cloud
                    {
                        lib.cloud_after_exit(play).map_err(|e| e.to_string())?;
                    }
                    announce(
                        "Exited",
                        format!("Process {pid} exited immediately: {status}"),
                    );
                    return Ok(());
                }
                announce("Running", format!("Process {pid} started"));
                let status = child.wait().map_err(|e| e.to_string())?;
                #[cfg(any(windows, target_os = "linux"))]
                if status.success()
                    && let Some(play) = cloud
                {
                    lib.cloud_after_exit(play).map_err(|e| e.to_string())?;
                }
                announce("Exited", format!("Process {pid} exited: {status}"));
                Ok(())
            })();
            if let Err(error) = result {
                announce("Launch failed", error)
            }
            if let Some(active) = ACTIVE.get()
                && let Ok(mut active) = active.lock()
            {
                active.remove(&key);
            }
        });
        Ok(())
    }
    pub fn send(&self, command: Command) {
        if let Command::CancelConnect(attempt) = &command {
            self.cancelled_connect.store(*attempt, Ordering::SeqCst);
        }
        let _ = self.commands.send(command);
    }
}

fn send(tx: &Sender<Event>, ctx: &egui::Context, event: Event) {
    if tx.send(event).is_ok() {
        ctx.request_repaint();
    }
}

fn send_jobs(
    lib: &Library,
    profile: &ServerProfileId,
    with_context: bool,
    tx: &Sender<Event>,
    ctx: &egui::Context,
) -> Result<(), String> {
    let jobs = lib.visible_jobs(profile).map_err(|e| e.to_string())?;
    let context = if with_context {
        let mut context = HashMap::new();
        for job in &jobs {
            if let Some(value) = lib
                .display_context_for_association(&job.profile_id, &job.association_id)
                .map_err(|e| e.to_string())?
            {
                context.insert(job.id.clone(), value);
            }
        }
        Some(context)
    } else {
        None
    };
    send(
        tx,
        ctx,
        Event::Jobs {
            profile: profile.clone(),
            jobs,
            context,
        },
    );
    Ok(())
}

fn client(profile: &Profile, memory: &HashMap<String, String>) -> Result<ApiClient, String> {
    let token = match memory.get(&profile.id.0) {
        Some(value) => Some(value.clone()),
        None => profile
            .credential_ref
            .as_deref()
            .map(|reference| NativeSecrets.get(reference))
            .transpose()
            .map_err(|e| e.to_string())?,
    };
    profile
        .connect(token, profile.origin.starts_with("http://"))
        .map_err(|e| e.to_string())
}

pub(crate) fn snapshot(
    lib: &Library,
    selected: Option<&ServerProfileId>,
) -> Result<Snapshot, String> {
    let mut result = Snapshot {
        selected: selected.cloned(),
        profiles: lib.profiles(true).map_err(|e| e.to_string())?,
        library_data: lib.paths.metadata.clone(),
        library_content: lib.paths.content.clone(),
        ..Snapshot::default()
    };
    if let Some(id) = selected {
        #[cfg(any(target_os = "linux", windows))]
        {
            result.cloud_groups = lib.cached_cloud_groups(id).map_err(|e| e.to_string())?;
        }
        result.jobs = lib.visible_jobs(id).map_err(|e| e.to_string())?;
    }
    for job in &result.jobs {
        if let Some(context) = lib
            .display_context_for_association(&job.profile_id, &job.association_id)
            .map_err(|e| e.to_string())?
        {
            result.job_context.insert(job.id.clone(), context);
        }
    }
    if let Some(id) = selected {
        #[cfg(target_os = "linux")]
        let available = app_depot_core::compatibility::discover();
        #[cfg(target_os = "linux")]
        let default = crate::preferences::load(&lib.paths.metadata)?.windows_runtime;
        #[cfg(target_os = "linux")]
        {
            result.runtimes = available
                .iter()
                .map(|r| r.executable().to_owned())
                .collect();
        }
        for row in lib.cached_apps(id).map_err(|e| e.to_string())? {
            #[cfg(target_os = "linux")]
            let selected_runtime = lib
                .selected_runtime(id, &row.value.id, default.as_deref(), &available)
                .map_err(|e| e.to_string())?;
            #[cfg(target_os = "linux")]
            let runtime_path = selected_runtime.as_ref().map(|r| r.executable().to_owned());
            #[cfg(not(target_os = "linux"))]
            let runtime_path = None;
            #[cfg(target_os = "linux")]
            let runtime = selected_runtime.map(|r| match r {
                app_depot_core::compatibility::Runtime::Wine(_) => "Wine".to_string(),
                app_depot_core::compatibility::Runtime::Proton { .. } => "Proton".to_string(),
            });
            #[cfg(not(target_os = "linux"))]
            let runtime: Option<String> = None;
            #[cfg(target_os = "linux")]
            let runtime_bound = lib
                .bound_runtime_path(id, &row.value.id)
                .map_err(|e| e.to_string())?
                .is_some();
            #[cfg(not(target_os = "linux"))]
            let runtime_bound = false;
            let mut releases = Vec::new();
            for release in lib
                .application_builds(id, &row.value.id, runtime.is_some())
                .map_err(|e| e.to_string())?
            {
                let mut associations = Vec::new();
                for association in lib
                    .cached_associations(id, &release.release.id)
                    .map_err(|e| e.to_string())?
                {
                    let artifact = lib
                        .cached_artifact(id, &association.value.artifact_id)
                        .map_err(|e| e.to_string())?
                        .map(|v| v.value);
                    associations.push(AssociationView {
                        association: association.value,
                        artifact,
                    });
                }
                releases.push(ReleaseView {
                    runtime: runtime.clone(),
                    runtime_path: runtime_path.clone(),
                    runtime_bound,
                    update: release.update,
                    declaration: release.snapshot,
                    direction: release.direction,
                    release: release.release,
                    associations,
                });
            }
            result.apps.push(AppView {
                preference: lib
                    .preference(id, &row.value.id)
                    .map_err(|e| e.to_string())?,
                user: lib
                    .personal_owner(id)
                    .map_err(|e| e.to_string())?
                    .map(|(_, user)| user),
                app: row.value,
                releases,
                stale: row.stale,
            });
        }
        let (files, file_issues) = lib.inspect_files(Some(id)).map_err(|e| e.to_string())?;
        result.files = files;
        result.local_issues.extend(file_issues);
        result.installations = lib.installations(Some(id)).map_err(|e| e.to_string())?;
        let (trees, tree_issues) = lib.inspect_trees(Some(id)).map_err(|e| e.to_string())?;
        result.trees = trees;
        result.local_issues.extend(tree_issues);

        for plan in lib.visible_plans(id).map_err(|e| e.to_string())? {
            result.plans.insert(plan.id.clone(), Arc::new(plan));
        }
        let releases: HashSet<_> = result
            .plans
            .values()
            .filter_map(|p| p.plan["releaseId"].as_str())
            .collect();
        for release in releases {
            if let Some(installation) = lib
                .release_installation(id, release)
                .map_err(|e| e.to_string())?
            {
                for generation in &installation.generations {
                    if (generation.state == "PrerequisitesPending"
                        || (generation.state == "Ready"
                            && result.plans.get(&generation.plan_id).is_some_and(|p| {
                                p.plan["prerequisites"]
                                    .as_array()
                                    .is_some_and(|p| !p.is_empty())
                            })))
                        && let Ok(progress) = lib.prerequisite_progress(id, &generation.id)
                    {
                        result.prerequisites.insert(generation.id.clone(), progress);
                    }
                }
                result
                    .standard
                    .insert(release.to_owned(), Arc::new(installation));
            }
        }
        // Installed Standard generations use their pinned plans even if the
        // current catalog declaration has disappeared.
        for release in result.standard.keys() {
            result.launches.extend(
                lib.launch_candidates(id, release)
                    .map_err(|e| e.to_string())?,
            );
        }
        for app in &result.apps {
            for release in &app.releases {
                if release.declaration.is_some()
                    && !result.standard.contains_key(&release.release.id)
                {
                    result.launches.extend(
                        lib.launch_candidates(id, &release.release.id)
                            .map_err(|e| e.to_string())?,
                    );
                }
            }
        }
    }
    #[cfg(windows)]
    {
        result.update_occupancy_clear = lib
            .windows_active_processes()
            .ok()
            .map(|processes| processes.is_empty());
    }
    Ok(result)
}

#[expect(
    clippy::too_many_arguments,
    reason = "one worker operation needs library, command, and event channels"
)]
fn operation(
    lib: &mut Library,
    selected: &mut Option<ServerProfileId>,
    memory: &mut HashMap<String, String>,
    paths: &LibraryPaths,
    cmd: Command,
    tx: &Sender<Event>,
    art_tx: &Sender<ArtTask>,
    ctx: &egui::Context,
) -> Result<bool, String> {
    if WINDOWS_INSTALL_ONLY && cmd.blocked_on_windows() {
        return Err(WINDOWS_INSTALL_NOTICE.into());
    }
    match &cmd {
        Command::Pause(id)
        | Command::Resume(id)
        | Command::Cancel(id)
        | Command::Retry(id)
        | Command::MoveToTop(id)
        | Command::TreeFiles(id)
            if !selected
                .as_ref()
                .is_some_and(|p| lib.job_visible(p, id).unwrap_or(false)) =>
        {
            return Err("Download unavailable for the selected account".into());
        }
        _ => {}
    }
    let jobs_only = matches!(
        &cmd,
        Command::Download { .. }
            | Command::Pause(_)
            | Command::Resume(_)
            | Command::Retry(_)
            | Command::MoveToTop(_)
            | Command::Cancel(_)
    );
    let standard_remove = matches!(&cmd, Command::StandardUninstall { .. });
    match cmd {
        Command::ResolveManifest {
            platform,
            request,
            profile,
            release,
            revision,
            selections,
        } => {
            let api = lib
                .profile(&profile)
                .map_err(|e| e.to_string())
                .and_then(|p| client(&p, memory));
            let paths = paths.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                let result = (|| {
                    let api = api?;
                    let lib = Library::open(paths).map_err(|e| e.to_string())?;
                    lib.resolve_plan(
                        &profile,
                        &api,
                        &release,
                        &ResolveRequest {
                            platform,
                            revision_id: Some(revision),
                            selections,
                        },
                    )
                    .map(Arc::new)
                    .map_err(|e| e.to_string())
                })();
                send(&tx, &ctx, Event::ManifestResolved { request, result });
            });
            return Ok(false);
        }
        Command::InstallManifest {
            remember_release,
            #[cfg(target_os = "linux")]
            runtime,
            profile,
            release,
            plan,
            fingerprint,
            selected: choices,
            generation,
            retry,
        } => {
            let key = standard_operation_key(&profile, &release);
            let p = match lib.profile(&profile) {
                Ok(p) => p,
                Err(e) => {
                    send(
                        tx,
                        ctx,
                        Event::LocalOperation {
                            id: key,
                            phase: None,
                        },
                    );
                    return Err(e.to_string());
                }
            };
            let api = if p.archived {
                None
            } else {
                client(&p, memory).ok()
            };
            if MANIFEST_BUSY.swap(true, Ordering::SeqCst) {
                send(
                    tx,
                    ctx,
                    Event::LocalOperation {
                        id: key,
                        phase: None,
                    },
                );
                return Err("Another installation is active".into());
            }
            let paths = paths.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                send(
                    &tx,
                    &ctx,
                    Event::LocalOperation {
                        id: key.clone(),
                        phase: Some("Downloading and preparing installation".into()),
                    },
                );
                let mut executor = native_prerequisite_executor();
                let result = Library::open(paths)
                    .map_err(|e| e.to_string())
                    .and_then(|mut lib| {
                        #[cfg(target_os = "linux")]
                        let saved = lib
                            .prerequisite_requirements(&profile, &plan)
                            .map_err(|e| e.to_string())?;
                        #[cfg(target_os = "linux")]
                        if saved.plan["platform"] == "windows/x86_64" {
                            let app = saved.plan["appId"]
                                .as_str()
                                .ok_or("Missing plan application")?;
                            let default =
                                crate::preferences::load(&lib.paths.metadata)?.windows_runtime;
                            let runtime = lib
                                .selected_runtime(
                                    &profile,
                                    app,
                                    runtime.as_deref().or(default.as_deref()),
                                    &app_depot_core::compatibility::discover(),
                                )
                                .map_err(|e| e.to_string())?
                                .ok_or("Selected Windows runtime is unavailable")?;
                            let selected = runtime.executable();
                            executor = Some(Box::new(
                                lib.bind_application_runtime(&profile, &plan, selected)
                                    .map_err(|e| e.to_string())?,
                            ));
                        }
                        if remember_release {
                            lib.prefer_install_plan(&profile, &plan)
                                .map_err(|e| e.to_string())?;
                        }
                        run_standard(
                            &mut lib,
                            &profile,
                            &release,
                            &plan,
                            &fingerprint,
                            &choices,
                            generation.as_deref(),
                            retry,
                            api.as_ref(),
                            executor
                                .as_mut()
                                .map(|e| e.as_mut() as &mut dyn PrerequisiteExecutor),
                            &mut |phase| {
                                send(
                                    &tx,
                                    &ctx,
                                    Event::LocalOperation {
                                        id: key.clone(),
                                        phase: Some(phase.to_owned()),
                                    },
                                )
                            },
                        )
                    });
                if let Err(e) = result {
                    send(
                        &tx,
                        &ctx,
                        Event::Error(format!(
                            "Installation attempt (build {}, plan {plan}): {e}",
                            env!("APP_DEPOT_SOURCE_REVISION")
                        )),
                    );
                }
                MANIFEST_BUSY.store(false, Ordering::SeqCst);
                send(
                    &tx,
                    &ctx,
                    Event::LocalOperation {
                        id: key,
                        phase: None,
                    },
                );
                send(&tx, &ctx, Event::JobChanged);
            });
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        Command::CancelPrerequisite { profile, release } => {
            lib.cancel_compatibility_prerequisite(&profile, &release)
                .map_err(|e| e.to_string())?;
        }
        Command::StandardVerify { profile, release }
        | Command::StandardUninstall { profile, release } => {
            let remove = standard_remove;
            let key = standard_operation_key(&profile, &release);
            let paths = paths.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                send(
                    &tx,
                    &ctx,
                    Event::LocalOperation {
                        id: key.clone(),
                        phase: Some(
                            if remove {
                                "Removing installation"
                            } else {
                                "Verifying installation"
                            }
                            .into(),
                        ),
                    },
                );
                let result = Library::open(paths).and_then(|mut lib| {
                    if remove {
                        lib.uninstall_release_installation(&profile, &release)
                    } else {
                        lib.verify_release_installation(&profile, &release)
                    }
                });
                match result {
                    Ok(()) => send(
                        &tx,
                        &ctx,
                        Event::Notice(
                            if remove {
                                "Application uninstalled; verified downloads retained"
                            } else {
                                "Installation verified"
                            }
                            .into(),
                        ),
                    ),
                    Err(e) => send(&tx, &ctx, Event::Error(e.to_string())),
                }
                send(
                    &tx,
                    &ctx,
                    Event::LocalOperation {
                        id: key,
                        phase: None,
                    },
                );
                send(&tx, &ctx, Event::JobChanged);
            });
            return Ok(false);
        }

        Command::Refresh(id) => {
            *selected = id.clone();
            if let Some(id) = id {
                let p = lib.profile(&id).map_err(|e| e.to_string())?;
                if p.account_id.is_some() {
                    let token = match memory.get(&id.0) {
                        Some(t) => Some(t.clone()),
                        None => p
                            .credential_ref
                            .as_deref()
                            .map(|r| NativeSecrets.get(r))
                            .transpose()
                            .map_err(|e| {
                                let _ = lib.lock_profile_account(&id);
                                e.to_string()
                            })?,
                    };
                    lib.restore_account(&p, token, !memory.contains_key(&id.0))
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        Command::RenameProfile { id, name } => {
            lib.rename_profile(&id, &name).map_err(|e| e.to_string())?
        }
        Command::MoveProfile {
            id,
            url,
            allow_http,
        } => {
            let profile = lib
                .replace_origin(&id, &url, allow_http)
                .map_err(|e| e.to_string())?;
            memory.remove(&id.0);
            *selected = Some(profile.id.clone());
            send(tx, ctx, Event::SelectProfile(profile.id));
        }
        Command::ArchiveProfile(id) => {
            let profile = lib.profile(&id).map_err(|e| e.to_string())?;
            if let Some(reference) = profile.credential_ref {
                NativeSecrets
                    .delete(&reference)
                    .map_err(|e| e.to_string())?;
                lib.set_credential_ref(&id, None)
                    .map_err(|e| e.to_string())?;
            }
            memory.remove(&id.0);
            lib.archive_profile(&id).map_err(|e| e.to_string())?;
            send(
                tx,
                ctx,
                Event::Notice(
                    "Profile archived; cached metadata and verified content retained".into(),
                ),
            );
        }
        #[cfg(any(target_os = "linux", windows))]
        Command::Cloud {
            profile,
            user,
            app,
            action,
        } => {
            let report = lib
                .device_cloud_panel(
                    &profile,
                    memory.get(&profile.0).cloned(),
                    &user,
                    &app,
                    action,
                )
                .map_err(|e| e.to_string());
            send(tx, ctx, Event::Cloud(profile, user, app, report));
        }
        Command::Preference {
            profile,
            user,
            app,
            favorite,
            hidden,
        } => {
            let p = lib.profile(&profile).map_err(|e| e.to_string())?;
            lib.update_preference(
                &profile,
                &client(&p, memory)?,
                &user,
                &app,
                favorite,
                hidden,
            )
            .map_err(|e| e.to_string())?;
        }
        Command::SetToken { id, token, persist } => {
            let profile = lib.profile(&id).map_err(|e| e.to_string())?;
            if profile.archived {
                return Err("cannot edit archived profile".into());
            }
            let allow_http = profile.origin.starts_with("http://");
            let instance = profile
                .connect(None, allow_http)
                .and_then(|api| api.discover_server_id())
                .map_err(|e| e.to_string())?;
            let candidate = ApiClient::new(&profile.origin, Some(token.clone()), allow_http)
                .map_err(|e| e.to_string())?;
            candidate
                .verify_identity(instance)
                .map_err(|e| e.to_string())?;
            lib.pin_server(&id, &instance.to_string())
                .map_err(|e| e.to_string())?;
            let caps = candidate
                .ensure_read_compatible()
                .map_err(|e| e.to_string())?;
            candidate
                .list_apps(caps.page_size().map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            if persist {
                let mut secrets = NativeSecrets;
                let reference = secrets.put(&token).map_err(|e| e.to_string())?;
                if let Err(e) = lib.set_credential_ref(&id, Some(&reference)) {
                    let _ = secrets.delete(&reference);
                    return Err(e.to_string());
                }
                if let Some(old) = profile.credential_ref {
                    secrets.delete(&old).map_err(|e| e.to_string())?;
                }
                memory.remove(&id.0);
                send(
                    tx,
                    ctx,
                    Event::Notice("Token saved in native secure storage".into()),
                );
            } else {
                lib.lock_profile_account(&id).map_err(|e| e.to_string())?;
                memory.insert(id.0.clone(), token);
                send(
                    tx,
                    ctx,
                    Event::Notice("Session token set; it will be forgotten on exit".into()),
                );
            }
        }
        Command::RemoveToken(id) => {
            let profile = lib.profile(&id).map_err(|e| e.to_string())?;
            if let Ok(api) = client(&profile, memory)
                && let (Ok(Some(server)), Some(user)) = (profile.server_id(), &profile.account_id)
                && let Ok(user) = user.parse()
            {
                let _ = api.end_device_session(server, user);
            }
            lib.set_credential_ref(&id, None)
                .map_err(|e| e.to_string())?;
            memory.remove(&id.0);
            if let Some(reference) = profile.credential_ref {
                NativeSecrets
                    .delete(&reference)
                    .map_err(|e| e.to_string())?;
            }
            send(tx, ctx, Event::Notice("Profile token removed".into()));
        }
        Command::Sync(_) | Command::Connect { .. } | Command::CancelConnect(_) => {
            unreachable!("handled by worker scheduler")
        }
        Command::Download {
            profile,
            release,
            association,
            kind,
        } => {
            let p = lib.profile(&profile).map_err(|e| e.to_string())?;
            let api = client(&p, memory)?;
            let job = match kind.as_str() {
                "File" => lib.queue_file(&api, &profile, &release, &association),
                "Tree" => lib.queue_tree(&api, &profile, &release, &association),
                _ => return Err("unsupported Artifact kind".into()),
            }
            .map_err(|e| e.to_string())?;
            if job.state == "Queued" {
                lib.move_job_to_top(&job.id).map_err(|e| e.to_string())?;
            }
        }
        #[cfg(windows)]
        Command::RemoveFailedDownload(id) => {
            lib.remove_failed_download(&id).map_err(|e| e.to_string())?;
            if let Some(profile) = selected.as_ref() {
                send_jobs(lib, profile, true, tx, ctx)?;
            }
            return Ok(false);
        }
        Command::Pause(id) => {
            lib.pause_job(&id).map_err(|e| e.to_string())?;
        }
        Command::Cancel(id) => {
            lib.cancel_job(&id)
                .map_err(|e| format!("cancel download {id}: {e}"))?;
        }
        Command::Resume(id) | Command::Retry(id) => {
            lib.retry_job(&id).map_err(|e| e.to_string())?;
        }
        Command::MoveToTop(id) => {
            lib.move_job_to_top(&id).map_err(|e| e.to_string())?;
        }
        Command::TreeFiles(id) => {
            let files = lib.tree_files(&id).map_err(|e| e.to_string())?;
            send(tx, ctx, Event::TreeFiles { job: id, files });
            return Ok(false);
        }
        Command::Artwork {
            profile,
            app,
            usage,
        } => {
            let p = lib.profile(&profile).map_err(|e| e.to_string())?;
            if p.archived {
                send(
                    tx,
                    ctx,
                    Event::ArtworkMissing {
                        profile,
                        app,
                        usage,
                    },
                );
                return Ok(false);
            }
            art_tx
                .send(ArtTask {
                    token: memory.get(&profile.0).cloned(),
                    profile: p,
                    app,
                    usage,
                })
                .map_err(|_| "artwork worker unavailable".to_owned())?;
            return Ok(false);
        }
        Command::Reveal(path) => {
            if !path.exists() {
                return Err("local content no longer exists".into());
            }
            let folder = if path.is_dir() {
                path
            } else {
                path.parent()
                    .ok_or("invalid local content path")?
                    .to_path_buf()
            };
            if cfg!(target_os = "windows") {
                std::process::Command::new("explorer").arg(&folder).spawn()
            } else if cfg!(target_os = "macos") {
                std::process::Command::new("open").arg(&folder).spawn()
            } else {
                std::process::Command::new("xdg-open").arg(&folder).spawn()
            }
            .map_err(|e| e.to_string())?;
            return Ok(false);
        }
        Command::StorageUsage => {
            let paths = paths.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            thread::spawn(
                move || match Library::open(paths).and_then(|lib| lib.storage_usage()) {
                    Ok(usage) => send(&tx, &ctx, Event::StorageUsage(usage)),
                    Err(error) => send(&tx, &ctx, Event::Error(error.to_string())),
                },
            );
            return Ok(false);
        }
        Command::RemoveInstallation { id, complete } => {
            send(
                tx,
                ctx,
                Event::LocalOperation {
                    id: id.clone(),
                    phase: Some("Checking active processes".into()),
                },
            );
            let paths = paths.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                let report = |phase: &str| {
                    send(
                        &tx,
                        &ctx,
                        Event::LocalOperation {
                            id: id.clone(),
                            phase: Some(phase.into()),
                        },
                    )
                };
                let result = Library::open(paths).and_then(|mut lib| {
                    lib.remove_installation_observed(&id, complete, &mut |phase| report(phase))
                });
                match result {
                    Ok(())=>send(&tx,&ctx,Event::Notice(if complete{"Managed application data and local download reference removed"}else{"Writable application copy removed; verified download and managed data kept"}.into())),
                    Err(error)=>send(&tx,&ctx,Event::Error(error.to_string())),
                }
                send(&tx, &ctx, Event::LocalOperation { id, phase: None });
                send(&tx, &ctx, Event::JobChanged);
            });
            return Ok(false);
        }
        #[cfg(windows)]
        Command::InstallArtifact(id) => {
            let paths = paths.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                send(
                    &tx,
                    &ctx,
                    Event::LocalOperation {
                        id: id.clone(),
                        phase: Some("Installing verified Artifact".into()),
                    },
                );
                match Library::open(paths).and_then(|mut lib| lib.install_windows_artifact(&id)) {
                    Ok(_) => send(&tx, &ctx, Event::Notice("Artifact installed".into())),
                    Err(error) => send(&tx, &ctx, Event::Error(error.to_string())),
                }
                send(&tx, &ctx, Event::LocalOperation { id, phase: None });
                send(&tx, &ctx, Event::JobChanged);
            });
            return Ok(false);
        }
        Command::VerifyInstallation(id) => {
            let paths = paths.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                send(
                    &tx,
                    &ctx,
                    Event::LocalOperation {
                        id: id.clone(),
                        phase: Some("Comparing installed files with the published Artifact".into()),
                    },
                );
                #[cfg(not(windows))]
                match Library::open(paths).and_then(|lib| lib.verify_installation(&id)) {
                    Ok(report) => send(&tx, &ctx, Event::Integrity(report)),
                    Err(error) => send(&tx, &ctx, Event::Error(error.to_string())),
                }
                #[cfg(windows)]
                match Library::open(paths).and_then(|lib| lib.verify_windows_installation(&id)) {
                    Ok(()) => send(
                        &tx,
                        &ctx,
                        Event::Notice("Installed payload matches its Artifact".into()),
                    ),
                    Err(error) => send(&tx, &ctx, Event::Error(error.to_string())),
                }
                send(&tx, &ctx, Event::LocalOperation { id, phase: None });
            });
            return Ok(false);
        }
        Command::RepairInstallation(id) => {
            let paths = paths.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                send(
                    &tx,
                    &ctx,
                    Event::LocalOperation {
                        id: id.clone(),
                        phase: Some(
                            "Preserving modified installation and restoring original files".into(),
                        ),
                    },
                );
                match Library::open(paths).and_then(|mut lib| lib.repair_installation(&id)) {
                    Ok((_, backup)) => send(
                        &tx,
                        &ctx,
                        Event::Notice(backup.map_or(
                            "Installation restored from verified local content".into(),
                            |backup| {
                                format!(
                                    "Installation restored. Previous files kept at {}",
                                    backup.display()
                                )
                            },
                        )),
                    ),
                    Err(error) => send(&tx, &ctx, Event::Error(error.to_string())),
                }
                send(&tx, &ctx, Event::LocalOperation { id, phase: None });
                send(&tx, &ctx, Event::JobChanged);
            });
            return Ok(false);
        }
        Command::RemoveArtifact {
            profile,
            association,
        } => {
            send(
                tx,
                ctx,
                Event::LocalOperation {
                    id: association.clone(),
                    phase: Some("Removing local download and unreferenced content".into()),
                },
            );
            let paths = paths.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                let result = Library::open(paths)
                    .and_then(|mut lib| lib.remove_local_artifact(&profile, &association));
                match result {
                    Ok(()) => send(
                        &tx,
                        &ctx,
                        Event::Notice("Selected local download removed".into()),
                    ),
                    Err(error) => send(&tx, &ctx, Event::Error(error.to_string())),
                };
                send(
                    &tx,
                    &ctx,
                    Event::LocalOperation {
                        id: association,
                        phase: None,
                    },
                );
                send(&tx, &ctx, Event::JobChanged);
            });
            return Ok(false);
        }
        Command::RemoveApp {
            profile,
            app,
            complete,
        } => {
            send(
                tx,
                ctx,
                Event::LocalOperation {
                    id: app.clone(),
                    phase: Some("Removing application items".into()),
                },
            );
            let paths = paths.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                let report = |index: usize, total: usize| {
                    send(
                        &tx,
                        &ctx,
                        Event::LocalOperation {
                            id: app.clone(),
                            phase: Some(format!("Removing item {index} of {total}")),
                        },
                    )
                };
                let result = Library::open(paths).and_then(|mut lib| {
                    lib.remove_local_app_observed(&profile, &app, complete, &mut |index, total| {
                        report(index, total)
                    })
                });
                match result {
                    Ok(count) => send(
                        &tx,
                        &ctx,
                        Event::Notice(format!(
                            "Processed {count} local application item(s); Server catalog and account remain"
                        )),
                    ),
                    Err(error) => send(&tx, &ctx, Event::Error(error.to_string())),
                };
                send(
                    &tx,
                    &ctx,
                    Event::LocalOperation {
                        id: app,
                        phase: None,
                    },
                );
                send(&tx, &ctx, Event::JobChanged);
            });
            return Ok(false);
        }
        Command::RepairSource {
            profile,
            association,
        } => {
            let paths = paths.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                let result = Library::open(paths)
                    .and_then(|mut lib| lib.repair_verified_tree(&profile, &association));
                match result {
                    Ok((_, quarantine)) => {
                        let detail = quarantine
                            .map_or("No previous directory was present.".into(), |p| {
                                format!("Previous files are preserved at {}", p.display())
                            });
                        send(
                            &tx,
                            &ctx,
                            Event::Notice(format!(
                                "Verified source restored from local objects. {detail}"
                            )),
                        );
                    }
                    Err(error) => send(&tx, &ctx, Event::Error(error.to_string())),
                }
                send(&tx, &ctx, Event::JobChanged);
            });
            return Ok(false);
        }
    }
    if jobs_only {
        if let Some(profile) = selected.as_ref() {
            send_jobs(lib, profile, true, tx, ctx)?;
        }
        Ok(false)
    } else {
        Ok(true)
    }
}

fn artwork_loop(paths: LibraryPaths, rx: Receiver<ArtTask>, tx: Sender<Event>, ctx: egui::Context) {
    let cache = Library::open(paths).ok();
    for task in rx {
        let ArtTask {
            profile,
            token,
            app,
            usage,
        } = task;
        let id = profile.id.clone();
        let mut memory = HashMap::new();
        if let Some(token) = token {
            memory.insert(id.0.clone(), token);
        }
        let role = match usage {
            ArtUse::Grid => "grid",
            ArtUse::Detail => "detail",
        };
        let cached = || {
            cache
                .as_ref()
                .and_then(|lib| {
                    lib.cached_catalog_artwork(&profile, &app, role)
                        .ok()
                        .flatten()
                })
                .and_then(|(item, bytes)| {
                    decode_image(&bytes, item.width, item.height, &item.mime_type)
                        .ok()
                        .map(|image| (format!("{}:{}", item.id, item.digest), image))
                })
        };
        let result = client(&profile, &memory).and_then(|api| {
            let items = match api.list_artwork(&app) {
                Ok(items) => items,
                Err(app_depot_core::api::ApiError::Transport(_)) => return Ok(cached()),
                Err(error) => return Err(error.to_string()),
            };
            let roles: &[&str] = match usage {
                ArtUse::Grid => &[
                    "steam.grid.horizontal",
                    "icon",
                    "steam.grid.vertical",
                    "logo",
                ],
                ArtUse::Detail => &["steam.hero", "steam.grid.horizontal", "icon", "logo"],
            };
            let item = roles
                .iter()
                .find_map(|role| items.iter().find(|item| item.role == *role));
            if let Some(item) = item {
                let image = api
                    .artwork_bytes(item)
                    .map_err(|e| e.to_string())
                    .and_then(|bytes| {
                        let image = decode_image(&bytes, item.width, item.height, &item.mime_type)?;
                        if let Some(lib) = &cache {
                            let _ = lib.save_catalog_artwork(&profile, &app, role, item, &bytes);
                        }
                        Ok(image)
                    });
                image.map(|image| Some((format!("{}:{}", item.id, item.digest), image)))
            } else {
                Ok(None)
            }
        });
        match result {
            Ok(Some((binding, image))) => send(
                &tx,
                &ctx,
                Event::Artwork {
                    profile: id,
                    app,
                    usage,
                    binding,
                    user: profile.account_id.clone(),
                    image,
                },
            ),
            Ok(None) => send(
                &tx,
                &ctx,
                Event::ArtworkMissing {
                    profile: id,
                    app,
                    usage,
                },
            ),
            Err(_) => {
                send(
                    &tx,
                    &ctx,
                    Event::ArtworkMissing {
                        profile: id,
                        app,
                        usage,
                    },
                );
            }
        }
    }
}

fn decode_image(
    bytes: &[u8],
    width: u32,
    height: u32,
    mime: &str,
) -> Result<egui::ColorImage, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let expected = match mime {
        "image/png" => image::ImageFormat::Png,
        "image/jpeg" => image::ImageFormat::Jpeg,
        "image/webp" => image::ImageFormat::WebP,
        _ => return Err("unsupported artwork MIME type".into()),
    };
    if reader.format() != Some(expected) {
        return Err("artwork encoding differs from binding MIME type".into());
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(|e| e.to_string())?;
    if image.width() != width
        || image.height() != height
        || u64::from(width) * u64::from(height) > 16_000_000
    {
        return Err("artwork dimensions differ from binding".into());
    }
    let rgba = image.to_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        rgba.as_raw(),
    ))
}

fn start_job(
    paths: LibraryPaths,
    profile: Profile,
    memory_token: Option<String>,
    job: DownloadJob,
    tx: Sender<Event>,
    ctx: egui::Context,
    background: Sender<Background>,
) {
    thread::spawn(move || {
        let result = (|| -> Result<(), String> {
            let mut lib = Library::open(paths).map_err(|e| e.to_string())?;
            let mut memory = HashMap::new();
            if let Some(token) = memory_token {
                memory.insert(profile.id.0.clone(), token);
            }
            let api = client(&profile, &memory)?;
            let mut last_sent = Instant::now() - Duration::from_secs(1);
            let mut observe = |observation: TransferObservation| {
                let at = Instant::now();
                let important = matches!(
                    observation.phase,
                    TransferPhase::PreparingInventory
                        | TransferPhase::PreparingLocalFiles
                        | TransferPhase::SavingVerifiedContent
                ) || (observation.phase == TransferPhase::Verifying
                    && observation.files_done == observation.files_total);
                let interval = if observation.phase == TransferPhase::Downloading {
                    Duration::from_millis(150)
                } else if observation.phase == TransferPhase::WaitingForServer {
                    Duration::from_secs(2)
                } else {
                    Duration::from_millis(500)
                };
                if important || at.duration_since(last_sent) >= interval {
                    last_sent = at;
                    send(
                        &tx,
                        &ctx,
                        Event::Transfer {
                            job: job.id.clone(),
                            observation,
                            at,
                        },
                    );
                }
            };
            if job.artifact_id.starts_with("adtree:") {
                lib.run_tree_job_observed(&api, &job.id, None, &mut observe)
                    .map_err(|e| e.to_string())?;
            } else {
                lib.run_file_job_observed(&api, &job.id, None, &mut observe)
                    .map_err(|e| e.to_string())?;
            }
            if !WINDOWS_INSTALL_ONLY
                && lib.job(&job.id).map_err(|e| e.to_string())?.state == "Completed"
            {
                let release: Option<String> = lib
                    .release_for_association(&job.profile_id, &job.association_id)
                    .map_err(|e| e.to_string())?;
                if let Some(release) = release {
                    let ready = lib
                        .launch_candidates(&job.profile_id, &release)
                        .map_err(|e| e.to_string())?
                        .iter()
                        .any(|c| {
                            c.association_id == job.association_id
                                && c.status == "PreparationRequired"
                        });
                    if ready {
                        send(
                            &tx,
                            &ctx,
                            Event::Notice("Preparing the downloaded application for Play".into()),
                        );
                        lib.prepare_portable(&job.profile_id, &job.association_id)
                            .map_err(|e| format!("Automatic preparation failed: {e}"))?;
                    }
                }
            }
            Ok(())
        })();
        let _ = background.send(Background::DownloadFinished {
            id: job.id.clone(),
            result,
        });
        send(&tx, &ctx, Event::JobChanged);
    });
}

fn run(
    paths: LibraryPaths,
    rx: Receiver<Command>,
    tx: Sender<Event>,
    ctx: egui::Context,
    cancelled_connect: Arc<AtomicU64>,
) {
    let (background_tx, background_rx) = mpsc::channel::<Background>();
    let (art_tx, art_rx) = mpsc::channel();
    thread::spawn({
        let tx = tx.clone();
        let ctx = ctx.clone();
        let paths = paths.clone();
        move || artwork_loop(paths, art_rx, tx, ctx)
    });
    let mut lib = match Library::open(paths.clone()) {
        Ok(mut lib) => {
            if let Err(e) = lib
                .reconcile_file_jobs()
                .and_then(|_| lib.reconcile_tree_jobs())
                .and_then(|_| lib.restore_preempted_jobs())
            {
                send(&tx, &ctx, Event::Error(format!("Job recovery: {e}")));
            }
            #[cfg(windows)]
            if let Err(error) = lib.reconcile_windows_installations() {
                send(
                    &tx,
                    &ctx,
                    Event::Error(format!("Installation recovery: {error}")),
                );
            }
            lib
        }
        Err(e) => {
            send(
                &tx,
                &ctx,
                Event::Error(format!("Cannot open local library: {e}")),
            );
            return;
        }
    };
    let mut selected = None;
    let mut memory = HashMap::new();
    let mut refreshes: HashMap<String, RefreshState> = HashMap::new();
    let mut pending_connect: Option<u64> = None;
    let mut active_download: Option<String> = None;
    let mut next_download_try = Instant::now();
    let mut next_manifest_poll = Instant::now();
    if let Ok(value) = snapshot(&lib, None) {
        send(&tx, &ctx, Event::Snapshot(Box::new(value)));
    }
    #[cfg(windows)]
    let mut previous_processes = Vec::new();
    #[cfg(windows)]
    let mut next_process_poll = Instant::now();
    loop {
        if MANIFEST_BUSY.load(Ordering::SeqCst) && Instant::now() >= next_manifest_poll {
            next_manifest_poll = Instant::now() + Duration::from_secs(1);
            if let Ok(value) = snapshot(&lib, selected.as_ref()) {
                send(&tx, &ctx, Event::Snapshot(Box::new(value)));
            }
        }
        #[cfg(windows)]
        if Instant::now() >= next_process_poll {
            next_process_poll = Instant::now() + Duration::from_secs(1);
            if let Ok(processes) = lib.windows_active_processes()
                && processes != previous_processes
            {
                previous_processes = processes;
                if let Ok(value) = snapshot(&lib, selected.as_ref()) {
                    send(&tx, &ctx, Event::Snapshot(Box::new(value)));
                }
            }
        }
        while let Ok(done) = background_rx.try_recv() {
            match done {
                Background::DownloadFinished { id, result } => {
                    if active_download.as_deref() == Some(&id) {
                        active_download = None;
                    }
                    if let Err(error) = result {
                        if error.contains("another application download holds the library slot") {
                            next_download_try = Instant::now() + Duration::from_secs(1);
                        } else {
                            let _ = lib.fail_queued_job(&id, &error);
                            send(&tx, &ctx, Event::Error(format!("Download: {error}")));
                        }
                    }
                    if let Err(error) = lib.restore_preempted_jobs() {
                        send(&tx, &ctx, Event::Error(error.to_string()));
                    }
                    send(&tx, &ctx, Event::JobChanged);
                }
                Background::Synced {
                    profile,
                    result,
                    retryable,
                    rate_limited,
                } => {
                    let jitter = profile
                        .0
                        .bytes()
                        .fold(0_u64, |sum, b| sum.wrapping_add(u64::from(b)))
                        % 7;
                    let state = refreshes
                        .entry(profile.0.clone())
                        .or_insert_with(RefreshState::new);
                    let pending_force = state.pending_force;
                    state.pending_force = false;
                    state.finish(result.is_ok(), retryable, rate_limited, jitter);
                    send(
                        &tx,
                        &ctx,
                        Event::SyncState {
                            profile: profile.clone(),
                            running: false,
                        },
                    );
                    if result.is_ok() {
                        send(&tx, &ctx, Event::CatalogChanged(profile.clone()));
                    }
                    if let Err(error) = result
                        && selected.as_ref() == Some(&profile)
                    {
                        send(
                            &tx,
                            &ctx,
                            Event::RefreshError {
                                profile: profile.clone(),
                                message: error,
                            },
                        );
                    }
                    if let Ok(value) = snapshot(&lib, selected.as_ref()) {
                        send(&tx, &ctx, Event::Snapshot(Box::new(value)));
                    }
                    if pending_force {
                        schedule_sync(
                            &paths,
                            &lib,
                            &memory,
                            &mut refreshes,
                            &profile,
                            true,
                            &background_tx,
                            &tx,
                            &ctx,
                        );
                    }
                }
                Background::Connected {
                    existing,
                    attempt,
                    name,
                    url,
                    allow_http,
                    token,
                    persist,
                    result,
                } => {
                    if pending_connect != Some(attempt)
                        || cancelled_connect.load(Ordering::SeqCst) == attempt
                    {
                        continue;
                    }
                    pending_connect = None;
                    match result {
                        Ok(server_id) => {
                            let credential_requested = token.is_some();
                            let created = (|| -> Result<Profile, String> {
                                let reference = if persist {
                                    token
                                        .as_ref()
                                        .map(|value| {
                                            NativeSecrets.put(value).map_err(|e| e.to_string())
                                        })
                                        .transpose()?
                                } else {
                                    None
                                };
                                let profile = match existing {
                                    Some(id) => lib.profile(&id),
                                    None => lib.add_profile(&name, &url, allow_http),
                                };
                                let profile = match profile {
                                    Ok(profile) => profile,
                                    Err(error) => {
                                        if let Some(reference) = reference {
                                            let _ = NativeSecrets.delete(&reference);
                                        }
                                        return Err(error.to_string());
                                    }
                                };
                                lib.pin_server(&profile.id, &server_id)
                                    .map_err(|e| e.to_string())?;
                                lib.set_credential_ref(&profile.id, reference.as_deref())
                                    .map_err(|e| e.to_string())?;
                                memory.remove(&profile.id.0);
                                if let Some(old) = profile.credential_ref {
                                    NativeSecrets.delete(&old).map_err(|e| e.to_string())?;
                                }
                                if !persist && let Some(token) = token {
                                    memory.insert(profile.id.0.clone(), token);
                                }
                                lib.profile(&profile.id).map_err(|e| e.to_string())
                            })();
                            match created {
                                Ok(profile) => {
                                    selected = Some(profile.id.clone());
                                    send(&tx, &ctx, Event::SelectProfile(profile.id.clone()));
                                    send(
                                        &tx,
                                        &ctx,
                                        Event::ConnectionResult {
                                            connected: true,
                                            needs_token: false,
                                            message: "Server connected. Loading catalog…".into(),
                                        },
                                    );
                                    if let Ok(value) = snapshot(&lib, selected.as_ref()) {
                                        send(&tx, &ctx, Event::Snapshot(Box::new(value)));
                                    }
                                    schedule_sync(
                                        &paths,
                                        &lib,
                                        &memory,
                                        &mut refreshes,
                                        &profile.id,
                                        true,
                                        &background_tx,
                                        &tx,
                                        &ctx,
                                    );
                                }
                                Err(error) => send(
                                    &tx,
                                    &ctx,
                                    Event::ConnectionResult {
                                        connected: false,
                                        needs_token: credential_requested,
                                        message: if credential_requested && persist {
                                            format!(
                                                "Could not save this credential securely: {error}. Choose Session only or make the system credential service available."
                                            )
                                        } else {
                                            error
                                        },
                                    },
                                ),
                            }
                        }
                        Err(error) => {
                            let needs_token = matches!(
                                error,
                                app_depot_core::api::ApiError::Authentication(_)
                                    | app_depot_core::api::ApiError::Authorization(_)
                            );
                            send(
                                &tx,
                                &ctx,
                                Event::ConnectionResult {
                                    connected: false,
                                    needs_token,
                                    message: if matches!(
                                        error,
                                        app_depot_core::api::ApiError::Authorization(_)
                                    ) {
                                        "This account cannot browse the catalog. Use a token with catalog access or ask the Server administrator for permission.".into()
                                    } else if needs_token {
                                        if token.is_some() {
                                            "The token was not accepted. Check it or create a new personal API token on the Server Account page.".into()
                                        } else {
                                            "This catalog requires a personal API token.".into()
                                        }
                                    } else {
                                        connection_guidance(&error)
                                    },
                                },
                            );
                        }
                    }
                }
            }
        }
        if let Some(current) = active_download.as_deref()
            && let (Ok(active), Ok(Some(next))) = (lib.job(current), lib.next_queued_job())
            && next.id != current
            && next.queue_rank > active.queue_rank
        {
            let _ = lib.preempt_job(current);
        }
        if !MANIFEST_BUSY.load(Ordering::SeqCst)
            && active_download.is_none()
            && Instant::now() >= next_download_try
        {
            if let Err(error) = lib.restore_preempted_jobs() {
                send(&tx, &ctx, Event::Error(error.to_string()));
            }
            match lib.next_queued_job() {
                Ok(Some(job)) => match lib.profile(&job.profile_id) {
                    Ok(profile) => {
                        let token = memory.get(&job.profile_id.0).cloned();
                        active_download = Some(job.id.clone());
                        start_job(
                            paths.clone(),
                            profile,
                            token,
                            job,
                            tx.clone(),
                            ctx.clone(),
                            background_tx.clone(),
                        );
                    }
                    Err(error) => send(&tx, &ctx, Event::Error(error.to_string())),
                },
                Ok(None) => next_download_try = Instant::now() + Duration::from_secs(1),
                Err(error) => send(&tx, &ctx, Event::Error(error.to_string())),
            }
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Command::Connect {
                existing,
                name,
                url,
                allow_http,
                mut token,
                password,
                pair,
                persist,
                attempt,
            }) => {
                pending_connect = Some(attempt);
                let out = background_tx.clone();
                let ui = tx.clone();
                let context = ctx.clone();
                let cancel = cancelled_connect.clone();
                let target = existing
                    .as_ref()
                    .map(|id| lib.profile(id).map_err(|e| e.to_string()))
                    .transpose();
                let device_id = lib
                    .device_id("desktop")
                    .map(|id| id.to_string())
                    .map_err(|e| e.to_string());
                thread::spawn(move || {
                    use app_depot_core::api::{
                        ApiError,
                        identity::{Device, Poll},
                    };
                    let result = (|| {
                        let anon = ApiClient::new(&url, None, allow_http)?;
                        let server = anon.discover_server_id()?;
                        if let Some(profile) = target.map_err(ApiError::Config)?
                            && (profile.origin != anon.origin()
                                || profile.server_id()?.is_some_and(|saved| saved != server))
                        {
                            return Err(ApiError::Config("Server identity changed. Add a new connection to approve this instance.".into()));
                        }
                        let device = Device {
                            device_id: device_id.map_err(ApiError::Config)?,
                            name: "App Depot Desktop",
                            client_type: "desktop",
                            platform: std::env::consts::OS,
                        };
                        if let Some((username, password)) = password {
                            token =
                                Some(anon.device_login(server, &device, &username, &password)?.0);
                        } else if pair {
                            let mut pairing = anon.begin_pairing(server, &device)?;
                            send(
                                &ui,
                                &context,
                                Event::Pairing {
                                    attempt,
                                    message: format!(
                                        "Open {} and approve code {}",
                                        pairing.verification_url, pairing.user_code
                                    ),
                                },
                            );
                            loop {
                                if cancel.load(Ordering::SeqCst) == attempt {
                                    return Err(ApiError::Config("Pairing cancelled".into()));
                                }
                                match anon.poll_pairing(&mut pairing)? {
                                    Poll::Pending(wait) => {
                                        thread::sleep(wait.min(Duration::from_secs(1)))
                                    }
                                    Poll::Expired => {
                                        return Err(ApiError::Config("Pairing expired".into()));
                                    }
                                    Poll::Denied => {
                                        return Err(ApiError::Config("Pairing denied".into()));
                                    }
                                    Poll::Authorized { token: issued, .. } => {
                                        token = Some(issued);
                                        break;
                                    }
                                }
                            }
                        }
                        let api = ApiClient::new(&url, token.clone(), allow_http)?;
                        if token.is_some() {
                            api.verify_identity(server)?;
                        }
                        let caps = api.ensure_read_compatible()?;
                        api.list_apps(caps.page_size().map_err(ApiError::Incompatible)?)?;
                        Ok(server.to_string())
                    })();
                    let _ = out.send(Background::Connected {
                        existing,
                        attempt,
                        name,
                        url,
                        allow_http,
                        token,
                        persist,
                        result,
                    });
                });
            }
            Ok(Command::CancelConnect(attempt)) => {
                if pending_connect == Some(attempt) {
                    pending_connect = None;
                }
            }
            Ok(Command::Sync(id)) => {
                schedule_sync(
                    &paths,
                    &lib,
                    &memory,
                    &mut refreshes,
                    &id,
                    true,
                    &background_tx,
                    &tx,
                    &ctx,
                );
            }
            Ok(Command::InstallManifest {
                profile, release, ..
            }) if active_download.is_some() => {
                send(
                    &tx,
                    &ctx,
                    Event::LocalOperation {
                        id: standard_operation_key(&profile, &release),
                        phase: None,
                    },
                );
                send(
                    &tx,
                    &ctx,
                    Event::Error("Wait for the active download before installing".into()),
                );
            }
            Ok(cmd) => {
                let priority_change =
                    matches!(&cmd, Command::Download { .. } | Command::MoveToTop(_));
                let activate = match &cmd {
                    Command::Refresh(Some(id)) => Some(id.clone()),
                    _ => None,
                };
                let token_change = match &cmd {
                    Command::SetToken { id, .. } | Command::RemoveToken(id) => Some(id.clone()),
                    _ => None,
                };
                let succeeded = match operation(
                    &mut lib,
                    &mut selected,
                    &mut memory,
                    &paths,
                    cmd,
                    &tx,
                    &art_tx,
                    &ctx,
                ) {
                    Ok(refresh) => {
                        if refresh {
                            match snapshot(&lib, selected.as_ref()) {
                                Ok(value) => send(&tx, &ctx, Event::Snapshot(Box::new(value))),
                                Err(e) => send(&tx, &ctx, Event::Error(e)),
                            }
                        }
                        true
                    }
                    Err(e) => {
                        send(&tx, &ctx, Event::Error(e));
                        if let Ok(value) = snapshot(&lib, selected.as_ref()) {
                            send(&tx, &ctx, Event::Snapshot(Box::new(value)));
                        }
                        false
                    }
                };
                if let Some(id) = token_change.filter(|_| succeeded) {
                    let state = refreshes
                        .entry(id.0.clone())
                        .or_insert_with(RefreshState::new);
                    if state.credential_changed() {
                        schedule_sync(
                            &paths,
                            &lib,
                            &memory,
                            &mut refreshes,
                            &id,
                            true,
                            &background_tx,
                            &tx,
                            &ctx,
                        );
                    }
                }
                if priority_change
                    && succeeded
                    && let Some(current) = active_download.as_deref()
                    && let (Ok(active), Ok(Some(next))) = (lib.job(current), lib.next_queued_job())
                    && next.id != current
                    && next.queue_rank > active.queue_rank
                {
                    let _ = lib.preempt_job(current);
                }
                if priority_change && succeeded {
                    next_download_try = Instant::now();
                }
                if let Some(id) = activate {
                    schedule_sync(
                        &paths,
                        &lib,
                        &memory,
                        &mut refreshes,
                        &id,
                        false,
                        &background_tx,
                        &tx,
                        &ctx,
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(id) = selected.as_ref() {
                    let _ = send_jobs(&lib, id, false, &tx, &ctx);
                }
                if let Some(id) = selected.as_ref() {
                    schedule_sync(
                        &paths,
                        &lib,
                        &memory,
                        &mut refreshes,
                        id,
                        false,
                        &background_tx,
                        &tx,
                        &ctx,
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn schedule_sync(
    paths: &LibraryPaths,
    lib: &Library,
    memory: &HashMap<String, String>,
    states: &mut HashMap<String, RefreshState>,
    id: &ServerProfileId,
    force: bool,
    out: &Sender<Background>,
    events: &Sender<Event>,
    ctx: &egui::Context,
) {
    let Ok(profile) = lib.profile(id) else { return };
    if profile.archived {
        return;
    }
    let state = states.entry(id.0.clone()).or_insert_with(RefreshState::new);
    if !refresh_due(
        state,
        profile.last_sync,
        Instant::now(),
        unix_now_millis(),
        force,
    ) {
        return;
    }
    if force {
        state.blocked = false;
        state.failures = 0;
    }
    state.running = true;
    send(
        events,
        ctx,
        Event::SyncState {
            profile: id.clone(),
            running: true,
        },
    );
    let paths = paths.clone();
    let id = id.clone();
    let token = memory.get(&id.0).cloned();
    let out = out.clone();
    thread::spawn(move || {
        let result = (|| -> Result<(), app_depot_core::library::LibraryError> {
            let mut library = Library::open(paths)?;
            let mut memory = HashMap::new();
            if let Some(token) = token {
                memory.insert(id.0.clone(), token);
            }
            let api = client(&profile, &memory)
                .map_err(app_depot_core::library::LibraryError::Invalid)?;
            library.sync(&id, &api)?;
            Ok(())
        })();
        let retryable = matches!(
            &result,
            Err(app_depot_core::library::LibraryError::Api(
                app_depot_core::api::ApiError::Transport(_)
                    | app_depot_core::api::ApiError::Http {
                        status: 429 | 500..=599,
                        ..
                    }
            ))
        );
        let rate_limited = matches!(
            &result,
            Err(app_depot_core::library::LibraryError::Api(
                app_depot_core::api::ApiError::Http { status: 429, .. }
            ))
        );
        let _ = out.send(Background::Synced {
            profile: id,
            result: result.map_err(|e| e.to_string()),
            retryable,
            rate_limited,
        });
    });
}

fn unix_now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn connection_guidance(error: &app_depot_core::api::ApiError) -> String {
    use app_depot_core::api::ApiError;
    match error {
        ApiError::Config(_) => "Enter the Server origin URL, without a path or credentials.".into(),
        ApiError::Transport(_) => "Could not reach this Server. Check its address and your network connection, then try again.".into(),
        ApiError::Authorization(_) => "This account cannot browse the catalog. Check its Server permissions.".into(),
        ApiError::Incompatible(_) => "This Server's API is not compatible with this client. Check the Server API version.".into(),
        ApiError::Protocol(_) => "The Server returned an invalid response. Check that this is an App Depot Server and try again.".into(),
        ApiError::Http { status: 429, .. } => "The Server is limiting requests. Wait a moment before trying again.".into(),
        ApiError::Http { status, .. } => format!("The Server could not complete this request (HTTP {status}). Try again later."),
        ApiError::Authentication(_) => "This catalog requires a personal API token.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn standard_desktop_worker_flow_with_mock_prerequisites() {
        use rusqlite::{Connection, params};
        use serde_json::{Value, json};
        use sha2::{Digest, Sha256};
        use std::fs;
        fn id() -> String {
            uuid::Uuid::new_v4().to_string()
        }
        fn source(
            db: &Connection,
            paths: &LibraryPaths,
            profile: &ServerProfileId,
            release: &str,
            bytes: &[u8],
        ) -> Value {
            let association = id();
            let job = id();
            let hash = format!("{:x}", Sha256::digest(bytes));
            let artifact = format!("adfile:sha256:{hash}");
            db.execute(
                "INSERT INTO artifacts(profile_id,id,metadata_json,last_seen) VALUES (?1,?2,?3,0)",
                params![
                    profile.0,
                    artifact,
                    json!({"id":artifact,"kind":"File","size":bytes.len()}).to_string()
                ],
            )
            .unwrap();
            db.execute("INSERT INTO associations(profile_id,id,release_id,artifact_id,metadata_json,last_seen) VALUES (?1,?2,?3,?4,?5,0)",params![profile.0,association,release,artifact,json!({"id":association,"releaseId":release,"artifactId":artifact}).to_string()]).unwrap();
            db.execute("INSERT INTO download_jobs(id,profile_id,artifact_id,state,created_at,association_id,expected_size,updated_at) VALUES (?1,?2,?3,'Completed',0,?4,?5,0)",params![job,profile.0,artifact,association,bytes.len()]).unwrap();
            let relative = format!("artifacts/{}/{}/{}", profile.0, association, hash);
            db.execute("INSERT INTO verified_content(profile_id,artifact_id,local_ref,verified_at,association_id) VALUES (?1,?2,?3,0,?4)",params![profile.0,artifact,relative,association]).unwrap();
            let object = paths.content.join("objects").join(&hash[..2]).join(&hash);
            fs::create_dir_all(object.parent().unwrap()).unwrap();
            fs::write(&object, bytes).unwrap();
            let visible = paths.content.join(relative);
            fs::create_dir_all(visible.parent().unwrap()).unwrap();
            fs::write(visible, bytes).unwrap();
            json!({"associationId":association,"artifactId":artifact,"fileId":null,"sha256":hash,"size":bytes.len(),"executable":false})
        }
        fn save(db: &Connection, profile: &ServerProfileId, plan: &Value) -> (String, String) {
            let id = id();
            let raw = plan.to_string();
            let fp = format!("{:x}", Sha256::digest(raw.as_bytes()));
            db.execute("INSERT INTO installation_plans(id,profile_id,plan_json,fingerprint) VALUES (?1,?2,?3,?4)",params![id,profile.0,raw,fp]).unwrap();
            (id, fp)
        }
        struct Mock {
            code: i32,
            calls: usize,
        }
        impl PrerequisiteExecutor for Mock {
            fn execute(&mut self, r: &PrerequisiteRequest<'_>) -> PrerequisiteOutcome {
                self.calls += 1;
                assert_eq!(fs::read(&r.source.file).unwrap(), b"synthetic prerequisite");
                PrerequisiteOutcome::Exited(self.code)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let paths = LibraryPaths {
            metadata: temp.path().join("metadata"),
            content: temp.path().join("content"),
        };
        let mut lib = Library::open(paths.clone()).unwrap();
        let profile = lib
            .add_profile("fixture", "http://localhost:8787", false)
            .unwrap()
            .id;
        let db = Connection::open(paths.metadata.join("library.sqlite")).unwrap();
        let (app, release, revision) = (id(), id(), id());
        db.execute(
            "INSERT INTO apps(profile_id,id,metadata_json,last_seen) VALUES (?1,?2,?3,0)",
            params![
                profile.0,
                app,
                json!({"id":app,"name":"Fixture","slug":"fixture","ownerId":app,"visibility":"Public","state":"Published"}).to_string()
            ],
        )
        .unwrap();
        db.execute("INSERT INTO releases(profile_id,id,app_id,metadata_json,last_seen) VALUES (?1,?2,?3,?4,0)",params![profile.0,release,app,json!({"id":release,"appId":app,"state":"Published","version":"1"}).to_string()]).unwrap();
        let payload = source(&db, &paths, &profile, &release, b"payload");
        let prereq = source(&db, &paths, &profile, &release, b"synthetic prerequisite");
        let mut plan = json!({"version":1,"appId":app,"releaseId":release,"revisionId":revision,"platform":manifest_platform().unwrap(),"selections":{},"unresolved":[],"files":{"app":payload},"directories":[],"prerequisites":[],"launch":null});
        let (base, fp) = save(&db, &profile, &plan);
        #[cfg(windows)]
        {
            let hash = payload["sha256"].as_str().unwrap();
            let object = paths.content.join("objects").join(&hash[..2]).join(hash);
            fs::write(&object, b"damaged").unwrap();
            let generation = id();
            let install = id();
            db.execute("INSERT INTO release_installations(id,profile_id,app_id,release_id) VALUES (?1,?2,?3,?4)",params![install,profile.0,app,release]).unwrap();
            db.execute("INSERT INTO installation_generations(id,installation_id,plan_id,state,last_error) VALUES (?1,?2,?3,'Preparing',?4)", params![generation,install,base,"old cached failure"]).unwrap();
            lib.uninstall_release_installation(&profile, &release)
                .unwrap();
            assert!(
                lib.release_installation(&profile, &release)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(fs::read(&object).unwrap(), b"damaged");
        }
        run_standard(
            &mut lib,
            &profile,
            &release,
            &base,
            &fp,
            &[],
            None,
            false,
            None,
            None,
            &mut |_| {},
        )
        .unwrap();
        let old = lib
            .release_installation(&profile, &release)
            .unwrap()
            .unwrap()
            .active_generation
            .unwrap();
        plan["prerequisites"] = json!([{"id":"required","name":"Required component","file":prereq,"path":"","arguments":[],"optional":false,"evidence":"fixture","successExitCodes":[7]},{"id":"optional","name":"Optional component","file":prereq,"path":"","arguments":[],"optional":true,"evidence":"fixture","successExitCodes":[0]}]);
        let (saved, fp) = save(&db, &profile, &plan);
        let selection = vec!["required".to_owned()];
        let mut mock = Mock { code: 9, calls: 0 };
        assert!(
            run_standard(
                &mut lib,
                &profile,
                &release,
                &saved,
                "wrong",
                &selection,
                None,
                false,
                None,
                Some(&mut mock),
                &mut |_| {},
            )
            .is_err()
        );
        assert_eq!(mock.calls, 0);
        run_standard(
            &mut lib,
            &profile,
            &release,
            &saved,
            &fp,
            &selection,
            None,
            false,
            None,
            None,
            &mut |_| {},
        )
        .unwrap();
        let pending = lib
            .release_installation(&profile, &release)
            .unwrap()
            .unwrap();
        assert_eq!(pending.active_generation.as_deref(), Some(old.as_str()));
        let prepared = pending.generations.last().unwrap().id.clone();
        assert_eq!(
            lib.prerequisite_progress(&profile, &prepared).unwrap()["consents"],
            json!([])
        );
        run_standard(
            &mut lib,
            &profile,
            &release,
            &saved,
            &fp,
            &selection,
            Some(&prepared),
            false,
            None,
            Some(&mut mock),
            &mut |_| {},
        )
        .unwrap();
        let state = lib
            .release_installation(&profile, &release)
            .unwrap()
            .unwrap();
        assert_eq!(state.active_generation.as_deref(), Some(old.as_str()));
        let generation = state.generations.last().unwrap().id.clone();
        let snap = snapshot(&lib, Some(&profile)).unwrap();
        assert_eq!(
            snap.standard[&release].generations.last().unwrap().state,
            "PrerequisitesPending"
        );
        assert_eq!(
            snap.prerequisites[&generation]["consents"][0]["attempts"][0]["state"],
            "Failed"
        );
        // Render the actual My Library projection without a native window or
        // touching a real user library.
        let ctx = egui::Context::default();
        let mut desktop = crate::Desktop::new(
            &ctx,
            LibraryPaths {
                metadata: temp.path().join("ui-meta"),
                content: temp.path().join("ui-content"),
            },
        );
        desktop.active = Some(profile.clone());
        desktop.snapshot = snap;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| desktop.manifest_library(ui));
        output.textures_delta.clear();
        assert!(!output.shapes.is_empty());
        mock.code = 7;
        run_standard(
            &mut lib,
            &profile,
            &release,
            &saved,
            &fp,
            &selection,
            Some(&generation),
            true,
            None,
            Some(&mut mock),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(mock.calls, 2);
        let state = lib
            .release_installation(&profile, &release)
            .unwrap()
            .unwrap();
        assert_eq!(
            state.active_generation.as_deref(),
            Some(generation.as_str())
        );
        lib.verify_release_installation(&profile, &release).unwrap();
        desktop.snapshot = snapshot(&lib, Some(&profile)).unwrap();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| desktop.manifest_library(ui));
        output.textures_delta.clear();
        assert!(!output.shapes.is_empty());
        let progress = lib.prerequisite_progress(&profile, &generation).unwrap();
        assert_eq!(progress["consents"][1]["attempts"][1]["state"], "Declined");
        lib.uninstall_release_installation(&profile, &release)
            .unwrap();
        assert!(
            lib.release_installation(&profile, &release)
                .unwrap()
                .is_none()
        );
        run_standard(
            &mut lib,
            &profile,
            &release,
            &saved,
            &fp,
            &selection,
            None,
            false,
            None,
            Some(&mut mock),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(mock.calls, 3);
        assert_eq!(
            lib.release_installation(&profile, &release)
                .unwrap()
                .unwrap()
                .generations
                .last()
                .unwrap()
                .state,
            "Ready"
        );
        plan["prerequisites"] = json!([{"id":"optional","name":"Optional component","file":prereq,"path":"","arguments":[],"optional":true,"evidence":"fixture","successExitCodes":[0]}]);
        let (optional, fp) = save(&db, &profile, &plan);
        run_standard(
            &mut lib,
            &profile,
            &release,
            &optional,
            &fp,
            &[],
            None,
            false,
            None,
            None,
            &mut |_| {},
        )
        .unwrap();
        let state = lib
            .release_installation(&profile, &release)
            .unwrap()
            .unwrap();
        let active = state.active_generation.unwrap();
        assert_eq!(state.generations.last().unwrap().state, "Ready");
        assert_eq!(
            lib.prerequisite_progress(&profile, &active).unwrap()["consents"][0]["attempts"][0]["state"],
            "Declined"
        );
        assert_eq!(mock.calls, 3);
    }

    #[test]
    fn refresh_policy_deduplicates_and_backs_off() {
        let mut state = RefreshState::new();
        let now = Instant::now();
        assert!(refresh_due(&state, None, now, 1000, false));
        state.running = true;
        assert!(!refresh_due(&state, None, now, 1000, true));
        state.finish(false, true, false, 3);
        assert!(!refresh_due(&state, None, Instant::now(), 1000, false));
        assert!(!state.blocked);
        state.finish(false, false, false, 0);
        assert!(state.blocked);
        assert!(!refresh_due(&state, None, Instant::now(), 1000, false));
        assert!(refresh_due(&state, None, Instant::now(), 1000, true));
        state.finish(true, false, false, 0);
        assert!(!refresh_due(
            &state,
            Some(1000),
            Instant::now(),
            1001,
            false
        ));
        assert!(refresh_due(&state, Some(1000), Instant::now(), 1001, true));
        let fresh = RefreshState::new();
        assert!(!refresh_due(
            &fresh,
            Some(1_000_000),
            Instant::now(),
            1_001_000,
            false
        ));
        assert!(refresh_due(
            &fresh,
            Some(1_000_000),
            Instant::now(),
            1_601_000,
            false
        ));
        let mut limited = RefreshState::new();
        limited.finish(false, true, true, 0);
        assert!(limited.next > Instant::now() + Duration::from_secs(59));
        let mut changing = RefreshState::new();
        changing.running = true;
        assert!(!changing.credential_changed());
        assert!(changing.pending_force);
        assert!(!refresh_due(&changing, None, Instant::now(), 0, true));
        changing.finish(false, false, false, 0);
        assert!(changing.pending_force);
        changing.pending_force = false;
        assert!(refresh_due(&changing, None, Instant::now(), 0, true));
    }
    #[test]
    fn malformed_and_oversized_artwork_is_rejected() {
        assert!(decode_image(b"not an image", 1, 1, "image/png").is_err());
        let encoded: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 11, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 240, 31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ];
        assert!(decode_image(encoded, 100_000, 100_000, "image/png").is_err());
        assert!(decode_image(encoded, 1, 1, "image/jpeg").is_err());
    }
    #[test]
    fn connection_errors_offer_distinct_recovery() {
        use app_depot_core::api::ApiError;
        assert!(connection_guidance(&ApiError::Transport("offline".into())).contains("network"));
        assert!(connection_guidance(&ApiError::Authorization(None)).contains("permissions"));
        assert!(
            connection_guidance(&ApiError::Incompatible("version".into())).contains("compatible")
        );
        assert!(
            connection_guidance(&ApiError::Protocol("bad".into())).contains("invalid response")
        );
    }
}
