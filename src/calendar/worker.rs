use super::{Access, Agenda, Calendar, Config, Monitor, native};
use chrono::Utc;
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
    fn fetch(
        &self,
        from: i64,
        to: i64,
        cfg: &Config,
        current: &dyn Fn() -> bool,
    ) -> Result<(Vec<Calendar>, Agenda), Access>;
}
impl Source for native::Store {
    fn fetch(
        &self,
        from: i64,
        to: i64,
        cfg: &Config,
        current: &dyn Fn() -> bool,
    ) -> Result<(Vec<Calendar>, Agenda), Access> {
        self.fetch(from, to, cfg, Some(current))
    }
}

pub(super) fn query(
    store: &impl Source,
    cfg: &Config,
    now: i64,
    current: &dyn Fn() -> bool,
) -> Result<(Vec<Calendar>, Agenda), Access> {
    // A queued request can expire while the native store is being created.
    if !current() {
        return Err(Access::Unavailable);
    }
    let until = now + cfg.fetch_seconds();
    // EventKit's range predicate includes occurrences overlapping the interval.
    store.fetch(now, until, cfg, current)
}

#[derive(Default)]
struct Refresh {
    next: i64,
    changed: Option<(Instant, Instant)>,
    retry_delay: i64,
}

impl Refresh {
    fn due(&mut self, now: i64, tick: Instant, changed: bool, wake: bool) -> bool {
        if changed {
            let first = self.changed.map_or(tick, |(first, _)| first);
            let due = (tick + Duration::from_millis(650)).min(first + Duration::from_secs(2));
            self.changed = Some((first, due));
        }
        // A long wait between checks is normal. Snapshot::observe handles
        // wake and clock jumps on the one-second dashboard cadence.
        let edited = self.retry_delay == 0 && self.changed.is_some_and(|(_, at)| tick >= at);
        if wake || now >= self.next || edited {
            self.changed = None;
            return true;
        }
        false
    }

    fn delay(&self, wall_ms: i64, tick: Instant) -> Duration {
        let remaining = self.next.saturating_mul(1000).saturating_sub(wall_ms);
        let poll = Duration::from_millis(remaining.max(0) as u64);
        match self.changed {
            Some((_, due)) if self.retry_delay == 0 => {
                poll.min(due.saturating_duration_since(tick))
            }
            _ => poll,
        }
    }

    // A discarded result leaves no usable snapshot. Retry soon, without
    // treating time spent inside EventKit as a wake or starting a tight loop.
    fn completed(&mut self, started: i64, now: i64, elapsed: Duration, interval: i64) -> bool {
        let late = !within_grace(started, now, elapsed);
        if late {
            if self.retry_delay == 0 {
                eprintln!("Calendar query timed out. Retrying with backoff.");
            }
            self.retry_delay = (self.retry_delay * 2).clamp(5, 300);
            self.next = now + self.retry_delay;
        } else {
            self.retry_delay = 0;
            self.next = now + interval;
        }
        !late
    }
}

pub(super) const FETCH_GRACE: i64 = 10;

// Wall seconds include sleep but are rounded down. Also enforce the precise
// monotonic budget, including time queued before EventKit started the work.
fn within_grace(started: i64, now: i64, elapsed: Duration) -> bool {
    (0..=FETCH_GRACE).contains(&(now - started))
        && elapsed <= Duration::from_secs(FETCH_GRACE as u64)
}

impl Monitor {
    pub fn run(&self, activity: &Arc<crate::live::Activity>) {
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
        let signal = activity.clone();
        self.supervise(activity, cfg, move |changed, woke| {
            let store = native::Store::with_flags(changed, woke, Some(signal));
            store.request();
            store
        });
    }

