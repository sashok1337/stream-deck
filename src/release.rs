//! An opt-in release watcher for the launchd-managed dashboard. The service
//! manager starts the replacement after the existing process cleans up.
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileId {
    device: u64,
    inode: u64,
}

impl FileId {
    fn running() -> Option<Self> {
        // Ask the kernel about the mapped executable. The path returned by
        // current_exe() may already refer to a different build after rename.
        let mut info = std::mem::MaybeUninit::<libc::proc_regionwithpathinfo>::zeroed();
        let size = i32::try_from(size_of_val(&info)).ok()?;
        // SAFETY: this function is in the main executable's text segment.
        // PROC_PIDREGIONPATHINFO writes the matching libc structure. Inspect
        // it only after the kernel reports a complete write.
        let stat = unsafe {
            if libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDREGIONPATHINFO,
                Self::running as *const () as u64,
                info.as_mut_ptr().cast(),
                size,
            ) != size
            {
                return None;
            }
            info.assume_init().prp_vip.vip_vi.vi_stat
        };
        (stat.vst_ino != 0).then_some(Self {
            device: stat.vst_dev.into(),
            inode: stat.vst_ino,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Build {
    file: FileId,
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
            file: FileId {
                device: meta.dev(),
                inode: meta.ino(),
            },
            size: meta.len(),
            modified: meta.modified().ok()?,
        })
    }
}

pub struct Watcher {
    link: PathBuf,
    running: FileId,
    pending: Option<Build>,
}

impl Watcher {
    pub fn from_env() -> Option<Self> {
        let link = PathBuf::from(std::env::var_os("NEO_WATCH_RELEASE")?);
        let running = FileId::running().or_else(|| {
            // Restricted environments may deny process inspection.
            Some(Build::at(&std::env::current_exe().ok()?)?.file)
        })?;
        link.is_absolute().then_some(Self {
            link,
            running,
            pending: None,
        })
    }

    pub fn replaced(&mut self) -> bool {
        // Cargo can temporarily remove its output while relinking. Require
        // two consecutive observations of the same new executable.
        let next = Build::at(&self.link).filter(|build| build.file != self.running);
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
    fn mapped_executable_identity_matches_current_file() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(FileId::running().unwrap(), Build::at(&exe).unwrap().file);
    }

    #[test]
    fn replacement_before_watcher_start_is_still_detected() {
        const CHILD: &str = "NEO_TEST_REPLACED_AT_START";
        if std::env::var_os(CHILD).is_some() {
            // Only rename the isolated test copy, after exec and before
            // constructing the watcher. Keep its original inode mapped.
            let exe = std::env::current_exe().unwrap();
            let dir = exe.parent().unwrap();
            assert_eq!(exe.file_name().unwrap(), "neo-test-copy");
            fs::rename(&exe, dir.join("old")).unwrap();
            fs::rename(dir.join("replacement"), &exe).unwrap();
            let mut watcher = Watcher::from_env().unwrap();
            assert!(!watcher.replaced());
            assert!(watcher.replaced());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("neo-test-copy");
        fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        fs::copy(&exe, dir.path().join("replacement")).unwrap();
        let status = std::process::Command::new(&exe)
            .args([
                "--exact",
                "release::tests::replacement_before_watcher_start_is_still_detected",
            ])
            .env(CHILD, "1")
            .env("NEO_WATCH_RELEASE", &exe)
            .status()
            .unwrap();
        assert!(status.success());
    }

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
            running: Build::at(&target).unwrap().file,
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
