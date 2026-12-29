use super::schedule::{Projection, normalized_title};
use super::*;
use chrono::{TimeZone, Timelike};
use chrono_tz::America::New_York;

const NOW: i64 = 1_800_000_000;
const MEET: &str = "https://meet.google.com/abc-defg-hij";
const TEAMS: &str = "https://teams.microsoft.com/meet/1234567890123";

fn config(overrides: &[(&str, &str)]) -> Config {
    Config::parse(|name| {
        overrides
            .iter()
            .find(|(k, _)| name == format!("NEO_CALENDAR_{k}"))
            .map(|(_, v)| v.to_string())
    })
    .unwrap()
}

fn event(id: &str, cal: &str, offset: i64) -> Event {
    Event {
        id: id.into(),
        calendar_id: cal.into(),
        start: NOW + offset,
        end: NOW + offset + 1800,
        ..Default::default()
    }
}
fn collect(events: Vec<(Event, &str)>, cfg: &Config) -> Agenda {
    let cals = ["work", "home", "holidays"].map(|id| Calendar {
        id: id.into(),
        name: "Shared name".into(),
        account: "CalDAV".into(),
        excluded: id == "holidays",
    });
    let mut projection = Projection::new(&cals, cfg, NOW, NOW + 86400 * 7);
    for (event, field) in events {
        projection.push(event, || links::extract(field), || "Reunión privada".into());
    }
    projection.finish()
}

#[test]
fn filters_and_opt_ins_use_ids_and_actual_links() {
    let rows = || {
        vec![
            (
                Event {
                    cancelled: true,
                    ..event("1", "work", 1)
                },
                MEET,
            ),
            (
                Event {
                    declined: true,
                    ..event("2", "work", 2)
                },
                MEET,
            ),
            (
                Event {
                    all_day: true,
                    ..event("3", "work", 3)
                },
                MEET,
            ),
            (
                Event {
                    free: true,
                    ..event("4", "work", 4)
                },
                MEET,
            ),
            (event("5", "work", 5), "https://unrelated.example"),
            (event("6", "work", -1800), MEET),
            (event("7", "holidays", 7), TEAMS),
            (event("8", "home", 8), TEAMS),
            (event("9", "work", 9), MEET),
            (event("10", "work", 86400 * 7), MEET),
        ]
    };
    let a = collect(rows(), &config(&[]));
    assert_eq!(a.meetings.len(), 2);
    assert_eq!(a.meetings[0].provider(), Provider::Teams);
    assert_eq!(a.meetings[1].provider(), Provider::Meet);
    assert_eq!(a.missing_links, 1);
    let cfg = config(&[
        ("IDS", "work"),
        ("INCLUDE_DECLINED", "1"),
        ("INCLUDE_ALL_DAY", "true"),
        ("INCLUDE_FREE_EVENTS", "true"),
        ("REQUIRE_MEETING_LINK", "false"),
    ]);
    let b = collect(rows(), &cfg);
    assert_eq!(
        b.meetings.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["2", "3", "4", "5", "9"]
    );
    assert_eq!(b.meetings[3].provider(), Provider::Other);
}

#[test]
fn dedup_uses_occurrences_and_prefers_priority_copy() {
    let cfg = config(&[("PRIORITY", "work,home")]);
    let copy = format!("{TEAMS}?p=placeholder");
    let a = collect(
        vec![
            (event("copy", "home", 600), &copy),
            (event("series", "work", 600), TEAMS),
            (event("series", "work", 600), TEAMS),
            (
                Event {
                    cancelled: true,
                    ..event("series", "work", 86400 + 600)
                },
                TEAMS,
            ),
            (event("series", "work", 86400 + 3600), TEAMS),
            (event("series", "work", 172800 + 600), TEAMS),
        ],
        &cfg,
    );
    assert_eq!(a.meetings.len(), 3);
    assert_eq!(a.meetings[0].id, "series");
    assert_eq!(
        a.selection(NOW + 86400, &cfg).0.unwrap().start,
        NOW + 86400 + 3600
    );
    assert_eq!(
        a.selection(NOW + 172800, &cfg).0.unwrap().start,
        NOW + 172800 + 600
    );
}

