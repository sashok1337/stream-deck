//! Discovery and process-group cleanup shared by the two local CLI probes.
use portable_pty::Child;
use std::{
    env,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

pub(crate) fn find(name: &str, override_key: &str, fallback: Option<PathBuf>) -> Option<PathBuf> {
    let executable = |path: &PathBuf| {
        path.is_absolute()
            && path
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if let Some(path) = env::var_os(override_key) {
        return Some(PathBuf::from(path)).filter(executable);
    }
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(name))
        .chain(fallback)
        .find(executable)
}

type Process = Box<dyn Child + Send + Sync>;

/// The leader must have been spawned with its own process group. Keep it
/// unreaped until after signalling the group, even if a launcher exits first.
pub(crate) struct Group(Option<Process>);

impl Group {
    pub(crate) fn new(leader: Process) -> Self {
        Self(Some(leader))
    }

    fn signal(&self, signal: libc::c_int) {
        if let Some(pid) = self
            .0
            .as_ref()
            .and_then(|c| c.process_id())
            .and_then(|id| libc::pid_t::try_from(id).ok())
            .filter(|&id| id > 1)
        {
            // SAFETY: process_group(0) or portable-pty's setsid isolated the
            // child. Its unreaped PID cannot have been reused.
            unsafe {
                if libc::killpg(pid, signal) != 0 {
                    libc::kill(pid, signal);
                }
            }
        }
    }

    pub(crate) fn terminate(&self) {
        self.signal(libc::SIGTERM);
    }

    /// Call after closing every pipe or PTY handle. A slow kernel exit
    /// cannot hold the shared CLI slot or stall shutdown indefinitely.
    pub(crate) fn finish(mut self, grace: Duration) {
        thread::sleep(grace);
        self.signal(libc::SIGKILL);
        if let Some(mut child) = self.0.take() {
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(500) {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
            reap_later(child);
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // Unwinding or early setup error. No sleep or blocking wait here.
        self.signal(libc::SIGKILL);
        if let Some(child) = self.0.take() {
            reap_later(child);
        }
    }
}

/// Reap a slow exit off the caller's thread, after termination was requested.
pub(crate) fn reap_later(mut child: Process) {
    // Thread creation itself can fail under resource pressure. Avoid
    // panicking a second time during unwinding.
    let _ = thread::Builder::new().spawn(move || {
        let _ = child.wait();
    });
}
