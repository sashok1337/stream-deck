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

const MAX_CACHE: u64 = 4096;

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

pub(super) struct Guard(File);

impl Drop for Guard {
    fn drop(&mut self) {
        // On macOS a concurrent PTY fork may retain the file description
        // until exec. Release explicitly when this poll finishes.
        let _ = self.0.unlock();
    }
}

// Use a separate lock inode so a slow request can't delay Claude status writes.
// Each process reloads the persisted deadlines and reset watermark under lock.
pub(super) fn lock(dir: &Path) -> Result<Guard> {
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
    Ok(Guard(file))
}

pub(super) fn load<T: DeserializeOwned>(dir: &Path, name: &str) -> Option<T> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(name))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_CACHE {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_CACHE + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_CACHE {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

pub(super) fn save(dir: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut file = NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, value)?;
    file.persist(dir.join(name))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_cache_cannot_be_accepted_as_valid_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("forecast.json");
        let mut bytes = vec![b' '; MAX_CACHE as usize];
        bytes[0] = b'1';
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(load::<u8>(dir.path(), "forecast.json"), Some(1));
        bytes.push(b' ');
        std::fs::write(path, bytes).unwrap();
        assert_eq!(load::<u8>(dir.path(), "forecast.json"), None);
    }
}
