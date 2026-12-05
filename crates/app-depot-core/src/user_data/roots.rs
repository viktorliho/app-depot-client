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
    let (drive, relative) = guest_registry_path(&registry, name)?;
    // Follow only the registered drive alias. Never use a host mount or a
    // symlink below the prefix-owned drive as filesystem authority.
    crate::launch::open_nofollow(prefix, "dosdevices", true)?;
    let alias = prefix.join("dosdevices").join(format!("{drive}:"));
    let mapped = std::fs::canonicalize(alias)?;
    let approved = prefix.join("drive_c");
    let within = mapped
        .strip_prefix(&approved)
        .map_err(|_| invalid("Wine shell folder drive is outside the approved prefix volume"))?;
    crate::launch::open_nofollow(prefix, "drive_c", true)?;
    Ok(approved.join(within).join(relative))
}
#[cfg(target_os = "linux")]
fn guest_registry_path(registry: &str, name: &str) -> Result<(char, PathBuf), LibraryError> {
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
            if drive.len() != 1
                || !drive.as_bytes()[0].is_ascii_alphabetic()
                || !portable(relative)
                || relative.contains('%')
                || result.is_some()
            {
                return Err(invalid(
                    "Wine shell folder outside approved prefix or ambiguous",
                ));
            }
            result = Some((
                char::from(drive.as_bytes()[0]).to_ascii_lowercase(),
                PathBuf::from(relative),
            ));
        }
    }
    result.ok_or_else(|| invalid("Wine prefix has no resolved shell folder"))
}
#[cfg(windows)]
fn saved_games() -> Result<PathBuf, LibraryError> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_SavedGames, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath},
    };
    let mut path = std::ptr::null_mut();
    // SAFETY: the API allocates a NUL-terminated UTF-16 string with the
    // COM allocator. The current user's registered folder is requested.
    unsafe {
        let hr = SHGetKnownFolderPath(
            &FOLDERID_SavedGames,
            KF_FLAG_DONT_VERIFY as u32,
            std::ptr::null_mut(),
            &mut path,
        );
        let result = if hr < 0 || path.is_null() {
            Err(invalid("Windows Saved Games unavailable"))
        } else {
            let mut len = 0;
            while *path.add(len) != 0 {
                len += 1;
            }
            Ok(PathBuf::from(std::ffi::OsString::from_wide(
                std::slice::from_raw_parts(path, len),
            )))
        };
        CoTaskMemFree(path.cast());
        result
    }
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
            (
                "observed",
                "winDocuments" | "winLocalAppData" | "winRoamingAppData" | "winSavedGames",
            ) if windows && src.path.contains('/') => {
                #[cfg(target_os = "linux")]
                {
                    let name = match src.root.as_str() {
                        "winDocuments" => "Personal",
                        "winLocalAppData" => "Local AppData",
                        "winSavedGames" => "{4C5C32FF-BB9D-43B0-B5B4-2D72E54EAAA4}",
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
                        "winSavedGames" => saved_games()?,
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
fn fixture_drives(prefix: &Path) {
    std::fs::create_dir(prefix.join("dosdevices")).unwrap();
    std::fs::create_dir(prefix.join("drive_c")).unwrap();
    for drive in ["c:", "d:"] {
        std::os::unix::fs::symlink("../drive_c", prefix.join("dosdevices").join(drive)).unwrap();
    }
    std::os::unix::fs::symlink("/", prefix.join("dosdevices/z:")).unwrap();
}
#[cfg(all(target_os = "linux", test))]
mod tests {
    use super::*;
    #[test]
    fn saved_games_uses_registered_folder_and_rejects_unsafe_paths() {
        let folder = "{4C5C32FF-BB9D-43B0-B5B4-2D72E54EAAA4}";
        let registry = r#"[Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Shell Folders] 178
"{4C5C32FF-BB9D-43B0-B5B4-2D72E54EAAA4}"="C:\\users\\other-user\\Custom Saves"
"#;
        assert_eq!(
            guest_registry_path(registry, folder).unwrap().1,
            Path::new("users/other-user/Custom Saves")
        );
        for bad in [
            registry.replace("C:", "BAD:"),
            registry.replace("other-user", ".."),
            registry.replace("other-user", "%USERNAME%"),
            registry.replace(folder, "Personal"),
            registry.replace("C:", "relative"),
        ] {
            assert!(guest_registry_path(&bad, folder).is_err());
        }
        let prefix = tempfile::tempdir().unwrap();
        fixture_drives(prefix.path());
        std::fs::write(prefix.path().join("user.reg"), registry.replace("C:", "Z:")).unwrap();
        assert!(guest_folder(prefix.path(), folder).is_err());
        std::fs::write(prefix.path().join("user.reg"), registry.replace("C:", "D:")).unwrap();
        let sources: Vec<Source> = serde_json::from_value(serde_json::json!([{
            "id":"saves","root":"winSavedGames","path":"Nightdive Studios/DOOM/saves",
            "type":"directory","depth":0,"include":["*.sav"],"exclude":[]
        }]))
        .unwrap();
        let roots = resolve(
            &sources,
            "observed",
            "windows/x86_64",
            prefix.path(),
            prefix.path(),
            Some(prefix.path()),
        )
        .unwrap();
        assert_eq!(
            roots["winSavedGames"],
            prefix.path().join("drive_c/users/other-user/Custom Saves")
        );
        let save = roots["winSavedGames"].join("Nightdive Studios/DOOM/saves");
        std::fs::create_dir_all(&save).unwrap();
        std::fs::write(save.join("quick.sav"), b"synthetic save").unwrap();
        std::fs::write(save.join("log.txt"), b"excluded").unwrap();
        let inventory = super::super::capture::capture(&sources, &roots)
            .unwrap()
            .inventory();
        assert_eq!(inventory.len(), 1);
        assert_eq!(inventory[0].name.key, "quick.sav");
        // Unsupported roots must not become empty inventories (including on
        // older clients when the server introduces another portable root).
        let mut unsupported: Vec<Source> =
            serde_json::from_value(serde_json::to_value(&sources).unwrap()).unwrap();
        unsupported[0].root = "winFutureFolder".into();
        assert!(
            resolve(
                &unsupported,
                "observed",
                "windows/x86_64",
                prefix.path(),
                prefix.path(),
                Some(prefix.path())
            )
            .is_err()
        );
        std::os::unix::fs::symlink(save.join("quick.sav"), save.join("copy.sav")).unwrap();
        assert!(super::super::capture::capture(&sources, &roots).is_err());
        assert_eq!(
            std::fs::read(save.join("quick.sav")).unwrap(),
            b"synthetic save"
        );
    }

    #[test]
    fn windows_guest_uses_registry_value_and_rejects_host_drive() {
        let prefix = r#"[Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Shell Folders] 178
"Personal"="C:\\users\\steamuser\\My Documents"
"#;
        assert_eq!(
            guest_registry_path(prefix, "Personal").unwrap().1,
            Path::new("users/steamuser/My Documents")
        );
        assert_eq!(
            guest_registry_path(&prefix.replace("C:", "D:"), "Personal")
                .unwrap()
                .0,
            'd'
        );
        assert!(guest_registry_path(&prefix.replace("users", ".."), "Personal").is_err());
    }
}

#[cfg(all(windows, test))]
mod windows_tests {
    #[test]
    fn saved_games_resolves_registered_current_user_folder() {
        let known = super::saved_games().unwrap();
        assert!(known.is_absolute());
        let sources: Vec<super::Source> = serde_json::from_value(serde_json::json!([{
            "id":"saves","root":"winSavedGames","path":"Nightdive Studios/DOOM/saves",
            "type":"directory","depth":0,"include":["*.sav"],"exclude":[]
        }]))
        .unwrap();
        let roots =
            super::resolve(&sources, "observed", "windows/x86_64", &known, &known, None).unwrap();
        assert_eq!(roots["winSavedGames"], known);
    }
}

#[cfg(test)]
mod portability_tests {
    use super::*;
    use crate::user_data::{apply::changes, capture::capture};
    use std::fs;

    #[test]
    fn windows_progress_round_trips_between_distinct_local_layouts() {
        let temp = tempfile::tempdir().unwrap();
        let sources: Vec<Source> = serde_json::from_value(serde_json::json!([{
            "id":"saves","root":"winDocuments","path":"My Games/Fixture/Saves",
            "type":"directory","depth":1,"include":["slot{digits}.osg"],"exclude":[]
        }]))
        .unwrap();
        let mut devices = Vec::new();
        for name in ["desktop", "handheld", "wine", "windows"] {
            let prefix = temp.path().join(name);
            fs::create_dir(&prefix).unwrap();
            #[cfg(target_os = "linux")]
            let roots = {
                assert!(
                    resolve(
                        &sources,
                        "observed",
                        "windows/x86_64",
                        &prefix,
                        &prefix,
                        Some(&prefix)
                    )
                    .is_err()
                );
                let registry = format!(
                    r#"[Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Shell Folders]
"Personal"="C:\\users\\{name}\\Documents"
"#
                );
                fixture_drives(&prefix);
                fs::write(prefix.join("user.reg"), registry).unwrap();
                resolve(
                    &sources,
                    "observed",
                    "windows/x86_64",
                    &prefix,
                    &prefix,
                    Some(&prefix),
                )
                .unwrap()
            };
            #[cfg(windows)]
            let roots = {
                let native = resolve(
                    &sources,
                    "observed",
                    "windows/x86_64",
                    &prefix,
                    &prefix,
                    None,
                )
                .unwrap();
                assert!(native["winDocuments"].is_absolute());
                // Never write into the runner's real Documents folder.
                BTreeMap::from([("winDocuments".into(), prefix.join("Documents"))])
            };
            fs::create_dir_all(&roots[&sources[0].root]).unwrap();
            devices.push(roots);
        }
        let relative = Path::new("My Games/Fixture/Saves/campaign/slot1.osg");
        for (sender, source) in devices.iter().enumerate() {
            let file = source["winDocuments"].join(relative);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, format!("checkpoint {sender}")).unwrap();
            let cloud = capture(&sources, source).unwrap();
            assert_eq!(cloud.inventory()[0].name.key, "campaign/slot1.osg");
            for target in &devices {
                let local = capture(&sources, target).unwrap();
                for edit in changes(&sources, target, &local, &cloud, &Default::default()).unwrap()
                {
                    let journal_id = uuid::Uuid::new_v4();
                    edit.apply(journal_id).unwrap();
                    edit.finish(journal_id).unwrap();
                }
                assert_eq!(
                    capture(&sources, target).unwrap().inventory(),
                    cloud.inventory()
                );
            }
        }
    }
}

#[cfg(test)]
fn write_test_checkpoint(path: &Path, snapshot: &super::snapshot::Snapshot) {
    let entries = snapshot.inventory();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.name.key, "campaign/slot4.osg");
    let body = (entry, snapshot.content(&entry.name).unwrap());
    std::fs::write(path, serde_json::to_vec(&body).unwrap()).unwrap();
}

#[cfg(test)]
fn read_test_checkpoint(path: &Path) -> super::snapshot::Snapshot {
    let (entry, bytes): (crate::api::user_data::Entry, Vec<u8>) =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(entry.name.source, "slots");
    assert_eq!(entry.name.key, "campaign/slot4.osg");
    let mut snapshot = super::snapshot::Snapshot::default();
    snapshot.insert(entry.name.clone(), bytes).unwrap();
    assert_eq!(snapshot.inventory(), [entry]);
    snapshot
}

#[cfg(all(test, windows))]
#[test]
#[ignore = "requires an explicitly selected synthetic checkpoint exchange directory"]
fn native_windows_checkpoint_exchange() {
    use super::{apply::changes, capture::capture};
    let exchange = PathBuf::from(std::env::var_os("APP_DEPOT_TEST_CLOUD_EXCHANGE").unwrap());
    let sources = |path: &str| -> Vec<Source> {
        serde_json::from_value(serde_json::json!([{
            "id":"slots","root":"winDocuments","path":path,
            "type":"directory","depth":1,"include":["slot{digits}.osg"],"exclude":[]
        }]))
        .unwrap()
    };
    let roots = resolve(
        &sources("Fixture/Saves"),
        "observed",
        "windows/x86_64",
        &exchange,
        &exchange,
        None,
    )
    .unwrap();
    // Only the disposable runner's unique test directory is written or removed.
    let fixture = tempfile::Builder::new()
        .prefix("AppDepotFixture-")
        .tempdir_in(&roots["winDocuments"])
        .unwrap();
    let folder = fixture.path().file_name().unwrap().to_str().unwrap();
    let sources = sources(&format!("{folder}/Saves"));
    let local_path = fixture.path().join("Saves/campaign/slot4.osg");
    if std::env::var_os("APP_DEPOT_TEST_CLOUD_RECEIVE").is_some() {
        for sender in [0, 1, 2, 4] {
            let snapshot = read_test_checkpoint(&exchange.join(format!("guest-{sender}.json")));
            let current = capture(&sources, &roots).unwrap();
            for edit in changes(&sources, &roots, &current, &snapshot, &Default::default()).unwrap()
            {
                let id = uuid::Uuid::new_v4();
                edit.apply(id).unwrap();
                edit.finish(id).unwrap();
            }
            assert_eq!(
                std::fs::read(&local_path).unwrap(),
                format!("checkpoint {sender}").as_bytes()
            );
            assert_eq!(
                capture(&sources, &roots).unwrap().inventory(),
                snapshot.inventory()
            );
        }
    } else {
        std::fs::create_dir_all(local_path.parent().unwrap()).unwrap();
        std::fs::write(&local_path, b"checkpoint from native Windows").unwrap();
        write_test_checkpoint(
            &exchange.join("native.json"),
            &capture(&sources, &roots).unwrap(),
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
#[ignore = "requires disposable loopback Server and five device sessions"]
fn portable_device_transfers() {
    use super::{apply::changes, capture::capture, snapshot::Snapshot};
    use crate::api::{
        ApiClient,
        user_data::{Entry, Environment, Publication, Stream, Upload},
    };
    use std::fs;
    use uuid::Uuid;

    let setting = |name: &str| std::env::var(format!("APP_DEPOT_TEST_CLOUD_{name}")).unwrap();
    let origin = setting("ORIGIN");
    assert_eq!(
        url::Url::parse(&origin).unwrap().host_str(),
        Some("127.0.0.1")
    );
    let server = setting("SERVER").parse().unwrap();
    let user = setting("USER").parse().unwrap();
    let app = setting("APP");
    let sessions: Vec<String> = serde_json::from_str(&setting("SESSIONS")).unwrap();
    assert_eq!(sessions.len(), 5);
    let temp = tempfile::tempdir().unwrap();
    let mut devices = Vec::new();
    let stream = Stream {
        app: &app,
        group: "progress",
        format: "data",
    };
    for ((name, runtime), session) in [
        ("desktop", "proton"),
        ("handheld", "proton"),
        ("custom-wine", "wine"),
        ("windows", "native"),
        ("linux", "native"),
    ]
    .into_iter()
    .zip(sessions)
    {
        let client = ApiClient::new(&origin, Some(session), false).unwrap();
        let env = Environment {
            target_platform: if name == "linux" {
                "linux/x86_64"
            } else {
                "windows/x86_64"
            }
            .into(),
            release_id: setting(if name == "linux" {
                "LINUX_RELEASE"
            } else {
                "RELEASE"
            }),
            runtime: runtime.into(),
            host_platform: if name == "windows" {
                "windows/x86_64"
            } else {
                "linux/x86_64"
            }
            .into(),
        };
        let plans = client
            .user_data(server, user)
            .unwrap()
            .declaration(&app, &env)
            .unwrap();
        let plan = &plans["groups"][0];
        assert_eq!(plan["policyState"], "enabledByDefault");
        assert_eq!(plan["groupId"], stream.group);
        assert_eq!(plan["binding"]["formatId"], stream.format);
        let sources: Vec<Source> =
            serde_json::from_value(plan["binding"]["sources"].clone()).unwrap();
        let prefix = temp.path().join(name);
        fs::create_dir(&prefix).unwrap();
        let roots = if name == "linux" {
            resolve(&sources, "observed", "linux/x86_64", &prefix, &prefix, None).unwrap()
        } else if name == "windows" {
            // Native known-folder lookup is covered on the Windows CI host.
            BTreeMap::from([("winDocuments".into(), prefix.join("Documents"))])
        } else {
            let registry = format!(
                r#"[Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Shell Folders]
"Personal"="C:\\users\\{name}\\Docs"
"#
            );
            fixture_drives(&prefix);
            fs::write(prefix.join("user.reg"), registry).unwrap();
            resolve(
                &sources,
                "observed",
                "windows/x86_64",
                &prefix,
                &prefix,
                Some(&prefix),
            )
            .unwrap()
        };
        fs::create_dir_all(&roots[&sources[0].root]).unwrap();
        devices.push((
            client,
            env,
            plan["scopeDigest"].as_str().unwrap().to_owned(),
            sources,
            roots,
        ));
    }
    let exchange = std::env::var_os("APP_DEPOT_TEST_CLOUD_EXCHANGE").map(PathBuf::from);
    let mut base = None;
    for (index, (client, env, scope, sources, roots)) in devices.iter().enumerate() {
        let path = roots[&sources[0].root]
            .join(&sources[0].path)
            .join("campaign/slot4.osg");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        if env.host_platform == "windows/x86_64"
            && let Some(exchange) = &exchange
        {
            let native = read_test_checkpoint(&exchange.join("native.json"));
            let key = &native.inventory()[0].name;
            fs::write(path, native.content(key).unwrap()).unwrap();
        } else {
            fs::write(path, format!("checkpoint {index}")).unwrap();
        }
        let local = capture(sources, roots).unwrap();
        let store = client.user_data(server, user).unwrap();
        let request = Upload {
            env: env.clone(),
            scope_digest: scope.clone(),
            base_revision: base,
            inventory: local.inventory(),
            deleted: vec![],
        };
        let up = store.prepare(&stream, Uuid::new_v4(), &request).unwrap();
        for i in up.missing {
            let entry = &request.inventory[i];
            store
                .send_entry(
                    &stream,
                    &up.upload_id,
                    i,
                    entry,
                    local.content(&entry.name).unwrap(),
                )
                .unwrap();
        }
        let Publication::Published { revision_id, .. } =
            store.commit(&stream, &up.upload_id).unwrap()
        else {
            panic!("expected new checkpoint")
        };
        for (reader, target_env, _, sources, roots) in &devices {
            let remote = reader.user_data(server, user).unwrap();
            assert_eq!(remote.head(&stream).unwrap()["head"]["id"], revision_id);
            let revision = remote.revision(&stream, &revision_id).unwrap();
            let entries: Vec<Entry> =
                serde_json::from_value(revision["inventory"].clone()).unwrap();
            let mut downloaded = Snapshot::default();
            for (i, entry) in entries.iter().enumerate() {
                downloaded
                    .insert(
                        entry.name.clone(),
                        remote.content(&stream, &revision_id, i, entry).unwrap(),
                    )
                    .unwrap();
            }
            if target_env.host_platform == "windows/x86_64"
                && env.host_platform != "windows/x86_64"
                && let Some(exchange) = &exchange
            {
                write_test_checkpoint(&exchange.join(format!("guest-{index}.json")), &downloaded);
            }
            let current = capture(sources, roots).unwrap();
            for edit in changes(sources, roots, &current, &downloaded, &Default::default()).unwrap()
            {
                let id = Uuid::new_v4();
                edit.apply(id).unwrap();
                edit.finish(id).unwrap();
            }
            assert_eq!(
                capture(sources, roots).unwrap().inventory(),
                request.inventory
            );
        }
        base = Some(revision_id);
    }
}