#[test]
fn overlap_and_handoff_are_deterministic_at_boundaries() {
    let cfg = config(&[("PRIORITY", "work,home")]);
    let a = collect(
        vec![
            (event("low", "home", -100), MEET),
            (event("high", "work", -200), TEAMS),
            (event("next", "work", 1600), MEET),
            (event("tie", "home", 1600), TEAMS),
        ],
        &cfg,
    );
    let selected = |t| a.selection(NOW + t, &cfg).0.map(|m| m.id.as_str());
    assert_eq!(selected(0), Some("high"));
    assert_eq!(selected(1299), Some("high"));
    assert_eq!(selected(1300), Some("next"));
    assert_eq!(selected(1600), Some("next"));
    assert_eq!(selected(3399), Some("next"));
    assert_eq!(selected(3400), None);
}

#[test]
fn spring_gap_and_autumn_fold_preserve_absolute_countdowns() {
    let cfg = config(&[]);
    for (month, day, hour) in [(3, 8, 3), (11, 1, 1)] {
        let local = New_York
            .with_ymd_and_hms(2026, month, day, 1, 58, 0)
            .earliest()
            .unwrap();
        let start = local.timestamp() + 240;
        let calendars = [Calendar {
            id: "work".into(),
            name: "Work".into(),
            account: "Exchange".into(),
            excluded: false,
        }];
        let mut projection = Projection::new(&calendars, &cfg, start - 240, start + 86400);
        projection.push(
            event("dst", "work", start - NOW),
            || links::extract(MEET),
            String::new,
        );
        let a = projection.finish();
        let View::Meeting {
            local_start,
            seconds,
            days,
            ..
        } = a.meetings[0].view(&local, &cfg, false)
        else {
            panic!()
        };
        assert_eq!(
            (local_start.hour(), local_start.minute(), seconds, days),
            (hour, 2, 240, 0)
        );
    }
}

#[test]
fn privacy_call_state_and_countdown_cadence() {
    let cfg = config(&[("SHOW_MEETING_TITLE", "0")]);
    let a = collect(vec![(event("t", "work", 1200), TEAMS)], &cfg);
    let view = |t, call| a.meetings[0].view(&Local.timestamp_opt(NOW + t, 0).unwrap(), &cfg, call);
    assert!(matches!(view(0,true),View::Meeting{title,call:false,..} if title.is_empty()));
    assert!(view(0, false) == view(59, false));
    assert!(view(300, false) != view(301, false));
    assert!(matches!(
        view(1200, false),
        View::Meeting { call: false, .. }
    ));
    assert!(matches!(view(1200, true), View::Meeting { call: true, .. }));
}

#[test]
fn reminder_is_once_per_threshold_across_refresh_restart_and_wake() {
    let cfg = config(&[]);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("neo");
    let mut h = History::in_dir(dir.clone()).unwrap();
    let s = Some(NOW + 300);
    assert_eq!(h.tick(s, NOW - 1, &cfg), None);
    for sec in 0..5 {
        assert_eq!(h.tick(s, NOW + sec, &cfg), Some((NOW + 300, NOW + 5)));
    }
    assert_eq!(h.tick(s, NOW + 5, &cfg), None);
    h.pending().unwrap().save().unwrap();
    let mut h = History::in_dir(dir.clone()).unwrap();
    assert_eq!(h.tick(s, NOW + 2, &cfg), None);
    assert_eq!(h.tick(s, NOW + 240, &cfg), Some((NOW + 300, NOW + 245)));
    assert_eq!(h.tick(None, NOW + 241, &cfg), None);
    assert_eq!(h.tick(s, NOW + 242, &cfg), None);
    assert_eq!(h.tick(Some(NOW + 600), NOW + 320, &cfg), None);
    assert!(h.tick(Some(NOW + 600), NOW + 540, &cfg).is_some());
    h.pending().unwrap().save().unwrap();
    let bytes = std::fs::read(dir.join("calendar-reminder")).unwrap();
    assert_eq!(bytes, (NOW + 540).to_be_bytes());
}

