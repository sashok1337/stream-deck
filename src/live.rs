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
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};
use sysinfo::System;

// Odd generations are connected. Keep workers and their polling schedules
// alive across USB outages, but park them until discovery succeeds again.
#[derive(Default)]
pub(crate) struct Activity {
    pub stop: Arc<AtomicBool>,
    generation: Mutex<u64>,
    resumed: Condvar,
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
        }
    }

    pub fn current(&self, session: u64) -> bool {
        let generation = self.generation.lock().unwrap();
        !self.stop.load(Ordering::Relaxed) && *generation == session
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
        let _guard = self.generation.lock().unwrap_or_else(|e| e.into_inner());
        self.stop.store(true, Ordering::Relaxed);
        self.resumed.notify_all();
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
    latest: Latest,
    limits: Arc<Mutex<Limits>>,
    activity: &Activity,
    controller: &teams::Controller,
    calendar: &calendar::Monitor,
) {
    let mut system = System::new();
    let mut metrics = Metrics::default();
    let mut last = None;
    let mut minute = None;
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
        if minute != Some(marker) {
            minute = Some(marker);
            clock_face = Some(Arc::new(render::clock(&fonts, local)));
        }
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
            clock_face.as_ref().unwrap().clone()
        };
        *latest.lock().unwrap() = Arc::new(Frame {
            session,
            sampled: wall,
            keys,
            clock,
            teams,
            target: display.target,
            led: display.led,
            reminder: display.flash.is_some(),
        });
        // Align samples and clock updates with local second boundaries.
        let nanos = Local::now().timestamp_subsec_nanos();
        thread::park_timeout(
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
    let brightness = std::env::var("NEO_BRIGHTNESS")
        .unwrap_or_else(|_| "45".into())
        .parse::<u8>()
        .context("NEO_BRIGHTNESS must be 0–100")?;
    ensure!(brightness <= 100, "NEO_BRIGHTNESS must be 0–100");
    let fonts = Fonts::load()?;
    let activity = Arc::new(Activity::default());
    install_shutdown_handler(&activity)?;
    let cfg = forecast::Config::load()?;
    let initial = Limits {
        forecast: if cfg.enabled {
            forecast::Reading::Missing
        } else {
            forecast::Reading::Disabled
        },
        ..Limits::default()
    };
    let limits = Arc::new(Mutex::new(initial));
    let refresh_requested = AtomicBool::new(false);
    let cli = CliSlot::default();
    let (controller, rx) = teams::Controller::new();
    let calendar = Arc::new(calendar::Monitor::new());
    let now = Local::now();
    let latest = Arc::new(Mutex::new(Arc::new(Frame {
        session: 0,
        sampled: SystemTime::now(),
        keys: render::keys(
            &fonts,
            &Metrics::default(),
            initial,
            now.timestamp(),
            &mut render::KeyCache::default(),
            None,
        ),
        clock: Arc::new(render::clock(&fonts, now.naive_local())),
        teams: teams::Sample::default(),
        target: calendar::Target::default(),
        led: calendar::Led::default(),
        reminder: false,
    })));
    thread::scope(|s| {
        let _guard = StopOnPanic(&activity);
        // Keep filesystem access to the build volume off the render and USB threads.
        let release = crate::release::Watcher::from_env().map(|mut watcher| {
            eprintln!("Neo main running. Watching for release updates.");
            let activity = &activity;
            s.spawn(supervised(activity, move || {
                while !activity.stop.load(Ordering::Relaxed) {
                    if watcher.replaced() {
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
        let events = s.spawn(supervised(&activity, || calendar.run(&activity)));
        let worker = s.spawn(supervised(&activity, || {
            dashboard(
                fonts,
                latest.clone(),
                limits.clone(),
                &activity,
                &controller,
                &calendar,
            )
        }));
        let cache = s.spawn(supervised(&activity, || {
            claude::monitor(&activity, &limits, &cli)
        }));
        s.spawn(supervised(&activity, || {
            teams::run(&controller, rx, &activity)
        }));
        s.spawn(supervised(&activity, || {
            codex::run(&activity, &limits, &refresh_requested, &cli)
        }));
        let forecast = cfg.enabled.then(|| {
            s.spawn(supervised(&activity, || {
                forecast::run(cfg, &activity, &limits, &refresh_requested)
            }))
        });
        let (apps, open) = Launcher::new(&activity.stop);
        s.spawn(supervised(&activity, open));
        device::run(
            latest.clone(),
            &activity,
            brightness,
            &controller,
            &calendar,
            &apps,
        );
        drop(apps);
        events.thread().unpark();
        worker.thread().unpark();
        cache.thread().unpark();
        if let Some(worker) = release {
            worker.thread().unpark();
        }
        if let Some(worker) = forecast {
            worker.thread().unpark();
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
