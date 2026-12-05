//! Explicit SteamOS fallback. Anchor operations to the opened credential directory.
use super::{SecretError, valid_ref, valid_token};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use uuid::Uuid;

fn directory() -> Result<File, SecretError> {
    let home = directories::BaseDirs::new().ok_or(SecretError::Unavailable)?;
    let dir = home.home_dir().join(".app-depot-device-credentials");
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(_) => return Err(SecretError::Unavailable),
    }
    let fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .map_err(|_| SecretError::Unavailable)?;
    let meta = fd.metadata().map_err(|_| SecretError::Unavailable)?;
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(SecretError::Unavailable);
    }
    Ok(fd)
}
fn entry(dir: &File, id: &str) -> Result<PathBuf, SecretError> {
    if !valid_ref(id) {
        return Err(SecretError::Invalid);
    }
    Ok(Path::new("/proc/self/fd")
        .join(dir.as_raw_fd().to_string())
        .join(id))
}
pub(super) fn get(id: &str) -> Result<String, SecretError> {
    let dir = directory()?;
    let fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(entry(&dir, id)?)
        .map_err(|_| SecretError::Missing)?;
    let meta = fd.metadata().map_err(|_| SecretError::Unavailable)?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > 16384
    {
        return Err(SecretError::Invalid);
    }
    let mut value = String::new();
    fd.take(16385)
        .read_to_string(&mut value)
        .map_err(|_| SecretError::Invalid)?;
    if value.len() > 16384 || !valid_token(&value) {
        return Err(SecretError::Invalid);
    }
    Ok(value)
}
pub(super) fn put(token: &str) -> Result<String, SecretError> {
    if !valid_token(token) || token.len() > 16384 {
        return Err(SecretError::Invalid);
    }
    let dir = directory()?;
    let id = Uuid::new_v4().to_string();
    let dest = entry(&dir, &id)?;
    let tmp = entry(&dir, &Uuid::new_v4().to_string())?;
    let mut fd = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|_| SecretError::Unavailable)?;
    let result = (|| {
        fd.write_all(token.as_bytes())?;
        fd.sync_all()?;
        fs::rename(&tmp, &dest)?;
        dir.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(SecretError::Unavailable);
    }
    Ok(format!("file:{id}"))
}
pub(super) fn delete(id: &str) -> Result<(), SecretError> {
    let dir = directory()?;
    match fs::remove_file(entry(&dir, id)?) {
        Ok(()) => dir.sync_all().map_err(|_| SecretError::Unavailable),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(SecretError::Missing),
        Err(_) => Err(SecretError::Unavailable),
    }
}
