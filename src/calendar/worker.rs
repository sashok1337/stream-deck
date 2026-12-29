use super::{Access, Agenda, Calendar, Config, Monitor, native};
use chrono::Local;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

// The source projects occurrences while its native objects are still in scope.
pub(super) trait Source {
    fn fetch(&self, from: i64, to: i64, cfg: &Config) -> Result<(Vec<Calendar>, Agenda), Access>;
}
impl Source for native::Store {
    fn fetch(&self, from: i64, to: i64, cfg: &Config) -> Result<(Vec<Calendar>, Agenda), Access> {
        self.fetch(from, to, cfg)
    }
}

pub(super) fn query(
    store: &impl Source,
    cfg: &Config,
    now: i64,
) -> Result<(Vec<Calendar>, Agenda), Access> {
    let until = now + cfg.fetch_seconds();
    // EventKit's range predicate includes occurrences overlapping the interval.
    store.fetch(now, until, cfg)
}

#[derive(Default)]
struct Refresh {
    last_idle: Option<i64>,
    next: i64,
    changed: Option<Instant>,
    late: bool,
}

impl Refresh {
    fn due(&mut self, now: i64, tick: Instant, changed: bool, wake: bool) -> bool {
        if changed {
            self.changed = Some(tick + Duration::from_millis(650));
        }
        let gap = self
            .last_idle
            .replace(now)
            .is_none_or(|last| !(0..=2).contains(&(now - last)));
        if gap || wake || now >= self.next || self.changed.is_some_and(|at| tick >= at) {
            self.changed = None;
            return true;
        }
        false
    }

    // A discarded result leaves no usable snapshot. Retry soon, without
    // treating time spent inside EventKit as a wake or starting a tight loop.
    fn completed(&mut self, started: i64, now: i64, interval: i64) -> bool {
        let late = !(0..=FETCH_GRACE).contains(&(now - started));
        if late && !self.late {
            eprintln!("Calendar query timed out. Retrying in five seconds.");
        }
        self.late = late;
        self.last_idle = Some(now);
        self.next = now + if late { 5 } else { interval };
        !late
    }
}

pub(super) const FETCH_GRACE: i64 = 10;

impl Monitor {
    pub fn run(&self, activity: &crate::live::Activity) {
        let Some(cfg) = self.cfg.as_ref().filter(|cfg| cfg.enabled) else {
            return;
        };
        if activity.wait().is_none() {
            return;
        }
        if cfg.infobar {
            let history = super::History::load();
            *self.history.lock().unwrap() = history;
        }
        self.supervise(activity, cfg, |changed, woke| {
            let store = native::Store::with_flags(changed, woke);
            store.request();
            store
        });
    }

