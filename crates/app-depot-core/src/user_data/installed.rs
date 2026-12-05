//! Resolve declarations against an active installed generation, never against a recommendation.
use crate::{
    ServerProfileId,
    api::{
        ApiClient,
        user_data::{Environment, Stream},
    },
    library::{Library, LibraryError},
    user_data::{
        capture::{Source, capture},
        state::Owner,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, path::PathBuf, time::Duration};
fn invalid(msg: &str) -> LibraryError {
    LibraryError::Invalid(msg.into())
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Binding {
    id: String,
    status: String,
    platform: String,
    format_id: String,
    mode: String,
    sources: Vec<Source>,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Group {
    #[serde(default)]
    app_revision: String,
    #[serde(default)]
    release_revision: String,
    #[serde(default)]
    policy_state: Option<String>,
    group_id: String,
    #[serde(default)]
    local_roots: BTreeMap<String, PathBuf>,
    binding: Binding,
    scope_digest: String,
    env: Environment,
    enabled: bool,
}
pub struct InstalledScope {
    app: String,
    env: Environment,
    platform: String,
    generation: String,
    root: PathBuf,
}
impl Library {
    pub fn cloud_installation(
        &self,
        profile: &ServerProfileId,
        release: &str,
    ) -> Result<InstalledScope, LibraryError> {
        let installation = self
            .release_installation(profile, release)?
            .ok_or_else(|| invalid("No installed release for this profile"))?;
        let active = installation
            .generations
            .into_iter()
            .find(|g| Some(&g.id) == installation.active_generation.as_ref() && g.state == "Ready")
            .ok_or_else(|| invalid("No ready generation"))?;
        let plan = self.load_install_plan(profile, &active.plan_id)?;
        if plan.app_id != installation.app_id || plan.release_id != release {
            return Err(invalid(
                "Saved plan identity differs from the installed release",
            ));
        }
        let host = crate::launch::host().ok_or_else(|| invalid("Unknown host platform"))?;
        #[cfg(target_os = "linux")]
        let runtime = if plan.platform.starts_with("windows/") {
            match self.application_runtime(profile, &plan.app_id)?.runtime {
                crate::compatibility::Runtime::Wine(_) => "wine",
                crate::compatibility::Runtime::Proton { .. } => "proton",
            }
        } else {
            "native"
        };
        #[cfg(windows)]
        let runtime = "native";
        let target_os = plan.platform.split('/').next();
        if !(runtime == "native" && target_os == host.split('/').next()
            || matches!(runtime, "proton" | "wine")
                && target_os == Some("windows")
                && host.starts_with("linux/"))
        {
            return Err(invalid("Unsupported Cloud Saves execution environment"));
        }
        Ok(InstalledScope {
            app: plan.app_id,
            env: Environment {
                target_platform: plan.platform.clone(),
                release_id: release.into(),
                host_platform: host.into(),
                runtime: runtime.into(),
            },
            platform: plan.platform,
            generation: active.id,
            root: active.path,
        })
    }
}
impl InstalledScope {
    pub fn app_id(&self) -> &str {
        &self.app
    }
    pub fn declaration(&self, api: &ApiClient, owner: &Owner) -> Result<Value, LibraryError> {
        Ok(api
            .user_data(owner.server, owner.user)?
            .declaration(&self.app, &self.env)?)
    }
    fn group(
        &self,
        api: &ApiClient,
        owner: &Owner,
        group: &str,
        scope: &str,
    ) -> Result<Group, LibraryError> {
        let store = api.user_data(owner.server, owner.user)?;
        let v = store.declaration(&self.app, &self.env)?;
        if v["version"].as_u64() != Some(2) {
            return Err(invalid("Unsupported cloud manifest version"));
        }
        let groups: Vec<Group> = serde_json::from_value(v["groups"].clone())?;
        let mut found = groups.into_iter().filter(|g| g.group_id == group);
        let mut g = found
            .next()
            .ok_or_else(|| invalid("No applicable cloud binding"))?;
        if found.next().is_some()
            || g.scope_digest != scope
            || g.binding.status != "approved"
            || g.env.target_platform != self.platform
            || g.env.release_id != self.env.release_id
            || g.env.host_platform != self.env.host_platform
            || g.env.runtime != self.env.runtime
            || g.binding.platform != self.platform
        {
            return Err(invalid("Cloud scope changed or binding is unsupported"));
        }
        {
            g.enabled &= v["administrativelyEnabled"] == true
                && v["personalAppEnabled"] == true
                && matches!(
                    g.policy_state.as_deref(),
                    Some("enabledByDefault" | "explicitlyEnabled")
                )
                && !g.app_revision.is_empty()
                && !g.release_revision.is_empty();
        }
        Ok(g)
    }
    pub fn set_consent(
        &self,
        api: &ApiClient,
        owner: &Owner,
        group: &str,
        scope: &str,
        enabled: bool,
    ) -> Result<(), LibraryError> {
        let g = self.group(api, owner, group, scope)?;
        Ok(api.user_data(owner.server, owner.user)?.grant(
            &self.app,
            group,
            &g.binding.id,
            &self.env,
            scope,
            enabled,
        )?)
    }
    fn idle(&self, lib: &Library) -> Result<(), LibraryError> {
        #[cfg(target_os = "linux")]
        {
            let (pid, start): (Option<i64>, Option<String>) = lib.conn.query_row(
                "SELECT process_id,process_start FROM installation_generations WHERE id=?",
                [&self.generation],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if crate::managed::runtime_busy(&self.root, pid, start.as_deref())? {
                return Err(invalid("Game must exit before cloud capture"));
            }
        }
        #[cfg(windows)]
        if lib.windows_generation_occupancy(&self.generation)?
            != crate::windows_process::ProcessState::Idle
        {
            return Err(invalid("Cloud capture requires a confirmed game exit"));
        }
        Ok(())
    }
    fn roots(
        &self,
        lib: &Library,
        profile: &ServerProfileId,
        owner: &Owner,
        g: &Group,
    ) -> Result<BTreeMap<String, PathBuf>, LibraryError> {
        let generation_root = lib.paths.content.join("apps").join(&self.generation);
        if self.root != generation_root.join("payload") {
            return Err(invalid("Installation payload path changed"));
        }
        #[cfg(target_os = "linux")]
        crate::materialization::verify_linux_marker(&generation_root, &self.generation)?;
        #[cfg(windows)]
        crate::windows_fs::installation_chain(&generation_root, &self.generation)?;
        #[cfg(target_os = "linux")]
        let prefix = if self.env.runtime != "native" {
            Some(
                lib.application_runtime(profile, &self.app)?
                    .data
                    .join("pfx"),
            )
        } else {
            None
        };
        #[cfg(windows)]
        let prefix: Option<PathBuf> = {
            let _ = profile;
            None
        };
        let managed = lib
            .paths
            .content
            .join("userdata")
            .join(owner.server.to_string())
            .join(owner.user.to_string())
            .join(
                self.app
                    .parse::<uuid::Uuid>()
                    .map_err(|_| invalid("Invalid app UUID"))?
                    .to_string(),
            );
        if g.binding.mode == "managed" {
            crate::library::ensure_directory(&managed)?;
        }
        super::roots::resolve(
            &g.binding.sources,
            &g.binding.mode,
            &self.platform,
            &self.root,
            &managed,
            prefix.as_deref(),
        )
    }
    fn claim_requires_review(
        &self,
        db: &rusqlite::Connection,
        profile: &ServerProfileId,
        owner: &Owner,
        path: &str,
        inherited: bool,
    ) -> Result<bool, LibraryError> {
        use rusqlite::params;
        // Older versions removed path claims on logout but retained the generation binding.
        let prior_account: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM cloud_bindings WHERE generation=? AND (server!=? OR user!=?))",
            params![self.generation,owner.server.to_string(),owner.user.to_string()], |row|row.get(0))?;
        let exact:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM cloud_local_owners WHERE path=? AND profile=? AND server=? AND user=?)",params![path,profile.0,owner.server.to_string(),owner.user.to_string()],|r|r.get(0))?;
        let overlap:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM cloud_local_owners WHERE (path!=? OR profile!=? OR server!=? OR user!=?) AND (path=? OR instr(path||'/',?||'/')=1 OR instr(?||'/',path||'/')=1))",params![path,profile.0,owner.server.to_string(),owner.user.to_string(),path,path,path],|r|r.get(0))?;
        Ok((inherited || prior_account) && !exact || overlap)
    }
    fn bind_local(
        &self,
        lib: &mut Library,
        profile: &ServerProfileId,
        owner: &Owner,
        g: &Group,
        roots: &BTreeMap<String, PathBuf>,
        automatic: bool,
    ) -> Result<(), LibraryError> {
        use rusqlite::params;
        owner.check(lib, profile)?;
        let tx = lib
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let unchanged:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM catalog_identity WHERE profile_id=? AND server_id=? AND principal=?)",params![profile.0,owner.server.to_string(),owner.user.to_string()],|r|r.get(0))?;
        if !unchanged {
            return Err(invalid("Account changed during cloud import"));
        }
        let mut inherited = false;
        if automatic {
            use rusqlite::OptionalExtension;
            let pending: Option<(i64,String,bool)> = tx.query_row(
                "SELECT j.stream,j.request, j.alternative IS NOT NULL AND EXISTS(
                    SELECT 1 FROM cloud_job_generations job JOIN cloud_bindings old USING(generation)
                    WHERE job.stream=j.stream AND old.profile=? AND old.server=s.server
                    AND old.user=s.user AND old.group_id=s.group_id AND old.digest=?
                    AND NOT EXISTS(SELECT 1 FROM installation_generations i WHERE i.id=old.generation)
                    AND NOT EXISTS(SELECT 1 FROM cloud_followup f WHERE f.stream=j.stream))
                 FROM cloud_streams s JOIN cloud_jobs j ON j.stream=s.id
                 WHERE s.server=? AND s.user=? AND s.app=? AND s.group_id=? AND s.format=?",
                params![profile.0,g.scope_digest,owner.server.to_string(),owner.user.to_string(),self.app,g.group_id,g.binding.format_id],
                |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            if let Some((stream, request, retained)) = pending {
                let staged: crate::api::user_data::Upload = serde_json::from_str(&request)?;
                if !retained
                    || staged.env.release_id != self.env.release_id
                    || staged.env.runtime != self.env.runtime
                    || staged.env.host_platform != self.env.host_platform
                    || staged.scope_digest != g.scope_digest
                    || capture(&g.binding.sources, roots)?.inventory() != staged.inventory
                {
                    return Err(invalid(
                        "Review pending cloud data before registering a new binding",
                    ));
                }
                tx.execute(
                    "UPDATE cloud_job_generations SET generation=? WHERE stream=?",
                    params![self.generation, stream],
                )?;
                inherited = true;
            }
        }
        for src in &g.binding.sources {
            let path = roots[&src.root].join(&src.path);
            let path = path
                .to_str()
                .ok_or_else(|| invalid("Unsupported source path"))?
                .replace(std::path::MAIN_SEPARATOR, "/")
                .to_ascii_lowercase();
            let reserved:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM (SELECT lower(replace(c.root,char(92),'/')||'/'||c.relative) AS destination FROM cloud_changes c JOIN cloud_streams s ON s.id=c.stream WHERE ? OR s.server!=? OR s.user!=?) WHERE destination=? OR instr(destination||'/',?||'/')=1 OR instr(?||'/',destination||'/')=1)",params![automatic,owner.server.to_string(),owner.user.to_string(),path,path,path],|r|r.get(0))?;
            if reserved {
                return Err(invalid(
                    "A previous owner must finish recovering these game files",
                ));
            }
            if automatic && self.claim_requires_review(&tx, profile, owner, &path, inherited)? {
                return Err(invalid("Review required for local ownership"));
            }
            // An explicit transfer invalidates overlapping claims, including a previous
            // owner that registered a parent directory instead of individual files.
            if !automatic {
                tx.execute("DELETE FROM cloud_local_owners WHERE (server!=? OR user!=?) AND (path=? OR instr(path||'/',?||'/')=1 OR instr(?||'/',path||'/')=1)",params![owner.server.to_string(),owner.user.to_string(),path,path,path])?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO cloud_local_owners VALUES(?,?,?,?)",
                params![
                    path,
                    profile.0,
                    owner.server.to_string(),
                    owner.user.to_string()
                ],
            )?;
        }
        let mut cached = serde_json::to_value(g)?;
        cached["localRoots"] = serde_json::to_value(roots)?;
        tx.execute(
            "INSERT OR REPLACE INTO cloud_bindings VALUES(?,?,?,?,?,?,?,?)",
            params![
                profile.0,
                self.generation,
                owner.server.to_string(),
                owner.user.to_string(),
                g.group_id,
                g.scope_digest,
                serde_json::to_string(&cached)?,
                "Enabled"
            ],
        )?;
        if automatic && !inherited {
            tx.execute(
                "INSERT OR IGNORE INTO cloud_initial VALUES(?,?,?,?)",
                params![
                    self.generation,
                    owner.server.to_string(),
                    owner.user.to_string(),
                    g.group_id
                ],
            )?;
            // A different generation or declaration with pre-existing files has no
            // proven ancestor. Compare it to the remote head as an independent device.
            capture(&g.binding.sources, roots)?;
            tx.execute("UPDATE cloud_streams SET base=NULL,inventory='[]' WHERE server=? AND user=? AND app=? AND group_id=? AND format=?",params![owner.server.to_string(),owner.user.to_string(),self.app,g.group_id,g.binding.format_id])?;
        }
        if !automatic {
            tx.execute("DELETE FROM cloud_initial WHERE generation=? AND server=? AND user=? AND group_id=?",params![self.generation,owner.server.to_string(),owner.user.to_string(),g.group_id])?;
        }
        tx.commit()?;
        Ok(())
    }
    fn owns(
        &self,
        lib: &Library,
        profile: &ServerProfileId,
        owner: &Owner,
        g: &Group,
        roots: &BTreeMap<String, PathBuf>,
    ) -> Result<(), LibraryError> {
        owner.check(lib, profile)?;
        for src in &g.binding.sources {
            let path = roots[&src.root].join(&src.path);
            let key = path
                .to_str()
                .ok_or_else(|| invalid("Unsupported cloud root"))?
                .replace(std::path::MAIN_SEPARATOR, "/")
                .to_ascii_lowercase();
            let yes:bool=lib.conn.query_row("SELECT EXISTS(SELECT 1 FROM cloud_local_owners WHERE path=? AND profile=? AND server=? AND user=?)",rusqlite::params![key,profile.0,owner.server.to_string(),owner.user.to_string()],|r|r.get(0))?;
            if !yes {
                return Err(invalid("Review local ownership before synchronizing"));
            }
        }
        Ok(())
    }
    /// Explicitly transfer a source when automatic registration is blocked.
    /// The caller presents the scope and explicit import decision for this account.
    pub fn import_existing(
        &self,
        lib: &mut Library,
        profile: &ServerProfileId,
        api: &ApiClient,
        owner: &Owner,
        group: &str,
        scope: &str,
    ) -> Result<bool, LibraryError> {
        lib.check_client_epoch(profile, api)?;
        let g = self.group(api, owner, group, scope)?;
        if !g.enabled {
            return Err(invalid("Enable this cloud scope before importing files"));
        }
        let _lease = lib.manifest_lifecycle_lock()?;
        let current = lib.cloud_installation(profile, &self.env.release_id)?;
        if current.generation != self.generation {
            return Err(invalid("Installation changed during cloud review"));
        }
        let roots = self.roots(lib, profile, owner, &g)?;
        self.idle(lib)?;
        let interrupted: bool = lib.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM cloud_apply WHERE generation=?)",
            [&self.generation],
            |r| r.get(0),
        )?;
        if interrupted {
            let original:bool=lib.conn.query_row("SELECT EXISTS(SELECT 1 FROM cloud_apply a JOIN cloud_streams s ON s.id=a.stream WHERE a.generation=? AND a.scope=? AND s.server=? AND s.user=? AND s.app=? AND s.group_id=? AND s.format=?)",rusqlite::params![self.generation,scope,owner.server.to_string(),owner.user.to_string(),self.app,group,g.binding.format_id],|r|r.get(0))?;
            if !original {
                return Err(invalid(
                    "Complete the interrupted restore with the original account first",
                ));
            }
            self.bind_local(lib, profile, owner, &g, &roots, false)?;
            return Ok(false);
        }
        let before = capture(&g.binding.sources, &roots)?.inventory();
        std::thread::sleep(Duration::from_millis(500));
        self.idle(lib)?;
        let captured = capture(&g.binding.sources, &roots)?;
        if captured.inventory() != before {
            return Err(invalid("Game data is still changing"));
        }
        self.idle(lib)?;
        let stream = Stream {
            app: &self.app,
            group,
            format: &g.binding.format_id,
        };
        self.bind_local(lib, profile, owner, &g, &roots, false)?;
        lib.stage_cloud_snapshot(profile, owner, &stream, &self.env, scope, &captured)
    }
}

