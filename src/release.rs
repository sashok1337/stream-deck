//! An opt-in release watcher for the launchd-managed dashboard. The service
//! manager starts the replacement after the existing process cleans up.
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Build {
    device: u64,
    inode: u64,
    size: u64,
    modified: std::time::SystemTime,
}

impl Build {
    fn at(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        if !meta.is_file() || meta.mode() & 0o111 == 0 || meta.len() == 0 {
            return None;
        }
        Some(Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            modified: meta.modified().ok()?,
        })
    }
}

pub struct Watcher {
    link: PathBuf,
    running: Build,
    pending: Option<Build>,
}

impl Watcher {
    pub fn from_env() -> Option<Self> {
        let link = PathBuf::from(std::env::var_os("NEO_WATCH_RELEASE")?);
        let running = Build::at(&std::env::current_exe().ok()?)?;
        link.is_absolute().then_some(Self {
            link,
            running,
            pending: None,
        })
    }

    pub fn replaced(&mut self) -> bool {
        // Cargo can temporarily remove its output while relinking. Require
        // two consecutive observations of the same new executable.
        let next = Build::at(&self.link).filter(|build| *build != self.running);
        let ready = next.is_some() && self.pending == next;
        self.pending = next;
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn follows_symlink_and_waits_for_a_stable_executable() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("neo");
        let target = dir.path().join("target");
        let write = |path: &Path| {
            fs::write(path, b"release").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        write(&target);
        symlink(&target, &link).unwrap();
        let mut watcher = Watcher {
            link,
            running: Build::at(&target).unwrap(),
            pending: None,
        };
        assert!(!watcher.replaced());
        assert!(!watcher.replaced());
        fs::rename(&target, dir.path().join("old")).unwrap();
        assert!(!watcher.replaced());
        fs::write(&target, b"incomplete").unwrap();
        assert!(!watcher.replaced());
        assert!(!watcher.replaced());
        write(&target);
        assert!(!watcher.replaced());
        let next = dir.path().join("next");
        write(&next);
        fs::rename(next, &target).unwrap();
        assert!(!watcher.replaced());
        assert!(watcher.replaced());
    }
}
