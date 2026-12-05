//! The local queue owns immutable snapshot bytes separately from artifact CAS.
//! The stream key is independent of profile URL, device, installation and runtime.
use super::snapshot::Snapshot;
use crate::{
    ServerProfileId,
    api::{
        ApiClient,
        user_data::{Entry, Environment, Publication, Stream, Upload},
    },
    library::{Library, LibraryError},
};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;
pub(crate) const MIGRATE_V10: &str = r#"
BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS cloud_streams (
 id INTEGER PRIMARY KEY, server TEXT NOT NULL, user TEXT NOT NULL, app TEXT NOT NULL,
 group_id TEXT NOT NULL, format TEXT NOT NULL, base TEXT, inventory TEXT NOT NULL DEFAULT '[]',
 UNIQUE(server,user,app,group_id,format)
);
CREATE TABLE IF NOT EXISTS cloud_jobs (
 stream INTEGER PRIMARY KEY REFERENCES cloud_streams(id), request_key TEXT UNIQUE NOT NULL,
 request TEXT NOT NULL, attempted INTEGER NOT NULL DEFAULT 0, blocked TEXT, alternative TEXT
);
CREATE TABLE IF NOT EXISTS cloud_job_entries (
 stream INTEGER NOT NULL REFERENCES cloud_jobs(stream) ON DELETE CASCADE,
 ordinal INTEGER NOT NULL, bytes BLOB NOT NULL, PRIMARY KEY(stream,ordinal)
);
CREATE TABLE IF NOT EXISTS cloud_followup (
 stream INTEGER PRIMARY KEY REFERENCES cloud_jobs(stream) ON DELETE CASCADE, request TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS cloud_followup_entries (
 stream INTEGER NOT NULL REFERENCES cloud_followup(stream) ON DELETE CASCADE,
 ordinal INTEGER NOT NULL, bytes BLOB NOT NULL, PRIMARY KEY(stream,ordinal)
);
CREATE TABLE IF NOT EXISTS cloud_local_owners (
 path TEXT PRIMARY KEY, profile TEXT NOT NULL, server TEXT NOT NULL,user TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS cloud_bindings (
 profile TEXT NOT NULL, generation TEXT NOT NULL,server TEXT NOT NULL,user TEXT NOT NULL,
 group_id TEXT NOT NULL, digest TEXT NOT NULL,plan TEXT NOT NULL,last_status TEXT NOT NULL,
 PRIMARY KEY(profile,generation,server,user,group_id)
);
CREATE TABLE IF NOT EXISTS cloud_apply (
 stream INTEGER PRIMARY KEY REFERENCES cloud_streams(id), generation TEXT NOT NULL, scope TEXT NOT NULL,
 revision TEXT NOT NULL,inventory TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS cloud_changes (
 stream INTEGER NOT NULL REFERENCES cloud_apply(stream) ON DELETE CASCADE, ordinal INTEGER NOT NULL,
 token TEXT NOT NULL, root TEXT NOT NULL, relative TEXT NOT NULL, preimage BLOB, replacement BLOB,
 PRIMARY KEY(stream,ordinal)
);
PRAGMA user_version=10;
COMMIT;
"#;
fn invalid(msg: &str) -> LibraryError {
    LibraryError::Invalid(msg.into())
}
#[derive(Debug, Clone)]
pub struct Owner {
    pub server: Uuid,
    pub user: Uuid,
}
impl Owner {
    pub fn current(lib: &Library, profile: &ServerProfileId) -> Result<Self, LibraryError> {
        let (server, user) = lib
            .personal_owner(profile)?
            .ok_or_else(|| invalid("Cloud Saves require a verified device account"))?;
        Ok(Self {
            server: server
                .parse()
                .map_err(|_| invalid("Invalid Server identity"))?,
            user: user
                .parse()
                .map_err(|_| invalid("Invalid account identity"))?,
        })
    }
    pub(super) fn check(
        &self,
        lib: &Library,
        profile: &ServerProfileId,
    ) -> Result<(), LibraryError> {
        let current = Self::current(lib, profile)?;
        if current.server != self.server || current.user != self.user {
            return Err(invalid("Cloud job belongs to a different account"));
        }
        Ok(())
    }
}
pub(super) fn stream_id(
    conn: &rusqlite::Connection,
    owner: &Owner,
    stream: &Stream<'_>,
) -> Result<Option<i64>, LibraryError> {
    Ok(conn.query_row("SELECT id FROM cloud_streams WHERE server=? AND user=? AND app=? AND group_id=? AND format=?",
        params![owner.server.to_string(),owner.user.to_string(),stream.app,stream.group,stream.format],|r|r.get(0)).optional()?)
}

impl Library {
    /// Durably record already approved data. The caller establishes consent, local
    /// root ownership and file stability before passing a snapshot to the queue.
    pub(crate) fn stage_cloud_snapshot(
        &mut self,
        profile: &ServerProfileId,
        owner: &Owner,
        stream: &Stream<'_>,
        env: &Environment,
        scope: &str,
        snapshot: &Snapshot,
    ) -> Result<bool, LibraryError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let matches:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM catalog_identity WHERE profile_id=? AND server_id=? AND principal=?)",params![profile.0,owner.server.to_string(),owner.user.to_string()],|r|r.get(0))?;
        if !matches {
            return Err(invalid("Cloud owner changed before capture"));
        }
        tx.execute("INSERT INTO cloud_streams(server,user,app,group_id,format) VALUES (?,?,?,?,?) ON CONFLICT DO NOTHING",params![owner.server.to_string(),owner.user.to_string(),stream.app,stream.group,stream.format])?;
        let id =
            stream_id(&tx, owner, stream)?.ok_or_else(|| invalid("Missing local cloud stream"))?;
        let generation:Option<String>=tx.query_row("SELECT i.active_generation FROM release_installations i JOIN cloud_bindings b ON b.generation=i.active_generation WHERE i.profile_id=? AND i.release_id=? AND i.app_id=? AND b.server=? AND b.user=? AND b.group_id=? AND b.digest=?",params![profile.0,env.release_id,stream.app,owner.server.to_string(),owner.user.to_string(),stream.group,scope],|r|r.get(0)).optional()?;
        let stale:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM cloud_jobs j LEFT JOIN cloud_job_generations g USING(stream) WHERE j.stream=? AND g.generation IS NOT ?)",params![id,generation],|r|r.get(0))?;
        if stale {
            return Err(invalid(
                "Review pending snapshot from another installation generation",
            ));
        }
        let (base, inv): (Option<String>, String) = tx.query_row(
            "SELECT base,inventory FROM cloud_streams WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let before: Vec<Entry> = serde_json::from_str(&inv)?;
        let inventory = snapshot.inventory();
        // A vanished directory can look identical to deleting every slot while
        // an unrelated profile source still has files. Preserve queued bytes too.
        let sources: std::collections::HashSet<_> =
            inventory.iter().map(|entry| &entry.name.source).collect();
        let require_sources = |previous: &[Entry]| {
            if previous
                .iter()
                .any(|entry| !sources.contains(&entry.name.source))
            {
                return Err(invalid(
                    "Review required: a previously populated cloud save source is empty",
                ));
            }
            Ok(())
        };
        require_sources(&before)?;
        let pending: Option<(String, bool)> = tx
            .query_row(
                "SELECT request,attempted FROM cloud_jobs WHERE stream=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let mut deferred = false;
        if let Some((pending, attempted)) = pending {
            let staged: Upload = serde_json::from_str(&pending)?;
            require_sources(&staged.inventory)?;
            let followup: Option<String> = tx
                .query_row(
                    "SELECT request FROM cloud_followup WHERE stream=?",
                    [id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(request) = followup {
                require_sources(&serde_json::from_str::<Upload>(&request)?.inventory)?;
            }
            if staged.scope_digest != scope {
                return Err(invalid(
                    "Review the pending snapshot from the previous scope",
                ));
            }
            tx.execute("DELETE FROM cloud_followup WHERE stream=?", [id])?;
            if staged.inventory == inventory {
                tx.commit()?;
                return Ok(false);
            }
            if attempted {
                deferred = true;
            } else {
                tx.execute("DELETE FROM cloud_jobs WHERE stream=?", [id])?;
            }
        }
        if !deferred && before == inventory {
            tx.commit()?;
            return Ok(false);
        }
        let request = Upload {
            env: env.clone(),
            scope_digest: scope.into(),
            base_revision: base,
            deleted: snapshot.deleted_from(&before),
            inventory,
        };
        let serialized = serde_json::to_string(&request)?;
        let insert = if deferred {
            tx.execute(
                "INSERT INTO cloud_followup(stream,request) VALUES(?,?)",
                params![id, serialized],
            )?;
            "INSERT INTO cloud_followup_entries(stream,ordinal,bytes) VALUES(?,?,?)"
        } else {
            tx.execute(
                "INSERT INTO cloud_jobs(stream,request_key,request) VALUES(?,?,?)",
                params![id, Uuid::new_v4().to_string(), serialized],
            )?;
            if let Some(generation) = generation {
                tx.execute(
                    "INSERT INTO cloud_job_generations VALUES(?,?)",
                    params![id, generation],
                )?;
            }
            "INSERT INTO cloud_job_entries(stream,ordinal,bytes) VALUES(?,?,?)"
        };
        for (ordinal, entry) in request.inventory.iter().enumerate() {
            tx.execute(
                insert,
                params![
                    id,
                    ordinal,
                    snapshot
                        .content(&entry.name)
                        .ok_or_else(|| invalid("Missing captured bytes"))?
                ],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn resume_cloud_upload(
        &mut self,
        profile: &ServerProfileId,
        api: &ApiClient,
        owner: &Owner,
        stream: &Stream<'_>,
    ) -> Result<Option<Publication>, LibraryError> {
        self.check_client_epoch(profile, api)?;
        owner.check(self, profile)?;
        let store = api.user_data(owner.server, owner.user)?;
        let Some(id) = stream_id(&self.conn, owner, stream)? else {
            return Ok(None);
        };
        let job: Option<(String, String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT request_key, request, alternative FROM cloud_jobs WHERE stream=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((key, request, conflict)) = job else {
            return Ok(None);
        };
        if conflict.is_some() {
            return Err(invalid("Review the preserved cloud conflict"));
        }
        let request: Upload = serde_json::from_str(&request)?;
        #[cfg(any(target_os = "linux", windows))]
        self.verify_cloud_job(profile, api, owner, stream, &request, id)?;
        let verify = || {
            self.check_client_epoch(profile, api)?;
            owner.check(self, profile)
        };
        verify()?;
        let started = self.conn.execute(
            "UPDATE cloud_jobs SET attempted=1 WHERE stream=? AND request_key=?",
            params![id, key],
        )?;
        if started != 1 {
            return Err(invalid("Snapshot changed before upload"));
        }
        let blocked: Option<String> = self.conn.query_row(
            "SELECT blocked FROM cloud_jobs WHERE stream=? AND request_key=?",
            params![id, key],
            |r| r.get(0),
        )?;
        if let Some(reason) = blocked {
            return Err(invalid(&reason));
        }
        let mut handle_received = false;
        let transfer = (|| -> Result<Publication, LibraryError> {
            let prepared = store.prepare(
                stream,
                key.parse()
                    .map_err(|_| invalid("Invalid stored request key"))?,
                &request,
            )?;
            handle_received = true;
            for i in prepared.missing {
                verify()?;
                let bytes:Vec<u8>=self.conn.query_row("SELECT bytes FROM cloud_job_entries JOIN cloud_jobs USING(stream) WHERE stream=? AND ordinal=? AND request_key=?",params![id,i,key],|r|r.get(0))?;
                store.send_entry(
                    stream,
                    &prepared.upload_id,
                    i,
                    &request.inventory[i],
                    &bytes,
                )?;
            }
            verify()?;
            Ok(store.commit(stream, &prepared.upload_id)?)
        })();
        let publication = match transfer {
            #[cfg(any(windows, target_os = "linux"))]
            Err(LibraryError::Api(crate::api::ApiError::Http { status: 404, .. }))
                if handle_received =>
            {
                self.verify_cloud_job(profile, api, owner, stream, &request, id)?;
                store.head(stream)?;
                store.history(stream)?;
                self.conn.execute("UPDATE cloud_jobs SET request_key=?,attempted=0 WHERE stream=? AND request_key=?",params![Uuid::new_v4().to_string(),id,key])?;
                return Err(invalid(
                    "Server invalidated the upload. Local snapshot retained for a fresh transfer.",
                ));
            }
            Err(LibraryError::Api(crate::api::ApiError::Http {
                status: 409,
                problem: Some(problem),
            })) if matches!(problem.code.as_str(), "sync_disabled" | "scope_changed") => {
                // Obtain the current declaration before showing a policy failure. Keep
                // the immutable local request separate from any subsequent consent.
                store.declaration(stream.app, &request.env)?;
                return Err(invalid(if problem.code == "sync_disabled" {
                    "Disabled"
                } else {
                    "Review required: cloud scope changed"
                }));
            }
            Err(e @ LibraryError::Api(crate::api::ApiError::Http { status: 507, .. })) => {
                self.conn.execute(
                    "UPDATE cloud_jobs SET blocked=? WHERE stream=? AND request_key=?",
                    params![
                        "Cloud storage quota exceeded. Free space before retrying.",
                        id,
                        key
                    ],
                )?;
                return Err(e);
            }
            other => other?,
        };
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let active: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM cloud_jobs WHERE stream=? AND request_key=?)",
            params![id, key],
            |r| r.get(0),
        )?;
        if active {
            match &publication {
                Publication::Conflict { revision_id, .. } => {
                    tx.execute(
                        "UPDATE cloud_jobs SET alternative=? WHERE stream=?",
                        params![revision_id, id],
                    )?;
                }
                outcome => {
                    let rev = match outcome {
                        Publication::Published { revision_id, .. } => Some(revision_id),
                        Publication::Unchanged { revision_id } => revision_id.as_ref(),
                        _ => unreachable!(),
                    };
                    tx.execute(
                        "UPDATE cloud_streams SET base=?,inventory=? WHERE id=?",
                        params![rev, serde_json::to_string(&request.inventory)?, id],
                    )?;
                    let next: Option<String> = tx
                        .query_row(
                            "SELECT request FROM cloud_followup WHERE stream=?",
                            [id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if let Some(next) = next {
                        let mut next: Upload = serde_json::from_str(&next)?;
                        next.base_revision = rev.cloned();
                        next.deleted = request
                            .inventory
                            .iter()
                            .filter(|old| {
                                !next.inventory.iter().any(|entry| entry.name == old.name)
                            })
                            .map(|entry| entry.name.clone())
                            .collect();
                        tx.execute("UPDATE cloud_jobs SET request_key=?,request=?,attempted=0 WHERE stream=?",params![Uuid::new_v4().to_string(),serde_json::to_string(&next)?,id])?;
                        tx.execute("DELETE FROM cloud_job_entries WHERE stream=?", [id])?;
                        tx.execute("INSERT INTO cloud_job_entries SELECT * FROM cloud_followup_entries WHERE stream=?",[id])?;
                        tx.execute("DELETE FROM cloud_followup WHERE stream=?", [id])?;
                    } else {
                        tx.execute("DELETE FROM cloud_jobs WHERE stream=?", [id])?;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(Some(publication))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::user_data::InventoryKey, library::LibraryPaths};
    #[test]
    fn guest_is_not_assigned_a_snapshot_and_switch_preserves_old_owners_job() {
        let temp = tempfile::tempdir().unwrap();
        let paths = LibraryPaths {
            metadata: temp.path().join("db"),
            content: temp.path().join("fs"),
        };
        let mut lib = Library::open(paths.clone()).unwrap();
        let profile = lib
            .add_profile("fixture", "http://127.0.0.1:8765", false)
            .unwrap()
            .id;
        let stream = Stream {
            app: "app",
            group: "progress",
            format: "slots",
        };
        let a = Owner {
            server: Uuid::new_v4(),
            user: Uuid::new_v4(),
        };
        let b = Owner {
            server: a.server,
            user: Uuid::new_v4(),
        };
        let mut snapshot = Snapshot::default();
        snapshot
            .insert(
                InventoryKey {
                    source: "slots".into(),
                    key: "Save0.usa".into(),
                },
                b"alice".to_vec(),
            )
            .unwrap();
        let env = Environment {
            target_platform: "linux/x86_64".into(),
            release_id: "release".into(),
            host_platform: "linux/x86_64".into(),
            runtime: "native".into(),
        };
        assert!(
            lib.stage_cloud_snapshot(&profile, &a, &stream, &env, "scope", &snapshot)
                .is_err()
        );
        lib.conn.execute("INSERT OR REPLACE INTO catalog_identity(profile_id,server_id,principal) VALUES (?,?,?)",params![profile.0,a.server.to_string(),a.user.to_string()]).unwrap();
        assert!(
            lib.stage_cloud_snapshot(&profile, &a, &stream, &env, "scope", &snapshot)
                .unwrap()
        );
        assert!(
            !lib.stage_cloud_snapshot(&profile, &a, &stream, &env, "scope", &snapshot)
                .unwrap()
        );
        let mut initial_profile = Snapshot::default();
        initial_profile
            .insert(
                InventoryKey {
                    source: "profile".into(),
                    key: "UserData1.dat".into(),
                },
                b"initial".to_vec(),
            )
            .unwrap();
        for incomplete in [Snapshot::default(), initial_profile] {
            assert!(
                lib.stage_cloud_snapshot(&profile, &a, &stream, &env, "scope", &incomplete)
                    .is_err()
            );
        }
        drop(lib);
        let mut lib = Library::open(paths).unwrap();
        lib.conn
            .execute(
                "UPDATE catalog_identity SET principal=? WHERE profile_id=?",
                params![b.user.to_string(), profile.0],
            )
            .unwrap();
        assert!(a.check(&lib, &profile).is_err());
        assert!(stream_id(&lib.conn, &b, &stream).unwrap().is_none());
        assert!(
            lib.stage_cloud_snapshot(&profile, &a, &stream, &env, "scope", &snapshot)
                .is_err()
        );
        let id = stream_id(&lib.conn, &a, &stream).unwrap().unwrap();
        assert_eq!(
            lib.conn
                .query_row(
                    "SELECT bytes FROM cloud_job_entries WHERE stream=?",
                    [id],
                    |r| r.get::<_, Vec<u8>>(0)
                )
                .unwrap(),
            b"alice"
        );
    }
}
