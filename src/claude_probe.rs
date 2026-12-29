//! One short-lived PTY per /usage read. Only parsed numbers leave this module.
use crate::model::{Claude, Window};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Days, NaiveTime, Utc};
use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};
use std::{
    env,
    io::{ErrorKind, Read, Write},
    os::{fd::BorrowedFd, unix::fs::PermissionsExt},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const ROWS: u16 = 200;
const COLS: u16 = 160;
// A fixed screen does not bound the terminal parser's pending escape strings.
const MAX_OUTPUT: usize = 1024 * 1024;
const BATCH_BYTES: usize = 64 * 1024;
const BATCH_TIME: Duration = Duration::from_millis(4);
const PANEL_SETTLE: Duration = Duration::from_millis(800);

pub fn cli() -> Option<PathBuf> {
    let executable = |path: &PathBuf| {
        path.is_absolute()
            && path
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if let Some(path) = env::var_os("NEO_CLAUDE_PATH") {
        return Some(PathBuf::from(path)).filter(executable);
    }
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("claude"))
        .chain(env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/bin/claude")))
        .find(executable)
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Probe {
    pub limits: Claude,
    pub retry_at: Option<i64>,
}

pub fn probe(stop: &AtomicBool) -> Result<Probe> {
    let mut cmd = CommandBuilder::new(cli().context("Claude CLI unavailable")?);
    cmd.args([
        "--safe-mode",
        "--strict-mcp-config",
        "--tools",
        "",
        "--settings",
        r#"{"remoteControlAtStartup":false,"disableAllHooks":true}"#,
    ]);
    // Honor the caller's workspace trust. Never accept a trust prompt.
    let cwd = match env::var_os("NEO_CLAUDE_CWD") {
        Some(path) => PathBuf::from(path),
        None => env::current_dir().context("Claude workspace unavailable")?,
    };
    ensure!(
        cwd.is_absolute() && cwd.is_dir(),
        "NEO_CLAUDE_CWD must be an absolute directory"
    );
    cmd.cwd(cwd);
    for (key, value) in [
        ("TERM", "xterm-256color"),
        ("TZ", "UTC"),
        ("LC_ALL", "en_US.UTF-8"),
        ("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN", "1"),
        ("DISABLE_AUTOUPDATER", "1"),
        ("DISABLE_TELEMETRY", "1"),
        ("DISABLE_ERROR_REPORTING", "1"),
    ] {
        cmd.env(key, value);
    }
    run(cmd, stop, Duration::from_secs(20))
}

struct Session(Option<Box<dyn Child + Send + Sync>>);

impl Session {
    fn signal(&self, signal: i32) {
        if let Some(pid) = self
            .0
            .as_ref()
            .and_then(|c| c.process_id())
            .filter(|id| *id > 1)
        {
            // SAFETY: portable-pty calls setsid before exec. The still-unreaped
            // child owns this group, so its PID cannot have been reused.
            unsafe {
                libc::killpg(pid as i32, signal);
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        thread::sleep(Duration::from_millis(150));
        self.signal(libc::SIGKILL);
        let Some(mut child) = self.0.take() else {
            return;
        };
        for _ in 0..20 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        // A slow kernel exit must not stall refreshes or Ctrl-C.
        thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

fn run(cmd: CommandBuilder, stop: &AtomicBool, timeout: Duration) -> Result<Probe> {
    // Rust drops locals in reverse declaration order. On Darwin every PTY
    // handle must close before waiting for a child draining terminal output.
    let child;
    let pty = native_pty_system()
        .openpty(PtySize {
            rows: ROWS,
            cols: COLS,
            ..Default::default()
        })
        .map_err(|_| anyhow::anyhow!("Claude PTY unavailable"))?;
    let fd = pty.master.as_raw_fd().context("Claude PTY unavailable")?;
    ensure!(
        // SAFETY: the PTY master keeps this descriptor live throughout fcntl.
        unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } != -1,
        "Claude PTY setup failed"
    );
    let mut reader = pty.master.try_clone_reader()?;
    // portable-pty's writer emits a newline and EOF on drop. Never send
    // unrequested input, especially if a prompt is still open at timeout.
    // SAFETY: master owns fd until after we duplicate it below.
    let copy = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
    let mut writer = std::fs::File::from(copy);
    child = Session(Some(
        pty.slave
            .spawn_command(cmd)
            .map_err(|_| anyhow::anyhow!("Claude launch failed"))?,
    ));
    drop(pty.slave);
    let result = exchange(&mut reader, &mut writer, stop, timeout);
    child.signal(libc::SIGTERM);
    drop(writer);
    drop(reader);
    drop(pty.master);
    result
}

// Drain immediately available PTY fragments before rebuilding the screen.
// Bound both work and latency even when output never pauses.
fn read_batch(reader: &mut impl Read, buffer: &mut [u8]) -> Result<(usize, bool)> {
    let start = Instant::now();
    let mut count = 0;
    loop {
        match reader.read(&mut buffer[count..]) {
            Ok(0) => return Ok((count, true)),
            Ok(n) => count += n,
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => bail!("Claude PTY read failed"),
        }
        if count == buffer.len() || start.elapsed() >= BATCH_TIME {
            break;
        }
    }
    Ok((count, false))
}

// A bare reset at the active end of the terminal may still be missing
// digits, AM/PM or a zone. Even EOF or a long pause cannot settle that
// ambiguity. Keep complete rows and accept bare 24-hour times after CRLF.
fn complete_rows<'a>(screen: &'a str, terminal: &vt100::Screen) -> &'a str {
    let Some((head, tail)) = screen.rsplit_once('\n') else {
        return screen;
    };
    if tail.contains("reset")
        && tail.trim_end().ends_with(|c: char| c.is_ascii_digit())
        // contents() joins soft wraps, while the cursor uses physical rows.
        && screen.lines().count() == 1 + (0..terminal.cursor_position().0)
            .filter(|&row| !terminal.row_wrapped(row))
            .count()
    {
        head
    } else {
        screen
    }
}

fn exchange(
    mut reader: impl Read,
    mut writer: impl Write,
    stop: &AtomicBool,
    timeout: Duration,
) -> Result<Probe> {
    let mut parser = vt100::Parser::new(ROWS, COLS, 0);
    let deadline = Instant::now() + timeout;
    let mut typed = false;
    let mut submitted = false;
    let mut panel = Panel::default();
    let mut partial: Option<(Instant, Probe)> = None;
    let mut remaining = MAX_OUTPUT;
    let mut buffer = [0; BATCH_BYTES];
    loop {
        ensure!(!stop.load(Ordering::Relaxed), "Claude probe cancelled");
        if Instant::now() >= deadline {
            if !typed {
                bail!("Claude prompt unavailable")
            }
            if !submitted {
                bail!("Claude /usage command unavailable")
            }
            let screen = parser.screen().contents().to_lowercase();
            if screen.contains("refreshing") || screen.contains("loading usage") {
                bail!("Claude /usage timed out while refreshing");
            }
            if screen.contains("current session") || screen.contains("current week") {
                bail!("Claude /usage returned no supported quota/reset pairs");
            }
            bail!("Claude /usage timed out");
        }
        let received = Utc::now();
        let size = BATCH_BYTES.min(remaining + 1);
        let (count, eof) = read_batch(&mut reader, &mut buffer[..size])?;
        ensure!(count <= remaining, "Claude PTY output too large");
        remaining -= count;
        if count == 0 {
            if let Some((since, probe)) = partial
                && (eof || since.elapsed() >= PANEL_SETTLE)
            {
                return Ok(probe);
            }
            ensure!(!eof, "Claude exited before reporting limits");
            thread::sleep(Duration::from_millis(40));
            continue;
        }
        parser.process(&buffer[..count]);
        let screen = parser.screen().contents().to_lowercase();
        check_errors(&screen)?;
        if submitted {
            let rows = complete_rows(&screen, parser.screen());
            let probe = panel.observe(rows, received);
            let limits = probe.limits;
            if limits != Claude::default() || probe.retry_at.is_some() {
                // A PTY batch can end before " PM" or the last digit of a
                // reset. Wait for a stable result even when both rows parse.
                // Cursor-only redraws must not keep the probe alive forever.
                let since = partial
                    .filter(|(_, previous)| *previous == probe)
                    .map_or_else(Instant::now, |(since, _)| since);
                if eof || since.elapsed() >= PANEL_SETTLE {
                    return Ok(probe);
                }
                partial = Some((since, probe));
            } else {
                partial = None;
            }
        } else if !typed && screen.lines().any(|l| l.trim_start().starts_with('❯')) {
            writer.write_all(b"/usage")?;
            typed = true;
        } else if typed && usage_selected(&screen) {
            writer.write_all(b"\r")?;
            submitted = true;
        }
        ensure!(!eof, "Claude exited before reporting limits");
    }
}

// A prompt echo alone is insufficient. Confirm that the CLI is offering
// its exact built-in command, not a similarly named command or free text.
fn usage_selected(screen: &str) -> bool {
    let mut echo = false;
    let mut menu = false;
    for line in screen.lines() {
        let line = line.trim_matches([' ', '│', '┃', '|']);
        let marked = line.starts_with(['❯', '›']);
        let command = line.trim_start_matches(['❯', '›']).trim_start();
        if command == "/usage" && marked {
            echo = true;
        } else if let Some(description) = command.strip_prefix("/usage ") {
            menu = ["plan", "limit", "session", "show", "cost"]
                .iter()
                .any(|keyword| description.contains(keyword));
        } else if marked && command.starts_with('/') {
            // Some versions style the selected suggestion without a marker.
            // Never rely on that layout when another command is highlighted.
            return false;
        }
    }
    echo && menu
}

fn check_errors(screen: &str) -> Result<()> {
    for (patterns, message) in [
        (
            &[
                "not logged in",
                "not signed in",
                "please run /login",
                "please log in",
                "sign in to claude",
                "login method",
                "authentication failed",
                "invalid api key",
                "subscription required",
            ][..],
            "Claude sign-in or subscription required",
        ),
        (
            &[
                "rate limited",
                "rate limit exceeded",
                "too many requests",
                "error 429",
                "status code 429",
            ],
            "Claude rate limited",
        ),
        (
            &["unknown option", "unknown command"],
            "unsupported Claude CLI version",
        ),
        (
            &[
                "trust this folder",
                "trust the files",
                "trust this directory",
            ],
            "Claude requires workspace trust",
        ),
        (
            &[
                "failed to load usage",
                "could not load usage",
                "error fetching usage",
            ],
            "Claude usage unavailable",
        ),
    ] {
        ensure!(!patterns.iter().any(|p| screen.contains(p)), message);
    }
    Ok(())
}

fn percentage(line: &str) -> Option<(f64, bool)> {
    let (before, after) = line.split_once('%')?;
    // A row may have progress-bar cells, but never project names or other
    // contributions to the percentage from the separate insights section.
    let number = before
        .trim_start_matches(|c: char| c.is_whitespace() || ('▀'..='▟').contains(&c))
        .trim_end();
    if !number.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let n = number.parse::<f64>().ok()?;
    match after.split_whitespace().next()? {
        "used" => Some((n, true)),
        "left" | "remaining" => Some((100. - n, false)),
        _ => None,
    }
}

#[derive(Default)]
struct Panel {
    observed: Option<DateTime<Utc>>,
}

impl Panel {
    fn observe(&mut self, screen: &str, received: DateTime<Utc>) -> Probe {
        // A probe submits /usage exactly once. Keep its first observation
        // time across cursor movement and partial redraws. Otherwise the same
        // ambiguous weekday can roll forward a week at the minute boundary.
        let probe = parse_panel(screen, self.observed.unwrap_or(received));
        if probe.limits != Claude::default() || probe.retry_at.is_some() {
            self.observed.get_or_insert(received);
        }
        probe
    }
}

fn parse_panel(screen: &str, now: DateTime<Utc>) -> Probe {
    let mut probe = Probe::default();
    if screen.contains("refreshing") || screen.contains("loading usage") {
        return probe;
    }
    let limits = &mut probe.limits;
    let mut lines = screen
        .lines()
        .map(|l| l.trim_matches([' ', '│', '┃', '|', ':']))
        .filter(|l| !l.is_empty());
    while let Some(header) = lines.next() {
        if header.contains("contributing to your limits") || header.starts_with("usage insights") {
            break;
        }
        let (slot, days) = match header {
            "current session" | "session limit" | "5-hour limit" => (&mut limits.five_hour, 1),
            "current week (all models)"
            | "current week"
            | "weekly limit (all models)"
            | "weekly limit" => (&mut limits.seven_day, 7),
            _ => continue,
        };
        let mut rows = lines.clone();
        let Some(row) = rows.next() else { continue };
        let Some((used, explicit_used)) = percentage(row) else {
            continue;
        };
        let next = rows.next().unwrap_or_default();
        // An unused session has no running five-hour timer. Require a
        // complete row and its next header so a truncated screen cannot
        // turn a missing or malformed reset into an inactive window.
        if header == "current session"
            && explicit_used
            && used == 0.
            && row.ends_with("% used")
            && matches!(next, "current week" | "current week (all models)")
        {
            *slot = Some(Window::inactive_session(now.timestamp_millis()));
            continue;
        }
        let reset = row
            .split_once("reset")
            .map(|(_, s)| s)
            .or_else(|| next.strip_prefix("reset"));
        match reset.and_then(|s| reset_time(s.trim_start_matches('s'), now, days)) {
            Some(Reset::Upcoming(at)) => *slot = Window::new(used, at, now.timestamp_millis()),
            Some(Reset::CurrentMinute) => probe.retry_at = Some((now.timestamp() / 60 + 1) * 60),
            None => {}
        }
    }
    probe
}

enum Reset {
    Upcoming(i64),
    CurrentMinute,
}

// Force the child to render in UTC. Match only dates in the upcoming
// window, so omitted years, midnight and the December rollover need no guess.
fn reset_time(text: &str, now: DateTime<Utc>, days: u64) -> Option<Reset> {
    let text = text
        .split('·')
        .next()?
        .trim()
        .trim_start_matches(':')
        .trim();
    let text = ["(utc)", "(etc/utc)", "(gmt)", " utc"]
        .into_iter()
        .find_map(|suffix| text.strip_suffix(suffix))
        .unwrap_or(text)
        .trim();
    let clean = text
        .replace(',', " ")
        .replace(" at ", " ")
        .replace(['\u{202f}', '\u{a0}'], " ")
        .replace(" am", "am")
        .replace(" pm", "pm");
    let mut words = clean.split_whitespace();
    let time = words.next_back()?;
    let date = words.collect::<Vec<_>>().join(" ");
    let mut time = time.to_owned();
    if !time.contains(':') && (time.ends_with("am") || time.ends_with("pm")) {
        time.insert_str(time.len() - 2, ":00");
    }
    let time = NaiveTime::parse_from_str(&time, "%I:%M%P")
        .or_else(|_| NaiveTime::parse_from_str(&time, "%H:%M"))
        .ok()?;
    for offset in 0..=days {
        let d = now.date_naive().checked_add_days(Days::new(offset))?;
        let at = d.and_time(time).and_utc();
        let matches = if date.is_empty() || date == "today" {
            offset == 0 || (date.is_empty() && offset == 1)
        } else if date == "tomorrow" {
            offset == 1
        } else {
            ["%b %-d", "%B %-d", "%a", "%A", "%b %-d %Y", "%Y-%m-%d"]
                .iter()
                .any(|fmt| d.format(fmt).to_string().to_lowercase() == date)
        };
        if !matches {
            continue;
        }
        // A weekday with minute precision can mean the end of the current
        // week OR the beginning of the next. Never carry old usage forward.
        if at <= now && (now - at).num_seconds() < 60 {
            return Some(Reset::CurrentMinute);
        }
        if at > now && (at - now).num_minutes() <= if days == 1 { 300 } else { 10080 } {
            return Some(Reset::Upcoming(at.timestamp()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn parse(screen: &str, now: DateTime<Utc>) -> Claude {
        parse_panel(screen, now).limits
    }

    #[test]
    fn ambiguous_weekday_waits_for_the_next_minute_and_keeps_the_session() {
        let reset = at(1, 1, 18, 2); // Friday
        let panel =
            "current session\n16% used\nresets 19:00\ncurrent week\n93% used\nresets friday 18:02";
        for seconds in [0, 5, 59] {
            let probe = parse_panel(panel, reset + chrono::Duration::seconds(seconds));
            assert_eq!(probe.limits.five_hour.unwrap().used, 16.);
            assert!(probe.limits.seven_day.is_none());
            assert_eq!(probe.retry_at, Some(reset.timestamp() + 60));
        }
        let next = parse_panel(
            &panel.replace("93%", "1%"),
            reset + chrono::Duration::minutes(1),
        );
        assert_eq!(next.retry_at, None);
        let week = next.limits.seven_day.unwrap();
        assert_eq!(week.reset, Some(reset.timestamp() + 7 * 86400));
        assert_eq!(week.used, 1.);
        // An explicit future calendar date is not ambiguous.
        let dated = parse_panel(&panel.replace("friday", "jan 8"), reset);
        assert!(dated.limits.seven_day.is_some());
        assert!(dated.retry_at.is_none());
    }

    #[test]
    fn redraw_cannot_roll_an_ambiguous_reset_into_next_week() {
        let start = at(1, 1, 18, 2) + chrono::Duration::milliseconds(59_900);
        let later = start + chrono::Duration::milliseconds(200);
        let mut panel = Panel::default();
        let mut parser = vt100::Parser::new(ROWS, COLS, 0);
        parser.process(b"current week\r\n93% used\r\nresets friday 18:02");
        let first = panel.observe(&parser.screen().contents(), start);
        assert_eq!(first.retry_at, Some(at(1, 1, 18, 3).timestamp()));
        for update in [
            &b"\x1b[?25l"[..],
            b"\r\ncurrent session\r\n16% used\r\nresets 19:00",
        ] {
            parser.process(update);
            let probe = panel.observe(&parser.screen().contents(), later);
            assert_eq!(probe.retry_at, first.retry_at);
            assert!(probe.limits.seven_day.is_none());
        }
        let screen = parser.screen().contents();
        assert_eq!(
            panel.observe(&screen, later).limits.five_hour.unwrap().used,
            16.
        );
        let fresh = Panel::default().observe(&screen.replace("93%", "1%"), later);
        assert_eq!(fresh.limits.seven_day.unwrap().used, 1.);
        assert!(fresh.retry_at.is_none());
    }

    fn at(month: u32, day: u32, hour: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(
            if month == 12 { 2026 } else { 2027 },
            month,
            day,
            hour,
            min,
            0,
        )
        .unwrap()
    }

    #[test]
    fn menu_allows_nonbreaking_space_after_the_prompt() {
        assert!(usage_selected(
            "❯ /usage\n❯ /usage   session cost and plan usage"
        ));
    }
    #[test]
    fn ansi_replays_redraw_and_discards_model_specific_limits() {
        let mut parser = vt100::Parser::new(ROWS, COLS, 0);
        let now = at(12, 31, 22, 22);
        parser.process(
            b"\x1b[2J\x1b[HCurrent session\r\n80% used\r\nResets 11pm (UTC)\r\nRefreshing...",
        );
        assert_eq!(
            parse(&parser.screen().contents().to_lowercase(), now),
            Claude::default()
        );
        let fixture = include_str!("../tests/fixtures/usage-panel.txt").replace('\n', "\r\n");
        parser.process(b"\x1b[2J\x1b[H\x1b[32m");
        for chunk in fixture.as_bytes().chunks(4) {
            parser.process(chunk);
        }
        parser.process(b"\x1b[0m");
        let limits = parse(&parser.screen().contents().to_lowercase(), now);
        assert_eq!(
            limits.five_hour,
            Window::new(16., at(1, 1, 1, 55).timestamp(), now.timestamp_millis())
        );
        assert_eq!(
            limits.seven_day,
            Window::new(92., at(1, 1, 14, 25).timestamp(), now.timestamp_millis())
        );
    }

    #[test]
    fn incomplete_final_time_is_excluded_even_if_the_terminal_stops() {
        let now = at(12, 31, 22, 22);
        let mut parser = vt100::Parser::new(ROWS, COLS, 0);
        parser.process(&vec![b'x'; usize::from(COLS) + 1]);
        parser.process(
            b"\r\ncurrent session\r\n0% used\r\ncurrent week\r\n92% used\r\nresets tomorrow at 2:25",
        );
        assert!(parser.screen().row_wrapped(0));
        let read = |screen: &vt100::Screen| parse(complete_rows(&screen.contents(), screen), now);
        let truncated = read(parser.screen());
        assert!(truncated.five_hour.is_some());
        assert!(truncated.seven_day.is_none());
        parser.process(b"\r\n");
        assert_eq!(
            read(parser.screen()).seven_day.unwrap().reset,
            Some(at(1, 1, 2, 25).timestamp())
        );
    }

    #[test]
    fn exchange_waits_for_a_split_meridiem_and_time_zone() {
        struct Fragments<'a>(std::slice::Iter<'a, &'a str>);
        impl Read for Fragments<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.next() {
                    None => Ok(0),
                    Some(&"") => Err(ErrorKind::WouldBlock.into()),
                    Some(part) => part.as_bytes().read(buf),
                }
            }
        }
        for (suffix, expected) in [(" PM", "14:25"), (" AM", "02:25"), ("", "02:25")] {
            let parts = [
                "❯ ",
                "",
                "/usage\r\n❯ /usage   show plan limits",
                "",
                "\x1b[2J\x1b[HCurrent session\r\n0% used\r\nCurrent week\r\n92% used\r\nResets tomorrow at 2:2",
                "",
                "5",
                "",
                "",
                suffix,
                "",
                " (UT",
                "",
                "C)\r\n",
            ];
            let mut reader = Fragments(parts.iter());
            let mut sent = Vec::new();
            let probe = exchange(
                &mut reader,
                &mut sent,
                &AtomicBool::new(false),
                Duration::from_secs(2),
            )
            .unwrap();
            assert_eq!(sent, b"/usage\r");
            assert!(reader.0.as_slice().is_empty());
            let reset = probe.limits.seven_day.unwrap().reset.unwrap();
            assert_eq!(
                DateTime::from_timestamp(reset, 0)
                    .unwrap()
                    .format("%H:%M")
                    .to_string(),
                expected
            );
        }
    }

    #[test]
    fn legacy_left_and_remaining() {
        let fixture = include_str!("../tests/fixtures/usage-legacy.txt").to_lowercase();
        let limits = parse(&fixture, at(12, 31, 22, 22));
        assert_eq!(limits.five_hour.unwrap().used, 0.);
        assert_eq!(limits.seven_day.unwrap().used, 100.);
        assert_eq!(
            limits.seven_day.unwrap().reset,
            Some(at(1, 1, 18, 2).timestamp())
        );
    }

    #[test]
    fn malformed_or_missing_is_independent() {
        let now = at(12, 31, 22, 22);
        for bad in [
            "101% used\nresets 11pm",
            "1% used",
            "0% used\nresets tomorrow-ish",
            "100% left",
            "resets 11pm",
            "42% used\nresets 7am",
            "12% used\nresets 11pm (unknown)",
        ] {
            let frame = format!(
                "current session\n{bad}\ncurrent week (all models)\n78% used\nresets jan 2 7pm"
            );
            let limits = parse(&frame, now);
            assert!(limits.five_hour.is_none());
            assert_eq!(limits.seven_day.unwrap().used, 78.);
        }
        let model = "current week (opus only)\n98% used\nresets jan 2 7pm";
        assert_eq!(parse(model, now), Claude::default());
    }

    #[test]
    fn zero_session_without_reset_requires_week_header() {
        let now = at(12, 31, 22, 22);
        let fixture = "Current session\n  0% used\n\nCurrent week (all models)\n ██ 8% used\nResets Jan 4, 2027 at 2pm (UTC)";
        let limits = parse(&fixture.to_lowercase(), now);
        assert_eq!(
            limits.five_hour,
            Some(Window::inactive_session(now.timestamp_millis()))
        );
        assert_eq!(
            limits.seven_day,
            Window::new(8., at(1, 4, 14, 0).timestamp(), now.timestamp_millis())
        );
        for invalid in [
            "current session\n0% used",
            "current session\n0% used\ncurrent week (sonnet only)",
            "current session\n0% used\nresets unknown\ncurrent week",
            "current session\nwhat’s contributing to your limits usage?\n46% used\nresets 11pm",
            "current session\nproject 45% used\nresets 11pm",
            "usage insights\ncurrent week\n9% used\nresets jan 3 2pm",
        ] {
            assert_eq!(parse(invalid, now), Claude::default());
        }
    }

    #[test]
    fn enter_requires_command_echo_and_exact_suggestion() {
        assert!(usage_selected("❯ /usage\n│ ❯ /usage    show plan limits │"));
        assert!(usage_selected("❯ /usage\n /usage show plan limits"));
        for invalid in [
            "❯ /usage",
            "❯ /usage show plan limits",
            "❯ /usage\n /usage-credits show plan limits",
            "❯ try /usage\n /usage show plan limits",
            "❯ /usage plus a prompt\n /usage show plan limits",
            "❯ /usage\n❯ /usage-credits show credits\n  /usage show plan limits",
            "❯ /usage\n /usage show plan limits\n│ › /other show cost │",
            "❯ /usage\n❯ /usage show plan limits\n❯ /other",
        ] {
            assert!(!usage_selected(invalid));
        }
    }

    #[test]
    fn read_batch_collects_fragments_without_exceeding_buffer() {
        let mut reader = b"abc".as_slice().chain(b"defgh".as_slice());
        let mut buffer = [0; 6];
        assert_eq!(read_batch(&mut reader, &mut buffer).unwrap(), (6, false));
        assert_eq!(&buffer, b"abcdef");
        assert_eq!(read_batch(&mut reader, &mut buffer).unwrap(), (2, true));
        assert_eq!(&buffer[..2], b"gh");
    }

    #[test]
    fn oversized_osc_stops_at_one_byte_over_budget() {
        // Generate the review's unterminated OSC lazily. Neither the fixture
        // nor the parser should need to hold its entire payload in memory.
        const SIZE: u64 = 16 * 1024 * 1024;
        let mut bytes = b"\x1b]0;"
            .as_slice()
            .chain(std::io::repeat(b'a'))
            .take(SIZE);
        let mut sent = Vec::new();
        let error = exchange(
            &mut bytes,
            &mut sent,
            &AtomicBool::new(false),
            Duration::from_secs(20),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Claude PTY output too large");
        assert_eq!(SIZE - bytes.limit(), MAX_OUTPUT as u64 + 1);
        assert!(sent.is_empty());
    }

    #[test]
    fn errors_do_not_echo_the_cli_screen() {
        for text in [
            "not logged in",
            "too many requests",
            "error 429",
            "unknown option",
            "trust this folder",
        ] {
            let err = check_errors(&format!("{text}: SECRET")).unwrap_err();
            assert!(!err.to_string().contains("SECRET"));
        }
    }

    fn fake(dir: &std::path::Path) -> CommandBuilder {
        let now = Utc::now();
        let mut cmd = CommandBuilder::new("/bin/bash");
        cmd.cwd(dir);
        cmd.args([
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/usage-cli.bash"),
            &(now + chrono::Duration::hours(2))
                .format("%H:%M")
                .to_string(),
            &(now + chrono::Duration::days(4))
                .format("%b %-d %H:%M")
                .to_string(),
        ]);
        cmd
    }

    #[test]
    fn cold_start_without_terminal_or_existing_session() {
        let dir = tempfile::tempdir().unwrap();
        let limits = run(
            fake(dir.path()),
            &AtomicBool::new(false),
            Duration::from_secs(3),
        )
        .unwrap()
        .limits;
        assert_eq!(limits.five_hour.unwrap().used, 16.);
        assert_eq!(limits.seven_day.unwrap().used, 92.);
        assert_reaped(&dir);
    }

    #[test]
    fn timeout_reaps_unresponsive_process() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = fake(dir.path());
        cmd.env("NEO_TEST_TIMEOUT", "yes");
        let start = Instant::now();
        let err = run(cmd, &AtomicBool::new(false), Duration::from_millis(500)).unwrap_err();
        assert!(err.to_string().contains("prompt"));
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_reaped(&dir);
    }

    fn assert_reaped(dir: &tempfile::TempDir) {
        let pid = std::fs::read_to_string(dir.path().join("pid"))
            .unwrap()
            .parse::<i32>()
            .unwrap();
        // SAFETY: signal 0 only queries whether this child is still present.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
}
