mod cache;
mod config;
mod http;

use crate::model::Limits;
use anyhow::Result;
use chrono::{DateTime, Utc};
pub use config::Config;
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

const MIN_INTERVAL: u64 = 300;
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

fn poll(
    dir: &Path,
    cfg: Config,
    limits: &Mutex<Limits>,
    reset: &AtomicBool,
    clock: impl Fn() -> i64,
    fetch: impl FnOnce() -> http::Outcome,
) -> Result<i64> {
    if !cfg.enabled {
        limits.lock().unwrap().forecast = Reading::Disabled;
        return Ok(i64::MAX);
    }
    let _guard = cache::lock(dir)?;
    let now = clock();
    let old = cache::load::<Forecast>(dir, CACHE)
        .ok()
        .flatten()
        .filter(|o| o.last_reset_at <= o.generated_at && o.generated_at.timestamp_millis() <= now);
    // Only a missing schedule is a first run. A read or decode failure
    // must not erase a reservation made by an earlier process.
    let mut schedule: Schedule = cache::load(dir, SCHEDULE)?.unwrap_or_default();
    let mut interval = cfg.interval.max(MIN_INTERVAL);
    if let Some(data) = old {
        interval = interval.max(data.refresh_interval_seconds.into());
        schedule.next_ms = schedule.next_ms.max(
            data.generated_at
                .timestamp_millis()
                .saturating_add(millis(interval)),
        );
        limits.lock().unwrap().forecast = data.reading(cfg.stale);
    }
    if now < schedule.next_ms {
        return Ok(schedule.next_ms);
    }

    // Reserve the entire interval before sending, even if killed mid-request.
    schedule.next_ms = now.saturating_add(millis(interval));
    cache::save(dir, SCHEDULE, &schedule)?;
    let outcome = fetch();
    let done = clock();
    let mut new_reset = false;
    if let Some(mut data) = outcome.data.filter(|s| {
        s.last_reset_at <= s.generated_at
            && s.display(done, cfg.stale) != Display::Unavailable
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
        if cache::save(dir, CACHE, &data).is_err() {
            new_reset = false;
            eprintln!("Could not persist forecast. Keeping the reading in memory.");
        }
        limits.lock().unwrap().forecast = data.reading(cfg.stale);
    } else {
        // Even a stale publication may specify a longer polling floor.
        if let Some(data) = outcome.data {
            interval = interval.max(data.refresh_interval_seconds.into());
        }
        schedule.failures = schedule.failures.saturating_add(1).min(5);
        interval = interval.max((MIN_INTERVAL << (schedule.failures - 1)).min(3600));
        eprintln!("LunarWerx forecast unavailable. Retrying after the polling delay.");
    }
    // Signal only after the new high-water mark has been committed.
    if new_reset {
        reset.store(true, Ordering::Relaxed);
    }
    schedule.next_ms = done.saturating_add(millis(interval.max(outcome.retry_after)));
    if cache::save(dir, SCHEDULE, &schedule).is_err() {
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
    while activity.wait().is_some() {
        let result = crate::cache::directory().and_then(|dir| {
            poll(&dir, cfg, limits, reset, clock, || {
                http::fetch(cfg.timeout, &activity.stop)
            })
        });
        let next = match result {
            Ok(next) => next,
            Err(_) => {
                eprintln!("LunarWerx cache busy or unavailable. Will retry.");
                clock() + 30_000
            }
        };
        // Wall-clock comparison catches a deadline crossed during macOS sleep.
        while activity.wait().is_some() && clock() < next {
            thread::park_timeout(Duration::from_millis(500));
        }
    }
}

#[cfg(test)]
mod tests;
