use crate::{
    calendar, claude, codex,
    device::{self, Frame, Latest},
    forecast,
    input::Launcher,
    model::{Limits, Metrics},
    render::{self, Fonts},
    teams,
};
use anyhow::{Context, Result, ensure};
use chrono::{Local, Timelike};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};
use sysinfo::System;

// Odd generations have a connected, awake deck. Keep polling schedules
// across display sleep and USB outages while parking the workers.
// A poisoned session or frame cannot safely authorize actions. Propagate
// the panic to StopOnPanic, which wakes all waiters before the scope joins.
#[derive(Default)]
pub(crate) struct Activity {
    pub stop: Arc<AtomicBool>,
    generation: Mutex<u64>,
    resumed: Condvar,
    revision: AtomicU64,
}

impl Activity {
    pub fn connect(&self) -> u64 {
        let mut generation = self.generation.lock().unwrap();
        debug_assert_eq!(*generation % 2, 0);
        *generation = generation.wrapping_add(1);
        self.resumed.notify_all();
        *generation
    }

    pub fn disconnect(&self) {
        let mut generation = self.generation.lock().unwrap();
        if *generation % 2 == 1 {
            *generation = generation.wrapping_add(1);
            self.resumed.notify_all();
        }
    }

    pub fn current(&self, session: u64) -> bool {
        let generation = self.generation.lock().unwrap();
        session % 2 == 1 && !self.stop.load(Ordering::Relaxed) && *generation == session
    }

    pub fn wait(&self) -> Option<u64> {
        let mut generation = self.generation.lock().unwrap();
        while !self.stop.load(Ordering::Relaxed) {
            if *generation % 2 == 1 {
                return Some(*generation);
            }
            generation = self.resumed.wait(generation).unwrap();
        }
        None
    }

    // ctrlc runs its callback on a dedicated thread. Synchronize every stop
    // path with wait() so a sleeper cannot miss the last notification.
    pub fn shutdown(&self) {
        // Only synchronize with waiters. Never read a poisoned generation.
        let _guard = self.generation.lock().unwrap_or_else(|e| e.into_inner());
        self.stop.store(true, Ordering::Relaxed);
        self.resumed.notify_all();
    }

    // Interrupt a scheduled tick on sleep or USB loss, even if a new
    // session starts before this worker reaches the wait.
    pub fn wait_for_tick(&self, session: u64, delay: Duration) {
        let guard = self.generation.lock().unwrap();
        let _result = self
            .resumed
            .wait_timeout_while(guard, delay, |generation| {
                *generation == session && !self.stop.load(Ordering::Relaxed)
            })
            .unwrap();
    }

    // Sample before inspecting a deadline or an event flag. The revision
    // also covers a notification between that inspection and going to sleep.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn notify(&self) {
        let _guard = self.generation.lock().unwrap_or_else(|e| e.into_inner());
        self.revision.fetch_add(1, Ordering::Release);
        self.resumed.notify_all();
    }

    pub fn wait_for_change(&self, session: u64, revision: u64, delay: Duration) {
        let guard = self.generation.lock().unwrap();
        let _result = self
            .resumed
            .wait_timeout_while(guard, delay, |generation| {
                *generation == session
                    && self.revision() == revision
                    && !self.stop.load(Ordering::Relaxed)
            })
            .unwrap();
    }

    pub fn wait_for_retry(&self, delay: Duration) {
        let guard = self.generation.lock().unwrap();
        let _result = self
            .resumed
            .wait_timeout_while(guard, delay, |_| !self.stop.load(Ordering::Relaxed))
            .unwrap();
    }
}

// Keep the large CLI processes from overlapping on login, wake and resets.
// Neither the display lock nor any cache lock is held while a CLI runs.
#[derive(Default)]
pub(crate) struct CliSlot(Mutex<()>);

impl CliSlot {
    pub fn run<T>(&self, activity: &Activity, probe: impl FnOnce() -> T) -> Option<T> {
        let _guard = self.0.lock().unwrap();
        activity.wait().map(|_| probe())
    }
}