    fn supervise<S: Source>(
        &self,
        activity: &crate::live::Activity,
        cfg: &Config,
        make_store: impl FnOnce(Arc<AtomicBool>, Arc<AtomicBool>) -> S + Send + 'static,
    ) {
        // EventKit offers no cancellation for a synchronous fetch. One thread
        // owns the store for its lifetime. Dropping the channels stops it as
        // soon as the current call returns, without holding up dashboard exit.
        let changed = Arc::new(AtomicBool::new(false));
        let (requests, jobs) = mpsc::sync_channel(1);
        let (results, replies) = mpsc::sync_channel(1);
        let signals = (changed.clone(), self.woke.clone());
        let config = cfg.clone();
        thread::spawn(move || {
            let store = make_store(signals.0, signals.1);
            for now in jobs {
                let result = query(&store, &config, now).map(|(_, a)| Arc::new(a));
                if results.send(result).is_err() {
                    break;
                }
            }
        });
        let mut refresh = Refresh::default();
        let mut status = None;
        let mut requested_epoch = None;
        let mut in_flight = None;
        loop {
            let pending = self.history.lock().unwrap().pending();
            if let Some(history) = pending
                && history.save().is_err()
            {
                eprintln!("Calendar reminder timestamp could not be saved.");
            }
            let Some(session) = activity.wait() else {
                break;
            };
            let now = Local::now().timestamp();
            let epoch = self.snapshot(now).epoch;
            match replies.try_recv() {
                Ok(agenda) => {
                    let (generation, started) = in_flight.take().expect("one outstanding fetch");
                    if generation == epoch && refresh.completed(started, now, cfg.interval) {
                        let access = agenda.as_ref().err().copied().unwrap_or(Access::Full);
                        if status != Some(access) {
                            eprintln!("Calendar access: {access:?}");
                            status = Some(access);
                        }
                        self.snapshot(now).publish(
                            generation,
                            agenda,
                            now + cfg.interval + FETCH_GRACE,
                        );
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.snapshot(now).invalidate();
                    eprintln!("Calendar worker stopped.");
                    return;
                }
                Err(TryRecvError::Empty) => {}
            }
            if in_flight.is_none()
                && refresh.due(
                    now,
                    Instant::now(),
                    changed.swap(false, Ordering::AcqRel),
                    requested_epoch != Some(epoch),
                )
            {
                // A notification-driven fetch can start long before the next
                // scheduled poll. Bound the old snapshot in that case too.
                let mut snapshot = self.snapshot(now);
                // Disconnect invalidates the epoch under this same lock.
                // Don't start an old iteration against the new snapshot.
                if !activity.current(session) || snapshot.epoch != epoch {
                    continue;
                }
                snapshot.expires = snapshot.expires.min(now + FETCH_GRACE);
                if requests.try_send(now).is_err() {
                    snapshot.invalidate();
                    return;
                }
                requested_epoch = Some(epoch);
                in_flight = Some((epoch, now));
            }
            thread::park_timeout(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::{Event, View, schedule::Projection};
    use chrono::TimeZone;

    #[test]
    fn wake_cancels_the_painted_target_and_discards_late_replies() {
        let cfg = Config::parse(|_| None).unwrap();
        let monitor = Monitor::with_config(Some(cfg.clone()));
        let now = 1_800_000_000;
        let calendars = [Calendar {
            id: "local".into(),
            name: "Work".into(),
            account: "Local".into(),
            excluded: false,
        }];
        let mut projection = Projection::new(&calendars, &cfg, now, now + 86400);
        projection.push(
            Event {
                calendar_id: "local".into(),
                start: now + 60,
                end: now + 3600,
                ..Event::default()
            },
            || crate::calendar::links::extract("https://meet.google.com/abc-defg-hij"),
            || "Private".into(),
        );
        let agenda = Arc::new(projection.finish());
        let display = |t| monitor.display(Local.timestamp_opt(t, 0).unwrap(), false);
        monitor.publish_for_test(Ok(agenda.clone()), now);
        let painted = display(now).target;
        assert!(painted.meeting.is_some() && monitor.current(&painted, now));
        monitor.woke.store(true, Ordering::Release);
        assert!(!monitor.current(&painted, now));
        monitor
            .snapshot(now)
            .publish(painted.epoch, Ok(agenda.clone()), now + 65);
        let stale = display(now);
        assert!(matches!(stale.view, View::Refreshing));
        assert!(stale.flash.is_none() && stale.target.meeting.is_none());
        monitor.publish_for_test(Ok(agenda), now);
        assert!(!monitor.current(&painted, now));
        let fresh = display(now).target;
        assert!(monitor.current(&fresh, now));
        monitor.publish_for_test(Ok(Arc::default()), now);
        assert!(!monitor.current(&fresh, now));
        assert!(matches!(display(now + 20).view, View::Refreshing));
    }

    #[test]
    fn expired_snapshot_is_hidden_even_with_regular_ticks() {
        let mut snapshot = super::super::Snapshot::default();
        snapshot.publish(0, Ok(Arc::default()), 15);
        for now in 0..15 {
            snapshot.observe(now, false);
            assert!(snapshot.data.is_some());
        }
        snapshot.observe(15, false);
        assert!(snapshot.data.is_none());
    }

    #[test]
    fn blocked_native_fetch_does_not_prevent_shutdown_or_spawn_another_fetch() {
        struct Blocked(mpsc::SyncSender<()>, mpsc::Receiver<()>);
        impl Source for Blocked {
            fn fetch(&self, _: i64, _: i64, _: &Config) -> Result<(Vec<Calendar>, Agenda), Access> {
                self.0.send(()).unwrap();
                let _ = self.1.recv_timeout(Duration::from_secs(5));
                Ok((vec![], Agenda::default()))
            }
        }
        let cfg = Config::parse(|_| None).unwrap();
        let monitor = Monitor::with_config(Some(cfg.clone()));
        let activity = crate::live::Activity::default();
        activity.connect();
        let (entered, started) = mpsc::sync_channel(2);
        let (release, blocked) = mpsc::channel();
        let (exited, done) = mpsc::channel();
        thread::scope(|scope| {
            let supervisor = scope.spawn(|| {
                monitor.supervise(&activity, &cfg, move |_, _| Blocked(entered, blocked));
                exited.send(()).unwrap();
            });
            let limit = Duration::from_secs(2);
            let running = started.recv_timeout(limit);
            monitor.woke.store(true, Ordering::Release);
            supervisor.thread().unpark();
            let duplicate = started.recv_timeout(Duration::from_millis(250));
            activity.stop.store(true, Ordering::Relaxed);
            supervisor.thread().unpark();
            let stopped = done.recv_timeout(limit);
            let _ = release.send(());
            assert!(running.is_ok() && duplicate.is_err() && stopped.is_ok());
        });
    }

    #[test]
    fn reconnect_discards_in_flight_result_and_requests_new_snapshot() {
        struct Delayed(mpsc::SyncSender<()>, mpsc::Receiver<()>);
        impl Source for Delayed {
            fn fetch(&self, _: i64, _: i64, _: &Config) -> Result<(Vec<Calendar>, Agenda), Access> {
                self.0.send(()).unwrap();
                let _ = self.1.recv_timeout(Duration::from_secs(3));
                Ok((vec![], Agenda::default()))
            }
        }
        let cfg = Config::parse(|_| None).unwrap();
        let monitor = Monitor::with_config(Some(cfg.clone()));
        let activity = crate::live::Activity::default();
        let (entered, started) = mpsc::sync_channel(2);
        let (release, blocked) = mpsc::channel();
        thread::scope(|s| {
            let supervisor = s.spawn(|| {
                monitor.supervise(&activity, &cfg, move |_, _| Delayed(entered, blocked))
            });
            let limit = Duration::from_secs(2);
            let offline = started.recv_timeout(Duration::from_millis(50));
            activity.connect();
            let first = started.recv_timeout(limit);
            activity.disconnect();
            monitor.disconnect();
            release.send(()).unwrap();
            let paused = started.recv_timeout(Duration::from_millis(300));
            activity.connect();
            let second = started.recv_timeout(limit);
            let view = monitor.display(Local::now(), false).view;
            activity.stop.store(true, Ordering::Relaxed);
            supervisor.thread().unpark();
            let _ = release.send(());
            assert!(offline.is_err() && paused.is_err());
            assert!(first.is_ok() && second.is_ok());
            assert!(matches!(view, View::Refreshing));
        });
    }

    #[test]
    fn slow_fetches_cannot_trigger_a_refresh_loop() {
        let start = Instant::now();
        for (duration, delay) in [(3, 60), (10, 60), (11, 5), (70, 5)] {
            let mut r = Refresh::default();
            assert!(r.due(0, start, false, false));
            assert_eq!(r.completed(0, duration, 60), duration <= FETCH_GRACE);
            for ms in (200..=delay * 1000).step_by(200) {
                let elapsed = Duration::from_millis(duration as u64 * 1000 + ms);
                assert_eq!(
                    r.due(elapsed.as_secs() as i64, start + elapsed, false, false),
                    ms == delay * 1000
                );
            }
        }
    }

    #[test]
    fn discarded_fetch_retries_promptly_even_with_daily_polling() {
        let mut r = Refresh::default();
        let start = Instant::now();
        for t in [0, 16] {
            assert!(!r.completed(t, t + 11, 86400));
            for now in t + 11..=t + 16 {
                assert_eq!(r.due(now, start, false, false), now == t + 16);
            }
        }
        assert!(r.completed(32, 33, 86400));
        assert_eq!(r.next, 33 + 86400);
        assert!(!r.late);
    }

    #[test]
    fn refresh_debounces_and_detects_sleep_and_wall_clock_changes() {
        let mut r = Refresh::default();
        let tick = Instant::now();
        let mut due = |ms: i64, changed, wake| {
            let now = ms / 1000;
            let due = r.due(now, tick + Duration::from_millis(ms as u64), changed, wake);
            if due {
                r.completed(now, now, 60);
            }
            due
        };
        assert!(due(0, false, false));
        assert!(!due(300, true, false));
        assert!(!due(900, true, false));
        assert!(!due(1400, false, false));
        assert!(due(1600, false, false));
        for n in 2..61 {
            assert!(!due(n * 1000, false, false));
        }
        assert!(due(61000, false, false));
        assert!(due(61500, false, true));
        assert!(due(85000, false, false));
        assert!(due(81000, false, false));
    }
}
