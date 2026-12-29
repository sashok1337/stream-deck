use anyhow::{Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use std::{fs::File, io::Read, os::unix::fs::OpenOptionsExt, path::Path};
use tempfile::NamedTempFile;

const MAX_CACHE: u64 = 4096;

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
    crate::cache::create_dir(dir)?;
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

pub(super) fn load<T: DeserializeOwned>(dir: &Path, name: &str) -> Result<Option<T>> {
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(name))
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_CACHE,
        "invalid forecast cache"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_CACHE + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_CACHE, "oversized forecast cache");
    Ok(Some(serde_json::from_slice(&bytes)?))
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
        assert_eq!(load::<u8>(dir.path(), "forecast.json").unwrap(), Some(1));
        bytes.push(b' ');
        std::fs::write(path, bytes).unwrap();
        assert!(load::<u8>(dir.path(), "forecast.json").is_err());
    }
}
