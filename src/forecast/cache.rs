use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    env,
    fs::{DirBuilder, File},
    io::Read,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub(super) fn directory() -> Result<PathBuf> {
    let path = match env::var_os("NEO_CACHE_DIR") {
        Some(path) => PathBuf::from(path),
        None => {
            PathBuf::from(env::var_os("HOME").context("HOME is unset")?).join("Library/Caches/neo")
        }
    };
    ensure!(path.is_absolute(), "NEO_CACHE_DIR must be absolute");
    Ok(path)
}

// Use a separate lock inode so a slow request can't delay Claude status writes.
// Each process reloads the persisted deadlines and reset watermark under lock.
pub(super) fn lock(dir: &Path) -> Result<File> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let meta = dir.symlink_metadata()?;
    // SAFETY: geteuid has no preconditions.
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "forecast cache must be private"
    );
    let file = File::options()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join("forecast.lock"))?;
    ensure!(file.metadata()?.is_file(), "invalid forecast lock");
    file.try_lock()?;
    Ok(file)
}

pub(super) fn load<T: DeserializeOwned>(dir: &Path, name: &str) -> Option<T> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(name))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > 4096 {
        return None;
    }
    serde_json::from_reader(file.take(4096)).ok()
}

pub(super) fn save(dir: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut file = NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, value)?;
    file.persist(dir.join(name))?;
    Ok(())
}
