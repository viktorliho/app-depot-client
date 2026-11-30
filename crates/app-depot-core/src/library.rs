//! Local profile and catalog metadata. No Server paths or Bearer secrets are stored here.

use crate::{ServerProfileId, api::ApiClient, models::*};
use directories::BaseDirs;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::HashSet,
    fmt, fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const SCHEMA_VERSION: i64 = 10;
const MARKER: &str = ".app-depot-library-id";

#[derive(Debug)]
pub enum LibraryError {
    LocalSaveEdits,
    SaveConflict { user: String, app: String },
    Invalid(String),
    Io(std::io::Error),
    Sql(rusqlite::Error),
    Json(serde_json::Error),
    Api(crate::api::ApiError),
}

impl fmt::Display for LibraryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SaveConflict { .. } => f.write_str("Choose local or cloud saves before playing"),
            Self::LocalSaveEdits => {
                f.write_str("Local edits must be preserved before applying the cloud head")
            }
            Self::Invalid(message) => write!(f, "local library: {message}"),
            Self::Io(error) => write!(f, "local library I/O: {error}"),
            Self::Sql(error) => write!(f, "local library SQLite: {error}"),
            Self::Json(error) => write!(f, "local library JSON: {error}"),
            Self::Api(error) => write!(f, "{error}"),
        }
    }
}
impl std::error::Error for LibraryError {}
impl From<std::io::Error> for LibraryError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}
impl From<rusqlite::Error> for LibraryError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sql(value)
    }
}
impl From<serde_json::Error> for LibraryError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}
impl From<crate::api::ApiError> for LibraryError {
    fn from(value: crate::api::ApiError) -> Self {
        Self::Api(value)
    }
}

#[derive(Clone, Debug)]
pub struct LibraryPaths {
    pub metadata: PathBuf,
    pub content: PathBuf,
}

impl LibraryPaths {
    pub fn default_for_user() -> Result<Self, LibraryError> {
        let dirs = BaseDirs::new()
            .ok_or_else(|| LibraryError::Invalid("user data directory unavailable".into()))?;
        #[cfg(target_os = "linux")]
        let base = {
            let legacy = dirs.data_dir().join("app-depot-client");
            let current = dirs.home_dir().join(".appdepot");
            let legacy_id = read_marker(&legacy)?;
            let current_id = read_marker(&current)?;
            match (current_id, legacy_id) {
                (Some(current_id), Some(legacy_id)) if current_id != legacy_id => {
                    return Err(invalid(
                        "two distinct default-location libraries exist; select one explicitly",
                    ));
                }
                (Some(_), _) => current,
                (None, Some(_)) => legacy,
                (None, None) => current,
            }
        };
        #[cfg(windows)]
        let base = dirs.data_local_dir().join("app-depot-client");
        #[cfg(not(any(target_os = "linux", windows)))]
        let base = dirs.data_dir().join("app-depot-client");
        Ok(Self {
            metadata: base.clone(),
            content: base,
        })
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    #[serde(skip)]
    pub(crate) epoch: Option<i64>,
    pub account_id: Option<String>,
    pub account_name: Option<String>,
    pinned_server: Option<String>,
    pub id: ServerProfileId,
    pub name: String,
    pub origin: String,
    pub auth_mode: String,
    pub credential_ref: Option<String>,
    pub last_connection: Option<i64>,
    pub last_sync: Option<i64>,
    pub capabilities: Option<Capabilities>,
    pub connection_status: String,
    pub compatibility_issues: Vec<String>,
    pub archived: bool,
}

impl Profile {
    /// Older snapshots may predate Server identity discovery.
    pub fn server_id(&self) -> Result<Option<Uuid>, crate::api::ApiError> {
        if let Some(server) = &self.pinned_server {
            return Uuid::parse_str(server).map(Some).map_err(|_| {
                crate::api::ApiError::Protocol("invalid pinned Server identity".into())
            });
        }
        self.capabilities
            .as_ref()
            .and_then(|c| c.unknown.get("serverId"))
            .map(|value| {
                value
                    .as_str()
                    .and_then(|v| Uuid::parse_str(v).ok())
                    .ok_or_else(|| {
                        crate::api::ApiError::Protocol("invalid saved Server identity".into())
                    })
            })
            .transpose()
    }