#[test]
fn malformed_reminder_files_cannot_suppress_alerts() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("neo");
    let path = dir.join("calendar-reminder");
    let mut history = History::in_dir(dir.clone()).unwrap();
    let cfg = config(&[]);
    let start = Some(NOW + 300);
    history.tick(start, NOW, &cfg);
    history.save().unwrap();
    fs::write(&path, i64::MAX.to_be_bytes()).unwrap();
    let mut future = History::in_dir(dir.clone()).unwrap();
    assert!(future.tick(start, NOW, &cfg).is_some());
    fs::write(&path, [0; 9]).unwrap();
    assert!(History::in_dir(dir.clone()).is_err());
    fs::write(&path, NOW.to_be_bytes()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(History::in_dir(dir).is_err());
}

#[test]
fn reminder_save_rechecks_the_private_directory() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("neo");
    let mut history = History::in_dir(dir.clone()).unwrap();
    history.tick(Some(NOW + 300), NOW, &config(&[]));
    std::fs::remove_dir(&dir).unwrap();
    std::os::unix::fs::symlink(root.path(), &dir).unwrap();
    assert!(history.save().is_err());
    assert!(!root.path().join("calendar-reminder").exists());
}

#[test]
fn stale_requests_do_not_enter_eventkit() {
    struct Cancelled;
    impl worker::Source for Cancelled {
        fn fetch(
            &self,
            _: i64,
            _: i64,
            _: &Config,
            _: &dyn Fn() -> bool,
        ) -> Result<(Vec<Calendar>, Agenda), Access> {
            panic!("started a cancelled query")
        }
    }
    assert!(matches!(
        worker::query(&Cancelled, &config(&[]), NOW, &|| false),
        Err(Access::Unavailable)
    ));
}

#[test]
fn extreme_start_cannot_overflow_western_local_time() {
    let cfg = config(&[]);
    let mut row = event("invalid", "work", 60);
    row.start = DateTime::<chrono::Utc>::MIN_UTC.timestamp();
    let agenda = collect(vec![(row, MEET)], &cfg);
    assert!(agenda.selection(NOW, &cfg).0.is_none());
}

#[test]
fn led_boundaries_and_independent_switches() {
    let cfg = config(&[]);
    use Led::*;
    for (sec, led) in [
        (901, Default),
        (900, Yellow),
        (300, Yellow),
        (299, OrangePulse),
        (60, OrangePulse),
        (59, GreenPulse),
        (1, GreenPulse),
        (0, Green),
        (-119, Green),
        (-120, Default),
    ] {
        assert_eq!(Led::at(sec, &cfg), led);
    }
    assert_eq!(Default.color(0.), [0xd8, 0x85, 0x5c]);
    assert_eq!(Yellow.color(0.), [243, 201, 105]);
    assert_eq!(OrangePulse.color(0.), [255, 138, 66]);
    assert_eq!(GreenPulse.color(0.), [52, 199, 89]);
    assert_eq!(Green.color(0.), GreenPulse.color(0.));
    assert_eq!(OrangePulse.color(0.), OrangePulse.color(4.));
    assert_ne!(GreenPulse.color(0.), GreenPulse.color(2.));
    let cfg = config(&[("LED_ENABLED", "0")]);
    assert!(cfg.infobar);
    assert_eq!(Led::at(1, &cfg), Default);
    let cfg = config(&[("REMINDERS_ENABLED", "false")]);
    assert!(!cfg.infobar && !cfg.led);
}

