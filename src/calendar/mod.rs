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
    Arc, Mutex,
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
    NoAccess,
    Empty,
    Meeting {
        provider: Provider,
        title: String,
        local_start: chrono::NaiveDateTime,
        days: i64,
        seconds: i64,
        duration: i64,
        call: bool,
        upcoming: i64,
        imminent: i64,
    },
}

pub struct Monitor {
    cfg: Option<Config>,
    history: Mutex<History>,
    agenda: Mutex<Result<Arc<Agenda>, Access>>,
}

#[derive(Clone, Default)]
pub struct Target {
    enabled: bool,
    meeting: Option<Arc<Meeting>>,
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
        Self {
            cfg,
            agenda: Mutex::new(Err(Access::Unknown)),
            history: Mutex::default(),
        }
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
        let Ok(agenda) = self.agenda.lock().unwrap().clone() else {
            return display;
        };
        let stamp = now.timestamp();
        if let Some(selected) = agenda.select(stamp, cfg.imminent) {
            display.target.meeting = Some(selected.clone());
            display.view = selected.view(&now, cfg, in_call);
            let seconds = selected.start - stamp;
            display.led = Led::at(seconds, cfg);
            // The right LED can warn of the next appointment while the key
            // still offers a late join for the meeting in progress.
            if let Some(next) = agenda.next(stamp) {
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
                }
            }
        } else {
            display.view = View::Empty;
        }
        display
    }

    pub fn launch(&self, target: Target, long: bool) {
        let Some(cfg) = self.cfg.as_ref().filter(|_| target.enabled) else {
            return;
        };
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
        std::thread::spawn(move || {
            let selected = target.meeting.as_deref();
            let link = selected.filter(|_| !long).and_then(|m| m.link.as_ref());
            let date = selected.map(|m| (m.start, m.id.as_str()));
            if !links::open(link, date, native, &browser) {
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
