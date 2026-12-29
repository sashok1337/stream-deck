//! Local read-only event projection. Native event objects never leave the worker.
mod config;
mod diagnostics;
mod links;
mod native;
mod reminders;
mod schedule;
mod worker;

use chrono::{DateTime, Local};
use config::Config;
pub use diagnostics::{check, diagnose};
use reminders::History;
pub use reminders::Led;
use schedule::{Agenda, Meeting};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Unknown,
    Denied,
    Restricted,
    WriteOnly,
    Full,
    Unavailable,
}

pub struct Calendar {
    pub id: String,
    pub name: String,
    pub account: String,
    pub excluded: bool,
}

#[derive(Default)]
struct Event {
    pub id: String,
    pub calendar_id: String,
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
    pub declined: bool,
    pub cancelled: bool,
    pub free: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Teams,
    Meet,
    Zoom,
    Other,
}

#[derive(Clone, PartialEq, Eq)]
pub enum View {
    Disabled,
    Refreshing,
    NoAccess,
    Empty,
    Meeting {
        provider: Provider,
        title: String,
        local_start: chrono::NaiveDateTime,
        days: i64,
        seconds: i64,
        duration: i64,
        progress: u32,
        call: bool,
        upcoming: i64,
        imminent: i64,
    },
}

pub struct Monitor {
    cfg: Option<Config>,
    history: Mutex<History>,
    agenda: Arc<Mutex<Snapshot>>,
    changed: Arc<AtomicBool>,
    woke: Arc<AtomicBool>,
    activity: OnceLock<Arc<crate::live::Activity>>,
}

// The display, key handler and refresh supervisor can resume in any order.
// The first observer of a wake invalidates both painted and in-flight data.
#[derive(Default)]
struct Snapshot {
    epoch: u64,
    // Wake and reconnect bypass edit debouncing.
    resumed_at: u64,
    last: Option<i64>,
    expires: i64,
    data: Option<Result<Arc<Agenda>, Access>>,
}

impl Snapshot {
    fn observe(&mut self, now: i64, woke: bool) {
        // A renderer can have sampled just before a second boundary.
        if woke
            || self
                .last
                .is_some_and(|last| !(-1..=2).contains(&(now - last)))
        {
            self.invalidate();
        }
        self.last = Some(now);
        if now >= self.expires {
            self.data = None;
        }
    }

    fn invalidate(&mut self) {
        self.edited();
        self.resumed_at = self.epoch;
    }

    fn edited(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.data = None;
    }

    fn publish(&mut self, epoch: u64, data: Result<Arc<Agenda>, Access>, expires: i64) {
        if self.epoch == epoch {
            self.data = Some(data);
            self.expires = expires;
        }
    }
}

#[derive(Clone, Default)]
pub struct Target {
    enabled: bool,
    epoch: u64,
    meeting: Option<Arc<Meeting>>,
}

impl Target {
    pub fn same_action(&self, other: &Self) -> bool {
        self.enabled == other.enabled
            && self.epoch == other.epoch
            && match (&self.meeting, &other.meeting) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.same_action(b),
                _ => false,
            }
    }
}

pub struct Display {
    pub view: View,
    pub target: Target,
    pub led: Led,
    pub flash: Option<View>,
}

impl Monitor {
    pub fn new() -> Self {
        let cfg = Config::load()
            .map_err(|e| eprintln!("Calendar configuration error: {e}"))
            .ok();
        Self::with_config(cfg)
    }

    fn with_config(cfg: Option<Config>) -> Self {
        Self {
            cfg,
            agenda: Arc::default(),
            changed: Arc::default(),
            history: Mutex::default(),
            woke: Arc::default(),
            activity: OnceLock::new(),
        }
    }

    pub fn disconnect(&self) {
        self.agenda.lock().unwrap().invalidate();
    }