#[test]
fn denied_store_cannot_expose_an_event_or_change_other_keys() {
    struct Denied;
    impl worker::Source for Denied {
        fn fetch(
            &self,
            from: i64,
            to: i64,
            cfg: &Config,
            _: &dyn Fn() -> bool,
        ) -> Result<(Vec<Calendar>, Agenda), Access> {
            assert_eq!((from, to), (NOW, NOW + cfg.fetch_seconds()));
            assert!(cfg.ids.is_empty());
            Err(Access::Denied)
        }
    }
    let cfg = config(&[]);
    let result = worker::query(&Denied, &cfg, NOW, &|| true).map(|(_, a)| Arc::new(a));
    let monitor = Monitor::with_config(Some(cfg));
    monitor.publish_for_test(result, NOW);
    let display = monitor.display(Local.timestamp_opt(NOW, 0).unwrap(), true);
    assert!(matches!(display.view, View::NoAccess));
    assert!(display.target.meeting.is_none() && display.target.enabled);
    assert!(display.flash.is_none() && display.led == Led::Default);
}

#[test]
fn explicit_calendar_ids_override_name_heuristics_only() {
    let mut calendar = Calendar {
        id: "work".into(),
        name: "Work Holidays & Meetings".into(),
        account: "Exchange".into(),
        excluded: false,
    };
    let selected = config(&[("IDS", "work")]);
    assert!(!calendar.selected(&config(&[])));
    assert!(!calendar.selected(&config(&[("IDS", "other")])));
    assert!(calendar.selected(&selected));
    calendar.excluded = true;
    assert!(!calendar.selected(&selected));
}

#[test]
fn prefetch_does_not_display_early_or_miss_a_full_day_reminder() {
    struct Fake;
    impl worker::Source for Fake {
        fn fetch(
            &self,
            from: i64,
            to: i64,
            cfg: &Config,
            _: &dyn Fn() -> bool,
        ) -> Result<(Vec<Calendar>, Agenda), Access> {
            let calendars = vec![Calendar {
                id: "work".into(),
                name: "Work".into(),
                account: "Local".into(),
                excluded: false,
            }];
            let mut projection = Projection::new(&calendars, cfg, from, to);
            projection.push(
                event("tomorrow", "work", 86_400),
                || links::extract(MEET),
                String::new,
            );
            let agenda = projection.finish();
            Ok((calendars, agenda))
        }
    }
    let cfg = config(&[("LOOKAHEAD_DAYS", "1"), ("REMINDER_MINUTES", "1440")]);
    let previous_poll = NOW - cfg.interval - 2 * worker::FETCH_GRACE;
    let (_, a) = worker::query(&Fake, &cfg, previous_poll, &|| true).unwrap();
    assert_eq!(a.meetings.len(), 1);
    let (shown, next) = a.selection(NOW - 1, &cfg);
    assert!(shown.is_none() && next.is_none());
    let monitor = Monitor::with_config(Some(cfg));
    monitor.publish_for_test(Ok(Arc::new(a)), NOW);
    let display = monitor.display(Local.timestamp_opt(NOW, 0).unwrap(), false);
    assert!(matches!(
        display.flash,
        Some(View::Meeting {
            seconds: 86_400,
            ..
        })
    ));
    assert!(matches!(
        display.view,
        View::Meeting {
            seconds: 86_400,
            ..
        }
    ));
}

#[test]
fn short_meeting_progress_uses_elapsed_time_and_caches_whole_pixels() {
    let cfg = config(&[]);
    let view = |duration, elapsed| {
        let mut row = event("short", "work", 0);
        row.end = NOW + duration;
        let a = collect(vec![(row, MEET)], &cfg);
        a.meetings[0].view(&Local.timestamp_opt(NOW + elapsed, 0).unwrap(), &cfg, false)
    };
    for (duration, elapsed, pixels) in [
        (60, 0, 0),
        (60, 1, 1),
        (60, 30, 42),
        (60, 59, 83),
        (120, 61, 43),
    ] {
        let View::Meeting { progress, .. } = view(duration, elapsed) else {
            panic!()
        };
        assert_eq!(progress, pixels);
    }
    assert!(view(3600, 1) == view(3600, 2));
    assert!(view(3600, 21) != view(3600, 22));
}