fn dashboard(
    fonts: Fonts,
    latest: &Latest,
    limits: &Mutex<Limits>,
    activity: &Activity,
    controller: &teams::Controller,
    calendar: &calendar::Monitor,
) {
    let mut system = System::new();
    let mut metrics = Metrics::default();
    let mut last = None;
    let mut cache = render::KeyCache::default();
    let mut clock_face = None;
    while let Some(session) = activity.wait() {
        let wall = SystemTime::now();
        let now = chrono::DateTime::<Local>::from(wall);
        // Skip deltas that span a sleep or the initial CPU baseline.
        system.refresh_cpu_usage();
        system.refresh_memory_specifics(sysinfo::MemoryRefreshKind::nothing().with_ram());
        let interval = last.and_then(|prev| wall.duration_since(prev).ok());
        if interval.is_none_or(|d| d > Duration::from_secs(2)) {
            metrics = Metrics::default();
        } else if interval.is_some_and(|d| d >= sysinfo::MINIMUM_CPU_UPDATE_INTERVAL) {
            let percent = system.global_cpu_usage();
            if percent.is_finite() && !system.cpus().is_empty() {
                metrics.cpu.push(percent);
            }
        }
        last = Some(wall);
        metrics.memory(system.used_memory(), system.total_memory());
        let local = now.naive_local();
        let marker = (local.date(), local.hour(), local.minute());
        let snapshot = *limits.lock().unwrap();
        let teams = controller.current();
        let call = matches!(
            teams.reading.state,
            teams::State::Live | teams::State::Muted
        );
        let display = calendar.display(now, call);
        let keys = render::keys(
            &fonts,
            &metrics,
            snapshot,
            now.timestamp(),
            &mut cache,
            Some((teams.reading.inputs, display.view)),
        );
        let clock = if let Some(view) = &display.flash {
            Arc::new(render::reminder(&fonts, view))
        } else {
            if clock_face.as_ref().is_some_and(|(last, _)| *last != marker) {
                clock_face = None;
            }
            let (_, pixels) =
                clock_face.get_or_insert_with(|| (marker, Arc::new(render::clock(&fonts, local))));
            Arc::clone(pixels)
        };
        let frame = Arc::new(Frame {
            session,
            sampled: wall,
            keys,
            clock,
            teams,
            target: display.target,
            led: display.led,
            reminder: display.flash.is_some(),
        });
        {
            // A render started just before sleep may finish after the USB
            // thread parks this session. Never publish it in the new one.
            let mut latest = latest.lock().unwrap();
            if activity.current(session) {
                *latest = Some(frame);
            }
        }
        // Align samples and clock updates with local second boundaries.
        let nanos = Local::now().timestamp_subsec_nanos();
        activity.wait_for_tick(
            session,
            Duration::from_secs(1).saturating_sub(Duration::from_nanos(nanos.into())),
        );
    }
}

// Scoped threads propagate their panics only after all threads exit. Signal
// the others during unwinding so the USB loop and the joins can finish.
struct StopOnPanic<'a>(&'a Activity);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.shutdown();
        }
    }
}

fn supervised<'a>(activity: &'a Activity, work: impl FnOnce() + Send + 'a) -> impl FnOnce() + 'a {
    move || {
        let _guard = StopOnPanic(activity);
        work();
    }
}

pub(crate) fn install_shutdown_handler(activity: &Arc<Activity>) -> Result<()> {
    let signal = activity.clone();
    ctrlc::set_handler(move || signal.shutdown())?;
    Ok(())
}

