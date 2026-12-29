use std::{
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum App {
    Monitor,
    Terminal,
    Codex,
}

impl App {
    fn info(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Monitor => (
                "com.apple.ActivityMonitor",
                "Activity Monitor",
                "/System/Applications/Utilities/Activity Monitor.app",
            ),
            Self::Terminal => ("com.googlecode.iterm2", "iTerm", "/Applications/iTerm.app"),
            Self::Codex => ("com.openai.codex", "Codex", "/Applications/Codex.app"),
        }
    }

    fn open(self, stop: &AtomicBool) {
        let (bundle, name, _) = self.info();
        for args in [["-b", bundle], ["-a", name]] {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let Ok(mut child) = Command::new("/usr/bin/open")
                .args(args)
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            let start = SystemTime::now();
            loop {
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => return,
                    Ok(Some(_)) => break, // only retry a confirmed failure
                    Ok(None)
                        if !stop.load(Ordering::Relaxed)
                            && start.elapsed().is_ok_and(|d| d < Duration::from_secs(3)) =>
                    {
                        thread::sleep(Duration::from_millis(25));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                }
            }
        }
        eprintln!("Could not open {name}. Check installation.");
    }

    pub fn diagnose(self) {
        let (id, name, path) = self.info();
        let mut paths = vec![path];
        if self == App::Codex {
            paths.push("/Applications/ChatGPT.app");
        }
        let found = paths.into_iter().find(|p| {
            let plist = Path::new(p).join("Contents/Info.plist");
            plist.exists()
                && Command::new("/usr/bin/plutil")
                    .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
                    .arg(plist)
                    .output()
                    .is_ok_and(|o| {
                        o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == id
                    })
        });
        println!(
            "{name}: {}",
            found.unwrap_or("not found in standard locations")
        );
    }
}

/// The device thread must keep draining HID reports while Launch Services
/// is busy. Keep at most one row of requests and discard delayed presses.
pub struct Launcher(SyncSender<(App, SystemTime)>);

impl Launcher {
    pub fn new(stop: &AtomicBool) -> (Self, impl FnOnce() + '_) {
        Self::with_opener(stop, |app| app.open(stop))
    }

    fn with_opener<'a>(
        stop: &'a AtomicBool,
        mut open: impl FnMut(App) + Send + 'a,
    ) -> (Self, impl FnOnce() + 'a) {
        let (tx, rx) = mpsc::sync_channel::<(App, SystemTime)>(4);
        (Self(tx), move || {
            for (app, pressed) in rx {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if pressed
                    .elapsed()
                    .is_ok_and(|age| age < Duration::from_secs(1))
                {
                    open(app);
                }
            }
        })
    }

    pub fn request(&self, app: App) {
        let _ = self.0.try_send((app, SystemTime::now()));
    }
}

#[derive(Default)]
pub struct Buttons([bool; 5]);

impl Buttons {
    /// Dispatch app launches and report the independent Teams key's rising edge.
    pub fn update(&mut self, report: &[bool], mut launch: impl FnMut(App)) -> bool {
        let apps = [App::Monitor, App::Monitor, App::Terminal, App::Codex];
        for ((last, down), app) in self.0.iter_mut().zip(report).zip(apps) {
            if *down && !*last {
                launch(app);
            }
            *last = *down;
        }
        let down = report.get(4).copied().unwrap_or(false);
        let pressed = down && !self.0[4];
        self.0[4] = down;
        pressed
    }
}

/// Capture the painted frame on the first down report. A held key can
/// trigger before release, even when the device sends no further reports.
pub struct MeetingButton<T> {
    held: Option<(std::time::Instant, Option<T>)>,
}

impl<T: Clone> MeetingButton<T> {
    pub fn new() -> Self {
        Self { held: None }
    }

    pub fn held(&self) -> bool {
        self.held.is_some()
    }

    pub fn cancel(&mut self) {
        if let Some((_, target)) = &mut self.held {
            *target = None;
        }
    }

    pub fn suppress(&mut self, down: Option<bool>) {
        if let Some(down) = down {
            self.held = down.then(|| (std::time::Instant::now(), None));
        }
    }

    pub fn update(
        &mut self,
        down: Option<bool>,
        shown: &T,
        now: std::time::Instant,
    ) -> Option<(T, bool)> {
        if down == Some(true) && self.held.is_none() {
            self.held = Some((now, Some(shown.clone())));
        }
        let (start, target) = self.held.as_mut()?;
        let long = now.duration_since(*start) >= std::time::Duration::from_millis(700);
        let released = down == Some(false);
        let action = if released || long {
            target.take().map(|t| (t, long))
        } else {
            None
        };
        if released {
            self.held = None;
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stalled_launcher_does_not_block_mic_or_queue_unbounded_presses() {
        let stop = AtomicBool::new(false);
        let (started, ready) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (apps, worker) = Launcher::with_opener(&stop, move |app| {
            started.send(app).unwrap();
            blocked.recv_timeout(Duration::from_secs(2)).unwrap();
        });
        thread::scope(|s| {
            s.spawn(worker);
            apps.request(App::Terminal);
            assert_eq!(
                ready.recv_timeout(Duration::from_secs(2)).unwrap(),
                App::Terminal
            );
            let mut keys = Buttons::default();
            for _ in 0..20 {
                assert!(keys.update(&[true, false, false, false, true], |app| apps.request(app)));
                assert!(!keys.update(&[false; 5], |_| unreachable!()));
            }
            stop.store(true, Ordering::Relaxed);
            drop(apps);
            release.send(()).unwrap();
        });
        assert!(ready.try_recv().is_err());
    }

    #[test]
    fn meeting_press_captures_visible_target_and_fires_once() {
        let mut key = MeetingButton::new();
        let start = std::time::Instant::now();
        let mut press =
            |down, id, ms| key.update(down, &id, start + std::time::Duration::from_millis(ms));
        assert_eq!(press(Some(true), 1, 0), None);
        assert_eq!(press(Some(true), 2, 200), None);
        assert_eq!(press(Some(false), 2, 699), Some((1, false)));
        assert_eq!(press(Some(true), 3, 1000), None);
        assert_eq!(press(None, 4, 1700), Some((3, true)));
        assert_eq!(press(Some(true), 5, 1800), None);
        assert_eq!(press(Some(false), 5, 2000), None);
        assert_eq!(press(Some(true), 6, 3000), None);
        assert_eq!(press(Some(false), 6, 3700), Some((6, true)));
    }
    #[test]
    fn teams_edge_ignores_hold_and_touch() {
        let mut keys = Buttons::default();
        let mut report = [false; 10];
        report[4] = true;
        assert!(keys.update(&report, |_| panic!()));
        report[8] = true;
        assert!(!keys.update(&report, |_| panic!()));
        report[4] = false;
        assert!(!keys.update(&report, |_| panic!()));
    }
    #[test]
    fn only_rising_edges_on_top_row() {
        let mut buttons = Buttons::default();
        let mut launches = vec![];
        for i in 0..10 {
            let mut keys = [false; 10];
            keys[i] = true;
            for report in [keys, keys, [false; 10]] {
                buttons.update(&report, |app| launches.push(app));
            }
        }
        buttons.update(&[false, false, true, true], |app| launches.push(app));
        assert_eq!(
            launches,
            [
                App::Monitor,
                App::Monitor,
                App::Terminal,
                App::Codex,
                App::Terminal,
                App::Codex
            ]
        );
    }
}
