use crate::{
    cli::Group,
    model::{Limits, Period, Window},
};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const INTERVAL: i64 = 300;
const TIMEOUT: Duration = Duration::from_secs(20);
const INITIAL_RETRY: i64 = 30;
const RESET_COOLDOWN: Duration = Duration::from_secs(INITIAL_RETRY as u64);
const RESET_DEBOUNCE: Duration = Duration::from_secs(2);

pub fn cli() -> Option<PathBuf> {
    let bundled =
        "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex";
    crate::cli::find("codex", "NEO_CODEX_PATH", Some(PathBuf::from(bundled)))
}

// A malformed reply is a failed observation. Only a well-formed snapshot
// without a weekly Codex quota should clear the last good reading.
fn weekly(result: &Value, observed_ms: i64) -> Result<Option<Window>> {
    let snapshot = result["rateLimitsByLimitId"]
        .get("codex")
        .filter(|v| !v.is_null())
        .unwrap_or(&result["rateLimits"]);
    ensure!(snapshot.is_object(), "invalid Codex rate limits");
    if !snapshot["limitId"].is_null() {
        let id = snapshot["limitId"]
            .as_str()
            .context("invalid Codex limit ID")?;
        if id != "codex" {
            return Ok(None);
        }
    }
    // Explicit null windows report no quota. Missing both fields gives
    // us no evidence that this response even uses the expected schema.
    ensure!(
        snapshot.get("primary").is_some() || snapshot.get("secondary").is_some(),
        "missing Codex quota fields"
    );
    let mut invalid = false;
    for name in ["primary", "secondary"] {
        let w = &snapshot[name];
        if w.is_null() {
            continue;
        }
        match w["windowDurationMins"].as_u64() {
            Some(10080) => {
                if let (Some(used), Some(reset)) =
                    (w["usedPercent"].as_f64(), w["resetsAt"].as_i64())
                    && let Some(window) = Window::new(used, reset, observed_ms)
                    && Period::Week.accepts(&window)
                {
                    return Ok(Some(window));
                }
                invalid = true;
            }
            Some(1..) => continue,
            _ => invalid = true,
        }
    }
    ensure!(!invalid, "invalid Codex quota window");
    Ok(None)
}

// Newline-delimited JSON-RPC. A single deadline covers the handshake and read,
// including an endless stream of unrelated notifications or a partial line.
fn exchange(
    mut input: impl Write,
    output: impl Read,
    stop: &AtomicBool,
    timeout: Duration,
) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    let client = json!({"name":"neo","title":"Neo","version":env!("CARGO_PKG_VERSION")});
    writeln!(
        input,
        "{}",
        json!({"id":1,"method":"initialize","params":{"clientInfo":client}})
    )?;
    let mut reader = BufReader::new(output);
    let mut line = Vec::new();
    let mut expected = 1;
    const MAX_LINE: usize = 1024 * 1024;
    loop {
        input.flush()?;
        ensure!(
            !stop.load(Ordering::Relaxed) && Instant::now() < deadline,
            "Codex read cancelled or timed out"
        );
        ensure!(line.len() < MAX_LINE, "Codex response too large");
        match reader
            .by_ref()
            .take((MAX_LINE - line.len()) as u64)
            .read_until(b'\n', &mut line)
        {
            Ok(0) => bail!("Codex exited"),
            Ok(_) if line.last() != Some(&b'\n') => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40));
                continue;
            }
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        let mut message: Value = serde_json::from_slice(&line)?;
        line.clear();
        if message.get("method").is_some() || message["id"] != expected {
            continue;
        }
        ensure!(
            message.get("error").is_none() && message["result"].is_object(),
            "Codex request failed"
        );
        if expected == 2 {
            return Ok(message["result"].take());
        }
        writeln!(input, "{}", json!({"method":"initialized","params":{}}))?;
        writeln!(
            input,
            "{}",
            json!({"id":2,"method":"account/rateLimits/read"})
        )?;
        expected = 2;
    }
}

