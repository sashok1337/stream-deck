use crate::{
    cache::{self, directory},
    claude_probe,
    model::{Claude, Limits, Period, Window},
};
use anyhow::{Context, Result, ensure};
use chrono::Utc;
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs::TryLockError,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

const FILE: &str = "claude.json";
const MAX_CACHE: u64 = 4096;
const MAX_STATUS: u64 = 1024 * 1024;

fn bounded(input: impl Read, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= max, "oversized Claude input");
    Ok(bytes)
}

// Read the identity from the same open descriptor as the bytes. A writer
// atomically replacing the path during a read is picked up on the next tick.
#[derive(PartialEq)]
struct Revision {
    device: u64,
    inode: u64,
    modified: std::time::SystemTime,
    size: u64,
}

fn changed(dir: &Path, previous: &mut Option<Revision>) -> Result<Option<Claude>> {
    cache::open_dir(dir)?;
    let file = cache::open_file(&dir.join(FILE))?;
    let meta = file.metadata()?;
    let revision = Revision {
        device: meta.dev(),
        inode: meta.ino(),
        modified: meta.modified()?,
        size: meta.len(),
    };
    if previous.as_ref() == Some(&revision) {
        return Ok(None);
    }
    let bytes = bounded(file, MAX_CACHE)?;
    *previous = Some(revision);
    decode(&bytes).map(Some)
}

fn decode(bytes: &[u8]) -> Result<Claude> {
    let mut value: Value =
        serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid cache"))?;
    let now = Utc::now().timestamp();
    let mut window = |key: &str, period: Period| {
        let w: Window = serde_json::from_value(value.get_mut(key)?.take()).ok()?;
        (period.accepts(&w) && w.current(now)).then_some(w)
    };
    let data = Claude {
        five_hour: window("five_hour", Period::Session),
        seven_day: window("seven_day", Period::Week),
    };
    ensure!(data != Claude::default(), "no current Claude limits");
    Ok(data)
}

fn load(dir: &Path) -> Result<Claude> {
    decode(&bounded(cache::open_file(&dir.join(FILE))?, MAX_CACHE)?)
}

