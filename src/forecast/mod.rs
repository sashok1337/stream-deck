mod cache;
mod config;
mod http;

use crate::model::Limits;
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
pub use config::Config;
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const MIN_INTERVAL: u64 = 300;
const MAX_FAILURES: u8 = 5;
const CACHE: &str = "forecast.json";
const SCHEDULE: &str = "forecast-schedule.json";

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Forecast {
    generated_at: DateTime<Utc>,
    refresh_interval_seconds: u32,
    last_reset_at: DateTime<Utc>,
    next24_hours: Prediction,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Prediction {
    #[serde(deserialize_with = "fraction")]
    probability: f64,
}

fn fraction<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let p = f64::deserialize(d)?;
    if (0.0..=1.0).contains(&p) {
        Ok(p)
    } else {
        Err(serde::de::Error::custom("invalid probability"))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Display {
    Disabled,
    #[default]
    Unavailable,
    Percent(u8),
}

impl Forecast {
    fn display(&self, now_ms: i64, stale: u64) -> Display {
        self.reading(stale).visible(now_ms)
    }
    fn reading(&self, stale: u64) -> Reading {
        Reading::new(
            (self.next24_hours.probability * 100.).round() as u8,
            self.generated_at.timestamp_millis(),
            stale,
        )
    }
}

// Keep expiry in the snapshot, so the renderer can age out an observation
// even while the worker is waiting for DNS, an HTTP body, or a cache lock.
#[derive(Clone, Copy, Debug, Default)]
pub enum Reading {
    Disabled,
    #[default]
    Missing,
    Available {
        percentage: u8,
        from: i64,
        through: i64,
    },
}
impl Reading {
    pub fn new(percentage: u8, from: i64, stale: u64) -> Self {
        Self::Available {
            percentage,
            from,
            through: from.saturating_add(millis(stale)),
        }
    }
    pub fn visible(self, now_ms: i64) -> Display {
        match self {
            Self::Disabled => Display::Disabled,
            Self::Available {
                percentage,
                from,
                through,
            } if (from..=through).contains(&now_ms) => Display::Percent(percentage),
            _ => Display::Unavailable,
        }
    }
}

fn millis(seconds: u64) -> i64 {
    i64::try_from(seconds.saturating_mul(1000)).unwrap_or(i64::MAX)
}

#[derive(Default, Serialize, Deserialize)]
struct Schedule {
    next_ms: i64,
    failures: u8,
}

fn poll_current(
    dir: &Path,
    cfg: Config,
    limits: &Mutex<Limits>,
    reset: &AtomicBool,
    clock: impl Fn() -> i64,
    current: impl Fn() -> bool,
    fetch: impl FnOnce() -> Option<http::Outcome>,
) -> Result<i64> {
    if !cfg.enabled {
        limits.lock().unwrap().forecast = Reading::Disabled;
        return Ok(i64::MAX);
    }
    let guard = cache::lock(dir)?;
    let now = clock();
    let old = cache::load::<Forecast>(dir, CACHE)
        .ok()
        .flatten()
        .filter(|o| o.last_reset_at <= o.generated_at && o.generated_at.timestamp_millis() <= now);
    // After a failed write the display can be ahead of disk. Neither an
    // older file nor a delayed response may roll that observation back.
    let observed = {
        let mut current = limits.lock().unwrap();
        let previous = match current.forecast {
            Reading::Available { from, .. } if from <= now => Some(from),
            _ => None,
        };
        if let Some(data) = old
            && previous.is_none_or(|t| data.generated_at.timestamp_millis() >= t)
        {
            current.forecast = data.reading(cfg.stale);
        }
        previous
    };
    // A bad reservation blocks requests, even if a cached forecast can
    // still be displayed. Only a missing schedule is a first run.
    let mut schedule = match cache::load::<Schedule>(dir, SCHEDULE)? {
        Some(saved) => {
            ensure!(
                saved.next_ms > 0 && saved.failures <= MAX_FAILURES,
                "invalid forecast schedule"
            );
            saved
        }
        None => Schedule::default(),
    };
    let mut interval = cfg.interval.max(MIN_INTERVAL);
    if let Some(data) = old {
        interval = interval.max(data.refresh_interval_seconds.into());
        schedule.next_ms = schedule.next_ms.max(
            data.generated_at
                .timestamp_millis()
                .saturating_add(millis(interval)),
        );
    }
    if now < schedule.next_ms {
        return Ok(schedule.next_ms);
    }

    // Reserve the entire interval before sending, even if killed mid-request.
    if !current() {
        return Ok(now);
    }
    let previous = schedule.next_ms;
    schedule.next_ms = now.saturating_add(millis(interval));
    guard.save(SCHEDULE, &schedule)?;
    let Some(outcome) = current().then(fetch).flatten() else {
        // No request started. Restore the earlier deadline under the same
        // lock. A first run has no earlier reservation and is due immediately.
        schedule.next_ms = previous.max(1);
        guard.save(SCHEDULE, &schedule)?;
        return Ok(now);
    };
    let done = clock();
    let mut new_reset = false;
    if let Some(mut data) = outcome.data.filter(|s| {
        s.last_reset_at <= s.generated_at
            && s.display(done, cfg.stale) != Display::Unavailable
            && observed.is_none_or(|t| s.generated_at.timestamp_millis() >= t)
            && old.is_none_or(|o| o.generated_at <= s.generated_at)
    }) {
        if let Some(previous) = old {
            new_reset = data.last_reset_at > previous.last_reset_at;
            data.last_reset_at = data.last_reset_at.max(previous.last_reset_at);
        }
        interval = cfg
            .interval
            .max(MIN_INTERVAL)
            .max(data.refresh_interval_seconds.into());
        schedule.failures = 0;
        if guard.save(CACHE, &data).is_err() {
            new_reset = false;
            eprintln!("Could not persist forecast. Keeping the reading in memory.");
        }
        limits.lock().unwrap().forecast = data.reading(cfg.stale);
    } else {
        // Even a stale publication may specify a longer polling floor.
        if let Some(data) = outcome.data {
            interval = interval.max(data.refresh_interval_seconds.into());
        }
        schedule.failures = schedule.failures.saturating_add(1).min(MAX_FAILURES);
        interval = interval.max((MIN_INTERVAL << (schedule.failures - 1)).min(3600));
        eprintln!("LunarWerx forecast unavailable. Retrying after the polling delay.");
    }
    // Signal only after the new high-water mark has been committed.
    if new_reset {
        reset.store(true, Ordering::Release);
    }
    schedule.next_ms = done.saturating_add(millis(interval.max(outcome.retry_after)));
    if guard.save(SCHEDULE, &schedule).is_err() {
        // The worker still needs to honor Retry-After even when the file
        // system failed after the shorter pre-request reservation.
        eprintln!("Could not persist forecast polling deadline. Keeping it in memory.");
    }
    Ok(schedule.next_ms)
}

pub fn run(
    cfg: Config,
    activity: &crate::live::Activity,
    limits: &Mutex<Limits>,
    reset: &AtomicBool,
) {
    if !cfg.enabled {
        return;
    }
    let clock = || Utc::now().timestamp_millis();
    while let Some(session) = activity.wait() {
        let current = || activity.current(session);
        let result = crate::cache::directory().and_then(|dir| {
            poll_current(&dir, cfg, limits, reset, clock, current, || {
                http::fetch(cfg.timeout, &activity.stop, current)
            })
        });
        if reset.load(Ordering::Acquire) {
            activity.notify();
        }
        let next = match result {
            Ok(next) => next,
            Err(_) => {
                eprintln!("LunarWerx cache busy or unavailable. Will retry.");
                clock() + 30_000
            }
        };
        // Wall-clock comparison catches a deadline crossed during macOS sleep.
        while let Some(session) = activity.wait() {
            let revision = activity.revision();
            let remaining = next.saturating_sub(clock());
            if remaining <= 0 {
                break;
            }
            // Bound even a malformed or extremely distant Retry-After.
            let delay = Duration::from_millis(remaining as u64).min(Duration::from_secs(86400));
            activity.wait_for_change(session, revision, delay);
        }
    }
}

#[cfg(test)]
mod tests;