fn query(command: &mut Command, stop: &AtomicBool, timeout: Duration) -> Result<Value> {
    let mut child = command
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let input = child.stdin.take().expect("piped stdin");
    let output = child.stdout.take().expect("piped stdout");
    let child = Group::new(Box::new(child));
    // SAFETY: the descriptor belongs to this live, read-only pipe. This lets
    // the worker check cancellation without leaving a blocked reader thread.
    if unsafe { libc::fcntl(output.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    let result = exchange(input, output, stop, timeout);
    // Closing both pipes gives app-server a chance to exit cleanly.
    child.finish(Duration::from_millis(200));
    result
}

// One schedule per completed account read. A global reset can bring forward
// the next read, but cannot delay a personal expiry or bypass a failed read's
// backoff. Wall time handles sleep; a monotonic clock limits extra requests.
struct Schedule {
    scheduled: i64,
    interval: Duration,
    backing_off: bool,
    early: Option<Duration>,
}

impl Schedule {
    fn new(now: i64, wait: i64, reset: Option<i64>, backing_off: bool) -> Self {
        Self {
            scheduled: (now + wait).min(reset.unwrap_or(i64::MAX)),
            interval: Duration::from_secs(wait as u64),
            backing_off,
            early: None,
        }
    }

    fn remaining(&self, now: i64, elapsed: Duration) -> Duration {
        let wall = Duration::from_secs(self.scheduled.saturating_sub(now).max(0) as u64);
        self.early
            .unwrap_or(self.interval)
            .min(self.interval)
            .saturating_sub(elapsed)
            .min(wall)
    }

    fn due(&mut self, now: i64, elapsed: Duration, requested: bool) -> bool {
        if requested && !self.backing_off {
            self.early
                .get_or_insert((elapsed + RESET_DEBOUNCE).max(RESET_COOLDOWN));
        }
        now >= self.scheduled
            || elapsed >= self.interval
            || self.early.is_some_and(|at| elapsed >= at)
    }
}

// Consume the entire JSON tree before entering the polling wait. Failure
// preserves a prior reading, whereas a successful reply can clear it.
fn apply_response(
    limits: &Mutex<Limits>,
    response: Option<Value>,
    now_ms: i64,
) -> (bool, Option<i64>) {
    let reading = response.and_then(|value| weekly(&value, now_ms).ok());
    let mut current = limits.lock().unwrap();
    if let Some(window) = reading {
        current.codex = window;
    }
    let reset = current
        .codex
        .and_then(|w| w.reset)
        .filter(|r| *r > now_ms / 1000);
    (reading.is_some() && reset.is_some(), reset)
}

pub fn run(
    activity: &crate::live::Activity,
    limits: &Mutex<Limits>,
    refresh_requested: &AtomicBool,
    slot: &crate::live::CliSlot,
) {
    let stop = &activity.stop;
    let mut retry = INITIAL_RETRY;
    let mut warned = false;
    let mut connected = false;
    while activity.wait().is_some() {
        let response = cli().and_then(|path| {
            slot.run(activity, || {
                query(
                    Command::new(path).args(["app-server", "--listen", "stdio://"]),
                    stop,
                    TIMEOUT,
                )
            })?
            .ok()
        });
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let now = Utc::now();
        let (received, reset) = apply_response(limits, response, now.timestamp_millis());
        let wait = if received {
            if !connected || warned {
                eprintln!("Codex weekly limit received.");
                connected = true;
            }
            retry = INITIAL_RETRY;
            warned = false;
            INTERVAL
        } else {
            if !warned {
                eprintln!(
                    "Codex weekly limit unavailable. Check CLI, sign-in and connection. Retrying."
                );
                warned = true;
            }
            let delay = retry;
            retry = (retry * 2).min(900);
            delay
        };
        let completed = Instant::now();
        let mut schedule = Schedule::new(now.timestamp(), wait, reset, warned);
        while let Some(session) = activity.wait() {
            let revision = activity.revision();
            let wall = Utc::now().timestamp();
            let elapsed = completed.elapsed();
            if schedule.due(
                wall,
                elapsed,
                refresh_requested.swap(false, Ordering::AcqRel),
            ) {
                break;
            }
            activity.wait_for_change(session, revision, schedule.remaining(wall, elapsed));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PRIMARY: &str = include_str!("../tests/fixtures/codex-primary.json");
    const SECONDARY: &str = include_str!("../tests/fixtures/codex-secondary.json");
    const UNRELATED: &str = include_str!("../tests/fixtures/codex-unrelated.json");
    const OBS: i64 = 1_999_800_000_000;

    #[test]
    fn deadline_accounts_for_personal_reset_and_debounced_global_reset() {
        let mut schedule = Schedule::new(1000, 300, Some(1120), false);
        assert_eq!(
            schedule.remaining(1000, Duration::ZERO),
            Duration::from_secs(120)
        );
        assert!(!schedule.due(1040, Duration::from_secs(40), true));
        assert_eq!(
            schedule.remaining(1040, Duration::from_secs(40)),
            RESET_DEBOUNCE
        );
        assert_eq!(
            schedule.remaining(1120, Duration::from_secs(41)),
            Duration::ZERO
        );
        assert_eq!(
            schedule.remaining(100, Duration::from_secs(41)),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn clock_rollback_cannot_extend_normal_polling_or_retry_backoff() {
        let start = 1_800_000_000;
        for (wait, failed) in [(INTERVAL, false), (900, true)] {
            let mut schedule = Schedule::new(start, wait, None, failed);
            let wall = start - 3600 + wait;
            let elapsed = Duration::from_secs(wait as u64);
            assert!(!schedule.due(wall, elapsed - Duration::from_secs(1), false));
            assert!(schedule.due(wall, elapsed, false));
        }
    }

    #[test]
    fn global_reset_coalesces_and_observes_account_cooldown() {
        let mut schedule = Schedule::new(0, 300, None, false);
        assert!(!schedule.due(1, Duration::from_secs(1), true));
        assert!(!schedule.due(29, Duration::from_secs(29), true));
        assert!(schedule.due(30, Duration::from_secs(30), false));
        // A later event still gets a short delay, with one query for the burst.
        schedule.early = None;
        assert!(!schedule.due(100, Duration::from_secs(100), true));
        assert!(!schedule.due(101, Duration::from_secs(101), true));
        assert!(schedule.due(102, Duration::from_secs(102), false));
    }

    #[test]
    fn reset_never_bypasses_backoff_or_postpones_personal_expiry() {
        let mut retry = Schedule::new(0, 900, None, true);
        assert!(!retry.due(100, Duration::from_secs(100), true));
        assert!(!retry.due(899, Duration::from_secs(899), false));
        assert!(retry.due(900, Duration::from_secs(900), false));
        let mut expiry = Schedule::new(0, INTERVAL, Some(10), false);
        assert!(!expiry.due(9, Duration::from_secs(9), true));
        assert!(expiry.due(10, Duration::from_secs(10), false));
        let mut normal = Schedule::new(0, 300, None, false);
        assert!(!normal.due(299, Duration::from_secs(299), false));
        assert!(normal.due(301, Duration::from_secs(15), false));
    }

    #[test]
    fn polling_keeps_only_the_window_and_distinguishes_failure_from_no_quota() {
        let limits = Mutex::new(Limits::default());
        let reply = |s| Some(serde_json::from_str(s).unwrap());
        assert_eq!(
            apply_response(&limits, reply(PRIMARY), OBS),
            (true, Some(2_000_000_000))
        );
        assert_eq!(
            apply_response(&limits, None, OBS),
            (false, Some(2_000_000_000))
        );
        assert_eq!(limits.lock().unwrap().codex.unwrap().used, 38.);
        assert_eq!(
            apply_response(&limits, reply(UNRELATED), OBS),
            (false, None)
        );
        assert!(limits.lock().unwrap().codex.is_none());
    }

    #[test]
    fn malformed_reply_does_not_clear_a_valid_week() {
        let limits = Mutex::new(Limits::default());
        apply_response(&limits, Some(serde_json::from_str(PRIMARY).unwrap()), OBS);
        for bad in [
            json!({}),
            json!({"rateLimits":{}}),
            json!({"rateLimitsByLimitId":{"codex":{"limitId":"codex","unknown":true}}}),
            json!({"rateLimits":false}),
            json!({"rateLimits":{"primary":{"windowDurationMins":10080,"usedPercent":101,"resetsAt":2000000000}}}),
            json!({"rateLimits":{"secondary":{"windowDurationMins":"10080"}}}),
        ] {
            assert_eq!(
                apply_response(&limits, Some(bad), OBS),
                (false, Some(2_000_000_000))
            );
            assert_eq!(limits.lock().unwrap().codex.unwrap().used, 38.);
        }
    }

    #[test]
    fn selects_only_codex_week() {
        for (fixture, used) in [
            (PRIMARY, Some(38.)),
            (SECONDARY, Some(0.)),
            (UNRELATED, None),
        ] {
            let result = serde_json::from_str(fixture).unwrap();
            assert_eq!(
                weekly(&result, OBS).unwrap(),
                used.and_then(|v| Window::new(v, 2_000_000_000, OBS))
            );
        }
        let mut result: Value = serde_json::from_str(PRIMARY).unwrap();
        result["rateLimitsByLimitId"]["codex"]["primary"]["windowDurationMins"] = json!(300);
        assert!(weekly(&result, OBS).unwrap().is_none());
        assert!(
            weekly(
                &json!({"rateLimits":{"primary":null,"secondary":null}}),
                OBS
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn rejects_invalid_and_expired_data() {
        let mut result: Value = serde_json::from_str(SECONDARY).unwrap();
        assert!(weekly(&result, 2_000_000_000_000).is_err());
        for v in [json!(-1), json!(101), Value::Null, json!("38")] {
            result["rateLimits"]["secondary"]["usedPercent"] = v;
            assert!(weekly(&result, OBS).is_err());
        }
        result["rateLimits"]["secondary"]["usedPercent"] = json!(100);
        result["rateLimits"]["secondary"]["resetsAt"] = Value::Null;
        assert!(weekly(&result, OBS).is_err());
        result["rateLimits"]["secondary"]["resetsAt"] = json!(OBS / 1000 + 7 * 86400 + 60);
        assert!(weekly(&result, OBS).unwrap().is_some());
        result["rateLimits"]["secondary"]["resetsAt"] = json!(OBS / 1000 + 7 * 86400 + 61);
        assert!(weekly(&result, OBS).is_err());
    }

    #[test]
    fn handshake_then_quota_only() {
        let server = br#"{"method":"notification"}
{"id":1,"result":{}}
{"id":10,"result":{}}
{"method":"account/rateLimits/updated","params":{}}
{"id":2,"result":{"rateLimits":{"secondary":{"usedPercent":38}}}}
"#;
        let mut sent = Vec::new();
        let reply = exchange(
            &mut sent,
            server.as_slice(),
            &AtomicBool::new(false),
            TIMEOUT,
        )
        .unwrap();
        assert_eq!(
            reply,
            json!({"rateLimits":{"secondary":{"usedPercent":38}}})
        );
        let sent: Vec<Value> = sent
            .as_slice()
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0]["method"], "initialize");
        assert_eq!(sent[1]["method"], "initialized");
        assert_eq!(sent[2]["method"], "account/rateLimits/read");
    }

    #[test]
    fn sign_in_error_stops_exchange() {
        let mut sent = Vec::new();
        let server = b"{\"id\":1,\"error\":{}}\n";
        assert!(
            exchange(
                &mut sent,
                server.as_slice(),
                &AtomicBool::new(false),
                TIMEOUT
            )
            .is_err()
        );
        assert_eq!(sent.as_slice().lines().count(), 1);
    }

    #[test]
    fn early_exit_and_cancellation_stop_exchange() {
        let stop = AtomicBool::new(false);
        assert!(query(&mut Command::new("/usr/bin/true"), &stop, TIMEOUT).is_err());
        stop.store(true, Ordering::Relaxed);
        assert!(exchange(Vec::new(), &b"{}"[..], &stop, TIMEOUT).is_err());
    }

    #[test]
    fn timeout_cleans_up_descendant_even_when_launcher_exits_first() {
        let root = tempfile::tempdir().unwrap();
        let mut launcher = Command::new("/bin/sh");
        launcher.current_dir(root.path()).args([
            "-c",
            "trap '' TERM HUP; /bin/sleep 8 & echo $! > pid; exit 0",
        ]);
        assert!(
            query(
                &mut launcher,
                &AtomicBool::new(false),
                Duration::from_millis(500)
            )
            .is_err()
        );
        let pid = std::fs::read_to_string(root.path().join("pid"))
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        assert!(pid > 1);
        // Allow launchd time to reap the orphaned grandchild.
        for _ in 0..100 {
            // SAFETY: signal 0 only queries this fixture process's existence.
            if unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("Codex launcher left its descendant running");
    }

    #[test]
    fn times_out_and_reaps_unresponsive_process() {
        let start = Instant::now();
        assert!(
            query(
                Command::new("/bin/sleep").arg("30"),
                &AtomicBool::new(false),
                Duration::from_millis(60)
            )
            .is_err()
        );
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
