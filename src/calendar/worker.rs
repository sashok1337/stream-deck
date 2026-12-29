use super::{Access, Agenda, Calendar, Config, Monitor, native};
use chrono::Local;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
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
    let until = now + cfg.days * 86400;
    // EventKit's range predicate includes occurrences overlapping the interval.
    store.fetch(now, until, cfg)
}

#[derive(Default)]
struct Refresh {
    last_idle: Option<i64>,
    next: i64,
    changed: Option<Instant>,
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

    // Only an unexpected gap while idle indicates sleep. A slow fetch should
    // still leave a full polling interval before the next fallback refresh.
    fn completed(&mut self, now: i64, interval: i64) {
        self.last_idle = Some(now);
        self.next = now + interval;
    }
}

impl Monitor {
    pub fn run(&self, stop: &AtomicBool) {
        let Some(cfg) = self.cfg.as_ref().filter(|cfg| cfg.enabled) else {
            return;
        };
        if cfg.infobar {
            let history = super::History::load();
            *self.history.lock().unwrap() = history;
        }
        let store = native::Store::new();
        store.request();
        let mut refresh = Refresh::default();
        let mut status = None;
        loop {
            let pending = self.history.lock().unwrap().pending();
            if let Some(history) = pending
                && history.save().is_err()
            {
                eprintln!("Calendar reminder timestamp could not be saved.");
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let now = Local::now().timestamp();
            if refresh.due(now, Instant::now(), store.changed(), store.woke()) {
                let agenda = query(&store, cfg, now).map(|(_, a)| Arc::new(a));
                let access = agenda.as_ref().err().copied().unwrap_or(Access::Full);
                if status != Some(access) {
                    eprintln!("Calendar access: {access:?}");
                    status = Some(access);
                }
                *self.agenda.lock().unwrap() = agenda;
                refresh.completed(Local::now().timestamp(), cfg.interval);
            }
            thread::park_timeout(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slow_fetches_cannot_trigger_a_refresh_loop() {
        let start = Instant::now();
        for duration in [3, 70] {
            let mut r = Refresh::default();
            assert!(r.due(0, start, false, false));
            r.completed(duration, 60);
            for ms in (200..=60_000).step_by(200) {
                let elapsed = Duration::from_millis(duration as u64 * 1000 + ms);
                assert_eq!(
                    r.due(elapsed.as_secs() as i64, start + elapsed, false, false),
                    ms == 60_000
                );
            }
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
                r.completed(now, 60);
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
