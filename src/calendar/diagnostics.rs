use super::{Access, Config, Provider, native};
use anyhow::Result;
use chrono::{Local, TimeZone};
use std::time::{Duration, Instant};

fn status(a: Access) -> &'static str {
    match a {
        Access::Full => "full access (read-only use)",
        Access::Unknown => "not determined",
        Access::WriteOnly => "write-only permission cannot read events",
        Access::Denied => "denied",
        Access::Restricted => "restricted by system policy",
        Access::Unavailable => "EventKit unavailable",
    }
}

pub fn check() {
    println!("Calendar: {}", status(native::access()));
}

pub fn diagnose(command: &str) -> Result<()> {
    anyhow::ensure!(
        matches!(command, "list" | "next" | "doctor" | "authorize"),
        "Usage: neo calendar list | next | doctor | authorize"
    );
    let cfg = Config::load()?;
    if !cfg.enabled {
        println!("Calendar disabled by NEO_CALENDAR_ENABLED.");
        return Ok(());
    }
    let store = native::Store::new();
    if command == "authorize" {
        store.request();
        let start = Instant::now();
        while matches!(native::access(), Access::Unknown | Access::WriteOnly)
            && !store.changed()
            && start.elapsed() < Duration::from_secs(60)
        {
            crate::teams_native::pump();
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let access = native::access();
    println!("EventKit: {}", status(access));
    if access != Access::Full {
        println!(
            "Use neo calendar authorize or check System Settings → Privacy & Security → Calendars for the launching app."
        );
        return Ok(());
    }
    if command == "authorize" {
        return Ok(());
    }
    let now = Local::now().timestamp();
    let result = if command == "list" {
        store.fetch(0, 0, &cfg, None)
    } else {
        // Do not count the live worker's prefetched occurrences.
        store.fetch(now, now + cfg.visible_seconds() + 1, &cfg, None)
    };
    let (calendars, agenda) = match result {
        Err(err) => {
            println!(
                "Calendar query failed: {}. Check Calendar sync and access.",
                status(err)
            );
            return Ok(());
        }
        Ok(result) => result,
    };
    let allowed = calendars.iter().filter(|c| c.selected(&cfg)).count();
    println!(
        "Calendars: {} available, {allowed} selected.",
        calendars.len()
    );
    if allowed == 0 {
        println!("Check Internet Accounts → Calendars, sync in Calendar.app and NEO_CALENDAR_IDS.");
    }
    if command == "list" {
        for c in calendars {
            let clean = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>();
            println!(
                "{}  {}  {}{}",
                clean(&c.id),
                c.account,
                clean(&c.name),
                if !c.selected(&cfg) { " (excluded)" } else { "" }
            );
        }
        return Ok(());
    }
    if command == "doctor" {
        let count = |provider| {
            agenda
                .meetings
                .iter()
                .filter(|m| m.provider() == provider)
                .count()
        };
        println!(
            "Eligible events: {}. Teams: {}. Google Meet: {}. Zoom: {}.",
            agenda.meetings.len(),
            count(Provider::Teams),
            count(Provider::Meet),
            count(Provider::Zoom)
        );
        println!(
            "Events without a supported link in EventKit: {}.",
            agenda.missing_links
        );
        if agenda.missing_links > 0 || agenda.meetings.is_empty() {
            println!("Compare with Calendar.app. Sync can lag or omit conference fields.");
        }
    } else if let Some(m) = agenda.selection(now, &cfg).0 {
        let time = Local.timestamp_opt(m.start, 0).single().unwrap();
        let provider = match m.provider() {
            Provider::Meet => "Google Meet",
            Provider::Teams => "Teams",
            Provider::Zoom => "Zoom",
            Provider::Other => "Calendar",
        };
        let (when, t) = if m.start > now {
            ("starts in", m.start - now)
        } else {
            ("scheduled, ends in", m.end - now)
        };
        println!(
            "{} · {provider} · {when} {}h {:02}m {:02}s · valid link: {}",
            time.format("%Y-%m-%d %H:%M %:z"),
            t / 3600,
            t / 60 % 60,
            t % 60,
            m.link.is_some()
        );
        if m.provider() == Provider::Zoom {
            let native = cfg.native_zoom
                && m.link
                    .as_ref()
                    .and_then(super::links::zoom_native)
                    .is_some();
            println!(
                "Zoom first choice: {}",
                if native { "Zoom Workplace" } else { "HTTPS" }
            );
        }
    } else {
        println!("No eligible meeting in the configured window.");
    }
    Ok(())
}