pub fn run() -> Result<()> {
    let brightness = std::env::var_os("NEO_BRIGHTNESS")
        .unwrap_or_else(|| "45".into())
        .to_str()
        .context("NEO_BRIGHTNESS must be 0–100")?
        .parse::<u8>()
        .context("NEO_BRIGHTNESS must be 0–100")?;
    ensure!(brightness <= 100, "NEO_BRIGHTNESS must be 0–100");
    let fonts = Fonts::load()?;
    let activity = Arc::new(Activity::default());
    install_shutdown_handler(&activity)?;
    let _clock = crate::notifications::clock_changes(&activity);
    let cfg = forecast::Config::load()?;
    let initial = Limits {
        forecast: if cfg.enabled {
            forecast::Reading::Missing
        } else {
            forecast::Reading::Disabled
        },
        ..Limits::default()
    };
    let limits = Mutex::new(initial);
    let refresh_requested = AtomicBool::new(false);
    let cli = CliSlot::default();
    let (controller, rx) = teams::Controller::new();
    let calendar = Arc::new(calendar::Monitor::new());
    let latest = Latest::default();
    thread::scope(|s| {
        let _guard = StopOnPanic(&activity);
        let (apps, open) = Launcher::new(&activity);
        // Keep filesystem access to the build volume off the render and USB threads.
        let release = crate::release::Watcher::from_env().map(|mut watcher| {
            eprintln!("Neo main running. Watching for release updates.");
            let activity = &activity;
            let power = apps.power.clone();
            s.spawn(supervised(activity, move || {
                while !activity.stop.load(Ordering::Relaxed) {
                    // Skip disk access while dark. Restarting mid-sleep
                    // would also lose the input baseline needed for wake.
                    if !power.asleep() && watcher.replaced() {
                        eprintln!("New Neo release detected. Restarting through launchd.");
                        activity.shutdown();
                        break;
                    }
                    thread::park_timeout(Duration::from_secs(1));
                }
            }))
        });
        if release.is_none() {
            eprintln!("Neo main running. Press Ctrl-C to stop.");
        }
        s.spawn(supervised(&activity, || calendar.run(&activity)));
        s.spawn(supervised(&activity, || {
            dashboard(fonts, &latest, &limits, &activity, &controller, &calendar)
        }));
        s.spawn(supervised(&activity, || {
            claude::monitor(&activity, &limits, &cli)
        }));
        s.spawn(supervised(&activity, || {
            teams::run(&controller, rx, &activity)
        }));
        s.spawn(supervised(&activity, || {
            codex::run(&activity, &limits, &refresh_requested, &cli)
        }));
        if cfg.enabled {
            s.spawn(supervised(&activity, || {
                forecast::run(cfg, &activity, &limits, &refresh_requested)
            }));
        }
        s.spawn(supervised(&activity, open));
        device::run(
            &latest,
            &activity,
            brightness,
            &controller,
            &calendar,
            &apps,
        );
        drop(apps);
        if let Some(worker) = release {
            worker.thread().unpark();
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_wait_observes_early_events_and_session_transitions() {
        let a = Activity::default();
        let session = a.connect();
        let revision = a.revision();
        let start = std::time::Instant::now();
        a.notify();
        a.wait_for_change(session, revision, Duration::from_secs(3));
        a.disconnect();
        a.connect();
        a.wait_for_change(session, a.revision(), Duration::from_secs(3));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn dashboard_stops_publishing_while_dark_and_resumes_with_a_fresh_frame() {
        let activity = Activity::default();
        let latest = Latest::default();
        let limits = Mutex::new(Limits::default());
        let (controller, _rx) = teams::Controller::new();
        let calendar = calendar::Monitor::new();
        let fonts = Fonts::load().unwrap();
        let wait_for_frame = |session| {
            let start = std::time::Instant::now();
            loop {
                if let Some(frame) = latest.lock().unwrap().clone() {
                    assert_eq!(frame.session, session);
                    return frame;
                }
                assert!(start.elapsed() < Duration::from_secs(2));
                thread::sleep(Duration::from_millis(5));
            }
        };
        thread::scope(|s| {
            let _guard = StopOnPanic(&activity);
            s.spawn(supervised(&activity, || {
                dashboard(fonts, &latest, &limits, &activity, &controller, &calendar)
            }));
            let first = activity.connect();
            wait_for_frame(first);
            activity.disconnect();
            *latest.lock().unwrap() = None;
            // Wait past a full sampling interval while all workers are parked.
            thread::sleep(Duration::from_millis(1100));
            assert!(latest.lock().unwrap().is_none());
            let wake = SystemTime::now();
            let next = activity.connect();
            assert_ne!(first, next);
            assert!(wait_for_frame(next).sampled >= wake);
            activity.shutdown();
        });
    }

    #[test]
    fn short_sleep_interrupts_the_dashboard_tick_even_if_wake_races_the_wait() {
        let activity = Activity::default();
        let old = activity.connect();
        activity.disconnect();
        let new = activity.connect();
        let start = std::time::Instant::now();
        activity.wait_for_tick(old, Duration::from_secs(2));
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(activity.wait(), Some(new));
    }

    #[test]
    fn disconnected_generation_never_authorizes_an_action() {
        let activity = Activity::default();
        assert!(!activity.current(0));
        let connected = activity.connect();
        activity.disconnect();
        assert!(!activity.current(connected));
        assert!(!activity.current(connected + 1));
    }

    #[test]
    fn cli_slot_covers_the_probe_and_skips_waiters_on_shutdown() {
        let slot = CliSlot::default();
        let activity = Activity::default();
        activity.connect();
        assert_eq!(
            slot.run(&activity, || slot.0.try_lock().is_err()),
            Some(true)
        );
        let guard = slot.0.lock().unwrap();
        thread::scope(|s| {
            let queued = s.spawn(|| slot.run(&activity, || panic!("late launch")));
            activity.shutdown();
            drop(guard);
            assert!(queued.join().unwrap().is_none());
        });
    }

    #[test]
    fn probes_pause_at_start_and_on_disconnect_then_resume_or_exit() {
        let slot = CliSlot::default();
        let activity = Activity::default();
        for _ in 0..2 {
            let (tx, rx) = std::sync::mpsc::channel();
            thread::scope(|s| {
                let worker = s.spawn(|| slot.run(&activity, || tx.send(()).unwrap()));
                assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
                let session = activity.connect();
                rx.recv_timeout(Duration::from_secs(2)).unwrap();
                assert_eq!(worker.join().unwrap(), Some(()));
                assert!(activity.current(session));
                activity.disconnect();
                assert!(!activity.current(session));
            });
        }
        thread::scope(|s| {
            let waiting = s.spawn(|| slot.run(&activity, || panic!("disconnected probe")));
            activity.shutdown();
            assert!(waiting.join().unwrap().is_none());
        });
    }

    #[test]
    fn panicking_worker_stops_peers_before_scope_joins() {
        let activity = Activity::default();
        let stop = &activity.stop;
        thread::scope(|s| {
            let waiting = s.spawn(|| activity.wait());
            let failed = s.spawn(supervised(&activity, || panic!("simulated worker failure")));
            let start = std::time::Instant::now();
            while !stop.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(2) {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(stop.load(Ordering::Relaxed));
            assert!(failed.join().is_err());
            assert_eq!(waiting.join().unwrap(), None);
        });
    }

    #[test]
    fn release_shutdown_wakes_all_disconnected_workers_and_usb_retry() {
        let activity = Activity::default();
        thread::scope(|s| {
            let (tx, rx) = std::sync::mpsc::channel();
            for _ in 0..6 {
                let tx = tx.clone();
                let a = &activity;
                s.spawn(move || {
                    assert!(a.wait().is_none());
                    tx.send(()).unwrap();
                });
            }
            let a = &activity;
            s.spawn(move || {
                a.wait_for_retry(Duration::from_secs(8));
                tx.send(()).unwrap();
            });
            assert!(rx.recv_timeout(Duration::from_millis(40)).is_err());
            activity.shutdown();
            for _ in 0..7 {
                rx.recv_timeout(Duration::from_secs(1)).unwrap();
            }
        });
    }

    #[test]
    fn normal_optional_worker_exit_does_not_stop_dashboard() {
        let activity = Activity::default();
        let stop = &activity.stop;
        supervised(&activity, || {})();
        assert!(!stop.load(Ordering::Relaxed));
    }
}