    fn supervise<S: Source>(
        &self,
        activity: &Arc<crate::live::Activity>,
        cfg: &Config,
        make_store: impl FnOnce(Arc<AtomicBool>, Arc<AtomicBool>) -> S + Send + 'static,
    ) {
        // EventKit offers no cancellation for a synchronous fetch. One thread
        // owns the store for its lifetime. Dropping the channels stops it as
        // soon as the current call returns, without holding up dashboard exit.
        let _ = self.activity.set(activity.clone());
        let supervisor = activity.clone();
        let agenda = self.agenda.clone();
        let stop = activity.stop.clone();
        let (requests, jobs) = mpsc::sync_channel::<(u64, i64, Instant)>(1);
        let (results, replies) = mpsc::sync_channel(1);
        let signals = (self.changed.clone(), self.woke.clone());
        let config = cfg.clone();
        thread::spawn(move || {
            // Notify on a worker panic as well, after closing the reply channel.
            struct OnExit(Arc<crate::live::Activity>);
            impl Drop for OnExit {
                fn drop(&mut self) {
                    self.0.notify();
                }
            }
            let _exit = OnExit(supervisor.clone());
            let reply_sender = results;
            let store = make_store(signals.0.clone(), signals.1.clone());
            for (epoch, now, sent) in jobs {
                // A native call cannot be interrupted. Stop before starting
                // another batch on a disconnected or out-of-date snapshot.
                let current = || {
                    !stop.load(Ordering::Relaxed)
                        && !signals.0.load(Ordering::Acquire)
                        && !signals.1.load(Ordering::Acquire)
                        && agenda.lock().unwrap().epoch == epoch
                        && within_grace(now, chrono::Utc::now().timestamp(), sent.elapsed())
                };
                let result = query(&store, &config, now, &current).map(|(_, a)| Arc::new(a));
                if reply_sender.send(result).is_err() {
                    break;
                }
                supervisor.notify();
            }
        });
        let mut refresh = Refresh::default();
        let mut status = None;
        let mut requested_resume = None;
        let mut seen_epoch = None;
        let mut in_flight: Option<(u64, i64, Instant)> = None;
        loop {
            let revision = activity.revision();
            let pending = self.history.lock().unwrap().pending();
            if let Some(history) = pending
                && history.save().is_err()
            {
                eprintln!("Calendar reminder timestamp could not be saved.");
            }
            let Some(session) = activity.wait() else {
                break;
            };
            let now = Utc::now().timestamp();
            let (epoch, resumed_at) = {
                let snapshot = self.snapshot(now);
                (snapshot.epoch, snapshot.resumed_at)
            };
            match replies.try_recv() {
                Ok(agenda) => {
                    let (generation, started, sent) =
                        in_flight.take().expect("one outstanding fetch");
                    if requested_resume == Some(resumed_at)
                        && refresh.completed(started, now, sent.elapsed(), cfg.interval)
                        && generation == epoch
                    {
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
                    seen_epoch.replace(epoch) != Some(epoch),
                    requested_resume != Some(resumed_at),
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
                let job = (epoch, now, Instant::now());
                if requests.try_send(job).is_err() {
                    snapshot.invalidate();
                    return;
                }
                requested_resume = Some(resumed_at);
                in_flight = Some(job);
            }
            let delay = if in_flight.is_some() {
                // Publication validity is checked by the reader and on reply.
                // A stuck EventKit call needs no recurring short timer.
                Duration::from_secs(86400)
            } else {
                refresh.delay(Utc::now().timestamp_millis(), Instant::now())
            };
            activity.wait_for_change(session, revision, delay);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::{Event, View, schedule::Projection};
    use chrono::{Local, TimeZone};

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
    fn edit_during_fetch_discards_old_link_and_refetches_after_deletion() {
        struct Edited {
            changed: Arc<AtomicBool>,
            first: std::cell::Cell<bool>,
        }
        impl Source for Edited {
            fn fetch(
                &self,
                from: i64,
                to: i64,
                cfg: &Config,
                current: &dyn Fn() -> bool,
            ) -> Result<(Vec<Calendar>, Agenda), Access> {
                if !self.first.replace(false) {
                    return Ok((vec![], Agenda::default()));
                }
                let calendars = [Calendar {
                    id: "local".into(),
                    name: "Work".into(),
                    account: "Local".into(),
                    excluded: false,
                }];
                let mut projection = Projection::new(&calendars, cfg, from, to);
                projection.push(
                    Event {
                        calendar_id: "local".into(),
                        start: from + 60,
                        end: from + 3600,
                        ..Event::default()
                    },
                    || crate::calendar::links::extract("https://meet.google.com/abc-defg-hij"),
                    String::new,
                );
                assert!(current());
                self.changed.store(true, Ordering::Release);
                assert!(!current());
                // Simulate a blocking call that returned the old link anyway.
                Ok((vec![], projection.finish()))
            }
        }
        let cfg = Config::parse(|_| None).unwrap();
        let monitor = Monitor::with_config(Some(cfg.clone()));
        let activity = Arc::new(crate::live::Activity::default());
        activity.connect();
        thread::scope(|s| {
            s.spawn(|| {
                monitor.supervise(&activity, &cfg, |changed, _| Edited {
                    changed,
                    first: std::cell::Cell::new(true),
                })
            });
            let start = Instant::now();
            let result = loop {
                let display = monitor.display(Local::now(), false);
                if !matches!(display.view, View::Refreshing)
                    || start.elapsed() >= Duration::from_secs(4)
                {
                    break display;
                }
                thread::sleep(Duration::from_millis(10));
            };
            activity.shutdown();

            assert!(matches!(result.view, View::Empty));
            assert!(result.target.meeting.is_none());
        });
    }

    #[test]
    fn blocked_native_fetch_does_not_prevent_shutdown_or_spawn_another_fetch() {
        struct Blocked(mpsc::SyncSender<()>, mpsc::Receiver<()>);
        impl Source for Blocked {
            fn fetch(
                &self,
                _: i64,
                _: i64,
                _: &Config,
                _: &dyn Fn() -> bool,
            ) -> Result<(Vec<Calendar>, Agenda), Access> {
                self.0.send(()).unwrap();
                let _ = self.1.recv_timeout(Duration::from_secs(5));
                Ok((vec![], Agenda::default()))
            }
        }
        let cfg = Config::parse(|_| None).unwrap();
        let monitor = Monitor::with_config(Some(cfg.clone()));
        let activity = Arc::new(crate::live::Activity::default());
        activity.connect();
        let (entered, started) = mpsc::sync_channel(2);
        let (release, blocked) = mpsc::channel();
        let (exited, done) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                monitor.supervise(&activity, &cfg, move |_, _| Blocked(entered, blocked));
                exited.send(()).unwrap();
            });
            let limit = Duration::from_secs(2);
            let running = started.recv_timeout(limit);
            monitor.woke.store(true, Ordering::Release);
            activity.notify();
            let duplicate = started.recv_timeout(Duration::from_millis(250));
            activity.shutdown();

            let stopped = done.recv_timeout(limit);
            let _ = release.send(());
            assert!(running.is_ok() && duplicate.is_err() && stopped.is_ok());
        });
    }

