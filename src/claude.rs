use crate::{
    claude_probe,
    model::{Claude, Limits, Window},
};
use anyhow::{Context, Result, ensure};
use chrono::Utc;
use serde::Deserialize;
use serde_json::Value;
use std::{
    env,
    fs::{DirBuilder, File, TryLockError},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

const FILE: &str = "claude.json";

fn directory() -> Result<PathBuf> {
    let path = match env::var_os("NEO_CACHE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => {
            PathBuf::from(env::var_os("HOME").context("HOME is unset")?).join("Library/Caches/neo")
        }
    };
    ensure!(path.is_absolute(), "cache directory must be absolute");
    Ok(path)
}

fn private(path: &Path, is_dir: bool) -> Result<File> {
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | if is_dir { libc::O_DIRECTORY } else { 0 };
    let file = File::options().read(true).custom_flags(flags).open(path)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions or failure modes.
    let uid = unsafe { libc::geteuid() };
    let mode = if is_dir { 0o700 } else { 0o600 };
    ensure!(
        meta.uid() == uid && meta.mode() & 0o777 == mode && (is_dir || meta.is_file()),
        "expected private Claude cache"
    );
    Ok(file)
}

fn load(dir: &Path) -> Result<Claude> {
    let file = private(&dir.join(FILE), false)?;
    ensure!(file.metadata()?.len() <= 4096, "oversized cache");
    let value: Value =
        serde_json::from_reader(file.take(4096)).map_err(|_| anyhow::anyhow!("invalid cache"))?;
    let now = Utc::now().timestamp();
    let window = |key: &str| {
        let w: Window = serde_json::from_value(value[key].clone()).ok()?;
        let w = match w.reset {
            Some(time) => Window::new(w.used, time, w.observed_ms)?,
            None if key == "five_hour" && w.used == 0. => Window::inactive_session(w.observed_ms),
            None => return None,
        };
        w.current(now).then_some(w)
    };
    let data = Claude {
        five_hour: window("five_hour"),
        seven_day: window("seven_day"),
    };
    ensure!(data != Claude::default(), "no current Claude limits");
    Ok(data)
}

pub fn read() -> Result<Claude> {
    let dir = directory()?;
    private(&dir, true)?;
    load(&dir)
}

// Ignore all other status-line fields, including workspace and context details.
#[derive(Deserialize)]
struct Status {
    rate_limits: Option<RateLimits>,
}
#[derive(Deserialize)]
struct RateLimits {
    five_hour: Option<Value>,
    seven_day: Option<Value>,
}

fn parse(input: impl Read, observed_ms: i64) -> Result<Claude> {
    let status: Status = serde_json::from_reader(input)
        .map_err(|_| anyhow::anyhow!("invalid Claude status line"))?;
    let Some(limits) = status.rate_limits else {
        return Ok(Claude::default());
    };
    let window = |v: Option<Value>| {
        let v = v?;
        Window::new(
            v["used_percentage"].as_f64()?,
            v["resets_at"].as_i64()?,
            observed_ms,
        )
    };
    Ok(Claude {
        five_hour: window(limits.five_hour),
        seven_day: window(limits.seven_day),
    })
}

fn merge(slot: &mut Option<Window>, incoming: Option<Window>) {
    let Some(new) = incoming else { return };
    // A delayed helper may finish last. For a tie, prefer the later reset
    // and then higher usage within that same limit window.
    if slot.is_none_or(|old| {
        // The terminal displays reset times with minute precision. A newer
        // reading in the same minute can supplement an exact status-line time.
        (new.reset >= old.reset
            || !old.current(new.observed_ms / 1000)
            || new
                .reset
                .zip(old.reset)
                .is_some_and(|(n, o)| n % 60 == 0 && n / 60 == o / 60))
            && (new.observed_ms, new.reset, new.used) > (old.observed_ms, old.reset, old.used)
    }) {
        let reset = slot
            .filter(|old| {
                old.reset
                    .zip(new.reset)
                    .is_some_and(|(o, n)| o / 60 == n / 60)
            })
            .map_or(new.reset, |old| old.reset.max(new.reset));
        *slot = Some(Window { reset, ..new });
    }
}

fn save(dir: &Path, incoming: Claude) -> Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    // Lock the directory, since atomic replacement changes the file's inode.
    let lock = private(dir, true)?;
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if start.elapsed() < Duration::from_millis(200) => {
                thread::sleep(Duration::from_millis(4))
            }
            Err(e) => return Err(e.into()),
        }
    }
    let old = load(dir).unwrap_or_default();
    let mut data = old;
    merge(&mut data.five_hour, incoming.five_hour);
    merge(&mut data.seven_day, incoming.seven_day);
    if data != old {
        // NamedTempFile creates a private 0600 file on Unix.
        let mut file = NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, &data)?;
        file.persist(dir.join(FILE))?;
    }
    Ok(())
}

pub fn helper() -> Result<()> {
    let observed_ms = Utc::now().timestamp_millis();
    let incoming = parse(io::stdin().lock(), observed_ms)?;
    if incoming != Claude::default() {
        save(&directory()?, incoming).map_err(|_| anyhow::anyhow!("cannot update Claude cache"))?;
    }
    Ok(())
}

const REFRESH: i64 = 15 * 60;
const RESET_GRACE: i64 = 5;