impl InstalledScope {
    /// Apply an explicitly reviewed head. Durable preimages and replacements are
    /// written before any mutation. Recovery uses the same verified account.
    pub fn pull_head(
        &self,
        lib: &mut Library,
        profile: &ServerProfileId,
        api: &ApiClient,
        owner: &Owner,
        group: &str,
        scope: &str,
    ) -> Result<(), LibraryError> {
        self.pull_revision(lib, profile, api, owner, (group, scope), None)
    }

    fn pull_revision(
        &self,
        lib: &mut Library,
        profile: &ServerProfileId,
        api: &ApiClient,
        owner: &Owner,
        binding: (&str, &str),
        expected: Option<&str>,
    ) -> Result<(), LibraryError> {
        let (group, scope) = binding;
        use super::{
            apply::changes,
            snapshot::{Comparison, Snapshot, compare},
            state::stream_id,
        };
        use crate::api::user_data::{Entry, InventoryKey};
        use rusqlite::{OptionalExtension, params};
        lib.check_client_epoch(profile, api)?;
        owner.check(lib, profile)?;
        let g = self.group(api, owner, group, scope)?;
        if !g.enabled {
            return Err(invalid("Cloud scope requires consent"));
        }
        let _lease = lib.manifest_lifecycle_lock()?;
        self.idle(lib)?;
        if lib
            .cloud_installation(profile, &self.env.release_id)?
            .generation
            != self.generation
        {
            return Err(invalid("Installation changed"));
        }
        let roots = self.roots(lib, profile, owner, &g)?;
        self.owns(lib, profile, owner, &g, &roots)?;
        let stream = Stream {
            app: &self.app,
            group,
            format: &g.binding.format_id,
        };
        let store = api.user_data(owner.server, owner.user)?;
        let remote = store.head(&stream)?;
        let rev = remote["head"]["id"]
            .as_str()
            .ok_or_else(|| invalid("Stream has no cloud revision"))?;
        if expected.is_some_and(|selected| selected != rev) {
            return Err(invalid(
                "Cloud saves changed during resolution. Compare the current versions again.",
            ));
        }
        let db = &lib.conn;
        db.execute("INSERT INTO cloud_streams(server,user,app,group_id,format) VALUES (?,?,?,?,?) ON CONFLICT DO NOTHING",params![owner.server.to_string(),owner.user.to_string(),stream.app,group,stream.format])?;
        let id = stream_id(db, owner, &stream)?.ok_or_else(|| invalid("Missing stream"))?;
        let existing: Option<(String, String)> = db
            .query_row(
                "SELECT generation,scope FROM cloud_apply WHERE stream=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((generation, prior_scope)) = existing {
            if generation != self.generation || prior_scope != scope {
                return Err(invalid(
                    "Interrupted apply requires its original scope and generation",
                ));
            }
        } else {
            let pending: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM cloud_jobs WHERE stream=?)",
                [id],
                |r| r.get(0),
            )?;
            if pending {
                return Err(invalid("Resolve the pending local snapshot before pulling"));
            }
            let base_id: Option<String> =
                db.query_row("SELECT base FROM cloud_streams WHERE id=?", [id], |r| {
                    r.get(0)
                })?;
            let local = capture(&g.binding.sources, &roots)?;
            let base: String = db.query_row(
                "SELECT inventory FROM cloud_streams WHERE id=?",
                [id],
                |r| r.get(0),
            )?;
            let base: Vec<Entry> = serde_json::from_str(&base)?;
            let local_inventory = local.inventory();
            if base_id.as_deref() == Some(rev) && local_inventory == base {
                return Ok(());
            }
            let missing_only = local_inventory.len() < base.len()
                && local_inventory.iter().all(|entry| base.contains(entry));
            let detail = store.revision(&stream, rev)?;
            let inventory: Vec<Entry> = serde_json::from_value(detail["inventory"].clone())?;
            if inventory.len() > 256 || !inventory.windows(2).all(|e| e[0].name < e[1].name) {
                return Err(invalid("Invalid revision inventory"));
            }
            let mut cloud = Snapshot::default();
            for (i, e) in inventory.iter().enumerate() {
                cloud
                    .insert(e.name.clone(), store.content(&stream, rev, i, e)?)
                    .map_err(invalid)?;
            }
            if !missing_only
                && !matches!(
                    compare(&base, &local.inventory(), &inventory),
                    Comparison::Equal | Comparison::ApplyCloud
                )
            {
                return Err(LibraryError::LocalSaveEdits);
            }
            let explicit: Option<String> = db
                .query_row(
                    "SELECT keys_json FROM cloud_decision_deletions WHERE stream=? AND revision=?",
                    params![id, rev],
                    |r| r.get(0),
                )
                .optional()?;
            let mut deleted: std::collections::BTreeSet<InventoryKey> = explicit
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or_default();
            let missing = cloud.deleted_from(&base);
            let mut ancestor = detail;
            let mut visited = std::collections::HashSet::new();
            loop {
                let explicit: Vec<InventoryKey> =
                    serde_json::from_value(ancestor["deleted"].clone())?;
                deleted.extend(explicit);
                if missing.iter().all(|key| deleted.contains(key)) {
                    break;
                }
                let Some(parent) = ancestor["parent"].as_str() else {
                    break;
                };
                if base_id.as_deref() == Some(parent) {
                    break;
                }
                if !visited.insert(parent.to_owned()) || visited.len() > 256 {
                    return Err(invalid("Invalid retained revision ancestry"));
                }
                ancestor = store.revision(&stream, parent)?;
            }
            let edits = changes(&g.binding.sources, &roots, &local, &cloud, &deleted)?;
            let tx = lib
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            Library::check_connection_epoch(&tx, profile, api)?;
            tx.execute("INSERT INTO cloud_apply(stream,generation,scope,revision,inventory) VALUES (?,?,?,?,?)",params![id,self.generation,scope,rev,serde_json::to_string(&inventory)?])?;
            for (index, edit) in edits.into_iter().enumerate() {
                tx.execute("INSERT INTO cloud_changes(stream,ordinal,token,root,relative,preimage,replacement) VALUES(?,?,?,?,?,?,?)",params![id,index,uuid::Uuid::new_v4().to_string(),edit.root.to_str().ok_or_else(||invalid("Invalid root encoding"))?,edit.relative,edit.before,edit.after])?;
            }
            tx.commit()?;
        }
        let edits = journal_changes(&lib.conn, id)?;
        let undoing: bool = lib.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM cloud_rollback WHERE stream=?)",
            [id],
            |r| r.get(0),
        )?;
        if undoing {
            return Err(invalid(
                "Finish the interrupted rollback before applying cloud data",
            ));
        }
        for finish in [false, true] {
            for (token, change) in &edits {
                lib.check_client_epoch(profile, api)?;
                owner.check(lib, profile)?;
                if !roots.values().any(|r| r == &change.root) {
                    return Err(invalid("Approved cloud root changed"));
                }
                let token = token
                    .parse()
                    .map_err(|_| invalid("Invalid saved apply token"))?;
                if finish {
                    change.finish(token)?;
                } else {
                    change.apply(token)?;
                }
            }
        }
        let tx = lib.conn.transaction()?;
        tx.execute("UPDATE cloud_streams SET (base,inventory)=(SELECT revision,inventory FROM cloud_apply WHERE stream=?) WHERE id=?",params![id,id])?;
        tx.execute("DELETE FROM cloud_decision_deletions WHERE stream=?", [id])?;
        tx.execute("DELETE FROM cloud_apply WHERE stream=?", [id])?;
        tx.commit()?;
        Ok(())
    }
}