    #[test]
    fn reconnect_discards_in_flight_result_and_requests_new_snapshot() {
        struct Delayed(mpsc::SyncSender<()>, mpsc::Receiver<()>);
        impl Source for Delayed {
            fn fetch(
                &self,
                _: i64,
                _: i64,
                _: &Config,
                current: &dyn Fn() -> bool,
            ) -> Result<(Vec<Calendar>, Agenda), Access> {
                self.0.send(()).unwrap();
                let _ = self.1.recv_timeout(Duration::from_secs(3));
                assert!(!current(), "disconnected or stopped fetch continued");
                Ok((vec![], Agenda::default()))
            }
        }
        let cfg = Config::parse(|_| None).unwrap();
        let monitor = Monitor::with_config(Some(cfg.clone()));
        let activity = Arc::new(crate::live::Activity::default());
        let (entered, started) = mpsc::sync_channel(2);
        let (release, blocked) = mpsc::channel();
        thread::scope(|s| {
            s.spawn(|| monitor.supervise(&activity, &cfg, move |_, _| Delayed(entered, blocked)));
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
            activity.shutdown();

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
            assert_eq!(
                r.completed(0, duration, Duration::from_secs(duration as u64), 60),
                duration <= FETCH_GRACE
            );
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
    fn subsecond_overrun_cannot_publish_or_skip_backoff() {
        let mut r = Refresh::default();
        assert!(!r.completed(0, 10, Duration::from_millis(10_001), 60));
        assert_eq!(r.next, 15);
        assert!(!within_grace(0, 11, Duration::from_secs(1)));
        assert!(!within_grace(10, 9, Duration::from_secs(1)));
    }

    #[test]
    fn repeated_overruns_back_off_even_with_edits_and_recover() {
        let mut r = Refresh::default();
        let start = Instant::now();
        let mut t = 0;
        for delay in [5, 10, 20, 40, 80, 160, 300, 300] {
            assert!(!r.completed(t, t + 11, Duration::from_secs(11), 86400));
            t += 11;
            for now in t..=t + delay {
                let tick = start + Duration::from_secs(now as u64);
                assert_eq!(r.due(now, tick, true, false), now == t + delay);
            }
            t += delay;
        }
        assert!(r.completed(t, t + 1, Duration::from_secs(1), 86400));
        assert_eq!(r.next, t + 1 + 86400);
        assert_eq!(r.retry_delay, 0);
    }

    #[test]
    fn exact_debounce_deadline_and_backoff_do_not_require_polling() {
        let tick = Instant::now();
        let mut r = Refresh::default();
        assert!(r.completed(0, 0, Duration::ZERO, 60));
        assert_eq!(r.delay(1, tick), Duration::from_millis(59999));
        assert!(!r.due(0, tick, true, false));
        assert_eq!(r.delay(1, tick), Duration::from_millis(650));
        for ms in [500, 1000, 1500, 1999] {
            let at = tick + Duration::from_millis(ms);
            assert!(!r.due(1, at, true, false));
        }
        assert_eq!(
            r.delay(2000, tick + Duration::from_millis(1999)),
            Duration::from_millis(1)
        );
        assert!(r.due(2, tick + Duration::from_secs(2), true, false));
        assert!(!r.completed(2, 13, Duration::from_secs(11), 60));
        assert!(!r.due(13, tick, true, false));
        assert_eq!(r.delay(13000, tick), Duration::from_secs(5));
    }

    #[test]
    fn continuous_edits_cannot_starve_refresh() {
        let start = Instant::now();
        let mut r = Refresh::default();
        assert!(r.completed(0, 0, Duration::ZERO, 60));
        for n in 1..=13 {
            let tick = start + Duration::from_millis(n * 200);
            assert_eq!(r.due(n as i64 / 5, tick, n % 3 == 0, false), n == 13);
        }
    }

    #[test]
    fn refresh_debounces_and_detects_sleep_and_wall_clock_changes() {
        let mut r = Refresh::default();
        let tick = Instant::now();
        let mut due = |ms: i64, changed, wake| {
            let now = ms / 1000;
            let due = r.due(now, tick + Duration::from_millis(ms as u64), changed, wake);
            if due {
                r.completed(now, now, Duration::ZERO, 60);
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
        // Long idle waits no longer imply sleep. The snapshot reports a
        // wake or clock jump separately through its resume generation.
        assert!(!due(85000, false, false));
        assert!(due(85000, false, true));
        assert!(due(81000, false, true));
    }
}