    pub fn connect(
        &self,
        token: Option<String>,
        allow_http: bool,
    ) -> Result<ApiClient, crate::api::ApiError> {
        if token.is_some() && self.credential_ref.is_some() && self.server_id()?.is_none() {
            return Err(crate::api::ApiError::Config(
                "Confirm this legacy profile's Server identity before using its saved credential"
                    .into(),
            ));
        }
        let mut client = ApiClient::new(&self.origin, token, allow_http)?;
        client.profile_epoch = Some((self.id.clone(), self.epoch));
        if let Some(expected) = self.server_id()? {
            client.check_server(expected)?;
        }
        Ok(client)
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cached<T> {
    pub profile_id: ServerProfileId,
    pub value: T,
    pub last_seen: i64,
    pub last_sync: Option<i64>,
    pub stale: bool,
    pub source: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalIssue {
    pub profile_id: ServerProfileId,
    pub association_id: Option<String>,
    pub artifact_id: String,
    pub kind: String,
    pub reason: String,
}

pub struct Library {
    pub(crate) conn: Connection,
    pub paths: LibraryPaths,
    pub id: String,
    pub(crate) running_install: Option<i64>,
    pub(crate) transfer_observer: Option<crate::transfer::SessionObserver>,
    _access_lock: fs::File,
}

pub(crate) fn now() -> Result<i64, LibraryError> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| LibraryError::Invalid("system time before Unix epoch".into()))?
        .as_millis() as i64)
}

fn invalid(message: &str) -> LibraryError {
    LibraryError::Invalid(message.into())
}

pub(crate) fn ensure_directory(path: &Path) -> Result<(), LibraryError> {
    let path_text = path.as_os_str().to_string_lossy();
    if !path.is_absolute()
        || path_text
            .split(['/', '\\'])
            .any(|segment| matches!(segment, "." | ".."))
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
        || path.parent().is_none()
    {
        return Err(invalid(
            "library roots must be absolute, non-root paths without . or ..",
        ));
    }
    #[cfg(windows)]
    {
        crate::windows_fs::ensure_directory(path).map_err(Into::into)
    }

    #[cfg(not(windows))]
    {
        let mut current = PathBuf::new();
        for component in path.components() {
            current.push(component.as_os_str());
            if matches!(component, Component::Prefix(_)) {
                continue;
            }
            match fs::symlink_metadata(&current) {
                Ok(metadata) if is_redirect(&metadata) => {
                    return Err(invalid("symlink or reparse point in library path"));
                }
                Ok(metadata) if !metadata.is_dir() => {
                    return Err(invalid("non-directory in library path"));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&current)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(&current, fs::Permissions::from_mode(0o700))?;
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

fn is_redirect(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

#[cfg(windows)]
fn open_lock_without_following_reparse_point(options: &mut fs::OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
}

fn ensure_private_root(path: &Path) -> Result<(), LibraryError> {
    ensure_directory(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
            return Err(invalid(
                "library root must not be accessible by group or others",
            ));
        }
    }
    Ok(())
}

pub(crate) fn access_lock(root: &Path, exclusive: bool) -> Result<fs::File, LibraryError> {
    use fs2::FileExt;
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    open_lock_without_following_reparse_point(&mut options);
    let file = options.open(root.join(".app-depot-access.lock"))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_redirect(&metadata) {
        return Err(invalid("unsafe library access lock"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(invalid("library access lock must be private"));
        }
    }
    let locked = if exclusive {
        FileExt::try_lock_exclusive(&file)
    } else {
        FileExt::try_lock_shared(&file)
    };
    locked.map_err(|_| invalid("library is in use by another operation"))?;
    Ok(file)
}

fn schema_open_lock(root: &Path) -> Result<fs::File, LibraryError> {
    use fs2::FileExt;
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    open_lock_without_following_reparse_point(&mut options);
    let file = options.open(root.join(".app-depot-schema.lock"))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_redirect(&metadata) {
        return Err(invalid("unsafe schema lock"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(invalid("schema lock must be private"));
        }
    }
    FileExt::lock_exclusive(&file)?;
    Ok(file)
}

pub(crate) fn read_marker(path: &Path) -> Result<Option<String>, LibraryError> {
    let marker = path.join(MARKER);
    #[cfg(windows)]
    let file = crate::windows_fs::regular_file(&marker, false);
    #[cfg(not(windows))]
    let file = match fs::symlink_metadata(&marker) {
        Ok(metadata) => {
            if !metadata.is_file() || is_redirect(&metadata) {
                return Err(invalid("unsafe library identity marker"));
            }
            if metadata.len() > 64 {
                return Err(invalid("invalid library identity marker"));
            }
            Ok(fs::File::open(marker)?)
        }
        Err(error) => Err(error),
    };
    let file = match file {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut value = String::new();
    file.take(65).read_to_string(&mut value)?;
    if value.len() > 64 || Uuid::parse_str(value.trim()).is_err() {
        return Err(invalid("invalid library identity marker"));
    }
    Ok(Some(value.trim().into()))
}

pub(crate) fn write_marker(path: &Path, id: &str) -> Result<(), LibraryError> {
    let marker = path.join(MARKER);
    #[cfg(windows)]
    let mut file = crate::windows_fs::regular_file(&marker, true)?;
    #[cfg(not(windows))]
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)?;
    file.write_all(id.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

impl Library {
    pub fn open(paths: LibraryPaths) -> Result<Self, LibraryError> {
        ensure_private_root(&paths.metadata)?;
        ensure_private_root(&paths.content)?;
        let schema_lock = schema_open_lock(&paths.metadata)?;
        let access = access_lock(&paths.metadata, false)?;
        let metadata_id = read_marker(&paths.metadata)?;
        let content_id = read_marker(&paths.content)?;
        if metadata_id.is_none() && paths.metadata.join("library.sqlite").exists() {
            return Err(invalid("existing database has no library identity marker"));
        }
        if metadata_id.is_some() && content_id.is_some() && metadata_id != content_id {
            return Err(invalid(
                "metadata and content roots belong to different libraries",
            ));
        }
        let id = metadata_id
            .or(content_id)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        if read_marker(&paths.metadata)?.is_none() {
            write_marker(&paths.metadata, &id)?;
        }
        if paths.content != paths.metadata && read_marker(&paths.content)?.is_none() {
            write_marker(&paths.content, &id)?;
        }
        for directory in [
            "objects",
            "artifacts",
            "staging",
            "artwork",
            "apps",
            "userdata",
        ] {
            ensure_directory(&paths.content.join(directory))?;
        }
        let db = paths.metadata.join("library.sqlite");
        let existing_db = match fs::symlink_metadata(&db) {
            Ok(meta) if !meta.is_file() || is_redirect(&meta) => {
                return Err(invalid("unsafe SQLite database path"));
            }
            Ok(_meta) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if _meta.permissions().mode() & 0o077 != 0 {
                        return Err(invalid(
                            "SQLite database must not be accessible by group or others",
                        ));
                    }
                }
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        let conn = Connection::open(&db)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if !existing_db {
                fs::set_permissions(&db, fs::Permissions::from_mode(0o600))?;
            }
        }
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(invalid("library schema is newer than this client"));
        }
        if version == 0 {
            let table_count: i64 = conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'", [], |row| row.get(0))?;
            if table_count != 0 {
                return Err(invalid("unrecognized existing SQLite schema"));
            }
            conn.execute_batch(SCHEMA)?;
            conn.execute_batch(MIGRATE_V2)?;
            conn.execute_batch(MIGRATE_V3)?;
            conn.execute_batch(MIGRATE_V4)?;
            conn.execute_batch(MIGRATE_V5)?;
        } else if version == 1 {
            conn.execute_batch(MIGRATE_V2)?;
            conn.execute_batch(MIGRATE_V3)?;
            conn.execute_batch(MIGRATE_V4)?;
            conn.execute_batch(MIGRATE_V5)?;
        } else if version == 2 {
            conn.execute_batch(MIGRATE_V3)?;
            conn.execute_batch(MIGRATE_V4)?;
            conn.execute_batch(MIGRATE_V5)?;
        } else if version == 3 {
            conn.execute_batch(MIGRATE_V4)?;
            conn.execute_batch(MIGRATE_V5)?;
        } else if version == 4 {
            conn.execute_batch(MIGRATE_V5)?;
        } else if version != 5
            && version != 6
            && version != 7
            && version != 8
            && version != 9
            && version != SCHEMA_VERSION
        {
            return Err(invalid("library schema migration is required"));
        }
        if version < 6 {
            conn.execute_batch(MIGRATE_V6)?;
        }
        if version < 7 {
            conn.execute_batch(MIGRATE_V7)?;
        }
        if version < 8 {
            conn.execute_batch(MIGRATE_V8)?;
        }
        if version < 9 {
            conn.execute_batch(MIGRATE_V9)?;
        }
        if version < 10 {
            conn.execute_batch(crate::user_data::state::MIGRATE_V10)?;
        }
        conn.execute_batch(crate::install_queue::SCHEMA)?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS catalog_refreshes(profile_id TEXT NOT NULL, server_id TEXT NOT NULL,principal TEXT NOT NULL,at INTEGER NOT NULL, PRIMARY KEY(profile_id,server_id,principal));
        CREATE TABLE IF NOT EXISTS catalog_view_bindings(profile_id TEXT PRIMARY KEY,epoch INTEGER NOT NULL,credential_ref TEXT NOT NULL,digest BLOB NOT NULL);")?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS cloud_fresh_generations(generation TEXT PRIMARY KEY REFERENCES installation_generations(id) ON DELETE CASCADE, profile TEXT NOT NULL,server TEXT NOT NULL,user TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS cloud_initial(generation TEXT NOT NULL,server TEXT NOT NULL,user TEXT NOT NULL,group_id TEXT NOT NULL, PRIMARY KEY(generation,server,user,group_id));
        CREATE TABLE IF NOT EXISTS cloud_job_generations(stream INTEGER PRIMARY KEY REFERENCES cloud_jobs(stream) ON DELETE CASCADE,generation TEXT NOT NULL);")?;
        conn.execute_batch("
            CREATE TABLE IF NOT EXISTS generation_install_times(
              generation TEXT PRIMARY KEY REFERENCES installation_generations(id) ON DELETE CASCADE, installed INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS generation_play_times(
              generation TEXT NOT NULL REFERENCES installation_generations(id) ON DELETE CASCADE,
              epoch INTEGER NOT NULL, played INTEGER NOT NULL, PRIMARY KEY(generation,epoch));
            CREATE TRIGGER IF NOT EXISTS record_install_time AFTER UPDATE OF state ON installation_generations
              WHEN NEW.state='Ready' AND OLD.state!='Ready' BEGIN
                INSERT OR IGNORE INTO generation_install_times VALUES(NEW.id,unixepoch());
              END;
            CREATE TRIGGER IF NOT EXISTS record_play_time AFTER UPDATE OF process_id ON installation_generations
              WHEN NEW.process_id IS NOT NULL BEGIN
                INSERT OR REPLACE INTO generation_play_times SELECT NEW.id,ci.epoch,unixepoch()
                FROM release_installations i JOIN catalog_identity ci ON ci.profile_id=i.profile_id
                WHERE i.id=NEW.installation_id;
              END;
        ")?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS cloud_decision_requests(
            stream INTEGER PRIMARY KEY REFERENCES cloud_streams(id), generation TEXT NOT NULL,
            scope TEXT NOT NULL, head TEXT NOT NULL, source TEXT NOT NULL, action TEXT NOT NULL, key TEXT NOT NULL)")?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS catalog_artwork_cache(
          profile TEXT NOT NULL REFERENCES profiles(id), epoch INTEGER NOT NULL, app TEXT NOT NULL,
          role TEXT NOT NULL, metadata TEXT NOT NULL, bytes BLOB NOT NULL CHECK(length(bytes)<=8388608),
          PRIMARY KEY(profile,epoch,app,role))")?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS cloud_decision_deletions(stream INTEGER PRIMARY KEY REFERENCES cloud_streams(id),revision TEXT NOT NULL,keys_json TEXT NOT NULL);CREATE TABLE IF NOT EXISTS cloud_rollback(stream INTEGER PRIMARY KEY REFERENCES cloud_apply(stream) ON DELETE CASCADE)")?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS release_history_order(profile_id TEXT NOT NULL, release_id TEXT NOT NULL, position INTEGER NOT NULL, PRIMARY KEY(profile_id,release_id), FOREIGN KEY(profile_id,release_id) REFERENCES releases(profile_id,id) ON DELETE CASCADE)")?;
        #[cfg(windows)]
        conn.execute_batch(crate::windows_install::REMOVAL_SCHEMA)?;
        let stored: Option<String> = conn
            .query_row(
                "SELECT value FROM library_meta WHERE key='library_id'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match stored {
            Some(stored) if stored != id => {
                return Err(invalid("SQLite library identity does not match root"));
            }
            None => {
                conn.execute(
                    "INSERT INTO library_meta(key,value) VALUES ('library_id',?1)",
                    [&id],
                )?;
            }
            _ => {}
        }
        if !existing_db {
            conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        }
        conn.execute_batch("PRAGMA synchronous=FULL;")?;
        drop(schema_lock);
        let mut library = Self {
            conn,
            paths,
            id,
            transfer_observer: None,
            running_install: None,
            _access_lock: access,
        };
        library.recover_removals()?;
        #[cfg(windows)]
        library.recover_windows_quarantines()?;
        #[cfg(windows)]
        library.recover_windows_generation_removals()?;
        Ok(library)
    }

    /// Each frontend creates its own device sessions, even when sharing a library.
    pub fn device_id(&self, frontend: &str) -> Result<Uuid, LibraryError> {
        if !matches!(frontend, "desktop" | "cli" | "decky") {
            return Err(invalid("unknown device client type"));
        }
        let key = format!("device-id/{frontend}");
        self.conn.execute(
            "INSERT INTO library_meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO NOTHING",
            params![key, Uuid::new_v4().to_string()],
        )?;
        let id: String =
            self.conn
                .query_row("SELECT value FROM library_meta WHERE key=?1", [key], |r| {
                    r.get(0)
                })?;
        Uuid::parse_str(&id).map_err(|_| invalid("invalid saved device identity"))
    }

    pub fn add_profile(
        &mut self,
        name: &str,
        url: &str,
        allow_http: bool,
    ) -> Result<Profile, LibraryError> {
        if name.trim().is_empty() {
            return Err(invalid("profile name is empty"));
        }
        let origin = ApiClient::new(url, None, allow_http)?.origin().to_owned();
        let id = Uuid::new_v4().to_string();
        self.conn.execute("INSERT INTO profiles(id,name,origin,auth_mode,connection_status,compatibility_json) VALUES (?1,?2,?3,'anonymous','never','[]')", params![id, name, origin])?;
        self.profile(&ServerProfileId(id))
    }

    pub fn profile(&self, id: &ServerProfileId) -> Result<Profile, LibraryError> {
        let raw = self.conn.query_row("SELECT name,origin,auth_mode,credential_ref,last_connection,last_sync,capabilities_json,connection_status,compatibility_json,archived FROM profiles WHERE id=?1", [&id.0], |row| {
            Ok((row.get::<_,String>(0)?, row.get::<_,String>(1)?, row.get::<_,String>(2)?, row.get::<_,Option<String>>(3)?, row.get::<_,Option<i64>>(4)?, row.get::<_,Option<i64>>(5)?, row.get::<_,Option<String>>(6)?, row.get::<_,String>(7)?, row.get::<_,String>(8)?, row.get::<_,bool>(9)?))
        }).optional()?.ok_or_else(|| invalid("profile not found"))?;
        Ok(Profile {
            pinned_server:self.conn.query_row("SELECT server_id FROM catalog_identity WHERE profile_id=?1",[&id.0],|r|r.get(0)).optional()?.flatten(),
            account_name:self.conn.query_row("SELECT a.name FROM account_names a JOIN catalog_identity USING(server_id,principal) WHERE profile_id=?1",[&id.0],|r|r.get(0)).optional()?,
            epoch: self.catalog_epoch(id)?,
            account_id: self.personal_owner(id)?.map(|(_, user)| user),
            id: id.clone(),
            name: raw.0,
            origin: raw.1,
            auth_mode: raw.2,
            credential_ref: raw.3,
            last_connection: raw.4,
            last_sync: raw.5,
            capabilities: raw
                .6
                .map(|value| serde_json::from_str(&value))
                .transpose()?,
            connection_status: raw.7,
            compatibility_issues: serde_json::from_str(&raw.8)?,
            archived: raw.9,
        })
    }

    pub fn release_for_association(
        &self,
        profile: &ServerProfileId,
        association: &str,
    ) -> Result<Option<String>, LibraryError> {
        Ok(self
            .conn
            .query_row(
                "SELECT release_id FROM associations WHERE profile_id=?1 AND id=?2",
                params![profile.0, association],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn display_context_for_association(
        &self,
        profile: &ServerProfileId,
        association: &str,
    ) -> Result<Option<(String, String, String)>, LibraryError> {
        let raw:Option<(String,String,String)>=self.conn.query_row("SELECT apps.metadata_json,releases.metadata_json,profiles.name FROM associations JOIN releases ON releases.profile_id=associations.profile_id AND releases.id=associations.release_id JOIN apps ON apps.profile_id=releases.profile_id AND apps.id=releases.app_id JOIN profiles ON profiles.id=associations.profile_id WHERE associations.profile_id=?1 AND associations.id=?2",params![profile.0,association],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        raw.map(|(app, release, server)| {
            let app: serde_json::Value = serde_json::from_str(&app)?;
            let release: serde_json::Value = serde_json::from_str(&release)?;
            Ok((
                app.get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Saved application")
                    .to_owned(),
                release
                    .get("version")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Release")
                    .to_owned(),
                server,
            ))
        })
        .transpose()
    }

    pub fn profiles(&self, include_archived: bool) -> Result<Vec<Profile>, LibraryError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM profiles WHERE archived=0 OR ?1 ORDER BY name,id")?;
        let ids = stmt
            .query_map([include_archived], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        ids.into_iter()
            .map(|id| self.profile(&ServerProfileId(id)))
            .collect()
    }

    pub fn rename_profile(&mut self, id: &ServerProfileId, name: &str) -> Result<(), LibraryError> {
        if name.trim().is_empty() {
            return Err(invalid("profile name is empty"));
        }
        if self.conn.execute(
            "UPDATE profiles SET name=?2 WHERE id=?1 AND archived=0",
            params![id.0, name],
        )? == 0
        {
            return Err(invalid("active profile not found"));
        }
        Ok(())
    }

    /// A changed origin always gets a new identity. The old profile and cache stay archived.
    pub fn replace_origin(
        &mut self,
        id: &ServerProfileId,
        url: &str,
        allow_http: bool,
    ) -> Result<Profile, LibraryError> {
        let old = self.profile(id)?;
        if old.archived {
            return Err(invalid("cannot edit an archived profile"));
        }
        if old.credential_ref.is_some() {
            return Err(invalid(
                "remove the old profile token before changing its URL",
            ));
        }
        let origin = ApiClient::new(url, None, allow_http)?.origin().to_owned();
        if origin == old.origin {
            return Ok(old);
        }
        let next = Uuid::new_v4().to_string();
        let tx = self.conn.transaction()?;
        tx.execute("UPDATE profiles SET archived=1 WHERE id=?1", [&id.0])?;
        tx.execute("INSERT INTO profiles(id,name,origin,auth_mode,connection_status,compatibility_json) VALUES (?1,?2,?3,'anonymous','never','[]')", params![next,old.name,origin])?;
        tx.commit()?;
        self.profile(&ServerProfileId(next))
    }

    pub fn archive_profile(&mut self, id: &ServerProfileId) -> Result<(), LibraryError> {
        if self.conn.execute(
            "UPDATE profiles SET archived=1 WHERE id=?1 AND archived=0 AND credential_ref IS NULL",
            [&id.0],
        )? == 0
        {
            return Err(invalid(
                "active profile not found or token must be removed first",
            ));
        }
        Ok(())
    }

    pub fn pin_server(&self, id: &ServerProfileId, expected: &str) -> Result<(), LibraryError> {
        let expected = Uuid::parse_str(expected).map_err(|_| invalid("invalid Server identity"))?;
        let profile = self.profile(id)?;
        if profile
            .server_id()?
            .is_some_and(|server| server != expected)
        {
            return Err(invalid(
                "Server identity changed; create a separate connection",
            ));
        }
        if self.conn.execute("INSERT INTO catalog_identity(profile_id,server_id) VALUES(?1,?2) ON CONFLICT(profile_id) DO UPDATE SET server_id=excluded.server_id WHERE catalog_identity.server_id IS NULL OR catalog_identity.server_id=excluded.server_id",params![id.0,expected.to_string()])?!=1 {
            return Err(invalid("Server identity changed during confirmation"));
        }
        Ok(())
    }

    fn lock_account(
        tx: &rusqlite::Transaction<'_>,
        id: &ServerProfileId,
    ) -> Result<(), LibraryError> {
        tx.execute(
            "DELETE FROM cloud_fresh_generations WHERE profile=?",
            [&id.0],
        )?;
        tx.execute("DELETE FROM cloud_local_owners WHERE profile=?", [&id.0])?;
        tx.execute("INSERT INTO catalog_identity(profile_id,epoch) VALUES(?1,1) ON CONFLICT(profile_id) DO UPDATE SET principal=NULL,epoch=epoch+1",[&id.0])?;
        tx.execute("UPDATE download_jobs SET state='Paused',auto_resume=0 WHERE profile_id=?1 AND state IN ('Queued','Downloading','FetchingInventory','Verifying','Paused')",[&id.0])?;
        Ok(())
    }

    pub fn catalog_refresh_time(&self, id: &ServerProfileId) -> Result<Option<i64>, LibraryError> {
        Ok(self.conn.query_row("SELECT at FROM catalog_refreshes JOIN catalog_identity USING(profile_id,server_id,principal) WHERE profile_id=?", [&id.0],|r|r.get(0)).optional()?)
    }
    /// Render an offline view only for the credential last verified in this epoch.
    /// Network operations continue to verify their own authority.
    pub fn restore_catalog_view(
        &mut self,
        p: &Profile,
        token: Option<String>,
        native: bool,
    ) -> Result<(), LibraryError> {
        use sha2::{Digest, Sha256};
        if !native || p.credential_ref.is_none() || token.is_none() {
            return self.restore_account(p, token, false);
        }
        let mut hash = Sha256::new();
        hash.update(self.id.as_bytes());
        hash.update(p.id.0.as_bytes());
        hash.update(token.as_deref().unwrap().as_bytes());
        let digest = hash.finalize().to_vec();
        let previous:Option<Vec<u8>>=self.conn.query_row("SELECT digest FROM catalog_view_bindings b JOIN catalog_identity i USING(profile_id,epoch) WHERE b.profile_id=? AND b.credential_ref=? AND i.principal=?",params![p.id.0,p.credential_ref,p.account_id],|r|r.get(0)).optional()?;
        if previous.as_ref() == Some(&digest) {
            return Ok(());
        }
        // The first visit after an upgrade retains the existing offline recovery
        // rule. Only a successful online owner check establishes a new binding.
        let verified = p
            .connect(token, p.origin.starts_with("http://"))
            .map_err(LibraryError::Api)
            .and_then(|api| self.require_authenticated_owner(&p.id, &api));
        match verified {
            Ok(()) => {
                self.conn.execute("INSERT OR REPLACE INTO catalog_view_bindings SELECT profile_id,epoch,?,? FROM catalog_identity WHERE profile_id=? AND epoch=? AND principal=?",params![p.credential_ref,digest,p.id.0,p.epoch,p.account_id])?;
                Ok(())
            }
            Err(LibraryError::Api(crate::api::ApiError::Transport(_))) if previous.is_none() => {
                Ok(())
            }
            Err(error) => {
                self.lock_matching_account(&p.id, p.epoch)?;
                Err(error)
            }
        }
    }
    /// Revalidate a restored account before exposing its personal view. Transient
    /// outages may use an already-bound native credential for offline browsing.
    pub fn restore_account(
        &mut self,
        profile: &Profile,
        token: Option<String>,
        allow_cached: bool,
    ) -> Result<(), LibraryError> {
        let Some(user) = &profile.account_id else {
            return Ok(());
        };
        let expected = profile
            .server_id()?
            .ok_or_else(|| invalid("profile has no verified Server identity"))?;
        let user = Uuid::parse_str(user).map_err(|_| invalid("invalid saved account identity"))?;
        let result = match token {
            Some(token) => ApiClient::new(
                &profile.origin,
                Some(token),
                profile.origin.starts_with("http://"),
            )?
            .verify_owner(expected, user)
            .map(|_| ()),
            None => Err(crate::api::ApiError::Authentication(None)),
        };
        match result {
            Ok(()) => Ok(()),
            Err(crate::api::ApiError::Transport(_))
                if allow_cached && profile.credential_ref.is_some() =>
            {
                Ok(())
            }
            Err(e) => {
                if !matches!(
                    e,
                    crate::api::ApiError::Transport(_)
                        | crate::api::ApiError::Http {
                            status: 429 | 500..=599,
                            ..
                        }
                ) {
                    self.lock_matching_account(&profile.id, profile.epoch)?;
                }
                Err(e.into())
            }
        }
    }

    fn lock_matching_account(
        &mut self,
        id: &ServerProfileId,
        expected: Option<i64>,
    ) -> Result<(), LibraryError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if Self::connection_epoch(&tx, id)? == expected {
            Self::lock_account(&tx, id)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn lock_profile_account(&mut self, id: &ServerProfileId) -> Result<(), LibraryError> {
        let tx = self.conn.transaction()?;
        Self::lock_account(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_credential_ref(
        &mut self,
        id: &ServerProfileId,
        reference: Option<&str>,
    ) -> Result<(), LibraryError> {
        if reference.is_some_and(|reference| {
            Uuid::parse_str(reference.strip_prefix("file:").unwrap_or(reference)).is_err()
        }) {
            return Err(invalid("credential reference must be a generated UUID"));
        }
        let mode = if reference.is_some() {
            "secure"
        } else {
            "anonymous"
        };
        let tx = self.conn.transaction()?;
        if tx.execute(
            "UPDATE profiles SET auth_mode=?2,credential_ref=?3 WHERE id=?1 AND archived=0",
            params![id.0, mode, reference],
        )? == 0
        {
            return Err(invalid("active profile not found"));
        }
        Self::lock_account(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    pub fn connection_result(
        &mut self,
        id: &ServerProfileId,
        caps: Option<&Capabilities>,
        status: &str,
    ) -> Result<(), LibraryError> {
        let current = self.profile(id)?;
        let issues = caps
            .map(Capabilities::incompatibilities)
            .unwrap_or(current.compatibility_issues);
        let timestamp = if caps.is_some() {
            Some(now()?)
        } else {
            current.last_connection
        };
        self.conn.execute("UPDATE profiles SET capabilities_json=COALESCE(?2,capabilities_json),last_connection=?3,connection_status=?4,compatibility_json=?5 WHERE id=?1", params![id.0,caps.map(serde_json::to_string).transpose()?,timestamp,status,serde_json::to_string(&issues)?])?;
        Ok(())
    }

    pub(crate) fn check_client_epoch(
        &self,
        id: &ServerProfileId,
        client: &ApiClient,
    ) -> Result<(), LibraryError> {
        Self::check_connection_epoch(&self.conn, id, client)
    }

    pub(crate) fn check_connection_epoch(
        conn: &rusqlite::Connection,
        id: &ServerProfileId,
        client: &ApiClient,
    ) -> Result<(), LibraryError> {
        if let Some((bound, epoch)) = &client.profile_epoch
            && (bound != id || *epoch != Self::connection_epoch(conn, id)?)
        {
            return Err(invalid("session changed; reopen the connection"));
        }
        Ok(())
    }

    fn catalog_epoch(&self, id: &ServerProfileId) -> Result<Option<i64>, LibraryError> {
        Self::connection_epoch(&self.conn, id)
    }

    fn connection_epoch(
        conn: &rusqlite::Connection,
        id: &ServerProfileId,
    ) -> Result<Option<i64>, LibraryError> {
        Ok(conn
            .query_row(
                "SELECT epoch FROM catalog_identity WHERE profile_id=?1",
                [&id.0],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn scoped_cache<T: DeserializeOwned>(
        &self,
        id: &ServerProfileId,
        kind: &str,
        parent: Option<&str>,
        key: Option<&str>,
    ) -> Result<Option<Vec<Cached<T>>>, LibraryError> {
        if self.catalog_epoch(id)?.is_none() {
            return Ok(None);
        }
        let mut stmt=self.conn.prepare("SELECT c.metadata_json,c.last_seen FROM account_catalog c JOIN catalog_identity i USING(profile_id,server_id,principal) WHERE profile_id=?1 AND kind=?2 AND (?3 IS NULL OR parent=?3) AND (?4 IS NULL OR id=?4) ORDER BY position,id")?;
        let mut rows = stmt.query(params![id.0, kind, parent, key])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            let seen = row.get(1)?;
            result.push(Cached {
                profile_id: id.clone(),
                value: serde_json::from_str(&row.get::<_, String>(0)?)?,
                last_seen: seen,
                last_sync: Some(seen),
                stale: false,
                source: "cache",
            });
        }
        Ok(Some(result))
    }

    pub fn catalog_allows(
        &self,
        profile: &ServerProfileId,
        kind: &str,
        id: &str,
    ) -> Result<bool, LibraryError> {
        Ok(self.conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM catalog_identity WHERE profile_id=?1) OR EXISTS(SELECT 1 FROM account_catalog JOIN catalog_identity USING(profile_id,server_id,principal) WHERE profile_id=?1 AND kind=?2 AND id=?3)",params![profile.0,kind,id],|r|r.get(0))?)
    }

    pub(crate) fn require_authenticated_owner(
        &self,
        id: &ServerProfileId,
        client: &ApiClient,
    ) -> Result<(), LibraryError> {
        self.check_client_epoch(id, client)?;
        if client.has_bearer() {
            let (server, user) = self.personal_owner(id)?.ok_or_else(|| {
                invalid("synchronize the authenticated catalog before saving account data")
            })?;
            client.verify_owner(
                Uuid::parse_str(&server).map_err(|_| invalid("invalid Server identity"))?,
                Uuid::parse_str(&user).map_err(|_| invalid("invalid account identity"))?,
            )?;
        }
        Ok(())
    }

    /// Used for privacy cleanup of an existing external binding, including before
    /// an identity can be restored after migration. Returns no catalog metadata.
    pub fn last_known_public(&self, id: &ServerProfileId, app: &str) -> Result<bool, LibraryError> {
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM apps WHERE profile_id=?1 AND id=?2 AND json_extract(metadata_json,'$.visibility')='Public' AND json_extract(metadata_json,'$.state')='Published')",params![id.0,app],|r|r.get(0))?)
    }

    pub fn require_catalog_entry(
        &self,
        profile: &ServerProfileId,
        kind: &str,
        id: &str,
    ) -> Result<(), LibraryError> {
        if self.catalog_allows(profile, kind, id)? {
            Ok(())
        } else {
            Err(invalid("item unavailable to current account"))
        }
    }

    pub fn require_generation_access(
        &self,
        profile: &ServerProfileId,
        generation: &str,
    ) -> Result<(), LibraryError> {
        let release: String = self.conn.query_row("SELECT r.release_id FROM installation_generations g JOIN release_installations r ON r.id=g.installation_id WHERE g.id=?1 AND r.profile_id=?2",params![generation,profile.0],|r|r.get(0))?;
        self.require_catalog_entry(profile, "releases", &release)
    }

    pub fn personal_owner(
        &self,
        profile: &ServerProfileId,
    ) -> Result<Option<(String, String)>, LibraryError> {
        Ok(self.conn.query_row("SELECT server_id,principal FROM catalog_identity WHERE profile_id=?1 AND principal!='guest'",[&profile.0],|r|Ok((r.get(0)?,r.get(1)?))).optional()?)
    }

    pub fn preference(
        &self,
        profile: &ServerProfileId,
        app: &str,
    ) -> Result<(bool, bool), LibraryError> {
        Ok(self.conn.query_row("SELECT favorite,hidden FROM personal_preferences JOIN catalog_identity USING(server_id,principal) WHERE profile_id=?1 AND app_id=?2",params![profile.0,app],|r|Ok((r.get(0)?,r.get(1)?))).optional()?.unwrap_or_default())
    }

    pub fn update_preference(
        &mut self,
        profile: &ServerProfileId,
        client: &ApiClient,
        owner: &str,
        app: &str,
        favorite: bool,
        hidden: bool,
    ) -> Result<(), LibraryError> {
        let (server, user) = self
            .personal_owner(profile)?
            .ok_or_else(|| invalid("sign in before editing library preferences"))?;
        if owner != user {
            return Err(invalid("account changed"));
        }
        let parse =
            |value: &str| Uuid::parse_str(value).map_err(|_| invalid("invalid library identity"));
        client.set_library_preference(
            parse(&server)?,
            parse(&user)?,
            parse(app)?,
            favorite,
            hidden,
        )?;
        self.conn.execute("INSERT INTO personal_preferences(server_id,principal,app_id,favorite,hidden) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(server_id,principal,app_id) DO UPDATE SET favorite=excluded.favorite,hidden=excluded.hidden",params![server,user,app,favorite,hidden])?;
        Ok(())
    }

    pub fn cached_apps(&self, id: &ServerProfileId) -> Result<Vec<Cached<App>>, LibraryError> {
        self.cached_rows(id, "apps", None)
    }
    pub fn cached_releases(
        &self,
        id: &ServerProfileId,
        app_id: &str,
    ) -> Result<Vec<Cached<Release>>, LibraryError> {
        self.cached_rows(id, "releases", Some(app_id))
    }
    pub fn cached_associations(
        &self,
        id: &ServerProfileId,
        release_id: &str,
    ) -> Result<Vec<Cached<Association>>, LibraryError> {
        self.cached_rows(id, "associations", Some(release_id))
    }
    pub fn save_catalog_artwork(
        &self,
        profile: &Profile,
        app: &str,
        role: &str,
        item: &Artwork,
        bytes: &[u8],
    ) -> Result<(), LibraryError> {
        if item.app_id != app || bytes.len() as u64 != item.size {
            return Err(invalid("Artwork binding changed"));
        }
        self.require_catalog_entry(&profile.id, "apps", app)?;
        self.conn.execute("INSERT OR REPLACE INTO catalog_artwork_cache SELECT profile_id,epoch,?,?,?,? FROM catalog_identity
            WHERE profile_id=? AND epoch=?",params![app,role,serde_json::to_string(item)?,bytes,profile.id.0,profile.epoch])?;
        Ok(())
    }

    pub fn cached_catalog_artwork(
        &self,
        profile: &Profile,
        app: &str,
        role: &str,
    ) -> Result<Option<(Artwork, Vec<u8>)>, LibraryError> {
        use rusqlite::OptionalExtension;
        use sha2::{Digest, Sha256};
        self.require_catalog_entry(&profile.id, "apps", app)?;
        let entry:Option<(String,Vec<u8>)>=self.conn.query_row(
            "SELECT metadata,bytes FROM catalog_artwork_cache a JOIN catalog_identity ci ON ci.profile_id=a.profile AND ci.epoch=a.epoch
             WHERE a.profile=? AND a.epoch=? AND a.app=? AND a.role=?",params![profile.id.0,profile.epoch,app,role],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        let Some((raw, bytes)) = entry else {
            return Ok(None);
        };
        let item: Artwork = serde_json::from_str(&raw)?;
        if item.app_id != app
            || bytes.len() as u64 != item.size
            || format!("{:x}", Sha256::digest(&bytes)) != item.digest
        {
            return Err(invalid("Invalid cached artwork"));
        }
        Ok(Some((item, bytes)))
    }

    pub fn cached_artifact(
        &self,
        id: &ServerProfileId,
        artifact_id: &str,
    ) -> Result<Option<Cached<Artifact>>, LibraryError> {
        if let Some(rows) = self.scoped_cache(id, "artifacts", None, Some(artifact_id))? {
            return Ok(rows.into_iter().next());
        }
        let profile = self.profile(id)?;
        let raw: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT metadata_json,last_seen FROM artifacts WHERE profile_id=?1 AND id=?2",
                params![id.0, artifact_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        raw.map(|(json, last_seen)| {
            Ok(Cached {
                profile_id: id.clone(),
                value: serde_json::from_str(&json)?,
                last_seen,
                last_sync: profile.last_sync,
                stale: profile.last_sync != Some(last_seen),
                source: "cache",
            })
        })
        .transpose()
    }
    pub fn cached_snapshot(
        &self,
        id: &ServerProfileId,
        release_id: &str,
    ) -> Result<Option<Cached<DeclarationSnapshot>>, LibraryError> {
        if let Some(rows) = self.scoped_cache(id, "snapshots", None, Some(release_id))? {
            return Ok(rows.into_iter().next());
        }
        let profile = self.profile(id)?;
        let raw: Option<(String,i64)> = self.conn.query_row("SELECT snapshot_json,last_seen FROM snapshots WHERE profile_id=?1 AND release_id=?2", params![id.0,release_id], |row| Ok((row.get(0)?,row.get(1)?))).optional()?;
        raw.map(|(json, last_seen)| {
            Ok(Cached {
                profile_id: id.clone(),
                value: serde_json::from_str(&json)?,
                last_seen,
                last_sync: profile.last_sync,
                stale: profile.last_sync != Some(last_seen),
                source: "cache",
            })
        })
        .transpose()
    }

    fn cached_rows<T: DeserializeOwned>(
        &self,
        id: &ServerProfileId,
        table: &str,
        parent: Option<&str>,
    ) -> Result<Vec<Cached<T>>, LibraryError> {
        if let Some(rows) = self.scoped_cache(id, table, parent, None)? {
            return Ok(rows);
        }
        let profile = self.profile(id)?;
        let (sql, parent) = match (table, parent) {
            ("apps", _) => (
                "SELECT metadata_json,last_seen FROM apps WHERE profile_id=?1 ORDER BY id",
                "",
            ),
            ("releases", Some(parent)) => (
                "SELECT metadata_json,last_seen FROM releases r WHERE profile_id=?1 AND app_id=?2 ORDER BY (SELECT position FROM release_history_order h WHERE h.profile_id=r.profile_id AND h.release_id=r.id) ASC NULLS LAST,id",
                parent,
            ),
            ("associations", Some(parent)) => (
                "SELECT metadata_json,last_seen FROM associations WHERE profile_id=?1 AND release_id=?2 ORDER BY id",
                parent,
            ),
            _ => return Err(invalid("invalid cache query")),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let parse = |row: &rusqlite::Row<'_>| -> rusqlite::Result<(String, i64)> {
            Ok((row.get(0)?, row.get(1)?))
        };
        let rows = if table == "apps" {
            stmt.query_map([&id.0], parse)?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            stmt.query_map(params![id.0, parent], parse)?
                .collect::<Result<Vec<_>, _>>()?
        };
        rows.into_iter()
            .map(|(json, last_seen)| {
                Ok(Cached {
                    profile_id: id.clone(),
                    value: serde_json::from_str(&json)?,
                    last_seen,
                    last_sync: profile.last_sync,
                    stale: profile.last_sync != Some(last_seen),
                    source: "cache",
                })
            })
            .collect()
    }

    pub fn sync(
        &mut self,
        id: &ServerProfileId,
        client: &ApiClient,
    ) -> Result<SyncSummary, LibraryError> {
        let profile = self.profile(id)?;
        if profile.archived {
            return Err(invalid("archived profiles cannot synchronize"));
        }
        if profile.origin != client.origin() {
            return Err(invalid("client origin does not match profile"));
        }
        if profile.auth_mode == "secure" && !client.has_bearer() {
            return Err(crate::api::ApiError::Authentication(None).into());
        }
        self.check_client_epoch(id, client)?;
        let epoch = self.catalog_epoch(id)?;
        let fetched = fetch_catalog(client);
        let fetched = match fetched {
            Ok(value) => value,
            Err(error) => {
                let status = match &error {
                    LibraryError::Api(crate::api::ApiError::Transport(_)) => "unreachable",
                    LibraryError::Api(crate::api::ApiError::Authentication(_)) => {
                        "authentication-required"
                    }
                    LibraryError::Api(crate::api::ApiError::Authorization(_)) => "forbidden",
                    LibraryError::Api(crate::api::ApiError::Incompatible(_)) => "incompatible",
                    LibraryError::Api(crate::api::ApiError::Protocol(_))
                    | LibraryError::Invalid(_) => "protocol-error",
                    _ => "http-error",
                };
                if matches!(status, "authentication-required" | "forbidden") {
                    self.lock_matching_account(id, epoch)?;
                }
                self.connection_result(id, None, status)?;
                return Err(error);
            }
        };
        if profile
            .server_id()?
            .is_some_and(|id| fetched.owner.0.as_deref() != Some(&id.to_string()))
            || (profile.account_id.is_some() && fetched.owner.1 != profile.account_id)
        {
            self.lock_matching_account(id, epoch)?;
            return Err(invalid(
                "account differs from the connected profile; sign in explicitly to switch",
            ));
        }
        let time = now()?.max(profile.last_sync.unwrap_or(0).saturating_add(1));
        let tx = self.conn.transaction()?;
        let current: Option<i64> = tx
            .query_row(
                "SELECT epoch FROM catalog_identity WHERE profile_id=?1",
                [&id.0],
                |r| r.get(0),
            )
            .optional()?;
        if current != epoch {
            return Err(invalid("account changed during catalog synchronization"));
        }
        if let (Some(server), user) = &fetched.owner {
            if user.is_some() {
                tx.execute(
                    "UPDATE profiles SET auth_mode='secure' WHERE id=?1",
                    [&id.0],
                )?;
            }
            let principal = user.as_deref().unwrap_or("guest");
            tx.execute(
                "INSERT OR REPLACE INTO catalog_refreshes VALUES(?,?,?,?)",
                params![id.0, server, principal, time],
            )?;
            tx.execute("INSERT INTO catalog_identity(profile_id,server_id,principal,epoch) VALUES(?1,?2,?3,1) ON CONFLICT(profile_id) DO UPDATE SET server_id=excluded.server_id,principal=excluded.principal,epoch=CASE WHEN catalog_identity.principal IS excluded.principal AND catalog_identity.server_id IS excluded.server_id THEN epoch ELSE epoch+1 END",params![id.0,server,principal])?;
            tx.execute(
                "DELETE FROM account_catalog WHERE profile_id=?1 AND server_id=?2 AND principal=?3",
                params![id.0, server, principal],
            )?;
            if let Some(name) = &fetched.username {
                tx.execute("INSERT INTO account_names(server_id,principal,name) VALUES(?1,?2,?3) ON CONFLICT(server_id,principal) DO UPDATE SET name=excluded.name",params![server,principal,name])?;
            }
            if user.is_some() {
                tx.execute(
                    "DELETE FROM personal_preferences WHERE server_id=?1 AND principal=?2",
                    params![server, principal],
                )?;
                for pref in &fetched.preferences {
                    tx.execute("INSERT INTO personal_preferences(server_id,principal,app_id,favorite,hidden) VALUES(?1,?2,?3,?4,?5)",params![server,principal,pref.app_id,pref.favorite,pref.hidden])?;
                }
            }
            let mut insert=tx.prepare("INSERT INTO account_catalog(profile_id,server_id,principal,kind,id,parent,position,metadata_json,last_seen) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")?;
            let mut save = |kind: &str,
                            key: &str,
                            parent: &str,
                            position: usize,
                            json: String|
             -> Result<(), LibraryError> {
                insert.execute(params![
                    id.0, server, principal, kind, key, parent, position, json, time
                ])?;
                Ok(())
            };
            for (pos, v) in fetched.apps.iter().enumerate() {
                save("apps", &v.id, "", pos, serde_json::to_string(v)?)?;
            }
            for (pos, v) in fetched.releases.iter().enumerate() {
                save("releases", &v.id, &v.app_id, pos, serde_json::to_string(v)?)?;
            }
            for (pos, v) in fetched.associations.iter().enumerate() {
                save(
                    "associations",
                    &v.id,
                    &v.release_id,
                    pos,
                    serde_json::to_string(v)?,
                )?;
            }
            for v in &fetched.artifacts {
                save("artifacts", &v.id, "", 0, serde_json::to_string(v)?)?;
            }
            for (v, _) in &fetched.snapshots {
                save("snapshots", &v.release_id, "", 0, serde_json::to_string(v)?)?;
            }
        }
        for app in &fetched.apps {
            tx.execute("INSERT INTO apps(profile_id,id,metadata_json,last_seen) VALUES (?1,?2,?3,?4) ON CONFLICT(profile_id,id) DO UPDATE SET metadata_json=excluded.metadata_json,last_seen=excluded.last_seen", params![id.0,app.id,serde_json::to_string(app)?,time])?;
        }
        for (position, release) in fetched.releases.iter().enumerate() {
            tx.execute("INSERT INTO releases(profile_id,id,app_id,metadata_json,last_seen) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(profile_id,id) DO UPDATE SET app_id=excluded.app_id,metadata_json=excluded.metadata_json,last_seen=excluded.last_seen", params![id.0,release.id,release.app_id,serde_json::to_string(release)?,time])?;
            tx.execute("INSERT OR REPLACE INTO release_history_order(profile_id,release_id,position) VALUES (?1,?2,?3)",params![id.0,release.id,position as i64])?;
        }
        for item in &fetched.artifacts {
            tx.execute("INSERT INTO artifacts(profile_id,id,metadata_json,last_seen) VALUES (?1,?2,?3,?4) ON CONFLICT(profile_id,id) DO UPDATE SET metadata_json=excluded.metadata_json,last_seen=excluded.last_seen", params![id.0,item.id,serde_json::to_string(item)?,time])?;
        }
        for item in &fetched.associations {
            tx.execute("INSERT INTO associations(profile_id,id,release_id,artifact_id,metadata_json,last_seen) VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(profile_id,id) DO UPDATE SET release_id=excluded.release_id,artifact_id=excluded.artifact_id,metadata_json=excluded.metadata_json,last_seen=excluded.last_seen", params![id.0,item.id,item.release_id,item.artifact_id,serde_json::to_string(item)?,time])?;
        }
        for (association, revision, data) in &fetched.launch_revisions {
            tx.execute(
                "INSERT OR REPLACE INTO library_meta(key,value) VALUES(?1,?2)",
                params![
                    format!("launch-revision/{}/{association}/{revision}", id.0),
                    serde_json::to_string(data)?
                ],
            )?;
        }
        for (snapshot, etag) in &fetched.snapshots {
            tx.execute("INSERT INTO snapshots(profile_id,release_id,snapshot_json,app_revision,release_revision,etag,last_seen) VALUES (?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(profile_id,release_id) DO UPDATE SET snapshot_json=excluded.snapshot_json,app_revision=excluded.app_revision,release_revision=excluded.release_revision,etag=excluded.etag,last_seen=excluded.last_seen", params![id.0,snapshot.release_id,serde_json::to_string(snapshot)?,snapshot.app.revision_id,snapshot.release.revision_id,etag,time])?;
        }
        tx.execute("UPDATE profiles SET last_sync=?2,last_connection=?2,capabilities_json=?3,connection_status='connected',compatibility_json=?4 WHERE id=?1", params![id.0,time,serde_json::to_string(&fetched.capabilities)?,serde_json::to_string(&fetched.capabilities.incompatibilities())?])?;
        tx.commit()?;
        #[cfg(any(windows, target_os = "linux"))]
        if fetched
            .capabilities
            .unknown
            .get("userDataPolicyVersion")
            .and_then(serde_json::Value::as_u64)
            == Some(1)
            && fetched.owner.1.is_some()
        {
            let mut verified = client.clone();
            verified.profile_epoch = Some((id.clone(), self.profile(id)?.epoch));
            let _ = self.discover_cloud_after_reconnect(id, &verified);
        }
        Ok(SyncSummary {
            apps: fetched.apps.len(),
            releases: fetched.releases.len(),
            associations: fetched.associations.len(),
            artifacts: fetched.artifacts.len(),
            at: time,
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SyncSummary {
    pub apps: usize,
    pub releases: usize,
    pub associations: usize,
    pub artifacts: usize,
    pub at: i64,
}

struct FetchedCatalog {
    owner: (Option<String>, Option<String>),
    preferences: Vec<crate::api::identity::Preference>,
    username: Option<String>,
    capabilities: Capabilities,
    apps: Vec<App>,
    releases: Vec<Release>,
    associations: Vec<Association>,
    artifacts: Vec<Artifact>,
    snapshots: Vec<(DeclarationSnapshot, Option<String>)>,
    launch_revisions: Vec<(String, String, serde_json::Value)>,
}

fn fetch_catalog(client: &ApiClient) -> Result<FetchedCatalog, LibraryError> {
    let capabilities = client.ensure_read_compatible()?;
    let owner = Library::download_owner(client, &capabilities)?;
    let page_size = capabilities
        .page_size()
        .map_err(crate::api::ApiError::Incompatible)?;
    let apps = client.list_apps(page_size)?;
    let mut releases = Vec::new();
    let mut associations = Vec::new();
    let mut artifacts = Vec::new();
    let mut snapshots = Vec::new();
    let mut seen_artifacts = HashSet::new();
    let mut launch_revisions = Vec::new();
    for app in &apps {
        for release in client.release_history(&app.id, None, page_size)? {
            let associated = client.associated_artifacts(&release.id, page_size)?;
            let (snapshot, etag) = client.declarations_with_etag(&release.id)?;
            let association_ids: HashSet<_> = associated
                .iter()
                .map(|item| item.association.id.as_str())
                .collect();
            let snapshot_ids: HashSet<_> = snapshot
                .associations
                .iter()
                .map(|item| item.association_id.as_str())
                .collect();
            if association_ids != snapshot_ids {
                return Err(invalid(
                    "Release associations changed during synchronization",
                ));
            }
            for item in associated {
                if seen_artifacts.insert(item.artifact.id.clone()) {
                    artifacts.push(item.artifact);
                }
                associations.push(item.association);
            }
            if let Some((association, revision)) = crate::selection::historical_launch(&snapshot) {
                match client.association_declaration_revision(association, revision) {
                    Ok(data) => {
                        launch_revisions.push((association.to_owned(), revision.to_owned(), data))
                    }
                    Err(
                        crate::api::ApiError::Http { status: 404, .. }
                        | crate::api::ApiError::Authorization(_),
                    ) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            snapshots.push((snapshot, etag));
            releases.push(release);
        }
    }
    let preferences = match &owner {
        (Some(server), Some(user)) => client.library_preferences(
            server
                .parse()
                .map_err(|_| invalid("invalid Server identity"))?,
            user.parse().map_err(|_| invalid("invalid user identity"))?,
        )?,
        _ => Vec::new(),
    };
    let username = if let (Some(server), Some(user)) = &owner {
        Some(
            client
                .verify_owner(
                    server
                        .parse()
                        .map_err(|_| invalid("invalid Server identity"))?,
                    user.parse()
                        .map_err(|_| invalid("invalid account identity"))?,
                )?
                .username,
        )
    } else {
        None
    };
    Ok(FetchedCatalog {
        username,
        preferences,
        owner,
        capabilities,
        apps,
        releases,
        associations,
        artifacts,
        snapshots,
        launch_revisions,
    })
}

const SCHEMA: &str = r#"
BEGIN IMMEDIATE;
CREATE TABLE library_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE profiles (id TEXT PRIMARY KEY, name TEXT NOT NULL, origin TEXT NOT NULL, auth_mode TEXT NOT NULL CHECK(auth_mode IN ('anonymous','secure')), credential_ref TEXT, last_connection INTEGER, last_sync INTEGER, capabilities_json TEXT, connection_status TEXT NOT NULL, compatibility_json TEXT NOT NULL, archived INTEGER NOT NULL DEFAULT 0 CHECK(archived IN (0,1)));
CREATE TABLE apps (profile_id TEXT NOT NULL REFERENCES profiles(id), id TEXT NOT NULL, metadata_json TEXT NOT NULL, last_seen INTEGER NOT NULL, PRIMARY KEY(profile_id,id));
CREATE TABLE releases (profile_id TEXT NOT NULL, id TEXT NOT NULL, app_id TEXT NOT NULL, metadata_json TEXT NOT NULL, last_seen INTEGER NOT NULL, PRIMARY KEY(profile_id,id), FOREIGN KEY(profile_id,app_id) REFERENCES apps(profile_id,id));
CREATE TABLE artifacts (profile_id TEXT NOT NULL REFERENCES profiles(id), id TEXT NOT NULL, metadata_json TEXT NOT NULL, last_seen INTEGER NOT NULL, PRIMARY KEY(profile_id,id));
CREATE TABLE associations (profile_id TEXT NOT NULL, id TEXT NOT NULL, release_id TEXT NOT NULL, artifact_id TEXT NOT NULL, metadata_json TEXT NOT NULL, last_seen INTEGER NOT NULL, PRIMARY KEY(profile_id,id), FOREIGN KEY(profile_id,release_id) REFERENCES releases(profile_id,id), FOREIGN KEY(profile_id,artifact_id) REFERENCES artifacts(profile_id,id));
CREATE TABLE snapshots (profile_id TEXT NOT NULL, release_id TEXT NOT NULL, snapshot_json TEXT NOT NULL, app_revision TEXT NOT NULL, release_revision TEXT NOT NULL, etag TEXT, last_seen INTEGER NOT NULL, PRIMARY KEY(profile_id,release_id), FOREIGN KEY(profile_id,release_id) REFERENCES releases(profile_id,id));
CREATE TABLE verified_content (profile_id TEXT NOT NULL, artifact_id TEXT NOT NULL, local_ref TEXT NOT NULL, verified_at INTEGER NOT NULL, PRIMARY KEY(profile_id,artifact_id,local_ref), FOREIGN KEY(profile_id,artifact_id) REFERENCES artifacts(profile_id,id));
CREATE TABLE download_jobs (id TEXT PRIMARY KEY, profile_id TEXT NOT NULL REFERENCES profiles(id), artifact_id TEXT NOT NULL, state TEXT NOT NULL, created_at INTEGER NOT NULL, FOREIGN KEY(profile_id,artifact_id) REFERENCES artifacts(profile_id,id));
PRAGMA user_version=1;
COMMIT;
"#;

const MIGRATE_V2: &str = r#"
BEGIN IMMEDIATE;
ALTER TABLE download_jobs ADD COLUMN association_id TEXT;
ALTER TABLE download_jobs ADD COLUMN expected_size INTEGER;
ALTER TABLE download_jobs ADD COLUMN etag TEXT;
ALTER TABLE download_jobs ADD COLUMN progress INTEGER NOT NULL DEFAULT 0;
ALTER TABLE download_jobs ADD COLUMN checkpoint_hash TEXT;
ALTER TABLE download_jobs ADD COLUMN last_error TEXT;
ALTER TABLE download_jobs ADD COLUMN updated_at INTEGER;
ALTER TABLE download_jobs ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE verified_content ADD COLUMN association_id TEXT;
CREATE UNIQUE INDEX download_jobs_active ON download_jobs(profile_id,artifact_id,association_id) WHERE state IN ('Queued','Downloading','Verifying','Committing','Paused');
PRAGMA user_version=2;
COMMIT;
"#;

const MIGRATE_V3: &str = r#"
BEGIN IMMEDIATE;
ALTER TABLE download_jobs ADD COLUMN inventory_json TEXT;
ALTER TABLE download_jobs ADD COLUMN inventory_etag TEXT;
DROP INDEX download_jobs_active;
CREATE UNIQUE INDEX download_jobs_active ON download_jobs(profile_id,artifact_id,association_id) WHERE state IN ('Queued','FetchingInventory','Downloading','Verifying','Committing','Paused');
CREATE TABLE tree_files (
  job_id TEXT NOT NULL REFERENCES download_jobs(id),
  path TEXT NOT NULL,
  file_id TEXT NOT NULL,
  size INTEGER NOT NULL CHECK(size >= 0),
  sha256 TEXT NOT NULL,
  executable INTEGER NOT NULL CHECK(executable IN (0,1)),
  progress INTEGER NOT NULL DEFAULT 0 CHECK(progress >= 0),
  etag TEXT,
  checkpoint_hash TEXT,
  verified INTEGER NOT NULL DEFAULT 0 CHECK(verified IN (0,1)),
  PRIMARY KEY(job_id,path), UNIQUE(job_id,file_id)
);
PRAGMA user_version=3;
COMMIT;
"#;

const MIGRATE_V4: &str = r#"
BEGIN IMMEDIATE;
CREATE TABLE installations (
  id TEXT PRIMARY KEY,
  profile_id TEXT NOT NULL,
  app_id TEXT NOT NULL,
  release_id TEXT NOT NULL,
  association_id TEXT NOT NULL,
  artifact_id TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('Preparing','Ready','Removing','Removed','NeedsRepair')),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  last_error TEXT,
  process_id INTEGER,
  process_start TEXT,
  remove_complete INTEGER NOT NULL DEFAULT 0 CHECK(remove_complete IN (0,1)),
  UNIQUE(profile_id,association_id,artifact_id),
  FOREIGN KEY(profile_id,association_id) REFERENCES associations(profile_id,id)
);
PRAGMA user_version=4;
COMMIT;
"#;

const MIGRATE_V7: &str = r#"
BEGIN IMMEDIATE;
CREATE TABLE release_installations (
 id TEXT PRIMARY KEY,
 profile_id TEXT NOT NULL REFERENCES profiles(id),
 app_id TEXT NOT NULL,
 release_id TEXT NOT NULL,
 active_generation TEXT,
 UNIQUE(profile_id,release_id)
);
CREATE TABLE installation_generations (
 id TEXT PRIMARY KEY,
 installation_id TEXT NOT NULL REFERENCES release_installations(id),
 plan_id TEXT NOT NULL REFERENCES installation_plans(id),
 state TEXT NOT NULL CHECK(state IN ('Preparing','Ready','PrerequisitesPending','Retired','Removing')),
 last_error TEXT,
 process_id INTEGER,
 process_start TEXT
);
CREATE UNIQUE INDEX one_preparing_generation ON installation_generations(installation_id) WHERE state='Preparing';
CREATE TABLE installation_sources (
 generation_id TEXT NOT NULL REFERENCES installation_generations(id),
 association_id TEXT NOT NULL,
 artifact_id TEXT NOT NULL,
 PRIMARY KEY(generation_id,association_id,artifact_id)
);
PRAGMA user_version=7;
COMMIT;
"#;

const MIGRATE_V9: &str = r#"
BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS catalog_identity(
 profile_id TEXT PRIMARY KEY REFERENCES profiles(id), server_id TEXT, principal TEXT, epoch INTEGER NOT NULL DEFAULT 0
);
INSERT OR IGNORE INTO catalog_identity(profile_id) SELECT id FROM profiles;
CREATE TABLE IF NOT EXISTS account_names(server_id TEXT NOT NULL,principal TEXT NOT NULL,name TEXT NOT NULL,PRIMARY KEY(server_id,principal));
CREATE TABLE IF NOT EXISTS personal_preferences(
 server_id TEXT NOT NULL, principal TEXT NOT NULL, app_id TEXT NOT NULL,
 favorite INTEGER NOT NULL,hidden INTEGER NOT NULL,PRIMARY KEY(server_id,principal,app_id)
);
CREATE TABLE IF NOT EXISTS account_catalog(
 profile_id TEXT NOT NULL REFERENCES profiles(id), server_id TEXT NOT NULL, principal TEXT NOT NULL,
 kind TEXT NOT NULL, id TEXT NOT NULL, parent TEXT NOT NULL, position INTEGER NOT NULL,
 metadata_json TEXT NOT NULL, last_seen INTEGER NOT NULL,
 PRIMARY KEY(profile_id,server_id,principal,kind,id)
);
CREATE INDEX IF NOT EXISTS account_catalog_parent ON account_catalog(profile_id,server_id,principal,kind,parent,position);
CREATE TABLE IF NOT EXISTS download_owners(
 job_id TEXT PRIMARY KEY REFERENCES download_jobs(id) ON DELETE CASCADE,
 server_id TEXT,
 user_id TEXT,
 CHECK(user_id IS NULL OR server_id IS NOT NULL)
);
UPDATE download_jobs SET state='Quarantined',auto_resume=0
 WHERE state IN ('Queued','FetchingInventory','Downloading','Paused','Verifying','Failed') AND id NOT IN (SELECT job_id FROM download_owners);
PRAGMA user_version=9;
COMMIT;
"#;

const MIGRATE_V8: &str = r#"
BEGIN IMMEDIATE;
CREATE TABLE prerequisite_consents (
 id TEXT PRIMARY KEY,
 generation_id TEXT NOT NULL REFERENCES installation_generations(id) ON DELETE CASCADE,
 fingerprint TEXT NOT NULL,
 selected_json TEXT NOT NULL,
 retry_authorized INTEGER NOT NULL CHECK(retry_authorized IN (0,1)),
 state TEXT NOT NULL CHECK(state IN ('Confirmed','Running','Finished','Superseded')),
 created_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE TABLE prerequisite_attempts (
 id TEXT PRIMARY KEY,
 consent_id TEXT NOT NULL REFERENCES prerequisite_consents(id) ON DELETE CASCADE,
 prerequisite_id TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('Running','Succeeded','Failed','Cancelled','Ambiguous','Declined','Reused')),
 exit_code INTEGER,
 detail TEXT,
 started_at INTEGER NOT NULL DEFAULT (unixepoch()),
 finished_at INTEGER,
 UNIQUE(consent_id,prerequisite_id)
);
PRAGMA user_version=8;
COMMIT;
"#;

const MIGRATE_V6: &str = r#"
BEGIN IMMEDIATE;
CREATE TABLE installation_plans (
 id TEXT PRIMARY KEY,
 profile_id TEXT NOT NULL REFERENCES profiles(id),
 plan_json TEXT NOT NULL,
 fingerprint TEXT NOT NULL
);
PRAGMA user_version=6;
COMMIT;
"#;

const MIGRATE_V5: &str = r#"
BEGIN IMMEDIATE;
ALTER TABLE download_jobs ADD COLUMN queue_rank INTEGER NOT NULL DEFAULT 0;
ALTER TABLE download_jobs ADD COLUMN auto_resume INTEGER NOT NULL DEFAULT 0 CHECK(auto_resume IN (0,1));
UPDATE download_jobs SET queue_rank=rowid;
PRAGMA user_version=5;
COMMIT;
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    fn paths(dir: &tempfile::TempDir) -> LibraryPaths {
        LibraryPaths {
            metadata: dir.path().join("metadata"),
            content: dir.path().join("content"),
        }
    }

    #[test]
    fn cached_cloud_summary_requires_current_account_catalog_and_generation() {
        let temp = tempfile::tempdir().unwrap();
        let mut lib = Library::open(paths(&temp)).unwrap();
        let profile = lib
            .add_profile("Cloud", "https://example.invalid", false)
            .unwrap()
            .id;
        let db = &lib.conn;
        db.execute(
            "INSERT OR REPLACE INTO catalog_identity VALUES(?,'s','alice',1)",
            [&profile.0],
        )
        .unwrap();
        db.execute(
            "INSERT INTO account_catalog VALUES(?,'s','alice','apps','app','',0,'{}',0)",
            [&profile.0],
        )
        .unwrap();
        db.execute(
            "INSERT INTO release_installations VALUES('install',?,'app','release','active')",
            [&profile.0],
        )
        .unwrap();
        for generation in ["active", "retired"] {
            db.execute(
                "INSERT INTO cloud_bindings VALUES(?,?,'s','alice','saves','digest',?,'Enabled')",
                params![profile.0, generation, r#"{"binding":{"formatId":"slots"}}"#],
            )
            .unwrap();
        }
        assert_eq!(lib.cached_cloud_status(&profile).unwrap(), ["Enabled"]);
        db.execute_batch("INSERT INTO cloud_streams(id,server,user,app,group_id,format) VALUES(1,'s','alice','app','saves','slots');
                          INSERT INTO cloud_jobs(stream,request_key,request,alternative) VALUES(1,'key','{}','other');
                          INSERT INTO cloud_job_generations VALUES(1,'active');").unwrap();
        assert_eq!(lib.cached_cloud_status(&profile).unwrap(), ["Conflict"]);
        db.execute(
            "UPDATE catalog_identity SET principal='bob' WHERE profile_id=?",
            [&profile.0],
        )
        .unwrap();
        assert!(lib.cached_cloud_status(&profile).unwrap().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_junction_in_library_path() {
        use std::os::windows::process::CommandExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let junction = dir.path().join("junction");
        fs::create_dir(&target).unwrap();
        let command = format!(
            r#"mklink /J "{}" "{}""#,
            junction.display(),
            target.display()
        );
        let output = std::process::Command::new("cmd.exe")
            .args(["/d", "/c"])
            .raw_arg(command)
            .output()
            .unwrap();
        assert!(output.status.success());
        let result = ensure_directory(&junction.join("library"));
        fs::remove_dir(junction).unwrap();
        assert!(result.is_err());
        assert!(!target.join("library").exists());
    }
    const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const CAPS: &str = r#"{"apiVersion":"1.0.0","ingestionModes":[],"zipMethods":[],"treeIdentity":"adtree:v1:sha256","fileIdentity":"adfile:sha256","uploadRanges":true,"downloadRanges":true,"limits":{"maxPageSize":1000,"maxConcurrentRanges":8,"maxUploadBytes":18446744073709551615},"features":[]}"#;
    fn replies() -> Vec<(u16, String)> {
        vec![
            (200,CAPS.into()),
            (200,r#"{"items":[{"id":"app","name":"Example","slug":"example","ownerId":"owner","visibility":"Public","state":"Published","future":18446744073709551616}],"nextCursor":null}"#.into()),
            (200,r#"{"items":[{"id":"release","appId":"app","state":"Published","version":"1"}],"nextCursor":null}"#.into()),
            (200,format!(r#"{{"items":[{{"id":"assoc","releaseId":"release","artifactId":"adfile:sha256:{DIGEST}"}}],"nextCursor":null}}"#)),
            (200,format!(r#"{{"id":"adfile:sha256:{DIGEST}","kind":"File","size":1}}"#)),
            (200,r#"{"releaseId":"release","app":{"revisionId":"a1","data":null},"release":{"revisionId":"r1","data":{"unknown":{"large":18446744073709551615}}},"associations":[{"associationId":"assoc","declaration":{"revisionId":"s1","data":[1,true,null]}}]}"#.into()),
        ]
    }
    fn server(responses: Vec<(u16, String)>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                    .unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut buf = [0; 512];
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buf[..n]);
                    if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let reason = if status == 200 { "OK" } else { "Bad Request" };
                write!(stream,"HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            }
        });
        (url, handle)
    }

    #[test]
    fn device_id_survives_restart_and_is_independent_for_each_frontend() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(paths(&dir)).unwrap();
        let desktop = library.device_id("desktop").unwrap();
        let decky = library.device_id("decky").unwrap();
        assert_ne!(desktop, decky);
        drop(library);
        let library = Library::open(paths(&dir)).unwrap();
        assert_eq!(desktop, library.device_id("desktop").unwrap());
        assert_eq!(decky, library.device_id("decky").unwrap());
        assert_ne!(decky, library.device_id("cli").unwrap());
    }

    #[test]
    fn library_reopens_and_rejects_unknown_schema() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let mut library = Library::open(paths.clone()).unwrap();
        let id = library.id.clone();
        let a = library
            .add_profile("One", "https://example.test", false)
            .unwrap();
        assert!(
            library
                .set_credential_ref(&a.id, Some("plaintext-token"))
                .is_err()
        );
        let b = library
            .add_profile("Two", "https://example.test", false)
            .unwrap();
        assert_ne!(a.id, b.id);
        drop(library);
        let reopened = Library::open(paths.clone()).unwrap();
        assert_eq!(reopened.id, id);
        assert_eq!(reopened.profiles(false).unwrap().len(), 2);
        reopened
            .conn
            .execute_batch("PRAGMA user_version=99")
            .unwrap();
        drop(reopened);
        assert!(matches!(
            Library::open(paths),
            Err(LibraryError::Invalid(_))
        ));
    }

    #[test]
    fn schema_five_migration_preserves_profile_and_cache() {
        let dir = tempfile::tempdir().unwrap();
        let roots = paths(&dir);
        let mut lib = Library::open(roots.clone()).unwrap();
        let profile = lib
            .add_profile("existing", "http://localhost:8787", false)
            .unwrap();
        lib.conn
            .execute(
                "INSERT INTO apps(profile_id,id,metadata_json,last_seen) VALUES (?1,'app','{}',1)",
                [&profile.id.0],
            )
            .unwrap();
        lib.conn
            .execute_batch("DROP TABLE prerequisite_attempts; DROP TABLE prerequisite_consents; DROP TABLE installation_sources; DROP TABLE installation_generations; DROP TABLE release_installations; DROP TABLE installation_plans; PRAGMA user_version=5;")
            .unwrap();
        drop(lib);
        let lib = Library::open(roots).unwrap();
        assert_eq!(lib.profile(&profile.id).unwrap().name, "existing");
        assert_eq!(
            lib.conn
                .query_row("SELECT count(*) FROM apps", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert!(lib.saved_plans(&profile.id).unwrap().is_empty());
        assert_eq!(
            lib.conn
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
    }

    #[test]
    fn migration_from_v6_preserves_saved_plan_and_profile() {
        let dir = tempfile::tempdir().unwrap();
        let roots = paths(&dir);
        let mut lib = Library::open(roots.clone()).unwrap();
        let profile = lib
            .add_profile("existing", "http://localhost:8787", false)
            .unwrap();
        let raw = "{\"unknown\":18446744073709551615}";
        use sha2::{Digest, Sha256};
        let fingerprint = format!("{:x}", Sha256::digest(raw.as_bytes()));
        lib.conn.execute("INSERT INTO installation_plans(id,profile_id,plan_json,fingerprint) VALUES ('saved',?1,?2,?3)",params![profile.id.0,raw,fingerprint]).unwrap();
        lib.conn.execute_batch("DROP TABLE prerequisite_attempts; DROP TABLE prerequisite_consents; DROP TABLE installation_sources; DROP TABLE installation_generations; DROP TABLE release_installations; PRAGMA user_version=6;").unwrap();
        drop(lib);
        let lib = Library::open(roots).unwrap();
        assert_eq!(lib.profile(&profile.id).unwrap().name, "existing");
        let plans = lib.saved_plans(&profile.id).unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].fingerprint, fingerprint);
        assert_eq!(plans[0].plan["unknown"].as_u64(), Some(u64::MAX));
        assert!(
            lib.release_installation(&profile.id, "release")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn concurrent_open_migrates_version_four_once() {
        let dir = tempfile::tempdir().unwrap();
        let roots = paths(&dir);
        ensure_private_root(&roots.metadata).unwrap();
        ensure_private_root(&roots.content).unwrap();
        let id = Uuid::new_v4().to_string();
        write_marker(&roots.metadata, &id).unwrap();
        write_marker(&roots.content, &id).unwrap();
        let db = roots.metadata.join("library.sqlite");
        let old = Connection::open(&db).unwrap();
        old.execute_batch(SCHEMA).unwrap();
        old.execute_batch(MIGRATE_V2).unwrap();
        old.execute_batch(MIGRATE_V3).unwrap();
        old.execute_batch(MIGRATE_V4).unwrap();
        old.execute(
            "INSERT INTO library_meta(key,value) VALUES ('library_id',?1)",
            [&id],
        )
        .unwrap();
        drop(old);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let roots = roots.clone();
                thread::spawn(move || {
                    let lib = Library::open(roots).unwrap();
                    assert_eq!(
                        lib.conn
                            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                            .unwrap(),
                        SCHEMA_VERSION
                    );
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(Library::open(roots).unwrap().id, id);
    }

    #[test]
    fn origin_change_and_removal_retain_separate_cached_identity() {
        let dir = tempfile::tempdir().unwrap();
        let mut library = Library::open(paths(&dir)).unwrap();
        let old = library
            .add_profile("One", "https://first.test", false)
            .unwrap();
        let same = library
            .add_profile("Other", "https://first.test", false)
            .unwrap();
        let next = library
            .replace_origin(&old.id, "https://second.test", false)
            .unwrap();
        assert_ne!(old.id, next.id);
        assert!(library.profile(&old.id).unwrap().archived);
        assert!(!library.profile(&same.id).unwrap().archived);
        library.archive_profile(&same.id).unwrap();
        assert!(library.profile(&same.id).unwrap().archived);
        assert_eq!(library.profiles(false).unwrap().len(), 1);
        assert_eq!(library.profiles(true).unwrap().len(), 3);
    }

    #[test]
    fn sync_is_atomic_preserves_exact_json_and_offline_cache() {
        let dir = tempfile::tempdir().unwrap();
        let mut library = Library::open(paths(&dir)).unwrap();
        let (url, handle) = server(replies());
        let profile = library.add_profile("Fixture", &url, false).unwrap();
        let client = ApiClient::new(&url, None, false).unwrap();
        let summary = library.sync(&profile.id, &client).unwrap();
        assert_eq!(
            (
                summary.apps,
                summary.releases,
                summary.associations,
                summary.artifacts
            ),
            (1, 1, 1, 1)
        );
        handle.join().unwrap();
        let cached = library.cached_apps(&profile.id).unwrap();
        assert_eq!(
            cached[0].value.unknown["future"].to_string(),
            "18446744073709551616"
        );
        assert!(!cached[0].stale);
        assert_eq!(
            library.cached_releases(&profile.id, "app").unwrap().len(),
            1
        );
        assert_eq!(
            library
                .cached_associations(&profile.id, "release")
                .unwrap()
                .len(),
            1
        );
        let snapshot = library
            .cached_snapshot(&profile.id, "release")
            .unwrap()
            .unwrap();
        assert_eq!(
            snapshot.value.release.data["unknown"]["large"].as_u64(),
            Some(u64::MAX)
        );
        assert_eq!(
            snapshot.value.associations[0].declaration.data,
            serde_json::json!([1, true, null])
        );
        drop(library);
        let mut library = Library::open(paths(&dir)).unwrap();
        assert_eq!(library.cached_apps(&profile.id).unwrap().len(), 1);
        let moved = library
            .replace_origin(&profile.id, "https://other.example.test", false)
            .unwrap();
        assert!(library.cached_apps(&moved.id).unwrap().is_empty());
        assert_eq!(library.cached_apps(&profile.id).unwrap().len(), 1);
    }

    #[test]
    fn failed_sync_cannot_delete_or_partially_replace_cache() {
        let dir = tempfile::tempdir().unwrap();
        let mut library = Library::open(paths(&dir)).unwrap();
        let mut response_list = replies();
        response_list.extend([
            (200, CAPS.into()),
            (200, r#"{"items":[],"nextCursor":"bad"}"#.into()),
            (400, "{}".into()),
        ]);
        let (url, handle) = server(response_list);
        let profile = library.add_profile("Fixture", &url, false).unwrap();
        let client = ApiClient::new(&url, None, false).unwrap();
        library.sync(&profile.id, &client).unwrap();
        let first_sync = library.profile(&profile.id).unwrap().last_sync;
        assert!(library.sync(&profile.id, &client).is_err());
        handle.join().unwrap();
        assert_eq!(library.profile(&profile.id).unwrap().last_sync, first_sync);
        assert_eq!(library.cached_apps(&profile.id).unwrap().len(), 1);
    }

    #[test]
    fn database_error_rolls_back_entire_catalog_and_profile_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let mut library = Library::open(paths(&dir)).unwrap();
        let (url, handle) = server(replies());
        let profile = library.add_profile("Fixture", &url, false).unwrap();
        library.conn.execute_batch("CREATE TRIGGER reject_release BEFORE INSERT ON releases BEGIN SELECT RAISE(ABORT,'test rollback'); END;").unwrap();
        let client = ApiClient::new(&url, None, false).unwrap();
        assert!(library.sync(&profile.id, &client).is_err());
        handle.join().unwrap();
        assert!(library.cached_apps(&profile.id).unwrap().is_empty());
        assert!(library.profile(&profile.id).unwrap().last_sync.is_none());
    }

    #[test]
    fn identical_remote_ids_remain_scoped_to_two_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let mut library = Library::open(paths(&dir)).unwrap();
        let (first_url, first_handle) = server(replies());
        let (second_url, second_handle) = server(replies());
        let first = library.add_profile("First", &first_url, false).unwrap();
        let second = library.add_profile("Second", &second_url, false).unwrap();
        library
            .sync(&first.id, &ApiClient::new(&first_url, None, false).unwrap())
            .unwrap();
        library
            .sync(
                &second.id,
                &ApiClient::new(&second_url, None, false).unwrap(),
            )
            .unwrap();
        first_handle.join().unwrap();
        second_handle.join().unwrap();
        let one = library.cached_apps(&first.id).unwrap();
        let two = library.cached_apps(&second.id).unwrap();
        assert_eq!(one[0].value.id, two[0].value.id);
        assert_ne!(one[0].profile_id, two[0].profile_id);
        library.archive_profile(&first.id).unwrap();
        assert_eq!(library.cached_apps(&second.id).unwrap().len(), 1);
        assert_eq!(library.cached_apps(&first.id).unwrap().len(), 1);
    }

    #[test]
    fn completed_sync_marks_absent_cached_items_stale_without_deleting_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut library = Library::open(paths(&dir)).unwrap();
        let mut response_list = replies();
        response_list.extend([
            (200, CAPS.into()),
            (200, r#"{"items":[],"nextCursor":null}"#.into()),
        ]);
        let (url, handle) = server(response_list);
        let profile = library.add_profile("Fixture", &url, false).unwrap();
        let client = ApiClient::new(&url, None, false).unwrap();
        library.sync(&profile.id, &client).unwrap();
        library.sync(&profile.id, &client).unwrap();
        handle.join().unwrap();
        let cached = library.cached_apps(&profile.id).unwrap();
        assert_eq!(cached.len(), 1);
        assert!(cached[0].stale);
    }

    #[test]
    fn unsafe_roots_and_mismatched_identity_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            Library::open(LibraryPaths {
                metadata: PathBuf::from("relative"),
                content: dir.path().join("content")
            })
            .is_err()
        );
        assert!(
            Library::open(LibraryPaths {
                metadata: dir.path().join(".").join("metadata"),
                content: dir.path().join("content")
            })
            .is_err()
        );
        let first = paths(&dir);
        let library = Library::open(first.clone()).unwrap();
        let other = tempfile::tempdir().unwrap();
        let other_paths = paths(&other);
        Library::open(other_paths.clone()).unwrap();
        assert!(
            Library::open(LibraryPaths {
                metadata: first.metadata.clone(),
                content: other_paths.content
            })
            .is_err()
        );
        drop(library);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&first.metadata, dir.path().join("linked")).unwrap();
            assert!(
                Library::open(LibraryPaths {
                    metadata: dir.path().join("linked"),
                    content: first.content
                })
                .is_err()
            );
        }
    }
}
