//! Reviewed install requests reference immutable local plans. Source transfers and
//! generation recovery stay in the existing download and installation journals.
use crate::{
    ServerProfileId,
    library::{Library, LibraryError},
};
#[cfg(any(target_os = "linux", windows))]
use crate::{
    api::ApiClient,
    prerequisite::{PrerequisiteExecutor, PrerequisiteOutcome, PrerequisiteRequest},
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{fs::File, path::PathBuf};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS install_requests (
 id INTEGER PRIMARY KEY AUTOINCREMENT, profile_id TEXT NOT NULL REFERENCES profiles(id),
 server_id TEXT NOT NULL, principal TEXT NOT NULL, release_id TEXT NOT NULL,
 plan_id TEXT NOT NULL REFERENCES installation_plans(id), review TEXT NOT NULL,
 rank INTEGER NOT NULL, state TEXT NOT NULL, error TEXT
 );
CREATE UNIQUE INDEX IF NOT EXISTS install_request_active ON install_requests(profile_id,server_id,principal,release_id)
 WHERE state NOT IN ('Completed','Cancelled');
CREATE TABLE IF NOT EXISTS install_request_work(
 request INTEGER PRIMARY KEY REFERENCES install_requests(id) ON DELETE CASCADE,
 generation TEXT, source TEXT, control TEXT
 );
CREATE VIEW IF NOT EXISTS queue_priorities AS SELECT queue_rank AS priority FROM download_jobs UNION ALL SELECT -rank FROM install_requests;
CREATE VIEW IF NOT EXISTS eligible_queue AS
 SELECT j.id AS id,0 AS installation,0 AS interrupted,j.queue_rank AS priority FROM download_jobs j JOIN profiles p ON p.id=j.profile_id
 LEFT JOIN catalog_identity i ON i.profile_id=j.profile_id LEFT JOIN download_owners o ON o.job_id=j.id
 WHERE j.state='Queued' AND p.archived=0 AND (i.profile_id IS NULL OR (i.server_id=o.server_id AND i.principal=COALESCE(o.user_id,'guest')))
 AND NOT EXISTS(SELECT 1 FROM install_request_work w JOIN install_requests r ON r.id=w.request WHERE w.source=j.id AND r.state NOT IN ('Completed','Cancelled'))
 UNION ALL SELECT CAST(r.id AS TEXT),1,r.state='Installing',-r.rank FROM install_requests r JOIN profiles p ON p.id=r.profile_id
 JOIN catalog_identity i USING(profile_id,server_id,principal) WHERE p.archived=0 AND r.state IN ('Queued','Installing');";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallReview {
    pub prepare_only: bool,
    pub plan: String,
    pub fingerprint: String,
    pub release: String,
    pub selected: Vec<String>,
    pub generation: Option<String>,
    pub retry: bool,
    pub runtime: Option<PathBuf>,
    pub remember_release: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InstallRequest {
    pub id: i64,
    pub profile: ServerProfileId,
    pub review: InstallReview,
    pub state: String,
    pub source: Option<String>,
    pub error: Option<String>,
}
pub struct InstallClaim {
    pub request: InstallRequest,
    _slot: File,
}

const VISIBLE: &str = "SELECT r.id,r.profile_id,r.review,r.state,r.error,(SELECT source FROM install_request_work WHERE request=r.id) FROM install_requests r JOIN catalog_identity i USING(profile_id,server_id,principal) JOIN profiles p ON p.id=r.profile_id";
impl Library {
    pub(crate) fn transfer_queue_guard(&self) -> Result<Option<File>, LibraryError> {
        if self.running_install.is_some() {
            return Ok(None);
        }
        self.try_queue_slot(".app-depot-install-queue.lock")?
            .map(Some)
            .ok_or_else(|| {
                LibraryError::Invalid("another application download holds the library slot".into())
            })
    }
    pub fn enqueue_install(
        &mut self,
        profile: &ServerProfileId,
        review: &InstallReview,
    ) -> Result<i64, LibraryError> {
        self.require_catalog_entry(profile, "releases", &review.release)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let id=tx.query_row("INSERT INTO install_requests(profile_id,server_id,principal,release_id,plan_id,review,rank,state)
        SELECT i.profile_id,i.server_id,i.principal,?2,?3,?4,(SELECT 1-COALESCE(MIN(priority),0) FROM queue_priorities),'Queued'
        FROM catalog_identity i JOIN installation_plans s USING(profile_id) JOIN profiles p ON p.id=i.profile_id
        WHERE i.profile_id=?1 AND i.principal IS NOT NULL AND i.server_id IS NOT NULL AND p.archived=0 AND s.id=?3 AND s.fingerprint=?5 AND json_extract(s.plan_json,'$.releaseId')=?2
        ON CONFLICT DO NOTHING RETURNING id",params![profile.0,review.release,review.plan,serde_json::to_string(review)?,review.fingerprint],|r|r.get(0)).optional()?;
        let id=match id {
            Some(id)=>id,
            None=>tx.query_row("SELECT id FROM install_requests JOIN catalog_identity USING(profile_id,server_id,principal) WHERE profile_id=? AND release_id=? AND plan_id=? AND state NOT IN ('Completed','Cancelled')",params![profile.0,review.release,review.plan],|r|r.get(0)).optional()?.ok_or_else(||LibraryError::Invalid("The account or reviewed installation changed".into()))?,
        };
        tx.execute(
            "INSERT OR IGNORE INTO install_request_work(request) VALUES(?)",
            [id],
        )?;
        tx.commit()?;
        Ok(id)
    }
    pub fn install_completed(
        &self,
        profile: &ServerProfileId,
        id: i64,
    ) -> Result<bool, LibraryError> {
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM install_requests JOIN catalog_identity USING(profile_id,server_id,principal) WHERE profile_id=? AND id=? AND state='Completed')",params![profile.0,id],|r|r.get(0))?)
    }
    pub fn install_requests(
        &self,
        profile: &ServerProfileId,
    ) -> Result<Vec<InstallRequest>, LibraryError> {
        let mut s = self.conn.prepare(&format!(
            "{VISIBLE} WHERE r.profile_id=? AND r.state NOT IN ('Completed','Cancelled') ORDER BY CASE r.state WHEN 'Installing' THEN 0 WHEN 'Queued' THEN 1 ELSE 2 END,r.rank,r.id"
        ))?;
        let rows = s.query_map([&profile.0], request_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
    pub fn pending_queue_work(&self) -> Result<bool, LibraryError> {
        Ok(self
            .conn
            .query_row("SELECT EXISTS(SELECT 1 FROM eligible_queue)", [], |r| {
                r.get(0)
            })?)
    }
    pub fn claim_install(&mut self) -> Result<Option<InstallClaim>, LibraryError> {
        if !self.pending_queue_work()? {
            return Ok(None);
        }
        let Some(slot) = self.try_queue_slot(".app-depot-install-queue.lock")? else {
            return Ok(None);
        };
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Holding the slot proves any previous executor has stopped.
        tx.execute("UPDATE install_requests SET state='Cancelled' WHERE state='Installing' AND id IN (SELECT request FROM install_request_work WHERE control='Cancel')",[])?;
        tx.execute("UPDATE install_requests SET state='Paused' WHERE state='Installing' AND id IN (SELECT request FROM install_request_work WHERE control='Pause')",[])?;
        let request = tx
            .query_row(
                &format!(
                    "{VISIBLE} WHERE r.id=(SELECT CASE WHEN installation=1 THEN id END FROM eligible_queue ORDER BY interrupted DESC,priority DESC,id LIMIT 1)"
                ),
                [],
                request_row,
            )
            .optional()?;
        if let Some(r) = &request {
            tx.execute(
                "UPDATE install_requests SET state='Installing' WHERE id=?",
                [r.id],
            )?;
        }
        tx.commit()?;
        Ok(request.map(|request| InstallClaim {
            request,
            _slot: slot,
        }))
    }
    pub fn authorize_install(
        &self,
        claim: &InstallClaim,
        api: &crate::api::ApiClient,
    ) -> Result<(), LibraryError> {
        let r = &claim.request;
        let p = self.profile(&r.profile)?;
        if p.archived
            || p.origin != api.origin()
            || (p.account_id.is_some() != api.has_bearer())
            || !self
                .install_requests(&r.profile)?
                .iter()
                .any(|j| j.id == r.id)
        {
            return Err(LibraryError::Invalid("Installation account changed".into()));
        }
        api.check_server(
            p.server_id()?
                .ok_or_else(|| LibraryError::Invalid("Unverified server".into()))?,
        )?;
        self.require_authenticated_owner(&r.profile, api)?;
        api.release(&r.review.release)?;
        self.check_client_epoch(&r.profile, api)
    }
    /// Execute one approved plan through the normal generation and prerequisite journals.
    #[cfg(any(target_os = "linux", windows))]
    pub fn execute_install(
        &mut self,
        claim: &InstallClaim,
        api: &ApiClient,
        check: &mut dyn FnMut() -> bool,
        progress: &mut dyn FnMut(&str),
    ) -> Result<(), String> {
        self.running_install = Some(claim.request.id);
        let result = self.run_claim(claim, api, check, progress);
        self.running_install = None;
        result
    }
    #[cfg(any(target_os = "linux", windows))]
    fn run_claim(
        &mut self,
        claim: &InstallClaim,
        api: &ApiClient,
        check: &mut dyn FnMut() -> bool,
        progress: &mut dyn FnMut(&str),
    ) -> Result<(), String> {
        let profile = &claim.request.profile;
        let review = &claim.request.review;
        self.authorize_install(claim, api)
            .map_err(|e| e.to_string())?;
        let saved = self
            .prerequisite_requirements(profile, &review.plan)
            .map_err(|e| e.to_string())?;
        let finished:bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM install_request_work w JOIN installation_generations g ON g.id=w.generation WHERE w.request=? AND g.state='Ready' AND g.plan_id=?)",params![claim.request.id,review.plan],|r|r.get(0)).map_err(|e|e.to_string())?;
        if finished {
            return Ok(());
        }
        if saved.fingerprint != review.fingerprint {
            return Err("Saved plan changed".into());
        }
        if !check() {
            return Err("Installation interrupted".into());
        }
        #[cfg(target_os = "linux")]
        let mut executor = if saved.plan["platform"] == "windows/x86_64" && !review.prepare_only {
            let path = review
                .runtime
                .as_ref()
                .ok_or("Select a compatibility runtime")?;
            Some(Box::new(
                self.bind_application_runtime(profile, &review.plan, path)
                    .map_err(|e| e.to_string())?,
            ) as Box<dyn PrerequisiteExecutor>)
        } else {
            None
        };
        #[cfg(not(target_os = "linux"))]
        let mut executor = cfg!(windows).then(|| {
            Box::new(crate::prerequisite::NativeExecutor) as Box<dyn PrerequisiteExecutor>
        });
        if review.remember_release {
            self.prefer_install_plan(profile, &review.plan)
                .map_err(|e| e.to_string())?;
        }
        if review.prepare_only {
            self.install_saved_plan_with_progress(profile, &review.plan, Some(api), progress)
                .map_err(|e| e.to_string())?;
        } else {
            struct Checked<'a> {
                inner: &'a mut dyn PrerequisiteExecutor,
                check: &'a mut dyn FnMut() -> bool,
            }
            impl PrerequisiteExecutor for Checked<'_> {
                fn execute(&mut self, r: &PrerequisiteRequest<'_>) -> PrerequisiteOutcome {
                    if (self.check)() {
                        self.inner.execute(r)
                    } else {
                        PrerequisiteOutcome::Cancelled
                    }
                }
            }
            let mut checked = executor.as_mut().map(|e| Checked {
                inner: e.as_mut(),
                check,
            });
            run_standard(
                self,
                profile,
                &review.release,
                &review.plan,
                &review.fingerprint,
                &review.selected,
                review.generation.as_deref(),
                review.retry,
                Some(api),
                checked.as_mut().map(|e| e as &mut dyn PrerequisiteExecutor),
                progress,
            )?;
            if let Some(error) = self
                .release_installation(profile, &review.release)
                .map_err(|e| e.to_string())?
                .and_then(|i| {
                    i.generations
                        .into_iter()
                        .rev()
                        .find(|g| g.plan_id == review.plan)
                })
                .and_then(|g| g.last_error)
            {
                return Err(error);
            }
        }
        Ok(())
    }
    pub fn finish_install(
        &self,
        claim: InstallClaim,
        error: Option<&str>,
    ) -> Result<(), LibraryError> {
        let control: Option<String> = self
            .conn
            .query_row(
                "SELECT control FROM install_request_work WHERE request=?",
                [claim.request.id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        if control.as_deref() == Some("Pause") && error.is_some() {
            self.conn.execute(
                "UPDATE install_requests SET state='Paused',error=NULL WHERE id=?",
                [claim.request.id],
            )?;
            return Ok(());
        }
        let error = error.filter(|_| control.as_deref() != Some("Cancel"));
        if let Some(error) = error {
            self.conn.execute(
                "UPDATE install_requests SET state='Failed',error=? WHERE id=?",
                params![error, claim.request.id],
            )?;
        } else {
            self.conn.execute(
                "UPDATE install_requests SET state=? WHERE id=?",
                params![
                    if control.as_deref() == Some("Cancel") {
                        "Cancelled"
                    } else {
                        "Completed"
                    },
                    claim.request.id
                ],
            )?;
        }
        Ok(())
    }
    pub fn change_install_request(
        &mut self,
        profile: &ServerProfileId,
        id: i64,
        action: &str,
    ) -> Result<(), LibraryError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let state:Option<String>=tx.query_row("SELECT state FROM install_requests JOIN catalog_identity USING(profile_id,server_id,principal) WHERE id=? AND profile_id=?",params![id,profile.0],|r|r.get(0)).optional()?;
        if state.as_deref() == Some("Installing") && matches!(action, "Pause" | "Cancel") {
            let stopped=tx.execute("UPDATE download_jobs SET state=?1,auto_resume=0 WHERE id=(SELECT source FROM install_request_work WHERE request=?2) AND state IN ('Queued','FetchingInventory','Downloading','Paused')",params![if action=="Pause"{"Paused"}else{"Cancelled"},id])?;
            if stopped == 0 {
                return Err(LibraryError::Invalid("Finishing the current installation step; try again once the next download begins".into()));
            }
            tx.execute(
                "UPDATE install_request_work SET control=? WHERE request=?",
                params![action, id],
            )?;
            tx.commit()?;
            return Ok(());
        }
        let update = match action {
            "Pause" => "UPDATE install_requests SET state='Paused' WHERE state='Queued'",
            "Retry" => {
                "UPDATE install_requests SET state='Queued',error=NULL, review=json_set(review,'$.retry',json('true')) WHERE state='Failed'"
            }
            "Resume" => {
                "UPDATE install_requests SET state='Queued',error=NULL WHERE state='Paused'"
            }
            "Move to front" => {
                "UPDATE install_requests SET rank=(SELECT -1-COALESCE(MAX(priority),0) FROM queue_priorities) WHERE state='Queued'"
            }
            "Cancel" => {
                "UPDATE install_requests SET state='Cancelled' WHERE state IN ('Queued','Paused','Failed')"
            }
            _ => return Err(LibraryError::Invalid("Unknown queue action".into())),
        };
        if tx.execute(&format!("{update} AND id=? AND profile_id=? AND EXISTS(SELECT 1 FROM catalog_identity i WHERE i.profile_id=install_requests.profile_id AND i.server_id=install_requests.server_id AND i.principal=install_requests.principal)"),params![id,profile.0])?!=1{
            return Err(LibraryError::Invalid("Installation state changed".into()));
        }
        if matches!(action, "Resume" | "Retry") {
            tx.execute(
                "UPDATE install_request_work SET control=NULL WHERE request=?",
                [id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}
fn request_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<InstallRequest> {
    let text: String = row.get(2)?;
    let review = serde_json::from_str(&text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(InstallRequest {
        id: row.get(0)?,
        profile: ServerProfileId(row.get(1)?),
        review,
        state: row.get(3)?,
        source: row.get(5)?,
        error: row.get(4)?,
    })
}

#[cfg(any(target_os = "linux", windows))]
struct UnavailableExecutor;
#[cfg(any(target_os = "linux", windows))]
impl PrerequisiteExecutor for UnavailableExecutor {
    fn execute(&mut self, _: &PrerequisiteRequest<'_>) -> PrerequisiteOutcome {
        PrerequisiteOutcome::Failed("Native prerequisite execution is unavailable".into())
    }
}
#[cfg(any(target_os = "linux", windows))]
#[expect(
    clippy::too_many_arguments,
    reason = "bind the exact reviewed plan and consent"
)]
pub fn run_standard(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::LibraryPaths;
    use serde_json::json;

    #[test]
    fn fifo_survives_restart_and_other_clients_cannot_claim_or_change_foreign_work() {
        let temp = tempfile::tempdir().unwrap();
        let paths = LibraryPaths {
            metadata: temp.path().join("lib"),
            content: temp.path().join("data"),
        };
        let mut lib = Library::open(paths.clone()).unwrap();
        let profile = lib
            .add_profile("Fixture", "https://example.invalid", false)
            .unwrap()
            .id;
        lib.conn
            .execute(
                "INSERT OR REPLACE INTO catalog_identity VALUES(?,'server','alice',1)",
                [&profile.0],
            )
            .unwrap();
        let mut ids = vec![];
        for release in ["one", "two", "three"] {
            let plan = json!({"releaseId":release});
            lib.conn
                .execute(
                    "INSERT INTO installation_plans VALUES(?,?,?,'fp')",
                    params![release, profile.0, plan.to_string()],
                )
                .unwrap();
            lib.conn.execute("INSERT INTO account_catalog(profile_id,server_id,principal,kind,id,parent,position,metadata_json,last_seen) VALUES(?,'server','alice','releases',?,'',0,'{}',0)",params![profile.0,release]).unwrap();
            let review = InstallReview {
                plan: release.into(),
                release: release.into(),
                fingerprint: "fp".into(),
                generation: None,
                selected: vec!["component".into()],
                runtime: Some("pinned-runtime".into()),
                retry: false,
                prepare_only: false,
                remember_release: true,
            };
            let id = lib.enqueue_install(&profile, &review).unwrap();
            assert_eq!(lib.enqueue_install(&profile, &review).unwrap(), id);
            ids.push(id);
        }
        let first = lib.claim_install().unwrap().unwrap();
        assert_eq!(first.request.id, ids[0]);
        let mut second = Library::open(paths.clone()).unwrap();
        assert!(second.claim_install().unwrap().is_none());
        second
            .change_install_request(&profile, ids[2], "Move to front")
            .unwrap();
        drop(first);
        drop(lib);
        let first = second.claim_install().unwrap().unwrap();
        assert_eq!(first.request.id, ids[0]);
        assert_eq!(first.request.review.selected, ["component"]);
        second
            .finish_install(first, Some("test network unavailable"))
            .unwrap();
        let third = second.claim_install().unwrap().unwrap();
        assert_eq!(third.request.id, ids[2]);
        second.finish_install(third, None).unwrap();
        second
            .change_install_request(&profile, ids[1], "Pause")
            .unwrap();
        assert!(second.claim_install().unwrap().is_none());
        second
            .change_install_request(&profile, ids[0], "Retry")
            .unwrap();
        second
            .conn
            .execute(
                "UPDATE catalog_identity SET principal='bob' WHERE profile_id=?",
                [&profile.0],
            )
            .unwrap();
        assert!(second.install_requests(&profile).unwrap().is_empty());
        assert!(second.claim_install().unwrap().is_none());
        assert!(
            second
                .change_install_request(&profile, ids[0], "Cancel")
                .is_err()
        );
        second
            .conn
            .execute(
                "UPDATE catalog_identity SET principal='alice' WHERE profile_id=?",
                [&profile.0],
            )
            .unwrap();
        second
            .change_install_request(&profile, ids[0], "Cancel")
            .unwrap();
        second
            .change_install_request(&profile, ids[1], "Resume")
            .unwrap();
        assert_eq!(second.claim_install().unwrap().unwrap().request.id, ids[1]);
    }
}