fn next_probe(last: i64, data: Claude) -> i64 {
    [data.five_hour, data.seven_day]
        .into_iter()
        .flatten()
        .filter_map(|w| w.reset.map(|reset| reset + RESET_GRACE))
        .filter(|t| *t > last)
        .fold(last + REFRESH, i64::min)
}

fn publish(limits: &Mutex<Limits>, data: Claude) {
    let dest = &mut limits.lock().unwrap().claude;
    merge(&mut dest.five_hour, data.five_hour);
    merge(&mut dest.seven_day, data.seven_day);
}

pub fn monitor(stop: &AtomicBool, limits: &Mutex<Limits>) {
    let mut last = None;
    let mut previous = Utc::now().timestamp();
    while !stop.load(Ordering::Relaxed) {
        if let Ok(data) = read() {
            publish(limits, data);
        }
        let now = Utc::now().timestamp();
        let data = limits.lock().unwrap().claude;
        // Use wall time so a missed deadline during sleep fires on wake.
        let stale = [data.five_hour, data.seven_day]
            .into_iter()
            .flatten()
            .any(|w| w.stale(now) || !w.current(now));
        let woke = now - previous > 5;
        if last.is_none_or(|t| {
            now < t || now >= next_probe(t, data) || (woke && stale && now - t >= 60)
        }) {
            last = Some(now);
            match claude_probe::probe(stop) {
                Ok(fresh) => {
                    publish(limits, fresh);
                    if directory().and_then(|dir| save(&dir, fresh)).is_err() {
                        eprintln!("Could not update private Claude cache. Using in-memory data.");
                    }
                }
                Err(e) if !stop.load(Ordering::Relaxed) => {
                    eprintln!("Claude usage unavailable: {e}")
                }
                Err(_) => return,
            }
        }
        previous = Utc::now().timestamp();
        thread::park_timeout(Duration::from_secs(1));
    }
}

pub fn diagnose() -> Result<()> {
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))?;
    let data = claude_probe::probe(&stop)?;
    for (name, window) in [("Session", data.five_hour), ("Week", data.seven_day)] {
        if let Some(w) = window {
            let Some(time) = w.reset else {
                println!("{name}: {}% used, no reset reported", w.used);
                continue;
            };
            let reset = chrono::DateTime::from_timestamp(time, 0).context("invalid reset")?;
            println!(
                "{name}: {}% used, resets {}",
                w.used,
                reset.with_timezone(&chrono::Local).format("%F %R %Z")
            );
        } else {
            println!("{name}: unavailable");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polling_honors_both_resets_and_keeps_previous_observations() {
        let data = Claude {
            five_hour: Window::new(1., 1200, 1_000_000),
            seven_day: Window::new(3., 1300, 1_000_000),
        };
        assert_eq!(next_probe(1000, Claude::default()), 1900);
        assert_eq!(next_probe(1000, data), 1205);
        assert_eq!(next_probe(1205, data), 1305);
        assert_eq!(next_probe(1305, data), 2205);
        let limits = Mutex::new(Limits::default());
        publish(&limits, data);
        publish(&limits, Claude::default());
        assert_eq!(limits.lock().unwrap().claude, data);
    }

    #[test]
    fn rejects_bad_values_per_window() {
        let input = br#"{"rate_limits":{"five_hour":{"used_percentage":101,"resets_at":201},"seven_day":{"used_percentage":0,"resets_at":202}}}"#;
        let result = parse(&input[..], 100_000).unwrap();
        assert_eq!(result.five_hour, None);
        assert_eq!(result.seven_day, Window::new(0., 202, 100_000));
        assert_eq!(parse(&input[..], 202_000).unwrap(), Claude::default());
        let missing = br#"{"rate_limits":{
            "five_hour":{"resets_at":205},"seven_day":{"used_percentage":100}
        }}"#;
        assert_eq!(parse(&missing[..], 100_000).unwrap(), Claude::default());
        assert_eq!(parse(&b"{}"[..], 100_000).unwrap(), Claude::default());
    }

    #[test]
    fn late_writers_cannot_regress_newer_limits() {
        let newest = Window::new(40., 200, 120_000);
        let mut slot = newest;
        merge(&mut slot, Window::new(12., 200, 110_000));
        merge(&mut slot, Window::new(99., 190, 130_000));
        merge(&mut slot, Window::new(12., 200, 120_000));
        merge(&mut slot, None);
        assert_eq!(slot, newest);
        merge(&mut slot, Window::new(0., 300, 220_000));
        assert_eq!(slot, Window::new(0., 300, 220_000));
    }

    #[test]
    fn simultaneous_partial_writers_preserve_both_windows() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("neo");
        let now = Utc::now().timestamp_millis();
        let five_hour = Window::new(0., now / 1000 + 300, now);
        let seven_day = Window::new(89., now / 1000 + 600, now);
        let barrier = std::sync::Barrier::new(2);
        thread::scope(|scope| {
            for incoming in [
                Claude {
                    five_hour,
                    seven_day: None,
                },
                Claude {
                    five_hour: None,
                    seven_day,
                },
            ] {
                let (dir, barrier) = (&dir, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    save(dir, incoming).unwrap();
                });
            }
        });
        assert_eq!(
            load(&dir).unwrap(),
            Claude {
                five_hour,
                seven_day
            }
        );
    }
}
