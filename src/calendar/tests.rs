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
        a.select(NOW + 86400, 300).unwrap().start,
        NOW + 86400 + 3600
    );
    assert_eq!(
        a.select(NOW + 172800, 300).unwrap().start,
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
    let selected = |t| a.select(NOW + t, 300).map(|m| m.id.as_str());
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
        ) -> Result<(Vec<Calendar>, Agenda), Access> {
            assert_eq!((from, to), (NOW, NOW + 7 * 86400));
            assert!(cfg.ids.is_empty());
            Err(Access::Denied)
        }
    }
    let cfg = config(&[]);
    let result = worker::query(&Denied, &cfg, NOW).map(|(_, a)| Arc::new(a));
    let monitor = Monitor {
        cfg: Some(cfg),
        history: Mutex::default(),
        agenda: Mutex::new(result),
    };
    let display = monitor.display(Local.timestamp_opt(NOW, 0).unwrap(), true);
    assert!(matches!(display.view, View::NoAccess));
    assert!(display.target.meeting.is_none() && display.target.enabled);
    assert!(display.flash.is_none() && display.led == Led::Default);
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
