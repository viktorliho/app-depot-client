//! Local reset preparation. Callers must release their ordinary Library handles first.
use crate::{
    library::{LibraryError, LibraryPaths, access_lock, read_marker},
    secrets::{SecretError, SecretStore},
};
use rusqlite::{Connection, OpenFlags};
use std::collections::HashSet;
use std::{fs, path::Path};

fn invalid(reason: &str) -> LibraryError {
    LibraryError::Invalid(reason.into())
}

/// An exclusive session over an existing pair of marked roots. Opening a session
/// never initializes a missing library or attaches a new content volume.
struct ResetSession {
    connection: Connection,
    _lock: fs::File,
}

fn existing_root(root: &Path) -> Result<(), LibraryError> {
    if !root.is_absolute()
        || root.parent().is_none()
        || root
            .as_os_str()
            .to_string_lossy()
            .split(['/', '\\'])
            .any(|p| matches!(p, "." | ".."))
    {
        return Err(invalid("reset requires an existing absolute library root"));
    }
    for part in root.ancestors() {
        let metadata = fs::symlink_metadata(part)?;
        if !metadata.is_dir() || crate::library::is_redirect(&metadata) {
            return Err(invalid("unsafe reset library path"));
        }
    }
    Ok(())
}

pub const CONFIRMATION: &str = "Close running games before continuing. Reset permanently removes local App Depot installations, downloads, managed dependencies and prefixes, connected servers, accounts and client settings. Game files outside managed storage may remain. Server data and remote cloud saves will not be deleted.";

const CONTENT: &[&str] = &[
    "apps",
    "objects",
    "artifacts",
    "staging",
    "userdata",
    "prefixes",
    "artwork",
];
const SETTINGS: &[&str] = &[
    "desktop-preferences.json",
    "decky-windows-runtime.json",
    "decky",
];

fn remove_child(library: &Path, root: &Path, name: &str) -> Result<(), LibraryError> {
    debug_assert!(root.starts_with(library));
    let path = root.join(name);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    #[cfg(target_os = "linux")]
    return crate::managed::delete_owned(library, root, name);
    #[cfg(windows)]
    {
        crate::windows_fs::remove_reset_child(root, name)?;
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    Err(invalid("reset unavailable on this platform"))
}

// A custom root can already contain user files. Only recognized entries of
// App Depot namespaces are candidates; the containing directories survive.
fn clear_namespace(
    root: &Path,
    namespace: &str,
    known: &HashSet<String>,
) -> Result<(), LibraryError> {
    let parent = root.join(namespace);
    let entries = match fs::symlink_metadata(&parent) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
        Ok(m) if crate::library::is_redirect(&m) || !m.is_dir() => {
            return Err(invalid("unsafe reset storage namespace"));
        }
        Ok(_) => fs::read_dir(&parent)?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let owned = match namespace {
            "objects" if name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit()) => {
                let shard = entry.path();
                existing_root(&shard)?;
                for object in fs::read_dir(&shard)? {
                    let object = object?.file_name();
                    if let Some(hash) = object.to_str()
                        && hash.len() == 64
                        && hash.starts_with(name)
                        && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        remove_child(root, &shard, hash)?;
                    }
                }
                false
            }
            "staging" => {
                known.contains(name)
                    || [
                        "runtime-quarantine-",
                        "source-quarantine-",
                        "source-repair-",
                        "manifest-",
                        "prerequisite-",
                        ".app-depot-removal-",
                    ]
                    .iter()
                    .any(|prefix| {
                        name.strip_prefix(prefix)
                            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
                    })
            }
            "decky" => name
                .strip_suffix(".json")
                .and_then(|name| name.get(..36))
                .is_some_and(|profile| known.contains(profile)),
            _ => uuid::Uuid::parse_str(name).is_ok() && known.contains(name),
        };
        if owned {
            remove_child(root, &parent, name)?;
        }
    }
    Ok(())
}

