//! A resumable set of preimage-checked file changes. Generated staging names
//! share the target directory so publication never crosses a filesystem.
use super::snapshot::portable;
use crate::library::LibraryError;
#[cfg(target_os = "linux")]
use std::fs::OpenOptions;
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;
fn invalid(msg: &str) -> LibraryError {
    LibraryError::Invalid(msg.into())
}

#[derive(Debug)]
pub struct Change {
    pub root: PathBuf,
    pub relative: String,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
}

struct Parent {
    #[cfg(target_os = "linux")]
    handle: File,
    #[cfg(windows)]
    _chain: Vec<File>,
    path: PathBuf,
}
impl Parent {
    fn pin(root: &Path, relative: &str) -> Result<(Self, String), LibraryError> {
        if !portable(relative) {
            return Err(invalid("Unsafe cloud destination"));
        }
        let (parent, name) = relative.rsplit_once('/').unwrap_or(("", relative));
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let handle = crate::launch::open_nofollow(root, parent, true)?;
            let path = PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()));
            Ok((Self { handle, path }, name.into()))
        }
        #[cfg(windows)]
        {
            let path = root.join(parent);
            let chain = crate::windows_fs::cloud_directory_chain(&path)?;
            Ok((
                Self {
                    _chain: chain,
                    path,
                },
                name.into(),
            ))
        }
    }
    /// Create only parent directories of an already journaled new file.
    fn for_new_file(root: &Path, relative: &str) -> Result<(Self, String), LibraryError> {
        if !portable(relative) {
            return Err(invalid("Unsafe cloud destination"));
        }
        let mut prefix = String::new();
        let mut parts = relative.split('/').peekable();
        while let Some(component) = parts.next() {
            if parts.peek().is_none() {
                break;
            }
            prefix.push_str(component);
            let (parent, name) = Self::pin(root, &prefix)?;
            match std::fs::create_dir(parent.path.join(name)) {
                Ok(()) => parent.sync()?,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
            prefix.push('/');
        }
        Self::pin(root, relative)
    }
    fn sync(&self) -> Result<(), LibraryError> {
        #[cfg(target_os = "linux")]
        self.handle.sync_all()?;
        #[cfg(windows)]
        crate::windows_fs::sync_directory(&self.path)?;
        Ok(())
    }
    fn bytes(&self, name: &str) -> Result<Option<Vec<u8>>, LibraryError> {
        let path = self.path.join(name);
        #[cfg(target_os = "linux")]
        let opened = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
        };
        #[cfg(windows)]
        let opened = crate::windows_fs::cloud_file(&path);
        let file = match opened {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > 8 * 1024 * 1024 {
            return Err(invalid("Invalid cloud preimage"));
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() != 1 {
                return Err(invalid("Cloud destination is hard linked"));
            }
        }
        let mut bytes = Vec::new();
        file.take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
        if meta.len() != bytes.len() as u64 {
            return Err(invalid("Cloud preimage changed"));
        }
        Ok(Some(bytes))
    }
    fn rename(&self, from: &str, to: &str) -> Result<(), LibraryError> {
        #[cfg(target_os = "linux")]
        {
            use std::{ffi::CString, os::fd::AsRawFd};
            let from = CString::new(from).map_err(|_| invalid("Invalid source name"))?;
            let to = CString::new(to).map_err(|_| invalid("Invalid target name"))?;
            let fd = self.handle.as_raw_fd();
            // Both leaves use the same pinned directory. Never replace a competing entry.
            if unsafe {
                libc::renameat2(fd, from.as_ptr(), fd, to.as_ptr(), libc::RENAME_NOREPLACE)
            } < 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        #[cfg(windows)]
        crate::windows_fs::cloud_rename(&self.path.join(from), to)?;
        self.sync()
    }
    fn complete_stage(&self, name: &str, expected: &[u8]) -> Result<(), LibraryError> {
        let path = self.path.join(name);
        #[cfg(target_os = "linux")]
        let mut file = {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            if !file.metadata()?.is_file() || file.metadata()?.nlink() != 1 {
                return Err(invalid("Unsafe interrupted stage"));
            }
            file
        };
        #[cfg(windows)]
        let mut file = crate::windows_fs::content_file(&path, false, true)?;
        let mut prefix = Vec::new();
        (&mut file)
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut prefix)?;
        let remaining = expected
            .strip_prefix(prefix.as_slice())
            .ok_or_else(|| invalid("Interrupted stage differs from verified bytes"))?;
        file.write_all(remaining)?;
        file.sync_all()?;
        self.sync()
    }
    fn create(&self, name: &str, bytes: &[u8]) -> Result<(), LibraryError> {
        let path = self.path.join(name);
        #[cfg(target_os = "linux")]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)?
        };
        #[cfg(windows)]
        let mut file = crate::windows_fs::regular_file(&path, true)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        self.sync()
    }
}

