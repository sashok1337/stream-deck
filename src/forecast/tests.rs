use super::*;
use crate::model::Window;
use reqwest::{
    StatusCode,
    header::{HeaderMap, RETRY_AFTER},
};
use serde_json::{Value, json};

fn poll(
    dir: &Path,
    cfg: Config,
    limits: &Mutex<Limits>,
    reset: &AtomicBool,
    clock: impl Fn() -> i64,
    fetch: impl FnOnce() -> http::Outcome,
) -> Result<i64> {
    poll_current(dir, cfg, limits, reset, clock, || true, || Some(fetch()))
}

#[test]
fn sleep_before_dispatch_never_spends_a_forecast_reservation() {
    for cancel_at in 1..=3 {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("neo");
        let activity = crate::live::Activity::default();
        let session = activity.connect();
        cache::lock(&dir)
            .unwrap()
            .save(
                SCHEDULE,
                &Schedule {
                    next_ms: NOW - 100,
                    failures: 2,
                },
            )
            .unwrap();
        let checks = std::cell::Cell::new(0);
        let current = || {
            checks.set(checks.get() + 1);
            if checks.get() == cancel_at {
                activity.disconnect();
            }
            activity.current(session)
        };
        let next = poll_current(
            &dir,
            defaults(),
            &Mutex::new(Limits::default()),
            &AtomicBool::new(false),
            || NOW,
            current,
            || {
                assert_eq!(cancel_at, 3);
                assert!(!current());
                None
            },
        )
        .unwrap();
        assert_eq!(next, NOW);
        let schedule = cache::load::<Schedule>(&dir, SCHEDULE).unwrap().unwrap();
        assert_eq!((schedule.next_ms, schedule.failures), (NOW - 100, 2));
    }
}

const NOW: i64 = 1_800_000_000_000;
fn timestamp(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339()
}
fn sample(now: i64, reset: i64) -> Value {
    json!({
        "apiVersion":"1","generatedAt":timestamp(now),
        "refreshIntervalSeconds":300,"lastResetAt":timestamp(reset),
        "next24Hours":{"probability":0.843,"low":0.664,"high":0.925},
        "other":{"probability":0.01}
    })
}
fn response(body: Value) -> http::Outcome {
    http::decode(
        StatusCode::OK,
        &HeaderMap::new(),
        body.to_string().as_bytes(),
    )
}
fn defaults() -> Config {
    Config::parse(|_| None).unwrap()
}

#[test]
fn round_and_cache_only_the_needed_fields() {
    let mut body = sample(NOW, NOW - 60000);
    for (p, want) in [
        (0., 0),
        (0.004, 0),
        (0.5, 50),
        (0.843, 84),
        (0.845, 85),
        (1., 100),
    ] {
        body["next24Hours"]["probability"] = json!(p);
        let observed = response(body.clone()).data.unwrap();
        assert_eq!(observed.display(NOW, 600), Display::Percent(want));
        let cached = serde_json::to_value(observed).unwrap();
        assert_eq!(cached.as_object().unwrap().len(), 4);
        assert_eq!(cached["next24Hours"], json!({"probability":p}));
    }
}

#[test]
fn reject_invalid_probability_and_missing_or_bad_fields() {
    let original = sample(NOW, NOW - 100000);
    for invalid in [
        json!(-0.1),
        json!(1.001),
        Value::Null,
        json!("NaN"),
        json!(false),
    ] {
        let mut v = original.clone();
        v["next24Hours"]["probability"] = invalid;
        assert!(response(v).data.is_none());
    }
    for field in [
        "generatedAt",
        "lastResetAt",
        "refreshIntervalSeconds",
        "next24Hours",
    ] {
        let mut v = original.clone();
        v.as_object_mut().unwrap().remove(field);
        assert!(response(v).data.is_none());
    }
    for bad in ["{", "NaN", "Infinity", "1e9999"] {
        let body = original.to_string().replace("0.843", bad);
        assert!(
            http::decode(StatusCode::OK, &HeaderMap::new(), body.as_bytes())
                .data
                .is_none()
        );
    }
    let mut v = original;
    v["next24Hours"] = json!({"low":0.2,"high":0.7});
    assert!(response(v).data.is_none());
}
#[test]
fn freshness_uses_generated_time_and_expires_during_backoff() {
    let data = response(sample(NOW, NOW - 100000)).data.unwrap();
    assert_eq!(data.display(NOW - 1, 600), Display::Unavailable);
    assert_eq!(data.display(NOW + 600000, 600), Display::Percent(84));
    assert_eq!(data.display(NOW + 600001, 600), Display::Unavailable);
    assert_eq!(data.display(NOW + 300001, 300), Display::Unavailable);
}