#[test]
fn dense_agenda_respects_calendar_priority_within_equal_start_groups() {
    let cfg = config(&[("PRIORITY", "home,work"), ("REQUIRE_MEETING_LINK", "false")]);
    let mut rows: Vec<_> = (1..=10_000)
        .rev()
        .map(|n| (event(&n.to_string(), "work", n * 60), MEET))
        .collect();
    rows.push((event("preferred", "home", 5000 * 60), ""));
    let a = collect(rows, &cfg);
    assert_eq!(a.meetings.len(), 10_001);
    let (shown, next) = a.selection(NOW + 4999 * 60, &cfg);
    assert_eq!(shown.unwrap().id, "preferred");
    assert_eq!(next.unwrap().id, "preferred");
    let (shown, next) = a.selection(NOW + 10_000 * 60, &cfg);
    assert_eq!(shown.unwrap().id, "10000");
    assert!(next.is_none());
}

#[test]
fn projection_skips_text_for_ineligible_rows_and_hidden_titles() {
    let cfg = config(&[("SHOW_MEETING_TITLE", "0")]);
    let calendars = [Calendar {
        id: "work".into(),
        name: "Work".into(),
        account: "Exchange".into(),
        excluded: false,
    }];
    let mut projection = Projection::new(&calendars, &cfg, NOW, NOW + 86400);
    for ignored in [
        event("absent", "other", 60),
        event("finished", "work", -1800),
        Event {
            free: true,
            ..event("free", "work", 60)
        },
    ] {
        projection.push(
            ignored,
            || panic!("read invitation"),
            || panic!("read title"),
        );
    }
    projection.push(event("empty", "work", 10), || None, || panic!("read title"));
    projection.push(
        event("match", "work", 60),
        || links::extract(MEET),
        || panic!("read title"),
    );
    let agenda = projection.finish();
    assert_eq!(agenda.missing_links, 1);
    assert_eq!(agenda.meetings.len(), 1);
    assert_eq!(agenda.meetings[0].id, "match");
}

#[test]
fn normalized_title_stops_after_the_display_limit() {
    let long = std::iter::repeat_n('🍏', 256)
        .chain(std::iter::once_with(|| panic!("read past title limit")));
    assert_eq!(normalized_title(long), "🍏".repeat(256));
    assert_eq!(normalized_title("    ".chars()), "Meeting");
    assert_eq!(
        normalized_title("  Daily  \t sync   ".chars()),
        "Daily sync"
    );
}

#[test]
fn refresh_keeps_a_stable_action_but_rejects_replaced_links_and_disconnects() {
    let cfg = config(&[]);
    let monitor = Monitor::with_config(Some(cfg.clone()));
    let show = |link| {
        let agenda = collect(vec![(event("one", "work", 30), link)], &cfg);
        monitor.publish_for_test(Ok(Arc::new(agenda)), NOW);
        monitor
            .display(Local.timestamp_opt(NOW, 0).unwrap(), false)
            .target
    };
    let first = show(MEET);
    assert!(first.same_action(&show(MEET)));
    monitor.changed.store(true, Ordering::Release);
    assert!(!monitor.current(&first, NOW));
    assert!(matches!(
        monitor
            .display(Local.timestamp_opt(NOW, 0).unwrap(), false)
            .view,
        View::Refreshing
    ));
    let replaced = show(TEAMS);
    assert!(!first.same_action(&replaced));
    assert!(!monitor.current(&first, NOW));
    monitor.disconnect();
    assert!(!monitor.current(&replaced, NOW));
    assert!(!replaced.same_action(&show(TEAMS)));
}

#[test]
fn live_projection_covers_every_selection_until_next_poll() {
    let cfg = config(&[
        ("LOOKAHEAD_DAYS", "365"),
        ("REFRESH_INTERVAL_SECONDS", "86400"),
    ]);
    let calendars = [Calendar {
        id: "work".into(),
        name: "Work".into(),
        account: "Local".into(),
        excluded: false,
    }];
    let mut projection = Projection::new(&calendars, &cfg, NOW, NOW + cfg.fetch_seconds());
    let last = cfg.interval + 2 * worker::FETCH_GRACE;
    for offset in [0, last, last + 1] {
        projection.push(
            event("event", "work", offset),
            || links::extract(MEET),
            String::new,
        );
        assert_eq!(projection.covers_next_poll(), offset > last);
    }
}