impl Change {
    /// The journal owns a random ID per file. Reopening it reuses that ID and verifies
    /// both saved names, allowing a restart between any two renames.
    pub fn apply(&self, id: Uuid) -> Result<(), LibraryError> {
        let (parent, target) = if self.before.is_none() && self.after.is_some() {
            Parent::for_new_file(&self.root, &self.relative)?
        } else {
            Parent::pin(&self.root, &self.relative)?
        };
        let backup = format!(".app-depot-{id}.original");
        let staged = format!(".app-depot-{id}.incoming");
        let old = parent.bytes(&backup)?;
        let current = parent.bytes(&target)?;
        if old.is_some() && old != self.before {
            return Err(invalid("Saved preimage differs; manual recovery required"));
        }
        if current == self.after {
            return Ok(());
        }
        if old.is_none() && current != self.before || old.is_some() && current.is_some() {
            return Err(invalid("Game file changed since cloud review"));
        }
        if let Some(bytes) = &self.after {
            match parent.bytes(&staged)? {
                None => parent.create(&staged, bytes)?,
                Some(existing) if existing == *bytes => {}
                Some(_) => parent.complete_stage(&staged, bytes)?,
            }
            if parent.bytes(&staged)?.as_deref() != Some(bytes) {
                return Err(invalid("Cloud staging differs from verified revision"));
            }
        }
        if current.is_some() {
            parent.rename(&target, &backup)?;
            if parent.bytes(&backup)? != self.before {
                parent.rename(&backup, &target)?;
                return Err(invalid("Concurrent game file change preserved"));
            }
        }
        if self.after.is_some() {
            parent.rename(&staged, &target)?;
        }
        if parent.bytes(&target)? != self.after {
            return Err(invalid("Cloud apply readback failed"));
        }
        Ok(())
    }
    /// Restore the original file from journaled bytes, including a restart
    /// between moving the original aside and publishing its replacement.
    pub(super) fn rollback(&self, id: Uuid) -> Result<(), LibraryError> {
        let (parent, target) = match Parent::pin(&self.root, &self.relative) {
            Err(LibraryError::Io(e))
                if e.kind() == std::io::ErrorKind::NotFound && self.before.is_none() =>
            {
                return Ok(());
            }
            result => result?,
        };
        let backup = format!(".app-depot-{id}.original");
        let staged = format!(".app-depot-{id}.incoming");
        let saved = parent.bytes(&backup)?;
        if saved.is_some() && saved != self.before {
            return Err(invalid("Original backup changed during recovery"));
        }
        let reverse = Self {
            root: self.root.clone(),
            relative: self.relative.clone(),
            before: self.after.clone(),
            after: self.before.clone(),
        };
        let reverse_id = Uuid::from_u128(id.as_u128() ^ (1u128 << 127));
        if parent.bytes(&target)?.is_none() && saved.is_some() {
            parent.rename(&backup, &target)?;
        }
        reverse.apply(reverse_id)?;
        reverse.finish(reverse_id)?;
        if let Some(bytes) = parent.bytes(&backup)? {
            if Some(&bytes) != self.before.as_ref() {
                return Err(invalid("Unexpected backup contents"));
            }
            std::fs::remove_file(parent.path.join(&backup))?;
        }
        if let Some(bytes) = parent.bytes(&staged)? {
            if !self
                .after
                .as_deref()
                .is_some_and(|expected| expected.starts_with(&bytes))
            {
                return Err(invalid("Unexpected staging contents"));
            }
            std::fs::remove_file(parent.path.join(staged))?;
        }
        parent.sync()
    }

    pub fn finish(&self, id: Uuid) -> Result<(), LibraryError> {
        let (parent, target) = Parent::pin(&self.root, &self.relative)?;
        if parent.bytes(&target)? != self.after {
            return Err(invalid("Game file changed before finalization"));
        }
        let backup = format!(".app-depot-{id}.original");
        if let Some(bytes) = parent.bytes(&backup)? {
            if Some(&bytes) != self.before.as_ref() {
                return Err(invalid("Cloud preimage backup changed"));
            }
            std::fs::remove_file(parent.path.join(backup))?;
            parent.sync()?;
        }
        Ok(())
    }
}
use super::{
    capture::{Selection, Source, read},
    ini::{IdentifierCase, Scalar},
    snapshot::{Snapshot, directory_selects},
};
use crate::api::user_data::InventoryKey;
use std::collections::{BTreeMap, BTreeSet};