#[test]
fn settings_and_disabled_transport() {
    let config = |suffix: &str, value: &str| {
        Config::parse(|name| name.ends_with(suffix).then(|| value.to_owned()))
    };
    assert_eq!(config("INTERVAL_SECONDS", "1").unwrap().interval, 300);
    assert_eq!(config("INTERVAL_SECONDS", "777").unwrap().interval, 777);
    assert!(config("TIMEOUT_SECONDS", "0").is_err());
    assert!(config("ENABLED", "maybe").is_err());
    assert!(config("STALE_AFTER_SECONDS", "-1").is_err());
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("neo");
    let limits = Mutex::new(Limits::default());
    poll(
        &dir,
        config("ENABLED", "false").unwrap(),
        &limits,
        &AtomicBool::new(false),
        || NOW,
        || panic!("disabled request"),
    )
    .unwrap();
    assert_eq!(
        limits.lock().unwrap().forecast.visible(NOW),
        Display::Disabled
    );
    assert!(!dir.exists());
}

#[test]
fn persists_retry_after_backoff_and_recovers() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("neo");
    let limits = Mutex::new(Limits::default());
    let event = AtomicBool::new(false);
    let at = |now: i64, reply: http::Outcome| {
        poll(&dir, defaults(), &limits, &event, || now, || reply).unwrap()
    };
    let mut headers = HeaderMap::new();
    headers.insert(RETRY_AFTER, "890".parse().unwrap());
    let mut time = NOW;
    for (i, (code, delay)) in [
        (429, 890),
        (503, 890),
        (500, 1200),
        (500, 2400),
        (500, 3600),
        (500, 3600),
    ]
    .into_iter()
    .enumerate()
    {
        let error = http::decode(
            StatusCode::from_u16(code).unwrap(),
            &headers,
            sample(time, time - 500).to_string().as_bytes(),
        );
        assert!(error.data.is_none());
        let next = at(time, error);
        assert_eq!(next, time + delay * 1000, "attempt {i}");
        poll(
            &dir,
            defaults(),
            &limits,
            &event,
            || next - 1,
            || panic!("early restart"),
        )
        .unwrap();
        time = next;
    }
    let next = at(time, response(sample(time, time - 10000)));
    assert_eq!(next, time + 300000);
    assert_eq!(
        limits.lock().unwrap().forecast.visible(time),
        Display::Percent(84)
    );
    assert_eq!(at(next, http::Outcome::default()), next + 300000);
}