pub fn read() -> Result<Claude> {
    let dir = directory()?;
    cache::open_dir(&dir)?;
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
    let status: Status = serde_json::from_slice(&bounded(input, MAX_STATUS)?)
        .map_err(|_| anyhow::anyhow!("invalid Claude status line"))?;
    let Some(limits) = status.rate_limits else {
        return Ok(Claude::default());
    };
    let window = |v: Option<Value>, period: Period| {
        let v = v?;
        Window::new(
            v["used_percentage"].as_f64()?,
            v["resets_at"].as_i64()?,
            observed_ms,
        )
        .filter(|w| period.accepts(w))
    };
    Ok(Claude {
        five_hour: window(limits.five_hour, Period::Session),
        seven_day: window(limits.seven_day, Period::Week),
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Helper,
    Probe,
}

fn merge(slot: &mut Option<Window>, incoming: Option<Window>, period: Period, source: Source) {
    // Compare against the actual clock. Using the incoming timestamp here
    // would let a delayed writer displace a more recent observation.
    let now = Utc::now().timestamp();
    let valid = |w: &Window| period.accepts(w) && w.observed_by(now);
    *slot = slot.filter(valid);
    let Some(new) = incoming.filter(valid) else {
        return;
    };
    // A delayed helper may finish last. For a tie, prefer the later reset
    // and then higher usage within that same limit window.
    if slot.is_none_or(|old| {
        // The terminal displays reset times with minute precision. A newer
        // reading in the same minute can supplement an exact status-line time.
        // The CLI reports the currently signed-in account. Its actual reset
        // can move earlier or disappear on a switch. Helpers can finish late.
        (source == Source::Probe
            || new.reset >= old.reset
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

fn merge_limits(dest: &mut Claude, incoming: Claude, source: Source) {
    merge(
        &mut dest.five_hour,
        incoming.five_hour,
        Period::Session,
        source,
    );
    merge(
        &mut dest.seven_day,
        incoming.seven_day,
        Period::Week,
        source,
    );
}

fn save(dir: &Path, incoming: Claude, source: Source) -> Result<()> {
    // Lock the directory, since atomic replacement changes the file's inode.
    let lock = cache::create_dir(dir)?;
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
    // Replace expired or malformed data, but do not erase a valid sibling
    // window if the existing cache cannot be opened or read.
    cache::verify_lock(&lock, cache::open_dir(dir)?)?;
    let old = match cache::open_optional(&dir.join(FILE))? {
        Some(file) if file.metadata()?.len() <= MAX_CACHE => {
            decode(&bounded(file, MAX_CACHE)?).unwrap_or_default()
        }
        _ => Claude::default(),
    };
    let mut data = old;
    merge_limits(&mut data, incoming, source);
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
        save(&directory()?, incoming, Source::Helper)
            .map_err(|_| anyhow::anyhow!("cannot update Claude cache"))?;
    }
    Ok(())
}

const REFRESH: i64 = 15 * 60;
const RESET_GRACE: i64 = 5;

fn next_probe(last: i64, data: Claude, retry_at: Option<i64>) -> i64 {
    [data.five_hour, data.seven_day]
        .into_iter()
        .flatten()
        .filter_map(|w| w.reset.map(|reset| reset + RESET_GRACE))
        .chain(retry_at)
        .filter(|t| *t > last)
        .fold(last + REFRESH, i64::min)
}

fn publish(limits: &Mutex<Limits>, data: Claude) {
    merge_limits(&mut limits.lock().unwrap().claude, data, Source::Probe);
}

pub fn monitor(
    activity: &crate::live::Activity,
    limits: &Mutex<Limits>,
    cli: &crate::live::CliSlot,
) {
    let stop = &activity.stop;
    let mut last = None;
    let mut retry_at = None;
    let mut revision = None;
    let cache_dir = directory().ok();
    let mut previous = Utc::now().timestamp();
    while let Some(session) = activity.wait() {
        if let Some(dir) = &cache_dir
            && let Ok(Some(data)) = changed(dir, &mut revision)
        {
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
            now < t || now >= next_probe(t, data, retry_at) || (woke && stale && now - t >= 60)
        }) {
            let Some(result) = cli.run(activity, || {
                last = Some(Utc::now().timestamp());
                claude_probe::probe(stop)
            }) else {
                return;
            };
            retry_at = None;
            match result {
                Ok(probe) => {
                    retry_at = probe.retry_at;
                    let fresh = probe.limits;
                    publish(limits, fresh);
                    if fresh != Claude::default()
                        && directory()
                            .and_then(|dir| save(&dir, fresh, Source::Probe))
                            .is_err()
                    {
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
        activity.wait_for_tick(session, Duration::from_secs(2));
    }
}

pub fn diagnose() -> Result<()> {
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))?;
    let probe = claude_probe::probe(&stop)?;
    if probe.retry_at.is_some() {
        eprintln!("Claude reset in progress. Retry after this minute.");
    }
    let data = probe.limits;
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
        assert_eq!(next_probe(1000, Claude::default(), None), 1900);
        assert_eq!(next_probe(1000, data, None), 1205);
        assert_eq!(next_probe(1205, data, Some(1260)), 1260);
        assert_eq!(next_probe(1205, data, None), 1305);
        assert_eq!(next_probe(1305, data, None), 2205);
        let limits = Mutex::new(Limits::default());
        publish(&limits, data);
        publish(&limits, Claude::default());
        assert_eq!(limits.lock().unwrap().claude, data);
    }

    #[test]
    fn terminal_readings_keep_the_precise_status_line_reset() {
        let mut slot = Window::new(1., 1259, 1_000_000);
        merge(
            &mut slot,
            Window::new(2., 1200, 1_100_000),
            Period::Session,
            Source::Probe,
        );
        assert_eq!(slot, Window::new(2., 1259, 1_100_000));
        merge(&mut slot, None, Period::Session, Source::Helper);
        assert_eq!(slot, Window::new(2., 1259, 1_100_000));
    }

    #[test]
    fn bounded_status_and_cache_reject_oversized_valid_prefixes() {
        let mut input = b"{}".to_vec();
        input.resize(MAX_STATUS as usize, b' ');
        assert!(parse(input.as_slice(), 100_000).is_ok());
        input.push(b' ');
        assert!(parse(input.as_slice(), 100_000).is_err());
        let mut reader = input.as_slice();
        assert!(bounded(&mut reader, MAX_CACHE).is_err());
        assert_eq!(input.len() - reader.len(), MAX_CACHE as usize + 1);
    }

    #[test]
    fn oversized_cache_is_repaired_on_the_next_valid_update() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("neo");
        cache::create_dir(&dir).unwrap();
        let file = NamedTempFile::new_in(&dir).unwrap();
        file.as_file().set_len(MAX_CACHE + 1).unwrap();
        file.persist(dir.join(FILE)).unwrap();
        let now = Utc::now().timestamp_millis();
        let data = Claude {
            five_hour: Window::new(1., now / 1000 + 500, now),
            seven_day: None,
        };
        save(&dir, data, Source::Helper).unwrap();
        assert_eq!(load(&dir).unwrap(), data);
    }

    #[test]
    fn unchanged_cache_is_skipped_but_same_size_replacement_is_loaded() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("neo");
        let now = Utc::now().timestamp_millis();
        let mut revision = None;
        let mut previous_size = None;
        for used in [1., 2.] {
            let data = Claude {
                five_hour: Window::new(used, now / 1000 + 500, now),
                seven_day: None,
            };
            save(&dir, data, Source::Helper).unwrap();
            let size = dir.join(FILE).metadata().unwrap().len();
            assert_eq!(size, *previous_size.get_or_insert(size));
            assert_eq!(changed(&dir, &mut revision).unwrap(), Some(data));
            assert_eq!(changed(&dir, &mut revision).unwrap(), None);
        }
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
    fn status_and_cache_bound_each_reset_from_observation_time() {
        let now = Utc::now().timestamp();
        let observed = (now - 120) * 1000;
        let five = observed / 1000 + 5 * 3600 + 60;
        let week = observed / 1000 + 7 * 86400 + 60;
        for (short, long, valid_short, valid_long) in [
            (five, week, true, true),
            (five + 1, week, false, true),
            (five, week + 1, true, false),
            (now + 30 * 86400, week, false, true),
        ] {
            let payload = serde_json::json!({"rate_limits": {
                "five_hour": {"used_percentage": 20, "resets_at": short},
                "seven_day": {"used_percentage": 30, "resets_at": long}
            }});
            let cached = Claude {
                five_hour: Window::new(20., short, observed),
                seven_day: Window::new(30., long, observed),
            };
            let parsed = parse(payload.to_string().as_bytes(), observed).unwrap();
            assert_eq!(parsed.five_hour.is_some(), valid_short);
            assert_eq!(parsed.seven_day.is_some(), valid_long);
            assert_eq!(
                decode(&serde_json::to_vec(&cached).unwrap()).unwrap(),
                parsed
            );
        }
    }

    #[test]
    fn bogus_reset_cannot_block_a_valid_replacement_or_displace_it() {
        for period in [Period::Session, Period::Week] {
            let mut slot = Window::new(93., 30 * 86400, 100_000);
            let valid = Window::new(1., 3700, 101_000);
            merge(&mut slot, valid, period, Source::Helper);
            assert_eq!(slot, valid);
            merge(
                &mut slot,
                Window::new(93., 30 * 86400, 102_000),
                period,
                Source::Helper,
            );
            assert_eq!(slot, valid);
        }
    }

    #[test]
    fn corrected_clock_replaces_future_limits_and_rejects_late_future_writers() {
        let now = Utc::now().timestamp();
        let future = Window::new(1., now + 3600, (now + 120) * 1000);
        let fresh = Window::new(2., now + 3500, now * 1000);
        for period in [Period::Session, Period::Week] {
            let mut slot = future;
            merge(&mut slot, fresh, period, Source::Helper);
            assert_eq!(slot, fresh);
            merge(&mut slot, future, period, Source::Helper);
            assert_eq!(slot, fresh);
        }
    }

    #[test]
    fn late_writers_cannot_regress_newer_limits() {
        let newest = Window::new(40., 200, 120_000);
        let mut slot = newest;
        merge(
            &mut slot,
            Window::new(12., 200, 110_000),
            Period::Session,
            Source::Helper,
        );
        merge(
            &mut slot,
            Window::new(99., 190, 130_000),
            Period::Session,
            Source::Helper,
        );
        merge(
            &mut slot,
            Window::new(12., 200, 120_000),
            Period::Session,
            Source::Helper,
        );
        merge(&mut slot, None, Period::Session, Source::Helper);
        assert_eq!(slot, newest);
        merge(
            &mut slot,
            Window::new(0., 300, 220_000),
            Period::Session,
            Source::Helper,
        );
        assert_eq!(slot, Window::new(0., 300, 220_000));
    }

    #[test]
    fn new_account_replaces_later_resets_in_memory_and_on_disk() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("neo");
        let now = Utc::now().timestamp();
        let old = Claude {
            five_hour: Window::new(80., now + 3600, (now - 10) * 1000),
            seven_day: Window::new(90., now + 3 * 86400, (now - 10) * 1000),
        };
        let fresh = Claude {
            five_hour: Some(Window::inactive_session(now * 1000)),
            seven_day: Window::new(5., now + 86400, now * 1000),
        };
        let limits = Mutex::new(Limits::default());
        for data in [old, fresh, old] {
            save(&dir, data, Source::Probe).unwrap();
            publish(&limits, data);
        }
        save(&dir, old, Source::Helper).unwrap();
        assert_eq!(load(&dir).unwrap(), fresh);
        assert_eq!(limits.lock().unwrap().claude, fresh);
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
                    save(dir, incoming, Source::Helper).unwrap();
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
