use crate::{
    live::Activity,
    notifications::{InputCounts, ScreenPower, input_counts},
};
use std::{
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::Ordering,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Open(App),
    Sleep,
}

impl Action {
    fn run(self, activity: &Activity, session: u64) -> bool {
        let (program, name, attempts): (_, _, &[&[&str]]) = match self {
            Self::Open(app) => {
                let (bundle, name, _) = app.info();
                ("/usr/bin/open", name, &[&["-b", bundle], &["-a", name]])
            }
            Self::Sleep => ("/usr/bin/pmset", "display sleep", &[&["displaysleepnow"]]),
        };
        let start = SystemTime::now();
        let active = || {
            // Arming sleep intentionally retires the dashboard session. Let
            // that one authorized pmset finish, still bounded by shutdown and timeout.
            !activity.stop.load(Ordering::Relaxed)
                && (self == Self::Sleep || activity.current(session))
                && start.elapsed().is_ok_and(|d| d < Duration::from_secs(3))
        };
        for &args in attempts {
            if !active() {
                return false;
            }
            let Ok(mut child) = Command::new(program)
                .args(args)
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            loop {
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => return true,
                    Ok(Some(_)) => break, // only retry a confirmed failure
                    Ok(None) if active() => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    _ => {
                        let _ = child.kill();
                        crate::cli::reap_later(Box::new(child));
                        return false;
                    }
                }
            }
        }
        eprintln!("Could not start {name}.");
        false
    }
}

/// The device thread must keep draining HID reports while Launch Services
/// is busy. Keep at most one row of requests and discard delayed presses.
pub struct Launcher {
    queue: SyncSender<(Action, u64, SystemTime)>,
    pub power: ScreenPower,
}

impl Launcher {
    pub fn new(activity: &Activity) -> (Self, impl FnOnce() + '_) {
        Self::with_opener(activity, input_counts, |action, session| {
            action.run(activity, session)
        })
    }

    fn with_opener<'a>(
        activity: &'a Activity,
        counts: impl Fn() -> InputCounts + Send + 'a,
        mut open: impl FnMut(Action, u64) -> bool + Send + 'a,
    ) -> (Self, impl FnOnce() + 'a) {
        let (tx, rx) = mpsc::sync_channel::<(Action, u64, SystemTime)>(4);
        let power = ScreenPower::default();
        let launcher = Self {
            queue: tx,
            power: power.clone(),
        };
        (launcher, move || {
            for (action, session, pressed) in rx {
                let valid = || {
                    activity.current(session)
                        && !power.asleep()
                        && pressed
                            .elapsed()
                            .is_ok_and(|age| age < Duration::from_secs(1))
                };
                if !valid() {
                    continue;
                }
                if action == Action::Sleep {
                    // Capture before launching pmset or blanking the deck so a
                    // quick tap during either operation still wakes it.
                    let before = counts();
                    if !valid() || !power.arm(before) {
                        continue;
                    }
                    if !open(action, session) {
                        power.cancel();
                    }
                } else {
                    open(action, session);
                }
            }
        })
    }

    pub fn request(&self, action: Action, session: u64) {
        let _ = self.queue.try_send((action, session, SystemTime::now()));
    }
}

#[derive(Default)]
pub struct Buttons([bool; 8]);

impl Buttons {
    /// Dispatch shortcuts and report the independent Teams key's rising edge.
    pub fn update(&mut self, report: &[bool], mut launch: impl FnMut(Action)) -> bool {
        let mut mic = false;
        for (index, (last, &down)) in self.0.iter_mut().zip(report).enumerate() {
            if down && !*last {
                match index {
                    0 | 1 => launch(Action::Open(App::Monitor)),
                    2 => launch(Action::Open(App::Terminal)),
                    3 => launch(Action::Open(App::Codex)),
                    4 => mic = true,
                    7 => launch(Action::Sleep),
                    _ => {}
                }
            }
            *last = down;
        }
        mic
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
    use Action::{Open, Sleep};
    #[test]
    fn missing_mic_field_cannot_rearm_a_held_key() {
        let mut keys = Buttons::default();
        let held = [false, false, false, false, true];
        assert!(keys.update(&held, |_| panic!()));
        assert!(!keys.update(&held[..4], |_| panic!()));
        assert!(!keys.update(&held, |_| panic!()));
    }

    #[test]
    fn sleep_command_blanks_deck_without_a_workspace_notification_and_rolls_back_failure() {
        for success in [true, false] {
            let activity = Activity::default();
            let session = activity.connect();
            let (apps, worker) = Launcher::with_opener(
                &activity,
                || [3; 7],
                |action, _| {
                    assert_eq!(action, Sleep);
                    success
                },
            );
            let power = apps.power.clone();
            apps.request(Sleep, session);
            drop(apps);
            worker();
            assert_eq!(power.asleep(), success);
        }
    }

    #[test]
    fn reconnect_drops_queued_launches_from_previous_session() {
        let activity = Activity::default();
        let first = activity.connect();
        let mut opened = Vec::new();
        let (apps, worker) = Launcher::with_opener(
            &activity,
            || panic!("unexpected sleep"),
            |app, _| {
                opened.push(app);
                true
            },
        );
        apps.request(Open(App::Terminal), first);
        apps.request(Sleep, first);
        activity.disconnect();
        apps.request(Open(App::Codex), activity.connect());
        drop(apps);
        worker();
        assert_eq!(opened, [Open(App::Codex)]);
    }

    #[test]
    fn stalled_launcher_does_not_block_mic_or_queue_unbounded_presses() {
        let activity = Activity::default();
        let session = activity.connect();
        let (started, ready) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (apps, worker) = Launcher::with_opener(
            &activity,
            || panic!("unexpected sleep"),
            move |app, _| {
                started.send(app).unwrap();
                blocked.recv_timeout(Duration::from_secs(2)).unwrap();
                true
            },
        );
        thread::scope(|s| {
            s.spawn(worker);
            apps.request(Open(App::Terminal), session);
            assert_eq!(
                ready.recv_timeout(Duration::from_secs(2)).unwrap(),
                Open(App::Terminal)
            );
            let mut keys = Buttons::default();
            for _ in 0..20 {
                assert!(keys.update(&[true, false, false, false, true], |app| {
                    apps.request(app, session)
                }));
                assert!(!keys.update(&[false; 5], |_| unreachable!()));
            }
            activity.shutdown();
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
    fn only_rising_edges_on_shortcuts() {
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
                Open(App::Monitor),
                Open(App::Monitor),
                Open(App::Terminal),
                Open(App::Codex),
                Sleep,
                Open(App::Terminal),
                Open(App::Codex)
            ]
        );
    }
}