#[test]
fn fresh_cache_server_minimum_wake_and_reset_dedup() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("neo");
    let personal = Window::new(38., NOW / 1000 + 10000, NOW);
    let limits = Mutex::new(Limits {
        codex: personal,
        ..Default::default()
    });
    let event = AtomicBool::new(false);
    let check = |at: i64, reset: i64, interval: u32| {
        let mut body = sample(at, reset);
        body["refreshIntervalSeconds"] = json!(interval);
        poll(&dir, defaults(), &limits, &event, || at, || response(body)).unwrap()
    };
    assert_eq!(check(NOW, NOW - 9000, 10), NOW + 300000);
    assert!(!event.load(Ordering::Relaxed));
    let restarted = Mutex::new(Limits::default());
    poll(
        &dir,
        defaults(),
        &restarted,
        &event,
        || NOW + 299999,
        || panic!("cache miss"),
    )
    .unwrap();
    assert_eq!(
        restarted.lock().unwrap().forecast.visible(NOW + 299999),
        Display::Percent(84)
    );
    let wake = NOW + 9_000_000;
    assert_eq!(check(wake, NOW, 720), wake + 720000);
    assert!(event.swap(false, Ordering::Relaxed));
    poll(
        &dir,
        defaults(),
        &limits,
        &event,
        || wake + 719999,
        || panic!("ignored server interval"),
    )
    .unwrap();
    check(wake + 720000, NOW - 1000, 300);
    check(wake + 1020000, NOW, 300);
    assert!(!event.load(Ordering::Relaxed));
    check(wake + 1320000, NOW + 1, 300);
    assert!(event.load(Ordering::Relaxed));
    assert_eq!(limits.lock().unwrap().codex, personal);
}
#[test]
fn overlapping_workers_cannot_issue_a_second_request() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("neo");
    let event = AtomicBool::new(false);
    let limits = Mutex::new(Limits::default());
    poll(
        &dir,
        defaults(),
        &limits,
        &event,
        || NOW,
        || {
            assert!(
                poll(
                    &dir,
                    defaults(),
                    &limits,
                    &event,
                    || NOW,
                    || panic!("overlap")
                )
                .is_err()
            );
            assert!(limits.try_lock().is_ok());
            response(sample(NOW, NOW - 1000))
        },
    )
    .unwrap();
}

#[test]
fn stale_and_malformed_replies_do_not_overwrite_last_success() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("neo");
    let limits = Mutex::new(Limits::default());
    let event = AtomicBool::new(false);
    let at = |time, reply| poll(&dir, defaults(), &limits, &event, || time, || reply).unwrap();
    at(NOW, response(sample(NOW, NOW - 60000)));
    let saved = std::fs::read(dir.join(CACHE)).unwrap();
    at(
        NOW + 300000,
        http::decode(StatusCode::OK, &HeaderMap::new(), b"{}"),
    );
    assert_eq!(
        limits.lock().unwrap().forecast.visible(NOW + 301000),
        Display::Percent(84)
    );
    let mut stale = sample(NOW + 1, NOW);
    stale["refreshIntervalSeconds"] = json!(1800);
    assert_eq!(at(NOW + 900000, response(stale)), NOW + 2700000);
    assert!(!event.load(Ordering::Relaxed));
    assert_eq!(
        limits.lock().unwrap().forecast.visible(NOW + 900000),
        Display::Unavailable
    );
    assert_eq!(std::fs::read(dir.join(CACHE)).unwrap(), saved);
}

#[test]
fn unreadable_or_corrupt_reservation_blocks_requests_until_recovery() {
    use std::{fs, os::unix::fs::symlink};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("neo");
    let limits = Mutex::new(Limits::default());
    let event = AtomicBool::new(false);
    let next = poll(
        &dir,
        defaults(),
        &limits,
        &event,
        || NOW,
        || http::Outcome {
            data: None,
            retry_after: 3600,
        },
    )
    .unwrap();
    let path = dir.join(SCHEDULE);
    let saved = fs::read(&path).unwrap();
    let retry = || {
        poll(
            &dir,
            defaults(),
            &limits,
            &event,
            || NOW + 1000,
            || panic!("early fetch"),
        )
    };
    // O_NOFOLLOW produces an open error even under privileged test runners.
    let original = dir.join("original");
    fs::rename(&path, &original).unwrap();
    symlink(&original, &path).unwrap();
    assert!(retry().is_err());
    assert!(path.is_symlink());
    fs::rename(&original, &path).unwrap();
    assert_eq!(fs::read(&path).unwrap(), saved);
    for bad in [
        r#"{"#,
        r#"{"next_ms":-1,"failures":0}"#,
        r#"{"next_ms":1,"failures":6}"#,
    ] {
        fs::write(&path, bad).unwrap();
        assert!(retry().is_err(), "accepted invalid schedule: {bad}");
        assert_eq!(fs::read_to_string(&path).unwrap(), bad);
    }
    fs::write(&path, saved).unwrap();
    assert_eq!(retry().unwrap(), next);
    assert_eq!(next, NOW + 3_600_000);
}

