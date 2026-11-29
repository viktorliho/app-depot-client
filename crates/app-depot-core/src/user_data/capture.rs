//! Capture only declared source keys beneath caller-approved roots.
use super::{
    ini::{IdentifierCase, Scalar},
    snapshot::{Snapshot, directory_selects, portable},
};
use crate::{api::user_data::InventoryKey, library::LibraryError};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Deserialize, Serialize)]
pub struct Source {
    pub id: String,
    pub root: String,
    pub path: String,
    #[serde(flatten)]
    pub selection: Selection,
}
#[derive(Deserialize, Serialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum Selection {
    #[serde(rename = "file")]
    File,
    #[serde(rename = "files")]
    Files { files: Vec<String> },
    #[serde(rename = "directory")]
    Directory {
        depth: u8,
        include: Vec<String>,
        exclude: Vec<String>,
    },
    #[serde(rename = "iniProperties/1")]
    Ini {
        encoding: String,
        case: String,
        properties: Vec<Property>,
    },
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Property {
    pub section: String,
    pub key: String,
    #[serde(default)]
    pub allowed_values: Vec<String>,
}
fn invalid(message: &str) -> LibraryError {
    LibraryError::Invalid(message.into())
}
fn slug(value: &str) -> bool {
    value.len() <= 64
        && value.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn pattern(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !matches!(value, "." | "..")
        && value
            .replace("{digits}", "0")
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-*? ".contains(&b))
}
fn property_name(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 128
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-[]".contains(&b))
}

impl Source {
    pub fn validate(&self) -> Result<(), LibraryError> {
        if !slug(&self.id) || !portable(&self.path) {
            return Err(invalid("Unsafe cloud source"));
        }
        let valid = match &self.selection {
            Selection::File => true,
            Selection::Files { files } => {
                let mut paths = HashSet::new();
                !files.is_empty()
                    && files.len() <= 256
                    && files
                        .iter()
                        .all(|f| portable(f) && paths.insert(f.to_ascii_lowercase()))
            }
            Selection::Directory {
                depth,
                include,
                exclude,
            } => {
                *depth <= 8
                    && !include.is_empty()
                    && include.len() + exclude.len() <= 32
                    && include.iter().chain(exclude).all(|s| pattern(s))
            }
            Selection::Ini {
                case,
                encoding,
                properties,
            } => {
                let mut keys = HashSet::new();
                encoding == "utf8-bom-optional"
                    && matches!(case.as_str(), "exact" | "ascii-insensitive")
                    && !properties.is_empty()
                    && properties.len() <= 128
                    && properties.iter().all(|p| {
                        let key = format!("{}/{}", p.section, p.key);
                        property_name(&p.section)
                            && property_name(&p.key)
                            && keys.insert(if case == "exact" {
                                key
                            } else {
                                key.to_ascii_lowercase()
                            })
                            && p.allowed_values.len() <= 64
                            && p.allowed_values
                                .iter()
                                .all(|v| v.len() <= 1024 && !v.chars().any(char::is_control))
                    })
            }
        };
        if !valid {
            return Err(invalid("Unsupported or ambiguous cloud selector"));
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn open(root: &Path, relative: &str, dir: bool) -> Result<File, LibraryError> {
    crate::launch::open_nofollow(root, relative, dir)
}
#[cfg(windows)]
fn open(root: &Path, relative: &str, dir: bool) -> Result<File, LibraryError> {
    if dir {
        return Ok(
            crate::windows_fs::cloud_directory_chain(&root.join(relative))?
                .pop()
                .expect("root directory handle"),
        );
    }
    Ok(crate::windows_fs::cloud_file(&root.join(relative))?)
}
#[cfg(not(any(target_os = "linux", windows)))]
fn open(_: &Path, _: &str, _: bool) -> Result<File, LibraryError> {
    Err(invalid("Unsupported cloud filesystem"))
}
#[cfg(any(target_os = "linux", windows))]
pub(super) fn pristine(
    root: &Path,
    relative: &str,
    allow_empty_directory: bool,
) -> Result<bool, LibraryError> {
    open(root, "", true)?;
    #[cfg(target_os = "linux")]
    let directory = open(root, relative, true);
    #[cfg(windows)]
    let directory =
        crate::windows_fs::cloud_directory_chain(&root.join(relative)).map_err(LibraryError::from);
    let handle = match directory {
        Ok(dir) => dir,
        Err(LibraryError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(LibraryError::Io(e)) if e.kind() == std::io::ErrorKind::NotADirectory => {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    #[cfg(target_os = "linux")]
    let anchored = {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()))
    };
    #[cfg(windows)]
    let anchored = root.join(relative);
    let empty = allow_empty_directory && std::fs::read_dir(anchored)?.next().transpose()?.is_none();
    drop(handle);
    Ok(empty)
}
fn optional<T>(result: Result<T, LibraryError>) -> Result<Option<T>, LibraryError> {
    match result {
        Err(LibraryError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        r => r.map(Some),
    }
}
pub(super) fn read(root: &Path, path: &str) -> Result<Option<Vec<u8>>, LibraryError> {
    let Some(mut f) = optional(open(root, path, false))? else {
        return Ok(None);
    };
    let m = f.metadata()?;
    if !m.is_file() || m.len() > 8 * 1024 * 1024 {
        return Err(invalid("Cloud entry is not a supported regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if m.nlink() != 1 {
            return Err(invalid("Cloud entry has multiple links"));
        }
    }
    let mut bytes = Vec::new();
    (&mut f).take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    let after = f.metadata()?;
    if m.len() != bytes.len() as u64
        || m.len() != after.len()
        || m.modified()? != after.modified()?
    {
        return Err(invalid("File changed during capture"));
    }
    Ok(Some(bytes))
}

fn directory(
    root: &Path,
    src: &Source,
    result: &mut Snapshot,
    depth: u8,
    include: &[String],
    exclude: &[String],
) -> Result<(), LibraryError> {
    let mut pending = vec![(String::new(), 0u8)];
    let mut visited = 0usize;
    while let Some((prefix, level)) = pending.pop() {
        let directory = if prefix.is_empty() {
            src.path.clone()
        } else {
            format!("{}/{}", src.path, prefix)
        };
        #[cfg(windows)]
        let handle = optional(
            crate::windows_fs::cloud_directory_chain(&root.join(&directory))
                .map_err(LibraryError::from),
        )?;
        #[cfg(not(windows))]
        let handle = optional(open(root, &directory, true))?;
        let Some(handle) = handle else {
            if prefix.is_empty() {
                continue;
            }
            return Err(invalid("Directory changed during capture"));
        };
        #[cfg(target_os = "linux")]
        let anchored = {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()))
        };
        #[cfg(not(target_os = "linux"))]
        let anchored = root.join(&directory);
        let mut folded = HashSet::new();
        for item in std::fs::read_dir(anchored)? {
            visited += 1;
            if visited > 65536 {
                return Err(invalid("Directory exceeds local enumeration limit"));
            }
            let item = item?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| invalid("Nonportable filename"))?;
            let key = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if !portable(&key) || !folded.insert(name.to_ascii_lowercase()) {
                return Err(invalid("Nonportable or colliding directory entry"));
            }
            let ty = item.file_type()?;
            if ty.is_symlink() {
                return Err(invalid("Symlink inside selected directory"));
            }
            if ty.is_dir() {
                if level < depth {
                    pending.push((key, level + 1));
                }
            } else if directory_selects(&key, depth, include, exclude) {
                let bytes = read(root, &format!("{}/{key}", src.path))?
                    .ok_or_else(|| invalid("File disappeared during capture"))?;
                result
                    .insert(
                        InventoryKey {
                            source: src.id.clone(),
                            key,
                        },
                        bytes,
                    )
                    .map_err(invalid)?;
            }
        }
        drop(handle);
    }
    Ok(())
}

pub fn capture(
    sources: &[Source],
    roots: &BTreeMap<String, PathBuf>,
) -> Result<Snapshot, LibraryError> {
    let mut result = Snapshot::default();
    let mut seen = HashSet::new();
    if sources.is_empty() || sources.len() > 32 {
        return Err(invalid("Invalid source count"));
    }
    for src in sources {
        src.validate()?;
        if !seen.insert(&src.id) {
            return Err(invalid("Duplicate cloud source"));
        }
        let root = roots
            .get(&src.root)
            .ok_or_else(|| invalid("Cloud root requires local approval"))?;
        // A missing or disconnected root cannot establish a complete empty snapshot.
        open(root, "", true)?;
        let mut add = |key: String, bytes: Vec<u8>| {
            result
                .insert(
                    InventoryKey {
                        source: src.id.clone(),
                        key,
                    },
                    bytes,
                )
                .map_err(invalid)
        };
        match &src.selection {
            Selection::File => {
                if let Some(bytes) = read(root, &src.path)? {
                    add("file".into(), bytes)?;
                }
            }
            Selection::Files { files } => {
                for file in files {
                    if let Some(bytes) = read(root, &format!("{}/{file}", src.path))? {
                        add(file.clone(), bytes)?;
                    }
                }
            }
            Selection::Directory {
                depth,
                include,
                exclude,
            } => directory(root, src, &mut result, *depth, include, exclude)?,
            Selection::Ini {
                case, properties, ..
            } => {
                if let Some(bytes) = read(root, &src.path)? {
                    for p in properties {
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
                        if let Some(value) = scalar.read(&bytes).map_err(invalid)? {
                            add(format!("{}/{}", p.section, p.key), value.into())?;
                        }
                    }
                }
            }
        }
    }
    Ok(result)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;
    #[test]
    fn real_slot_selector_and_structured_controls_keep_only_declared_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let save = root.join("Save");
        std::fs::create_dir(&save).unwrap();
        std::fs::write(save.join("Save9.usa"), b"fixture").unwrap();
        std::fs::write(save.join("Save.tmp"), b"not a save").unwrap();
        std::fs::write(
            root.join("User.ini"),
            b"\xef\xbb\xbf;local\r\n[Engine.Input]\r\nSpace=Jump\r\nOther=private\r\n",
        )
        .unwrap();
        let sources:Vec<Source>=serde_json::from_value(json!([
            {"id":"slots","path":"Save","root":"install","type":"directory","depth":0,"include":["Save{digits}.usa"],"exclude":["Save.tmp"]},
            {"id":"key","path":"User.ini","root":"install","type":"iniProperties/1","case":"exact","encoding":"utf8-bom-optional","properties":[{"section":"Engine.Input","key":"Space","allowedValues":["Jump"]}]}
        ])).unwrap();
        let roots = BTreeMap::from([("install".into(), root.into())]);
        let result = capture(&sources, &roots).unwrap();
        let inv = result.inventory();
        assert_eq!(inv.len(), 2);
        assert_eq!(result.content(&inv[0].name), Some(&b"Jump"[..]));
        assert_eq!(inv[1].name.key, "Save9.usa");
        symlink(root.join("User.ini"), save.join("Save0.usa")).unwrap();
        assert!(capture(&sources, &roots).is_err());
    }
}
