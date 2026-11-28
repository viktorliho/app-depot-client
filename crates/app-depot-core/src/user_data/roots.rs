//! Resolve only known folder names appropriate to the installed execution environment.
use super::capture::Source;
#[cfg(target_os = "linux")]
use super::snapshot::portable;
use crate::library::LibraryError;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
fn invalid(msg: &str) -> LibraryError {
    LibraryError::Invalid(msg.into())
}

#[cfg(target_os = "linux")]
fn guest_folder(prefix: &Path, name: &str) -> Result<PathBuf, LibraryError> {
    use std::io::Read;
    let mut registry = String::new();
    let file = crate::launch::open_nofollow(prefix, "user.reg", false)?;
    if !file.metadata()?.is_file() || file.metadata()?.len() > 16 * 1024 * 1024 {
        return Err(invalid("Invalid Wine user registry"));
    }
    file.take(16 * 1024 * 1024 + 1)
        .read_to_string(&mut registry)?;
    if registry.len() > 16 * 1024 * 1024 {
        return Err(invalid("Wine user registry too large"));
    }
    let relative = guest_registry_path(&registry, name)?;
    Ok(prefix.join("drive_c").join(relative))
}
#[cfg(target_os = "linux")]
fn guest_registry_path(registry: &str, name: &str) -> Result<PathBuf, LibraryError> {
    let mut selected = false;
    let mut section_seen = false;
    let mut result = None;
    for line in registry.lines() {
        if line.starts_with('[') {
            selected = line.split_once(']').is_some_and(|(header, _)| {
                header.eq_ignore_ascii_case(
                    r"[Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Shell Folders",
                )
            });
            if selected && section_seen {
                return Err(invalid("Ambiguous Wine shell folders"));
            }
            section_seen |= selected;
        } else if selected
            && let Some((key, value)) = line.split_once('=')
            && key.eq_ignore_ascii_case(&format!("\"{name}\""))
        {
            let v = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .ok_or_else(|| invalid("Unsupported Wine shell folder type"))?;
            let v = v.replace(r"\\", "/");
            let (drive, relative) = v
                .split_once(":/")
                .ok_or_else(|| invalid("Unresolved Wine shell folder"))?;
            if !drive.eq_ignore_ascii_case("C")
                || !portable(relative)
                || relative.contains('%')
                || result.is_some()
            {
                return Err(invalid(
                    "Wine shell folder outside approved prefix or ambiguous",
                ));
            }
            result = Some(PathBuf::from(relative));
        }
    }
    result.ok_or_else(|| invalid("Wine prefix has no resolved shell folder"))
}
pub(super) fn resolve(
    sources: &[Source],
    mode: &str,
    platform: &str,
    install: &Path,
    managed: &Path,
    _prefix: Option<&Path>,
) -> Result<BTreeMap<String, PathBuf>, LibraryError> {
    let mut roots = BTreeMap::new();
    for src in sources {
        src.validate()?;
        let windows = platform.starts_with("windows/");
        let linux = platform.starts_with("linux/");
        let home =
            directories::BaseDirs::new().ok_or_else(|| invalid("No local user directories"))?;
        let local = match (mode, src.root.as_str()) {
            ("managed", "managedAppData") => managed.to_owned(),
            ("observed", "install") => install.to_owned(),
            ("observed", "gameHome" | "xdgConfig" | "xdgData")
                if linux && cfg!(target_os = "linux") =>
            {
                let (subdir, _) = src
                    .path
                    .split_once('/')
                    .ok_or_else(|| invalid("Approve a specific application directory"))?;
                if matches!(
                    subdir,
                    ".ssh"
                        | ".gnupg"
                        | ".config"
                        | ".local"
                        | ".aws"
                        | ".kube"
                        | ".mozilla"
                        | ".password-store"
                ) {
                    return Err(invalid("Protected home directory"));
                }
                match src.root.as_str() {
                    "gameHome" => home.home_dir(),
                    "xdgConfig" => home.config_dir(),
                    _ => home.data_dir(),
                }
                .to_owned()
            }
            ("observed", "winDocuments" | "winLocalAppData" | "winRoamingAppData")
                if windows && src.path.contains('/') =>
            {
                #[cfg(target_os = "linux")]
                {
                    let name = match src.root.as_str() {
                        "winDocuments" => "Personal",
                        "winLocalAppData" => "Local AppData",
                        _ => "AppData",
                    };
                    guest_folder(
                        _prefix.ok_or_else(|| invalid("No bound Windows prefix"))?,
                        name,
                    )?
                }
                #[cfg(windows)]
                {
                    match src.root.as_str() {
                        "winDocuments" => directories::UserDirs::new()
                            .and_then(|d| d.document_dir().map(Path::to_owned))
                            .ok_or_else(|| invalid("Windows Documents unavailable"))?,
                        "winLocalAppData" => home.data_local_dir().to_owned(),
                        _ => home.data_dir().to_owned(),
                    }
                }
                #[cfg(not(any(windows, target_os = "linux")))]
                {
                    return Err(invalid("Windows environment unavailable"));
                }
            }
            _ => return Err(invalid("Unknown or incompatible portable root")),
        };
        if !local.is_absolute() {
            return Err(invalid("Portable root resolved to a relative path"));
        }
        roots.insert(src.root.clone(), local);
    }
    let mut paths = Vec::<PathBuf>::new();
    for src in sources {
        let path = roots[&src.root].join(&src.path);
        let folded = PathBuf::from(
            path.to_str()
                .ok_or_else(|| invalid("Unsupported cloud root encoding"))?
                .to_ascii_lowercase(),
        );
        if paths
            .iter()
            .any(|p| p.starts_with(&folded) || folded.starts_with(p))
        {
            return Err(invalid("Overlapping local source directories"));
        }
        paths.push(folded);
    }
    Ok(roots)
}
#[cfg(all(target_os = "linux", test))]
mod tests {
    use super::*;
    #[test]
    fn windows_guest_uses_registry_value_and_rejects_host_drive() {
        let prefix = r#"[Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Shell Folders] 178
"Personal"="C:\\users\\steamuser\\My Documents"
"#;
        assert_eq!(
            guest_registry_path(prefix, "Personal").unwrap(),
            Path::new("users/steamuser/My Documents")
        );
        assert!(guest_registry_path(&prefix.replace("C:", "Z:"), "Personal").is_err());
        assert!(guest_registry_path(&prefix.replace("users", ".."), "Personal").is_err());
    }
}
