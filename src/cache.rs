//! Shared path and ownership checks. Each feed keeps its own locking policy.
use anyhow::{Context, Result, ensure};
use std::{
    env,
    fs::{DirBuilder, File},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub fn directory() -> Result<PathBuf> {
    let path = match env::var_os("NEO_CACHE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => {
            PathBuf::from(env::var_os("HOME").context("HOME is unset")?).join("Library/Caches/neo")
        }
    };
    ensure!(path.is_absolute(), "cache directory must be absolute");
    Ok(path)
}

fn private(path: &Path, is_dir: bool) -> io::Result<File> {
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | if is_dir { libc::O_DIRECTORY } else { 0 };
    let file = File::options().read(true).custom_flags(flags).open(path)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions or failure modes.
    let uid = unsafe { libc::geteuid() };
    let mode = if is_dir { 0o700 } else { 0o600 };
    if meta.uid() != uid || meta.mode() & 0o777 != mode || (!is_dir && !meta.is_file()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected private cache",
        ));
    }
    Ok(file)
}

pub fn open_dir(path: &Path) -> io::Result<File> {
    private(path, true)
}

pub fn create_dir(path: &Path) -> io::Result<File> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    open_dir(path)
}

pub fn open_file(path: &Path) -> io::Result<File> {
    private(path, false)
}

// A lock covers the original inode, even if the cache path is replaced
// while waiting for the lock or fetching a response.
pub fn verify_lock(held: &File, current: File) -> Result<()> {
    let held = held.metadata()?;
    let current = current.metadata()?;
    ensure!(
        (held.dev(), held.ino()) == (current.dev(), current.ino()),
        "cache lock changed"
    );
    Ok(())
}

/// Only a missing file is a first run. A permissions or validation failure
/// must not let a writer discard an existing cache as if it were absent.
pub fn open_optional(path: &Path) -> io::Result<Option<File>> {
    match open_file(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn rejects_redirects_and_shared_cache_directories() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cache");
        create_dir(&dir).unwrap();
        let link = root.path().join("alias");
        symlink(&dir, &link).unwrap();
        assert!(create_dir(&link).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(open_dir(&dir).is_err());
        assert!(create_dir(&dir).is_err());
    }
}