#[test]
fn corrupt_schedule_pauses_requests_but_keeps_fresh_cached_data_visible() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("neo");
    crate::cache::create_dir(&dir).unwrap();
    cache::save(&dir, CACHE, &sample(NOW, NOW - 10_000)).unwrap();
    cache::save(&dir, SCHEDULE, &json!({})).unwrap();
    let limits = Mutex::new(Limits::default());
    assert!(
        poll(
            &dir,
            defaults(),
            &limits,
            &AtomicBool::new(false),
            || NOW + 1000,
            || panic!("invalid schedule allowed request"),
        )
        .is_err()
    );
    assert_eq!(
        limits.lock().unwrap().forecast.visible(NOW + 1000),
        Display::Percent(84)
    );
}

#[test]
fn cache_recovery_cannot_roll_back_a_newer_in_memory_forecast() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("neo");
    let event = AtomicBool::new(false);
    let limits = Mutex::new(Limits::default());
    poll(
        &dir,
        defaults(),
        &limits,
        &event,
        || NOW,
        || response(sample(NOW, NOW - 1000)),
    )
    .unwrap();
    let hidden = root.path().join("hidden");
    let mut newer = sample(NOW + 300_000, NOW - 1000);
    newer["next24Hours"]["probability"] = json!(0.33);
    poll(
        &dir,
        defaults(),
        &limits,
        &event,
        || NOW + 300_000,
        || {
            std::fs::rename(&dir, &hidden).unwrap();
            response(newer)
        },
    )
    .unwrap();
    std::fs::rename(&hidden, &dir).unwrap();
    let later = NOW + 600_000;
    poll(
        &dir,
        defaults(),
        &limits,
        &event,
        || later,
        || {
            assert_eq!(
                limits.lock().unwrap().forecast.visible(later),
                Display::Percent(33)
            );
            response(sample(NOW + 100_000, NOW - 1000))
        },
    )
    .unwrap();
    assert_eq!(
        limits.lock().unwrap().forecast.visible(later),
        Display::Percent(33)
    );
}

#[test]
fn replacing_the_cache_during_fetch_cannot_overwrite_another_schedule() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("neo");
    let replacement = root.path().join("replacement");
    crate::cache::create_dir(&replacement).unwrap();
    let later = NOW + 3_600_000;
    cache::save(
        &replacement,
        SCHEDULE,
        &Schedule {
            next_ms: later,
            failures: 0,
        },
    )
    .unwrap();
    poll(
        &dir,
        defaults(),
        &Mutex::new(Limits::default()),
        &AtomicBool::new(false),
        || NOW,
        || {
            std::fs::rename(&dir, root.path().join("old")).unwrap();
            std::fs::rename(&replacement, &dir).unwrap();
            response(sample(NOW, NOW - 1000))
        },
    )
    .unwrap();
    assert_eq!(
        cache::load::<Schedule>(&dir, SCHEDULE)
            .unwrap()
            .unwrap()
            .next_ms,
        later
    );
    assert!(!dir.join(CACHE).exists());
}

#[test]
fn failed_final_writes_preserve_retry_after_in_memory() {
    let root = tempfile::tempdir().unwrap();
    for success in [true, false] {
        let dir = root.path().join("neo");
        let event = AtomicBool::new(false);
        let limits = Mutex::new(Limits::default());
        let next = poll(
            &dir,
            defaults(),
            &limits,
            &event,
            || NOW,
            || {
                // Simulate losing the directory between reservation and commit.
                std::fs::rename(&dir, root.path().join(success.to_string())).unwrap();
                let data = if success {
                    response(sample(NOW, NOW - 1000)).data
                } else {
                    None
                };
                http::Outcome {
                    data,
                    retry_after: 3600,
                }
            },
        )
        .unwrap();
        assert_eq!(next, NOW + 3_600_000);
        assert!(!event.load(Ordering::Relaxed));
    }
}