fn journal_changes(
    db: &rusqlite::Connection,
    id: i64,
) -> Result<Vec<(String, super::apply::Change)>, LibraryError> {
    let mut stmt=db.prepare("SELECT token,root,relative,preimage,replacement FROM cloud_changes WHERE stream=? ORDER BY ordinal")?;
    let edits = stmt
        .query_map([id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                super::apply::Change {
                    root: PathBuf::from(r.get::<_, String>(1)?),
                    relative: r.get(2)?,
                    before: r.get(3)?,
                    after: r.get(4)?,
                },
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(edits)
}

#[derive(Clone)]
pub struct CloudPlay {
    observed: BTreeMap<String, Vec<crate::api::user_data::Entry>>,
    profile: ServerProfileId,
    owner: Owner,
    release: String,
    generation: String,
    epoch: Option<i64>,
}
impl Library {
    fn cloud_connection(&self, profile: &ServerProfileId) -> Result<ApiClient, LibraryError> {
        use crate::secrets::{NativeSecrets, SecretStore};
        let p = self.profile(profile)?;
        let reference = p
            .credential_ref
            .as_deref()
            .ok_or_else(|| invalid("Restore the device session to synchronize"))?;
        let token = NativeSecrets
            .get(reference)
            .map_err(|_| invalid("Device session storage is unavailable"))?;
        Ok(p.connect(Some(token), p.origin.starts_with("http://"))?)
    }

    pub(super) fn verify_cloud_job(
        &self,
        profile: &ServerProfileId,
        api: &ApiClient,
        owner: &Owner,
        stream: &Stream<'_>,
        request: &crate::api::user_data::Upload,
        id: i64,
    ) -> Result<(), LibraryError> {
        let local = self.cloud_installation(profile, &request.env.release_id)?;
        let recorded: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM cloud_job_generations WHERE stream=? AND generation=?)",
            rusqlite::params![id, local.generation],
            |r| r.get(0),
        )?;
        if !recorded
            || local.app != stream.app
            || local.env.host_platform != request.env.host_platform
            || local.env.runtime != request.env.runtime
        {
            return Err(invalid(
                "Review required: pending snapshot belongs to a different or unverified installation",
            ));
        }
        let g = local.group(api, owner, stream.group, &request.scope_digest)?;
        if !g.enabled || g.binding.format_id != stream.format {
            return Err(invalid(
                "Cloud synchronization disabled for pending snapshot",
            ));
        }
        local.owns(
            self,
            profile,
            owner,
            &g,
            &local.roots(self, profile, owner, &g)?,
        )?;
        self.check_client_epoch(profile, api)
    }
    fn discover_cloud_bindings(
        &mut self,
        profile: &ServerProfileId,
        api: &ApiClient,
        release: &str,
    ) -> Result<(), LibraryError> {
        use rusqlite::{OptionalExtension, params};
        self.check_client_epoch(profile, api)?;
        let owner = Owner::current(self, profile)?;
        let store = api.user_data(owner.server, owner.user)?;
        let local = self.cloud_installation(profile, release)?;
        let declaration = store.declaration(&local.app, &local.env)?;
        let available = declaration["administrativelyEnabled"] == true
            && declaration["personalAppEnabled"] == true;
        let groups: Vec<Group> = serde_json::from_value(declaration["groups"].clone())?;
        let _lock = self.manifest_lifecycle_lock()?;
        local.idle(self)?;
        if self.cloud_installation(profile, release)?.generation != local.generation {
            return Err(invalid("Installation changed during discovery"));
        }
        self.check_client_epoch(profile, api)?;
        // Invalidate cached capture consent even when the Server omits a former group.
        // A stored plan may allow offline capture, but never authorizes an upload.
        let cached = self
            .conn
            .prepare("SELECT plan FROM cloud_bindings WHERE generation=? AND server=? AND user=?")?
            .query_map(
                params![
                    local.generation,
                    owner.server.to_string(),
                    owner.user.to_string()
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        for plan in cached {
            let mut old: Group = serde_json::from_str(&plan)?;
            let current = groups
                .iter()
                .find(|g| g.group_id == old.group_id && g.scope_digest == old.scope_digest);
            let enabled = available
                && current.is_some_and(|g| {
                    g.enabled
                        && matches!(
                            g.policy_state.as_deref(),
                            Some("enabledByDefault" | "explicitlyEnabled")
                        )
                        && g.binding.id == old.binding.id
                        && !g.app_revision.is_empty()
                        && !g.release_revision.is_empty()
                });
            if old.enabled != enabled {
                old.enabled = enabled;
                let tx = self.conn.transaction()?;
                if enabled {
                    tx.execute(
                        "INSERT OR IGNORE INTO cloud_initial VALUES(?,?,?,?)",
                        params![
                            local.generation,
                            owner.server.to_string(),
                            owner.user.to_string(),
                            old.group_id
                        ],
                    )?;
                }
                tx.execute("UPDATE cloud_bindings SET plan=?, last_status=? WHERE generation=? AND server=? AND user=? AND group_id=?",params![serde_json::to_string(&old)?,if enabled {"Enabled"} else {"Disabled"},local.generation,owner.server.to_string(),owner.user.to_string(),old.group_id])?;
                tx.commit()?;
            }
        }
        if declaration["personalAppEnabled"] == false {
            // The Server discards incomplete stages on opt-out. A retained conflict
            // is a published alternative and remains available for explicit review.
            self.conn.execute("DELETE FROM cloud_jobs WHERE alternative IS NULL AND stream IN (SELECT id FROM cloud_streams WHERE server=? AND user=? AND app=?)",params![owner.server.to_string(),owner.user.to_string(),local.app])?;
        }
        if !available {
            return Ok(());
        }
        for group in groups {
            if !group.enabled
                || !matches!(
                    group.policy_state.as_deref(),
                    Some("enabledByDefault" | "explicitlyEnabled")
                )
            {
                continue;
            }
            let g = local.group(api, &owner, &group.group_id, &group.scope_digest)?;
            if !g.enabled || g.app_revision.is_empty() || g.release_revision.is_empty() {
                continue;
            }
            let roots = local.roots(self, profile, &owner, &g)?;
            let saved:Option<String>=self.conn.query_row("SELECT plan FROM cloud_bindings WHERE generation=? AND server=? AND user=? AND group_id=? AND digest=?",params![local.generation,owner.server.to_string(),owner.user.to_string(),g.group_id,g.scope_digest],|r|r.get(0)).optional()?;
            if let Some(plan) = saved {
                let prior: Group = serde_json::from_str(&plan)?;
                if prior.env.runtime == local.env.runtime
                    && prior.env.host_platform == local.env.host_platform
                    && prior.local_roots == roots
                {
                    continue;
                }
            }
            self.check_client_epoch(profile, api)?;
            match local.bind_local(self, profile, &owner, &g, &roots, true) {
                Ok(()) => {}
                Err(LibraryError::Invalid(_)) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    pub(crate) fn discover_cloud_after_reconnect(
        &mut self,
        profile: &ServerProfileId,
        api: &ApiClient,
    ) -> Result<(), LibraryError> {
        let releases=self.conn.prepare("SELECT release_id FROM release_installations WHERE profile_id=? AND active_generation IS NOT NULL")?.query_map([&profile.0],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
        let owner = Owner::current(self, profile)?;
        for release in releases {
            if self
                .discover_cloud_bindings(profile, api, &release)
                .is_err()
            {
                continue;
            }
            let local = self.cloud_installation(profile, &release)?;
            if self
                .sync_initial_groups(profile, api, &local, &release)
                .is_err()
            {
                continue;
            }
            let pending=self.conn.prepare("SELECT s.group_id,s.format FROM cloud_streams s JOIN cloud_jobs j ON j.stream=s.id JOIN cloud_job_generations g ON g.stream=j.stream WHERE g.generation=? AND s.server=? AND s.user=? AND j.blocked IS NULL AND j.alternative IS NULL")?.query_map(rusqlite::params![local.generation,owner.server.to_string(),owner.user.to_string()],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<Result<Vec<_>,_>>()?;
            for (group, format) in pending {
                let _ = self.resume_cloud_upload(
                    profile,
                    api,
                    &owner,
                    &Stream {
                        app: &local.app,
                        group: &group,
                        format: &format,
                    },
                );
            }
        }
        Ok(())
    }
    fn sync_initial_groups(
        &mut self,
        profile: &ServerProfileId,
        api: &ApiClient,
        local: &InstalledScope,
        release: &str,
    ) -> Result<(), LibraryError> {
        let owner = Owner::current(self, profile)?;
        let initial: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM cloud_initial WHERE generation=? AND server=? AND user=?)",
            rusqlite::params![
                local.generation,
                owner.server.to_string(),
                owner.user.to_string()
            ],
            |r| r.get(0),
        )?;
        if initial {
            let mut play = CloudPlay {
                observed: BTreeMap::new(),
                profile: profile.clone(),
                generation: local.generation.clone(),
                epoch: self.profile(profile)?.epoch,
                release: release.into(),
                owner,
            };
            self.cloud_play_sync(&mut play, false, Some(api))?;
        }
        Ok(())
    }
    pub fn cloud_before_play(
        &mut self,
        profile: &ServerProfileId,
        release: &str,
    ) -> Result<Option<CloudPlay>, LibraryError> {
        use rusqlite::params;
        let Some((server, user)) = self.personal_owner(profile)? else {
            return Ok(None);
        };
        if let Ok(api) = self.cloud_connection(profile) {
            let _ = self.discover_cloud_bindings(profile, &api, release);
        }
        let saved:bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM cloud_bindings b JOIN installation_generations g ON g.id=b.generation JOIN release_installations i ON i.id=g.installation_id AND i.active_generation=g.id WHERE b.profile=? AND i.release_id=? AND b.server=? AND b.user=?)",params![profile.0,release,server,user],|r|r.get(0))?;
        if !saved {
            return Ok(None);
        }
        let owner = Owner::current(self, profile)?;
        let local = self.cloud_installation(profile, release)?;
        let mut play = CloudPlay {
            observed: BTreeMap::new(),
            profile: profile.clone(),
            generation: local.generation.clone(),
            epoch: self.profile(profile)?.epoch,
            release: release.into(),
            owner,
        };
        self.cloud_play_sync(&mut play, false, None)?;
        let conflict: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM cloud_jobs j JOIN cloud_job_generations g USING(stream)
             JOIN cloud_streams s ON s.id=j.stream JOIN cloud_bindings b ON b.generation=g.generation
             AND b.server=s.server AND b.user=s.user AND b.group_id=s.group_id
             WHERE b.profile=? AND b.generation=? AND s.server=? AND s.user=? AND s.app=?
             AND json_extract(b.plan,'$.enabled') AND j.alternative IS NOT NULL)",
            params![profile.0, local.generation, server, user, local.app], |row| row.get(0))?;
        if conflict {
            return Err(LibraryError::SaveConflict {
                user,
                app: local.app,
            });
        }
        Ok(Some(play))
    }

    pub fn cloud_after_exit(&mut self, mut play: CloudPlay) -> Result<(), LibraryError> {
        self.cloud_play_sync(&mut play, true, None)
    }

    fn cloud_play_sync(
        &mut self,
        play: &mut CloudPlay,
        after: bool,
        refresh: Option<&ApiClient>,
    ) -> Result<(), LibraryError> {
        use rusqlite::params;
        let profile = &play.profile;
        let owner = &play.owner;
        owner.check(self, profile)?;
        if self.profile(profile)?.epoch != play.epoch {
            return Err(invalid("Device session changed during Play"));
        }
        let local = self.cloud_installation(profile, &play.release)?;
        if local.generation != play.generation {
            return Err(invalid("Installed generation changed during Play"));
        }
        let plans=self.conn.prepare("SELECT plan FROM cloud_bindings WHERE profile=? AND generation=? AND server=? AND user=? ORDER BY group_id")?.query_map(params![profile.0,play.generation,owner.server.to_string(),owner.user.to_string()],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
        let api = match refresh
            .cloned()
            .map_or_else(|| self.cloud_connection(profile), Ok)
        {
            Ok(api) => Some(api),
            Err(LibraryError::Api(crate::api::ApiError::Transport(_))) => None,
            Err(e) => {
                self.conn.execute("UPDATE cloud_bindings SET last_status=? WHERE profile=? AND generation=? AND server=? AND user=?",params![e.to_string(),profile.0,play.generation,owner.server.to_string(),owner.user.to_string()])?;
                if after {
                    return Err(e);
                }
                return self.reject_incomplete_cloud_apply(profile, &play.release);
            }
        };
        for plan in plans {
            let mut cached: Group = serde_json::from_str(&plan)?;
            let initial:bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM cloud_initial WHERE generation=? AND server=? AND user=? AND group_id=?)",params![local.generation,owner.server.to_string(),owner.user.to_string(),cached.group_id],|r|r.get(0))?;
            if refresh.is_some() && !initial {
                continue;
            }
            self.conn.execute("UPDATE cloud_bindings SET last_status='Synchronizing' WHERE profile=? AND generation=? AND server=? AND user=? AND group_id=?",params![profile.0,play.generation,owner.server.to_string(),owner.user.to_string(),cached.group_id])?;
            let result = (|| -> Result<&'static str, LibraryError> {
                if cached.env.release_id != local.env.release_id
                    || cached.env.runtime != local.env.runtime
                    || cached.env.host_platform != local.env.host_platform
                    || cached.binding.platform != local.platform
                {
                    return Err(invalid(
                        "Review Cloud Saves for the changed execution environment",
                    ));
                }
                let bound_roots = cached.local_roots.clone();
                let (g, connection) = if let Some(connection) = api.as_ref() {
                    self.check_client_epoch(profile, connection)?;
                    match local.group(connection, owner, &cached.group_id, &cached.scope_digest) {
                        Ok(verified) if verified.enabled => (verified, Some(connection)),
                        Err(LibraryError::Api(crate::api::ApiError::Transport(_)))
                            if cached.enabled =>
                        {
                            (cached, None)
                        }
                        other => {
                            let error = other
                                .err()
                                .unwrap_or_else(|| invalid("Cloud consent was disabled"));
                            cached.enabled = false;
                            self.conn.execute("UPDATE cloud_bindings SET plan=? WHERE profile=? AND generation=? AND server=? AND user=? AND group_id=?",params![serde_json::to_string(&cached)?,profile.0,play.generation,owner.server.to_string(),owner.user.to_string(),cached.group_id])?;
                            return Err(error);
                        }
                    }
                } else if cached.enabled {
                    (cached, None)
                } else {
                    return Err(invalid("Reconnect and review cloud consent"));
                };
                let stream = Stream {
                    app: &local.app,
                    group: &g.group_id,
                    format: &g.binding.format_id,
                };
                let roots = local.roots(self, profile, owner, &g)?;
                if roots != bound_roots {
                    return Err(invalid(
                        "Cloud save location changed; refresh the catalog before synchronization",
                    ));
                }
                local.owns(self, profile, owner, &g, &roots)?;
                if let Some(api) = connection {
                    let recovery:bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM cloud_apply a JOIN cloud_streams s ON a.stream=s.id WHERE a.generation=? AND s.server=? AND s.user=? AND s.app=? AND s.group_id=? AND s.format=?)",params![local.generation,owner.server.to_string(),owner.user.to_string(),stream.app,stream.group,stream.format],|r|r.get(0))?;
                    if recovery {
                        local.pull_head(self, profile, api, owner, &g.group_id, &g.scope_digest)?;
                    }
                }
                let mut no_local_files = false;
                if after {
                    if initial {
                        return Err(invalid(
                            "Review required before publishing independent local progress",
                        ));
                    }
                    let _lock = self.manifest_lifecycle_lock()?;
                    local.idle(self)?;
                    let snapshot = capture(&g.binding.sources, &roots)?;
                    std::thread::sleep(Duration::from_millis(500));
                    local.idle(self)?;
                    if capture(&g.binding.sources, &roots)?.inventory() != snapshot.inventory() {
                        return Err(invalid("Game data is still changing"));
                    }
                    local.owns(self, profile, owner, &g, &roots)?;
                    let observed = play.observed.get(&g.group_id).ok_or_else(|| {
                        invalid("Review required before publishing files not checked before launch")
                    })?;
                    if let Some(id) = super::state::stream_id(&self.conn, owner, &stream)? {
                        let base: String = self.conn.query_row(
                            "SELECT inventory FROM cloud_streams WHERE id=?",
                            [id],
                            |r| r.get(0),
                        )?;
                        let base: Vec<crate::api::user_data::Entry> = serde_json::from_str(&base)?;
                        if snapshot
                            .deleted_from(&base)
                            .iter()
                            .any(|key| !observed.iter().any(|entry| entry.name == *key))
                        {
                            return Err(invalid("Review required for files missing before launch"));
                        }
                    }
                    no_local_files = snapshot.inventory().is_empty();
                    self.stage_cloud_snapshot(
                        profile,
                        owner,
                        &stream,
                        &local.env,
                        &g.scope_digest,
                        &snapshot,
                    )?;
                }
                if let Some(api) = connection {
                    if let Some(id) = super::state::stream_id(&self.conn, owner, &stream)? {
                        let conflict:bool=self.conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM cloud_jobs WHERE stream=? AND alternative IS NOT NULL)",
                            [id], |row| row.get(0))?;
                        if conflict {
                            return Ok("Conflict");
                        }
                    }
                    if matches!(
                        self.resume_cloud_upload(profile, api, owner, &stream)?,
                        Some(crate::api::user_data::Publication::Conflict { .. })
                    ) {
                        return Ok("Conflict");
                    }
                    if !after
                        && api.user_data(owner.server, owner.user)?.head(&stream)?["head"]
                            .is_object()
                    {
                        match local.pull_head(
                            self,
                            profile,
                            api,
                            owner,
                            &g.group_id,
                            &g.scope_digest,
                        ) {
                            Err(LibraryError::LocalSaveEdits) => {
                                let lease = self.manifest_lifecycle_lock()?;
                                local.idle(self)?;
                                local.owns(self, profile, owner, &g, &roots)?;
                                let snapshot = capture(&g.binding.sources, &roots)?;
                                std::thread::sleep(Duration::from_millis(500));
                                if capture(&g.binding.sources, &roots)?.inventory()
                                    != snapshot.inventory()
                                {
                                    return Err(LibraryError::LocalSaveEdits);
                                }
                                let id = super::state::stream_id(&self.conn, owner, &stream)?
                                    .ok_or(LibraryError::LocalSaveEdits)?;
                                let base: String = self.conn.query_row(
                                    "SELECT inventory FROM cloud_streams WHERE id=?",
                                    [id],
                                    |r| r.get(0),
                                )?;
                                if !snapshot
                                    .deleted_from(&serde_json::from_str::<Vec<_>>(&base)?)
                                    .is_empty()
                                {
                                    return Err(LibraryError::LocalSaveEdits);
                                }
                                self.stage_cloud_snapshot(
                                    profile,
                                    owner,
                                    &stream,
                                    &local.env,
                                    &g.scope_digest,
                                    &snapshot,
                                )?;
                                drop(lease);
                                if matches!(
                                    self.resume_cloud_upload(profile, api, owner, &stream)?,
                                    Some(crate::api::user_data::Publication::Conflict { .. })
                                ) {
                                    return Ok("Conflict");
                                }
                            }
                            other => other?,
                        }
                    } else if !after && initial {
                        let lease = self.manifest_lifecycle_lock()?;
                        local.idle(self)?;
                        local.owns(self, profile, owner, &g, &roots)?;
                        let snapshot = capture(&g.binding.sources, &roots)?;
                        no_local_files = snapshot.inventory().is_empty();
                        if !no_local_files {
                            std::thread::sleep(Duration::from_millis(500));
                            local.idle(self)?;
                            if capture(&g.binding.sources, &roots)?.inventory()
                                != snapshot.inventory()
                            {
                                return Err(invalid("Game data is still changing"));
                            }
                            self.stage_cloud_snapshot(
                                profile,
                                owner,
                                &stream,
                                &local.env,
                                &g.scope_digest,
                                &snapshot,
                            )?;
                            drop(lease);
                            if matches!(
                                self.resume_cloud_upload(profile, api, owner, &stream)?,
                                Some(crate::api::user_data::Publication::Conflict { .. })
                            ) {
                                return Ok("Conflict");
                            }
                        }
                    }
                    if !after {
                        self.conn.execute("DELETE FROM cloud_initial WHERE generation=? AND server=? AND user=? AND group_id=?",params![local.generation,owner.server.to_string(),owner.user.to_string(),g.group_id])?;
                    }
                }
                if !after {
                    let _lease = self.manifest_lifecycle_lock()?;
                    local.idle(self)?;
                    play.observed.insert(
                        g.group_id.clone(),
                        capture(&g.binding.sources, &roots)?.inventory(),
                    );
                }
                Ok(if no_local_files && connection.is_some() {
                    "No local save files"
                } else if connection.is_some() {
                    "Synced"
                } else {
                    "Offline pending"
                })
            })();
            let group = serde_json::from_str::<Group>(&plan)?.group_id;
            let state = match &result {
                Ok(status) => status.to_string(),
                Err(e) => format!("Error · {e}"),
            };
            self.conn.execute("UPDATE cloud_bindings SET last_status=? WHERE profile=? AND generation=? AND server=? AND user=? AND group_id=?",params![state,profile.0,play.generation,owner.server.to_string(),owner.user.to_string(),group])?;
            if after || matches!(result, Err(LibraryError::LocalSaveEdits)) {
                result?;
            } else {
                // Incomplete filesystem changes must recover before handing off to the game.
                self.reject_incomplete_cloud_apply(profile, &play.release)?;
            }
        }
        Ok(())
    }

    pub(crate) fn reject_incomplete_cloud_apply(
        &self,
        profile: &ServerProfileId,
        release: &str,
    ) -> Result<(), LibraryError> {
        let pending:bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM cloud_apply a JOIN installation_generations g ON g.id=a.generation JOIN release_installations i ON i.id=g.installation_id WHERE i.profile_id=? AND i.release_id=?)",rusqlite::params![profile.0,release],|r|r.get(0))?;
        if pending {
            return Err(invalid(
                "Complete interrupted cloud restoration before launching",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum CloudAction {
    #[default]
    Inspect,
    AppPolicy {
        enabled: bool,
    },
    Rollback,
    Enable {
        group: String,
        scope: String,
    },
    Disable {
        group: String,
        scope: String,
    },
    Retry {
        group: String,
        scope: String,
    },
    Import {
        group: String,
        scope: String,
    },
    Pull {
        group: String,
        scope: String,
    },
    Decide {
        group: String,
        scope: String,
        head: String,
        source: String,
        decision: String,
        key: String,
    },
}
impl Library {
    /// Local, account-scoped status for the handheld overview. Never contacts the server.
    pub fn cached_cloud_status(
        &self,
        profile: &ServerProfileId,
    ) -> Result<Vec<String>, LibraryError> {
        Ok(self
            .cached_cloud_groups(profile)?
            .into_iter()
            .map(|(_, status)| status)
            .collect())
    }
    pub fn cached_cloud_groups(
        &self,
        profile: &ServerProfileId,
    ) -> Result<Vec<(String, String)>, LibraryError> {
        let mut query = self.conn.prepare(
            "SELECT i.release_id,CASE
               WHEN j.alternative IS NOT NULL THEN 'Conflict'
               WHEN a.stream IS NOT NULL THEN 'Interrupted restore'
               WHEN j.stream IS NOT NULL THEN 'Upload pending'
               WHEN lower(b.last_status) LIKE '%review%' OR json_extract(b.plan,'$.policyState')='reviewRequired' THEN 'Review required'
               WHEN b.last_status LIKE 'Error%' THEN 'Error'
               ELSE b.last_status END
             FROM cloud_bindings b
             JOIN release_installations i ON i.active_generation=b.generation AND i.profile_id=b.profile
             JOIN catalog_identity ci ON ci.profile_id=b.profile AND ci.server_id=b.server AND ci.principal=b.user
             JOIN account_catalog c ON c.profile_id=b.profile AND c.server_id=b.server AND c.principal=b.user
                                   AND c.kind='apps' AND c.id=i.app_id
             LEFT JOIN cloud_streams s ON s.server=b.server AND s.user=b.user AND s.app=i.app_id
                                       AND s.group_id=b.group_id AND s.format=json_extract(b.plan,'$.binding.formatId')
             LEFT JOIN cloud_job_generations g ON g.stream=s.id AND g.generation=b.generation
             LEFT JOIN cloud_jobs j ON j.stream=g.stream
             LEFT JOIN cloud_apply a ON a.stream=s.id AND a.generation=b.generation
             WHERE b.profile=?",
        )?;
        Ok(query
            .query_map([&profile.0], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn device_cloud_panel(
        &mut self,
        profile: &ServerProfileId,
        memory_token: Option<String>,
        user: &str,
        app: &str,
        action: CloudAction,
    ) -> Result<Value, LibraryError> {
        let p = self.profile(profile)?;
        let connection = match memory_token {
            Some(token) => p
                .connect(Some(token), p.origin.starts_with("http://"))
                .map_err(Into::into),
            None => self.cloud_connection(profile),
        };
        let inspect = matches!(action, CloudAction::Inspect);
        match connection.and_then(|api| self.cloud_panel(profile, &api, user, app, action)) {
            Err(LibraryError::Api(crate::api::ApiError::Transport(_))) if inspect => {
                let owner = Owner::current(self, profile)?;
                if owner.user.to_string() != user {
                    return Err(invalid("Account changed"));
                }
                self.require_catalog_entry(profile, "apps", app)?;
                let mut statement=self.conn.prepare("SELECT b.group_id, b.last_status, j.stream IS NOT NULL, j.alternative IS NOT NULL
                    FROM cloud_bindings b JOIN release_installations i ON i.active_generation=b.generation AND b.profile=i.profile_id
                    LEFT JOIN cloud_streams s ON s.app=i.app_id AND s.user=b.user AND s.server=b.server
                        AND s.group_id=b.group_id AND s.format=json_extract(b.plan,'$.binding.formatId')
                    LEFT JOIN cloud_job_generations g ON g.generation=b.generation AND g.stream=s.id
                    LEFT JOIN cloud_jobs j ON j.stream=g.stream WHERE b.profile=? AND b.server=? AND b.user=? AND i.app_id=?")?;
                let groups=statement.query_map(rusqlite::params![profile.0,owner.server.to_string(),user,app],|row|{
                    let group:String=row.get(0)?;
                    let status:String=row.get(1)?;
                    let queued:bool=row.get(2)?;
                    let conflict:bool=row.get(3)?;
                    Ok(serde_json::json!({"groupId":group,"title":group,"scopeDigest":"","localStatus":if conflict {"Conflict"}else if queued {"Offline pending"} else {&status},"pending":queued && !conflict,"enabled":false,"binding":{"status":"offline","sources":[]},"history":[]}))
                })?.collect::<Result<Vec<_>,_>>()?;
                Ok(serde_json::json!({"offline":true,"groups":groups}))
            }
            other => other,
        }
    }
    pub fn cloud_panel(
        &mut self,
        profile: &ServerProfileId,
        api: &ApiClient,
        user: &str,
        app: &str,
        action: CloudAction,
    ) -> Result<Value, LibraryError> {
        use rusqlite::{OptionalExtension, params};
        use serde_json::json;
        self.check_client_epoch(profile, api)?;
        let owner = Owner::current(self, profile)?;
        if owner.user.to_string() != user {
            return Err(invalid("Account changed"));
        }
        self.require_catalog_entry(profile, "apps", app)?;
        let releases=self.conn.prepare("SELECT release_id FROM release_installations WHERE profile_id=? AND app_id=? AND active_generation IS NOT NULL")?.query_map(params![profile.0,app],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
        let [release] = releases.as_slice() else {
            return Err(invalid("Select one installed release for Cloud Saves"));
        };
        let local = self.cloud_installation(profile, release)?;
        match action {
            CloudAction::Inspect => {}
            CloudAction::AppPolicy { enabled } => {
                api.user_data(owner.server, owner.user)?
                    .app_policy(app, enabled)?;
                self.discover_cloud_bindings(profile, api, release)?;
                if enabled {
                    self.sync_initial_groups(profile, api, &local, release)?;
                }
            }
            CloudAction::Rollback => {
                api.user_data(owner.server, owner.user)?;
                let _lock = self.manifest_lifecycle_lock()?;
                local.idle(self)?;
                let ids=self.conn.prepare("SELECT a.stream FROM cloud_apply a JOIN cloud_streams s ON a.stream=s.id WHERE a.generation=? AND s.server=? AND s.user=? AND s.app=?")?.query_map(params![local.generation,owner.server.to_string(),user,app],|r|r.get::<_,i64>(0))?.collect::<Result<Vec<_>,_>>()?;
                for id in ids {
                    self.conn.execute(
                        "INSERT OR IGNORE INTO cloud_rollback(stream) VALUES(?)",
                        [id],
                    )?;
                    for (token, change) in journal_changes(&self.conn, id)?.into_iter().rev() {
                        self.check_client_epoch(profile, api)?;
                        owner.check(self, profile)?;
                        change.rollback(
                            token
                                .parse()
                                .map_err(|_| invalid("Invalid journal token"))?,
                        )?;
                    }
                    self.conn
                        .execute("DELETE FROM cloud_apply WHERE stream=?", [id])?;
                }
            }
            CloudAction::Enable { group, scope } => {
                local.set_consent(api, &owner, &group, &scope, true)?;
                self.discover_cloud_bindings(profile, api, release)?;
                self.sync_initial_groups(profile, api, &local, release)?;
            }
            CloudAction::Disable { group, scope } => {
                let g = local.group(api, &owner, &group, &scope)?;
                let stream = Stream {
                    app,
                    group: &group,
                    format: &g.binding.format_id,
                };
                local.set_consent(api, &owner, &group, &scope, false)?;
                let tx = self.conn.transaction()?;
                tx.execute("DELETE FROM cloud_bindings WHERE profile=? AND generation=? AND server=? AND user=? AND group_id=?",params![profile.0,local.generation,owner.server.to_string(),user,group])?;
                if let Some(id) = super::state::stream_id(&tx, &owner, &stream)? {
                    tx.execute("DELETE FROM cloud_jobs WHERE stream=?", [id])?;
                }
                tx.commit()?;
            }
            CloudAction::Retry { group, scope } => {
                let g = local.group(api, &owner, &group, &scope)?;
                if !g.enabled {
                    return Err(invalid("Review the current scope before retrying"));
                }
                let stream = Stream {
                    app,
                    group: &group,
                    format: &g.binding.format_id,
                };
                if let Some(id) = super::state::stream_id(&self.conn, &owner, &stream)? {
                    self.conn
                        .execute("UPDATE cloud_jobs SET blocked=NULL WHERE stream=?", [id])?;
                }
                self.resume_cloud_upload(profile, api, &owner, &stream)?;
            }
            CloudAction::Import { group, scope } => {
                local.import_existing(self, profile, api, &owner, &group, &scope)?;
                let g = local.group(api, &owner, &group, &scope)?;
                self.resume_cloud_upload(
                    profile,
                    api,
                    &owner,
                    &Stream {
                        app,
                        group: &group,
                        format: &g.binding.format_id,
                    },
                )?;
            }
            CloudAction::Pull { group, scope } => {
                local.pull_head(self, profile, api, &owner, &group, &scope)?
            }
            CloudAction::Decide {
                group,
                scope,
                head,
                source,
                decision,
                key,
            } => {
                let g = local.group(api, &owner, &group, &scope)?;
                if !g.enabled {
                    return Err(invalid("Renew consent before restoring data"));
                }
                let stream = Stream {
                    app,
                    group: &group,
                    format: &g.binding.format_id,
                };
                let store = api.user_data(owner.server, owner.user)?;
                let lease = self.manifest_lifecycle_lock()?;
                local.idle(self)?;
                let roots = local.roots(self, profile, &owner, &g)?;
                local.owns(self, profile, &owner, &g, &roots)?;
                if let Some(id) = super::state::stream_id(&self.conn, &owner, &stream)? {
                    let request:Option<(String,Option<String>,Option<String>,bool)>=self.conn.query_row(
                        "SELECT j.request,j.alternative,g.generation,EXISTS(SELECT 1 FROM cloud_followup f WHERE f.stream=j.stream)
                         FROM cloud_jobs j LEFT JOIN cloud_job_generations g USING(stream) WHERE j.stream=?",
                        [id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).optional()?;
                    if let Some((request, alternative, generation, followup)) = request {
                        let request: crate::api::user_data::Upload =
                            serde_json::from_str(&request)?;
                        if alternative.as_deref() != Some(&source)
                            || generation.as_deref() != Some(&local.generation)
                            || followup
                            || capture(&g.binding.sources, &roots)?.inventory() != request.inventory
                        {
                            return Err(invalid(
                                "Local saves changed. Review the pending snapshot before resolving.",
                            ));
                        }
                    }
                }
                let key = if let Some(id) = super::state::stream_id(&self.conn, &owner, &stream)? {
                    self.conn.execute("INSERT INTO cloud_decision_requests VALUES(?,?,?,?,?,?,?)
                      ON CONFLICT(stream) DO UPDATE SET generation=excluded.generation,scope=excluded.scope,
                      head=excluded.head,source=excluded.source,action=excluded.action,key=excluded.key
                      WHERE (generation,scope,head,source,action)!=(excluded.generation,excluded.scope,excluded.head,excluded.source,excluded.action)",
                      params![id,local.generation,scope,head,source,decision,key])?;
                    self.conn.query_row(
                        "SELECT key FROM cloud_decision_requests WHERE stream=?",
                        [id],
                        |r| r.get(0),
                    )?
                } else {
                    key
                };
                let response = store.decide(
                    &stream,
                    key.parse().map_err(|_| invalid("Invalid decision ID"))?,
                    &head,
                    &source,
                    &decision,
                )?;
                let selected = response["revisionId"]
                    .as_str()
                    .ok_or_else(|| invalid("Decision returned no revision"))?;
                if store.head(&stream)?["head"]["id"] != selected {
                    return Err(invalid(
                        "The cloud saves have changed. Compare the current versions again.",
                    ));
                }
                let selected_inventory: Vec<crate::api::user_data::Entry> = serde_json::from_value(
                    store.revision(&stream, selected)?["inventory"].clone(),
                )?;
                // A locally staged alternative is durable on the Server after conflict.
                // Its inventory describes the last known local state for safe apply.
                let tx = self.conn.transaction()?;
                if let Some(id) = super::state::stream_id(&tx, &owner, &stream)? {
                    let prior: Option<String> = tx
                        .query_row(
                            "SELECT request FROM cloud_jobs WHERE stream=? AND alternative=?",
                            params![id, source],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if let Some(request) = prior {
                        let req: crate::api::user_data::Upload = serde_json::from_str(&request)?;
                        // Explicitly choosing the head retires alternative-only keys. They
                        // remain recoverable in the reviewed source revision. Bind this
                        // local decision to the exact returned head, never to a later head.
                        let removals: Vec<_> = req
                            .inventory
                            .iter()
                            .filter(|e| !selected_inventory.iter().any(|kept| e.name == kept.name))
                            .map(|e| &e.name)
                            .collect();
                        tx.execute(
                            "INSERT OR REPLACE INTO cloud_decision_deletions VALUES(?,?,?)",
                            params![id, selected, serde_json::to_string(&removals)?],
                        )?;
                        tx.execute(
                            "UPDATE cloud_streams SET base=?,inventory=? WHERE id=?",
                            params![source, serde_json::to_string(&req.inventory)?, id],
                        )?;
                        tx.execute("DELETE FROM cloud_jobs WHERE stream=?", [id])?;
                    }
                }
                tx.commit()?;
                drop(lease);
                local.pull_revision(
                    self,
                    profile,
                    api,
                    &owner,
                    (&group, &scope),
                    Some(selected),
                )?;
                let _lease = self.manifest_lifecycle_lock()?;
                local.idle(self)?;
                if store.head(&stream)?["head"]["id"] != selected
                    || capture(&g.binding.sources, &roots)?.inventory() != selected_inventory
                {
                    return Err(invalid(
                        "Saves changed during resolution. Review the current versions.",
                    ));
                }
                if let Some(id) = super::state::stream_id(&self.conn, &owner, &stream)? {
                    self.conn.execute(
                        "DELETE FROM cloud_decision_requests WHERE stream=? AND key=?",
                        params![id, key],
                    )?;
                }
                self.conn.execute("UPDATE cloud_bindings SET last_status='Synced' WHERE profile=? AND generation=? AND server=? AND user=? AND group_id=? AND digest=?",params![profile.0,local.generation,owner.server.to_string(),user,group,scope])?;
            }
        }
        let mut plans = local.declaration(api, &owner)?;
        plans["interrupted"]=json!(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM cloud_apply a JOIN cloud_streams s ON a.stream=s.id WHERE a.generation=? AND s.server=? AND s.user=? AND s.app=?)",params![local.generation,owner.server.to_string(),user,app],|r|r.get::<_,bool>(0))?);
        let available =
            plans["administrativelyEnabled"] != false && plans["personalAppEnabled"] != false;
        let groups = plans["groups"]
            .as_array_mut()
            .ok_or_else(|| invalid("Invalid declaration response"))?;
        let store = api.user_data(owner.server, owner.user)?;
        for plan in groups {
            let g: Group = serde_json::from_value(plan.clone())?;
            let stream = Stream {
                app,
                group: &g.group_id,
                format: &g.binding.format_id,
            };
            if available {
                plan["head"] = store.head(&stream)?["head"].clone();
                plan["history"] = store.history(&stream)?["items"].clone();
            } else {
                plan["head"] = Value::Null;
                plan["history"] = json!([]);
            }
            let status:Option<String>=self.conn.query_row("SELECT last_status FROM cloud_bindings WHERE profile=? AND generation=? AND server=? AND user=? AND group_id=? AND digest=?",params![profile.0,local.generation,owner.server.to_string(),user,g.group_id,g.scope_digest],|r|r.get(0)).optional()?;
            plan["localStatus"] = json!(match g.policy_state.as_deref() {
                Some("reviewRequired") => "Review required".to_owned(),
                Some("unsupported") => "Unsupported".to_owned(),
                Some("disabledByUser" | "disabledByAdministrator" | "disabledByDefault") =>
                    "Disabled".to_owned(),
                _ if !g.enabled => "Disabled".to_owned(),
                _ if status.as_deref() == Some("Enabled") => "Registered".to_owned(),
                _ if status.is_some() => status.unwrap(),
                _ => match local.roots(self, profile, &owner, &g) {
                    Ok(roots) => {
                        let mut review = false;
                        for src in &g.binding.sources {
                            let path = roots[&src.root].join(&src.path);
                            let path = path
                                .to_str()
                                .ok_or_else(|| invalid("Unsupported source path"))?
                                .replace(std::path::MAIN_SEPARATOR, "/")
                                .to_ascii_lowercase();
                            review |= local
                                .claim_requires_review(&self.conn, profile, &owner, &path, false)?;
                        }
                        if review {
                            "Review required"
                        } else {
                            "Awaiting enrollment"
                        }
                        .to_owned()
                    }
                    Err(error) => format!("Error · {error}"),
                },
            });
            if let Some(id) = super::state::stream_id(&self.conn, &owner, &stream)? {
                let pending: Option<Option<String>> = self
                    .conn
                    .query_row(
                        "SELECT alternative FROM cloud_jobs WHERE stream=?",
                        [id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if g.enabled && pending.as_ref().is_some_and(Option::is_some) {
                    plan["localStatus"] = json!("Conflict");
                }
                plan["pending"] = json!(matches!(pending, Some(None)));
                plan["alternative"] = json!(pending.flatten());
                if available
                    && let (Some(source), Some(head)) =
                        (plan["alternative"].as_str(), plan["head"]["id"].as_str())
                {
                    let entries=|revision:&str| -> Result<Vec<crate::api::user_data::Entry>,LibraryError>{
                        Ok(serde_json::from_value(store.revision(&stream,revision)?["inventory"].clone())?)
                    };
                    let local_entries = entries(source)?;
                    let remote_entries = entries(head)?;
                    let keys = local_entries
                        .iter()
                        .chain(&remote_entries)
                        .filter(|e| !local_entries.contains(e) || !remote_entries.contains(e))
                        .map(|e| e.name.key.as_str())
                        .collect::<std::collections::BTreeSet<_>>();
                    let writer = &plan["head"]["deviceId"];
                    let origin = plan["history"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|r| r["id"] == source);
                    let same_device = writer
                        .as_str()
                        .zip(origin.and_then(|r| r["deviceId"].as_str()))
                        .map(|(a, b)| a == b);
                    plan["cloudSource"] = json!(same_device.map(|same| if same {
                        "This device"
                    } else {
                        "Another device"
                    }));
                    plan["differences"] = json!(keys);
                }
            }
        }
        owner.check(self, profile)?;
        self.check_client_epoch(profile, api)?;
        Ok(plans)
    }
}