/// Build full-file preimages, including a single combined patch for a multi-key
/// INI. Only explicitly declared keys can become destinations.
pub(super) fn changes(
    sources: &[Source],
    roots: &BTreeMap<String, PathBuf>,
    local: &Snapshot,
    cloud: &Snapshot,
    deletions: &BTreeSet<InventoryKey>,
) -> Result<Vec<Change>, LibraryError> {
    let all: BTreeSet<_> = local
        .inventory()
        .into_iter()
        .chain(cloud.inventory())
        .map(|e| e.name)
        .collect();
    let mut edits: BTreeMap<(PathBuf, String), Change> = BTreeMap::new();
    for name in all {
        let src = sources
            .iter()
            .find(|s| s.id == name.source)
            .ok_or_else(|| invalid("Revision contains undeclared source"))?;
        let root = roots
            .get(&src.root)
            .ok_or_else(|| invalid("Root not approved on this device"))?;
        let relative = match &src.selection {
            Selection::File if name.key == "file" => src.path.clone(),
            Selection::Files { files } if files.contains(&name.key) => {
                format!("{}/{}", src.path, name.key)
            }
            Selection::Directory {
                depth,
                include,
                exclude,
            } if directory_selects(&name.key, *depth, include, exclude) => {
                format!("{}/{}", src.path, name.key)
            }
            Selection::Ini { properties, .. }
                if properties
                    .iter()
                    .any(|p| format!("{}/{}", p.section, p.key) == name.key) =>
            {
                src.path.clone()
            }
            _ => return Err(invalid("Revision contains a key outside the current scope")),
        };
        let current = local.content(&name);
        let next = cloud.content(&name);
        if next == current {
            continue;
        }
        if next.is_none() && !deletions.contains(&name) {
            return Err(invalid("Missing explicit cloud tombstone"));
        }
        let map_key = (root.clone(), relative.clone());
        if !edits.contains_key(&map_key) {
            let before = read(root, &relative)?;
            edits.insert(
                map_key.clone(),
                Change {
                    root: root.clone(),
                    relative,
                    before: before.clone(),
                    after: before,
                },
            );
        }
        let edit = edits.get_mut(&map_key).unwrap();
        if let Selection::Ini {
            case, properties, ..
        } = &src.selection
        {
            let p = properties
                .iter()
                .find(|p| format!("{}/{}", p.section, p.key) == name.key)
                .unwrap();
            let scalar = Scalar {
                section: &p.section,
                key: &p.key,
                case: if case == "exact" {
                    IdentifierCase::Exact
                } else {
                    IdentifierCase::AsciiInsensitive
                },
                allowed_values: &p.allowed_values,
            };
            let bytes = edit
                .after
                .as_deref()
                .ok_or_else(|| invalid("Game must initialize the INI before restore"))?;
            if scalar.read(bytes).map_err(invalid)? != current {
                return Err(invalid("INI changed since capture"));
            }
            edit.after = Some(scalar.patch(bytes, next).map_err(invalid)?);
        } else {
            if edit.before.as_deref() != current {
                return Err(invalid("File changed since local capture"));
            }
            edit.after = next.map(Vec::from);
        }
    }
    Ok(edits.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rollback_recovers_finalized_and_unpublished_files() {
        let root = tempfile::tempdir().unwrap();
        let change = Change {
            root: root.path().into(),
            relative: "slot".into(),
            before: Some(b"original".to_vec()),
            after: Some(b"new".to_vec()),
        };
        let id = Uuid::new_v4();
        std::fs::write(root.path().join("slot"), b"original").unwrap();
        change.apply(id).unwrap();
        change.finish(id).unwrap();
        change.rollback(id).unwrap();
        change.rollback(id).unwrap();
        assert_eq!(
            std::fs::read(root.path().join("slot")).unwrap(),
            b"original"
        );
    }
    #[test]
    fn completes_partial_verified_stage_on_restart() {
        let root = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let change = Change {
            root: root.path().into(),
            relative: "slot".into(),
            before: None,
            after: Some(b"verified bytes".to_vec()),
        };
        std::fs::write(
            root.path().join(format!(".app-depot-{id}.incoming")),
            b"verified",
        )
        .unwrap();
        change.apply(id).unwrap();
        change.finish(id).unwrap();
        assert_eq!(
            std::fs::read(root.path().join("slot")).unwrap(),
            b"verified bytes"
        );
    }
    #[test]
    fn restores_slot_under_missing_save_directory() {
        let root = tempfile::tempdir().unwrap();
        let change = Change {
            root: root.path().into(),
            relative: "Save/Save1.usa".into(),
            before: None,
            after: Some(b"slot".to_vec()),
        };
        let id = Uuid::new_v4();
        change.apply(id).unwrap();
        change.finish(id).unwrap();
        assert_eq!(
            std::fs::read(root.path().join("Save/Save1.usa")).unwrap(),
            b"slot"
        );
    }
    #[test]
    fn recovers_after_preimage_move_and_preserves_unexpected_target() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path().join("slot");
        let id = Uuid::new_v4();
        let change = Change {
            root: root.path().to_owned(),
            relative: "slot".into(),
            before: Some(b"old".to_vec()),
            after: Some(b"cloud".to_vec()),
        };
        std::fs::write(&p, b"local edit").unwrap();
        assert!(change.apply(id).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"local edit");
        std::fs::write(
            root.path().join(format!(".app-depot-{id}.original")),
            b"old",
        )
        .unwrap();
        std::fs::remove_file(&p).unwrap();
        change.apply(id).unwrap();
        change.apply(id).unwrap();
        change.finish(id).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"cloud");
    }
}