    fn snapshot(&self, stamp: i64) -> std::sync::MutexGuard<'_, Snapshot> {
        let mut snapshot = self.agenda.lock().unwrap();
        // Consume edits under the same lock used to publish and authorize
        // targets. Whichever observer arrives first invalidates old results.
        if self.changed.swap(false, Ordering::AcqRel) {
            snapshot.edited();
        }
        let previous = snapshot.resumed_at;
        snapshot.observe(stamp, self.woke.swap(false, Ordering::AcqRel));
        // The dashboard can be first to notice a discontinuity.
        if previous != snapshot.resumed_at
            && let Some(activity) = self.activity.get()
        {
            activity.notify();
        }
        snapshot
    }

    #[cfg(test)]
    fn publish_for_test(&self, result: Result<Arc<Agenda>, Access>, stamp: i64) {
        let mut snapshot = self.snapshot(stamp);
        let epoch = snapshot.epoch;
        snapshot.publish(epoch, result, stamp + 65);
    }

    pub fn display(&self, now: DateTime<Local>, in_call: bool) -> Display {
        let mut display = Display {
            view: View::NoAccess,
            target: Target::default(),
            led: Led::Default,
            flash: None,
        };
        let Some(cfg) = &self.cfg else { return display };
        if !cfg.enabled {
            display.view = View::Disabled;
            return display;
        }
        display.target.enabled = true;
        let stamp = now.timestamp();
        let agenda = {
            let snapshot = self.snapshot(stamp);
            display.target.epoch = snapshot.epoch;
            match snapshot.data.as_ref() {
                Some(Ok(agenda)) => Arc::clone(agenda),
                Some(Err(_)) => return display,
                None => {
                    display.view = View::Refreshing;
                    return display;
                }
            }
        };
        let (selected, next) = agenda.selection(stamp, cfg);
        if let Some(selected) = selected {
            display.target.meeting = Some(selected.clone());
            display.view = selected.view(&now, cfg, in_call);
            let seconds = selected.start - stamp;
            display.led = Led::at(seconds, cfg);
            // The right LED can warn of the next appointment while the key
            // still offers a late join for the meeting in progress.
            if let Some(next) = next {
                if display.led == Led::Default {
                    display.led = Led::at(next.start - stamp, cfg);
                }
                if cfg.infobar
                    && self
                        .history
                        .lock()
                        .unwrap()
                        .tick(Some(next.start), stamp, cfg)
                        .is_some()
                {
                    let mut view = next.view(&now, cfg, false);
                    if let View::Meeting { seconds, .. } = &mut view {
                        *seconds = next.start - stamp;
                    }
                    display.flash = Some(view);
                    if let Some(activity) = self.activity.get() {
                        activity.notify();
                    }
                }
            }
        } else {
            display.view = View::Empty;
        }
        display
    }

    fn current(&self, target: &Target, stamp: i64) -> bool {
        let snapshot = self.snapshot(stamp);
        if target.epoch != snapshot.epoch {
            return false;
        }
        let Some(m) = &target.meeting else {
            return true;
        };
        stamp < m.end
            && matches!(&snapshot.data, Some(Ok(agenda)) if agenda.meetings.iter().any(|entry| {
                Arc::ptr_eq(entry, m) || entry.same_action(m)
            }))
    }

    pub fn launch(self: &Arc<Self>, target: Target, long: bool, stop: &Arc<AtomicBool>) {
        let deadline = links::Deadline::new();
        let Some(cfg) = self.cfg.as_ref().filter(|_| target.enabled) else {
            return;
        };
        if !self.current(&target, Local::now().timestamp()) {
            return;
        }
        let native = match target.meeting.as_deref().map(Meeting::provider) {
            Some(Provider::Teams) => cfg.native_teams,
            Some(Provider::Zoom) => cfg.native_zoom,
            _ => false,
        };
        let browser = cfg.browser.clone();
        // One dispatch at a time. Never queue arbitrary delayed clicks when
        // LaunchServices is busy or a preferred application is unavailable.
        static BUSY: AtomicBool = AtomicBool::new(false);
        if BUSY.swap(true, Ordering::AcqRel) {
            return;
        }
        let monitor = self.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let selected = target.meeting.as_deref();
            let link = selected.filter(|_| !long).and_then(|m| m.link.as_ref());
            let date = selected.map(|m| (m.start, m.id.as_str()));
            if !links::open(link, date, native, &browser, deadline, || {
                !stop.load(Ordering::Relaxed) && monitor.current(&target, Local::now().timestamp())
            }) {
                eprintln!(
                    "Calendar action could not be confirmed. Check application availability."
                );
            }
            BUSY.store(false, Ordering::Release);
        });
    }
}

#[cfg(test)]
mod tests;