/// Reset one configured library without constructing an API client or running job recovery.
pub fn reset(paths: &LibraryPaths, secrets: &mut impl SecretStore) -> Result<(), LibraryError> {
    let session = ResetSession::acquire(paths)?;
    let exe = std::env::current_exe()?.canonicalize()?;
    let image = std::env::var_os("APPIMAGE").and_then(|p| fs::canonicalize(p).ok());
    for (root, names) in [(&paths.content, CONTENT), (&paths.metadata, SETTINGS)] {
        for name in names {
            let target = root.join(name);
            if [&paths.metadata, &paths.content, &exe]
                .into_iter()
                .chain(image.iter())
                .any(|p| p.starts_with(&target))
            {
                return Err(invalid(
                    "managed cleanup would overlap another root or the running application",
                ));
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let mut q=session.connection.prepare("SELECT process_id,process_start FROM installation_generations WHERE process_id IS NOT NULL UNION SELECT process_id,process_start FROM installations WHERE process_id IS NOT NULL")?;
        for row in q.query_map([], |r| {
            Ok((r.get::<_, u32>(0)?, r.get::<_, Option<String>>(1)?))
        })? {
            let (pid, start) = row?;
            if let Some(actual) = crate::managed::process_start(pid)?
                && start.as_ref().is_none_or(|s| s == &actual)
            {
                return Err(invalid("close the running managed game before resetting"));
            }
        }
    }
    #[cfg(windows)]
    if !crate::windows_process::active_processes(&session.connection)?.is_empty() {
        return Err(invalid("close the running managed game before resetting"));
    }
    let known = session
        .connection
        .prepare(
            "SELECT id FROM profiles UNION SELECT id FROM installations
         UNION SELECT id FROM installation_generations UNION SELECT id FROM download_jobs
         UNION SELECT id FROM release_installations",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;
    session.remove_local_credentials(secrets)?;
    // If file removal fails, no old profile may run a sync against partly removed storage.
    session.connection.execute(
        "UPDATE profiles SET credential_ref=NULL,auth_mode='anonymous',archived=1",
        [],
    )?;
    // Keep the exclusive access lock through removal of SQLite and its sidecars.
    drop(session.connection);
    for name in CONTENT {
        clear_namespace(&paths.content, name, &known)?;
    }
    for name in SETTINGS {
        if *name == "decky" {
            clear_namespace(&paths.metadata, name, &known)?;
        } else {
            let path = paths.metadata.join(name);
            if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                return Err(invalid("expected settings file, found a directory"));
            }
            remove_child(&paths.metadata, &paths.metadata, name)?;
        }
    }
    for name in [
        "library.sqlite-wal",
        "library.sqlite-shm",
        "library.sqlite-journal",
        "library.sqlite",
    ] {
        let file = paths.metadata.join(name);
        if fs::symlink_metadata(&file).is_ok_and(|m| m.is_dir()) {
            return Err(invalid("unexpected directory at SQLite file path"));
        }
        remove_child(&paths.metadata, &paths.metadata, name)?;
    }
    drop(session._lock);
    drop(crate::library::Library::open(paths.clone())?);
    Ok(())
}

impl ResetSession {
    fn acquire(paths: &LibraryPaths) -> Result<Self, LibraryError> {
        existing_root(&paths.metadata)?;
        existing_root(&paths.content)?;
        let lock = access_lock(&paths.metadata, true)?;
        let id = read_marker(&paths.metadata)?
            .ok_or_else(|| invalid("missing metadata library identity"))?;
        if read_marker(&paths.content)?.as_deref() != Some(id.as_str()) {
            return Err(invalid("reset content library identity mismatch"));
        }
        let database = paths.metadata.join("library.sqlite");
        let metadata = fs::symlink_metadata(&database)?;
        if !metadata.is_file() || crate::library::is_redirect(&metadata) {
            return Err(invalid("unsafe reset database"));
        }
        let connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let db_id: String = connection.query_row(
            "SELECT value FROM library_meta WHERE key='library_id'",
            [],
            |row| row.get(0),
        )?;
        if db_id != id {
            return Err(invalid("reset database and directory identities differ"));
        }
        if connection.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))? != 10 {
            return Err(invalid("unsupported reset database schema"));
        }
        Ok(Self {
            connection,
            _lock: lock,
        })
    }

    /// Keep the credential references in SQLite until the reset finishes. A retry
    /// after a keyring failure can safely revisit secrets that no longer exist.
    fn remove_local_credentials(&self, secrets: &mut impl SecretStore) -> Result<(), LibraryError> {
        let mut query = self.connection.prepare(
            "SELECT credential_ref FROM profiles WHERE credential_ref IS NOT NULL
             UNION SELECT credential_ref FROM catalog_view_bindings ORDER BY 1",
        )?;
        for reference in query.query_map([], |row| row.get::<_, String>(0))? {
            match secrets.delete(&reference?) {
                Ok(()) | Err(SecretError::Missing) => {}
                Err(error) => {
                    return Err(invalid(&format!(
                        "cannot remove a local credential: {error}"
                    )));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{library::Library, secrets::MemorySecrets};

    #[test]
    fn populated_offline_library_resets_without_following_external_data() {
        let temp = tempfile::tempdir().unwrap();
        let paths = LibraryPaths {
            metadata: temp.path().join("db"),
            content: temp.path().join("store"),
        };
        let mut library = Library::open(paths.clone()).unwrap();
        let profile = library
            .add_profile("Offline", "https://example.invalid", false)
            .unwrap()
            .id;
        let id = uuid::Uuid::new_v4().to_string();
        let generation = uuid::Uuid::new_v4().to_string();
        library
            .conn
            .execute(
                "INSERT INTO release_installations VALUES(?1,?2,'app','release',?3)",
                rusqlite::params![id, profile.0, generation],
            )
            .unwrap();
        library
            .conn
            .execute(
                "INSERT INTO installation_plans VALUES('plan',?,'{}','digest')",
                [&profile.0],
            )
            .unwrap();
        library.conn.execute("INSERT INTO installation_generations(id,installation_id,plan_id,state) VALUES(?1,?2,'plan','Ready')",rusqlite::params![generation,id]).unwrap();
        let mut secrets = MemorySecrets::default();
        let token = secrets.put("synthetic").unwrap();
        library.set_credential_ref(&profile, Some(&token)).unwrap();
        library.conn.execute("INSERT INTO cloud_streams(server,user,app,group_id,format) VALUES('s','u','a','progress','data')",[]).unwrap();
        library
            .conn
            .execute(
                "INSERT INTO cloud_jobs(stream,request_key,request) VALUES(1,'pending','{}')",
                [],
            )
            .unwrap();
        drop(library);
        let app = paths.content.join("apps").join(&generation);
        let prefix = paths.content.join("prefixes").join(&profile.0);
        let artifact = paths.content.join("artifacts").join(&profile.0);
        for dir in [&app, &prefix, &artifact] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("data"), b"managed").unwrap();
        }
        let other = paths.content.join("apps").join("unrelated");
        fs::write(&other, b"keep").unwrap();
        let binary = temp.path().join("app-depot");
        fs::write(&binary, b"keep").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&binary, prefix.join("redirect")).unwrap();
        let shard = paths.content.join("objects/ab");
        fs::create_dir_all(&shard).unwrap();
        let object = shard.join("ab".repeat(32));
        fs::write(&object, b"download").unwrap();
        #[cfg(windows)]
        {
            let mut mode = fs::metadata(&object).unwrap().permissions();
            mode.set_readonly(true);
            fs::set_permissions(&object, mode).unwrap();
        }
        let prefs = paths.metadata.join("desktop-preferences.json");
        fs::write(&prefs, b"{}").unwrap();
        reset(&paths, &mut secrets).unwrap();
        reset(&paths, &mut secrets).unwrap();
        assert_eq!(secrets.get(&token), Err(SecretError::Missing));
        for p in [app, prefix, artifact, object, prefs] {
            assert!(!p.exists(), "{}", p.display());
        }
        assert_eq!(fs::read(other).unwrap(), b"keep");
        assert_eq!(fs::read(binary).unwrap(), b"keep");
        let library = Library::open(paths).unwrap();
        assert!(library.profiles(true).unwrap().is_empty());
        for table in [
            "installation_generations",
            "cloud_jobs",
            "cloud_streams",
            "download_jobs",
        ] {
            assert_eq!(
                library
                    .conn
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                        .get::<_, u64>(0))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn mismatched_library_and_database_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let first = LibraryPaths {
            metadata: dir.path().join("meta1"),
            content: dir.path().join("store1"),
        };
        let second = LibraryPaths {
            metadata: dir.path().join("meta2"),
            content: dir.path().join("store2"),
        };
        drop(Library::open(first.clone()).unwrap());
        drop(Library::open(second.clone()).unwrap());
        assert!(
            ResetSession::acquire(&LibraryPaths {
                metadata: first.metadata.clone(),
                content: second.content.clone()
            })
            .is_err()
        );
        fs::copy(
            second.metadata.join("library.sqlite"),
            first.metadata.join("library.sqlite"),
        )
        .unwrap();
        assert!(ResetSession::acquire(&first).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_redirected_content_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let paths = LibraryPaths {
            metadata: dir.path().join("meta"),
            content: dir.path().join("sub").join("store"),
        };
        drop(Library::open(paths.clone()).unwrap());
        std::os::unix::fs::symlink(dir.path().join("sub"), dir.path().join("redirect")).unwrap();
        assert!(
            ResetSession::acquire(&LibraryPaths {
                metadata: paths.metadata,
                content: dir.path().join("redirect").join("store")
            })
            .is_err()
        );
    }

    #[test]
    fn credential_cleanup_requires_exclusive_access_and_can_be_retried_offline() {
        let dir = tempfile::tempdir().unwrap();
        let paths = LibraryPaths {
            metadata: dir.path().join("db"),
            content: dir.path().join("objects"),
        };
        let mut lib = Library::open(paths.clone()).unwrap();
        let profile = lib
            .add_profile("Offline", "https://example.invalid", false)
            .unwrap();
        let mut secrets = MemorySecrets::default();
        let stored = secrets.put("local-test").unwrap();
        let unrelated = secrets.put("unrelated-test").unwrap();
        lib.set_credential_ref(&profile.id, Some(&stored)).unwrap();
        assert!(ResetSession::acquire(&paths).is_err());
        drop(lib);
        let session = ResetSession::acquire(&paths).unwrap();
        assert!(Library::open(paths.clone()).is_err());
        session.remove_local_credentials(&mut secrets).unwrap();
        session.remove_local_credentials(&mut secrets).unwrap();
        assert_eq!(secrets.get(&stored), Err(SecretError::Missing));
        assert!(secrets.get(&unrelated).is_ok());
        drop(session);
        let missing = dir.path().join("offline-volume");
        assert!(
            ResetSession::acquire(&LibraryPaths {
                metadata: paths.metadata,
                content: missing.clone()
            })
            .is_err()
        );
        assert!(!missing.exists());
    }
}
