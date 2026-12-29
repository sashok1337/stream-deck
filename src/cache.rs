//! Shared path and ownership checks. Each feed keeps its own locking policy.
use anyhow::{Context, Result, ensure};
use std::{
    env,
    fs::{DirBuilder, File},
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

fn private(path: &Path, is_dir: bool) -> Result<File> {
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | if is_dir { libc::O_DIRECTORY } else { 0 };
    let file = File::options().read(true).custom_flags(flags).open(path)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions or failure modes.
    let uid = unsafe { libc::geteuid() };
    let mode = if is_dir { 0o700 } else { 0o600 };
    ensure!(
        meta.uid() == uid && meta.mode() & 0o777 == mode && (is_dir || meta.is_file()),
        "expected private cache"
    );
    Ok(file)
}

pub fn open_dir(path: &Path) -> Result<File> {
    private(path, true)
}

pub fn create_dir(path: &Path) -> Result<File> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    open_dir(path)
}

pub fn open_file(path: &Path) -> Result<File> {
    private(path, false)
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
