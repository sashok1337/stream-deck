//! EventKit objects and synchronous fetches stay on the calendar worker.
//! Callbacks may run on any queue and set flags and signal waiting workers.
use super::{
    Access, Agenda, Calendar, Config, Event, links,
    schedule::{Projection, normalized_title},
};
use crate::notifications::Observer;
use block2::RcBlock;
use objc2::{
    available, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::Bool,
};
use objc2_app_kit::{NSWorkspace, NSWorkspaceDidWakeNotification};
use objc2_event_kit::{
    EKAuthorizationStatus, EKCalendar, EKCalendarType, EKEntityType, EKEvent, EKEventAvailability,
    EKEventStatus, EKEventStore, EKEventStoreChangedNotification, EKParticipantStatus,
    EKSourceType,
};
use objc2_foundation::{
    NSArray, NSDate, NSError, NSNotificationCenter, NSString,
    NSSystemTimeZoneDidChangeNotification, NSUTF8StringEncoding,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

fn authorization(status: EKAuthorizationStatus) -> Access {
    match status {
        EKAuthorizationStatus::NotDetermined => Access::Unknown,
        EKAuthorizationStatus::Denied => Access::Denied,
        EKAuthorizationStatus::Restricted => Access::Restricted,
        EKAuthorizationStatus::WriteOnly => Access::WriteOnly,
        // On older systems Authorized has the same value as FullAccess.
        EKAuthorizationStatus::FullAccess => Access::Full,
        _ => Access::Unavailable,
    }
}

pub fn access() -> Access {
    // SAFETY: this status-only method accepts the event entity on all supported macOS versions.
    autoreleasepool(|_| unsafe {
        authorization(EKEventStore::authorizationStatusForEntityType(
            EKEntityType::Event,
        ))
    })
}

pub struct Store {
    _observers: [Observer; 3],
    changed: Arc<AtomicBool>,
    activity: Option<Arc<crate::live::Activity>>,
    events: Retained<EKEventStore>,
}

impl Store {
    pub fn new() -> Self {
        Self::with_flags(Arc::default(), Arc::default(), None)
    }

    pub fn with_flags(
        changed: Arc<AtomicBool>,
        woke: Arc<AtomicBool>,
        activity: Option<Arc<crate::live::Activity>>,
    ) -> Self {
        // SAFETY: these are the AppKit singleton and its notification center.
        // EventKit and Foundation use the default center instead.
        autoreleasepool(|_| unsafe {
            let events = EKEventStore::new();
            let center = NSWorkspace::sharedWorkspace().notificationCenter();
            let observers = [
                Observer::new(
                    NSNotificationCenter::defaultCenter(),
                    EKEventStoreChangedNotification,
                    &changed,
                    activity.as_ref(),
                ),
                Observer::new(
                    NSNotificationCenter::defaultCenter(),
                    NSSystemTimeZoneDidChangeNotification,
                    &changed,
                    activity.as_ref(),
                ),
                Observer::new(
                    center,
                    NSWorkspaceDidWakeNotification,
                    &woke,
                    activity.as_ref(),
                ),
            ];
            Self {
                _observers: observers,
                changed,
                activity,
                events,
            }
        })
    }

    pub fn request(&self) {
        if !matches!(access(), Access::Unknown | Access::WriteOnly) {
            return;
        }
        let changed = self.changed.clone();
        let activity = self.activity.clone();
        let reply = RcBlock::new(move |_: Bool, _: *mut NSError| {
            // The worker rechecks authorization. Don't retain or log NSError.
            changed.store(true, Ordering::Release);
            if let Some(activity) = &activity {
                activity.notify();
            }
        });
        // SAFETY: EventKit copies the completion block for asynchronous use.
        // The pre-Sonoma selector is only sent on systems that require it.
        autoreleasepool(|_| unsafe {
            if available!(macos = 14.0) {
                self.events
                    .requestFullAccessToEventsWithCompletion(RcBlock::as_ptr(&reply));
            } else {
                #[expect(deprecated, reason = "macOS before 14 lacks the FullAccess selector")]
                self.events.requestAccessToEntityType_completion(
                    EKEntityType::Event,
                    RcBlock::as_ptr(&reply),
                );
            }
        });
    }

    pub fn changed(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }

    pub fn fetch(
        &self,
        from: i64,
        to: i64,
        cfg: &Config,
        live: Option<&dyn Fn() -> bool>,
    ) -> Result<(Vec<Calendar>, Agenda), Access> {
        require_access()?;
        // SAFETY: only calendars from this store are passed to its predicate.
        // EventKit expands occurrences and applies recurrence exceptions.
        autoreleasepool(|_| unsafe {
            let mut calendars = Vec::new();
            let mut selected = Vec::new();
            for object in self
                .events
                .calendarsForEntityType(EKEntityType::Event)
                .iter()
            {
                let Some(info) = calendar(&object) else {
                    continue;
                };
                if info.selected(cfg) {
                    selected.push(object);
                }
                calendars.push(info);
            }
            if selected.is_empty() || from >= to {
                require_access()?;
                return Ok((calendars, Agenda::default()));
            }
            let selected = NSArray::from_retained_slice(&selected);
            let mut projection = Projection::new(&calendars, cfg, from, to);
            for window in windows(from, to) {
                if live.is_some_and(|current| !current()) {
                    return Err(Access::Unavailable);
                }
                // Release each native result set before materializing the next.
                autoreleasepool(|_| -> Result<(), Access> {
                    let predicate = self
                        .events
                        .predicateForEventsWithStartDate_endDate_calendars(
                            &NSDate::dateWithTimeIntervalSince1970(window.start as f64),
                            &NSDate::dateWithTimeIntervalSince1970(window.end as f64),
                            Some(&selected),
                        );
                    // Apple's header documents a possible nil result despite the
                    // nonnull annotation. Keep failure distinct from an empty agenda.
                    let rows: Option<Retained<NSArray<EKEvent>>> =
                        msg_send![&*self.events, eventsMatchingPredicate: &*predicate];
                    require_access()?;
                    let rows = rows.ok_or(Access::Unavailable)?;
                    for row in rows.iter() {
                        // A single batch can contain thousands of long invitations.
                        // Stop projecting it as soon as the snapshot is obsolete.
                        if live.is_some_and(|current| !current()) {
                            return Err(Access::Unavailable);
                        }
                        project(&row, &mut projection, &window, from);
                    }
                    Ok(())
                })?;
                if live.is_some() && projection.covers_next_poll() {
                    break;
                }
            }
            require_access()?;
            let agenda = projection.finish();
            Ok((calendars, agenda))
        })
    }
}

// Fit the default week and its prefetch in one query.
const WINDOW_SECONDS: i64 = 8 * 86_400;

fn windows(from: i64, to: i64) -> impl Iterator<Item = std::ops::Range<i64>> {
    (from..to)
        .step_by(WINDOW_SECONDS as usize)
        .map(move |start| start..(start + WINDOW_SECONDS).min(to))
}

// EventKit reports long events again in every window they overlap. Include
// meetings already underway at the start of the query only in its first batch.
fn belongs_to(window: &std::ops::Range<i64>, from: i64, start: i64) -> bool {
    window.contains(&start.max(from))
}

fn require_access() -> Result<(), Access> {
    match access() {
        Access::Full => Ok(()),
        other => Err(other),
    }
}

// EventKit has a dedicated calendar type for birthdays, but none for
// holidays. Match common localized calendar names, never individual titles.
fn special_name(name: &str) -> bool {
    let name = name.to_lowercase();
    name.split(|c: char| !c.is_alphabetic()).any(|word| {
        matches!(
            word,
            "holidays"
                | "birthdays"
                | "festivos"
                | "festividades"
                | "feriados"
                | "cumpleaños"
                | "свята"
                | "feiertage"
                | "fériés"
        )
    }) || name.contains("дні народження")
        || name.contains("святкові дні")
}

impl Calendar {
    pub(super) fn selected(&self, cfg: &Config) -> bool {
        if self.excluded {
            return false;
        }
        if cfg.ids.is_empty() {
            !special_name(&self.name)
        } else {
            cfg.ids.contains(&self.id)
        }
    }
}

// NSString may contain unpaired UTF-16 surrogates. Ask Foundation for a
// fallible conversion instead of assuming UTF8String returned a valid pointer.
fn utf8(s: &NSString) -> Option<String> {
    let data = s.dataUsingEncoding(NSUTF8StringEncoding)?;
    String::from_utf8(data.to_vec()).ok()
}

fn calendar(row: &EKCalendar) -> Option<Calendar> {
    // SAFETY: only read properties of a calendar from calendarsForEntityType.
    unsafe {
        let name = utf8(&row.title())?;
        let source = row.source().map(|s| s.sourceType());
        let account = match source {
            Some(EKSourceType::Local) => "Local",
            Some(EKSourceType::Exchange) => "Exchange",
            Some(EKSourceType::CalDAV) => "CalDAV",
            Some(EKSourceType::MobileMe) => "iCloud",
            Some(EKSourceType::Subscribed) => "Subscription",
            Some(EKSourceType::Birthdays) => "Birthdays",
            _ => "Unknown",
        };
        Some(Calendar {
            id: utf8(&row.calendarIdentifier())?,
            excluded: row.r#type() == EKCalendarType::Birthday
                || source == Some(EKSourceType::Birthdays),
            name,
            account: account.into(),
        })
    }
}

// Drain temporary conversions per occurrence. Each string slice is consumed
// inside its pool, and the projection keeps only the final owned values.
fn project(
    row: &EKEvent,
    projection: &mut Projection<'_>,
    window: &std::ops::Range<i64>,
    from: i64,
) {
    // SAFETY: row belongs to this fetch and its title may be absent.
    autoreleasepool(|_| unsafe {
        let Some(event) = event(row) else { return };
        if !belongs_to(window, from, event.start) {
            return;
        }
        let extract = |s: Retained<NSString>| extract_link(&s);
        projection.push(
            event,
            || {
                row.URL()
                    .and_then(|u| u.absoluteString())
                    .and_then(extract)
                    .or_else(|| row.location().and_then(extract))
                    .or_else(|| row.structuredLocation()?.title().and_then(extract))
                    .or_else(|| row.notes().and_then(extract))
            },
            || {
                let title: Option<Retained<NSString>> = msg_send![row, title];
                display_title(title.as_deref())
            },
        );
    });
}

const FIELD_UNITS: usize = 65_536;

fn extract_link(field: &NSString) -> Option<links::JoinLink> {
    autoreleasepool(|_| {
        let truncated = field.len_utf16() > FIELD_UNITS;
        let prefix = truncated.then(|| {
            // Avoid cutting through a surrogate pair at the prefix boundary.
            let high = (0xd800..=0xdbff).contains(&field.characterAtIndex(FIELD_UNITS - 1));
            field.substringToIndex(FIELD_UNITS - usize::from(high))
        });
        let data = prefix
            .as_deref()
            .unwrap_or(field)
            .dataUsingEncoding(NSUTF8StringEncoding)?;
        // SAFETY: the freshly encoded immutable data outlives this parse.
        let text = std::str::from_utf8(unsafe { data.as_bytes_unchecked() }).ok()?;
        if truncated {
            // Never hand off a partial link or silently truncate a passcode.
            links::extract(&text[..text.rfind(links::delimiter)?])
        } else {
            links::extract(text)
        }
    })
}

fn display_title(title: Option<&NSString>) -> String {
    // Cap the input as well as the normalized output, even for whitespace.
    let units = title
        .into_iter()
        .flat_map(|s| (0..s.len_utf16().min(2048)).map(|i| s.characterAtIndex(i)));
    normalized_title(char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)))
}

fn interval(start: f64, end: f64) -> Option<(i64, i64)> {
    // Validate before rounding. NaN casts to the Unix epoch, and a negative
    // subsecond interval could otherwise appear to last a full second.
    if !start.is_finite() || !end.is_finite() || start >= end {
        return None;
    }
    Some((start.floor() as i64, end.ceil() as i64))
}

fn event(row: &EKEvent) -> Option<Event> {
    // SAFETY: row belongs to this fetch. Dates may be absent on
    // incomplete records. Copy values only, never EventKit object references.
    unsafe {
        let calendar_id = utf8(&row.calendar()?.calendarIdentifier())?;
        let start: Option<Retained<NSDate>> = msg_send![row, startDate];
        let end: Option<Retained<NSDate>> = msg_send![row, endDate];
        let (start, end) = interval(start?.timeIntervalSince1970(), end?.timeIntervalSince1970())?;
        let declined = row.attendees().is_some_and(|attendees| {
            attendees.iter().any(|a| {
                a.isCurrentUser() && a.participantStatus() == EKParticipantStatus::Declined
            })
        });
        Some(Event {
            id: utf8(&row.calendarItemIdentifier())?,
            calendar_id,
            start,
            end,
            all_day: row.isAllDay(),
            declined,
            cancelled: row.status() == EKEventStatus::Canceled,
            free: row.availability() == EKEventAvailability::Free,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_native_intervals_are_rejected_before_rounding() {
        assert_eq!(interval(1.2, 1.8), Some((1, 2)));
        assert_eq!(interval(1.8, 1.2), None);
        assert_eq!(interval(1.2, 1.2), None);
        assert_eq!(interval(f64::NAN, 1.2), None);
        assert_eq!(interval(1.2, f64::INFINITY), None);
    }

    #[test]
    fn malformed_utf16_is_not_interpreted_as_utf8() {
        let text = NSString::from_str("https://meet.google.com/abc-defg-hij 🍏");
        let malformed = text.substringToIndex(text.len_utf16() - 1);
        assert!(utf8(&malformed).is_none());
        assert!(extract_link(&malformed).is_none());
        assert!(extract_link(&text).is_some());
    }

    #[test]
    fn native_titles_preserve_surrogate_pairs_at_the_cutoff() {
        let prefix = "A".repeat(255);
        let title = NSString::from_str(&format!("{prefix}🍏B"));
        assert_eq!(display_title(Some(&title)), format!("{prefix}🍏"));
        assert_eq!(display_title(None), "Meeting");
        let padded = NSString::from_str(&format!("{}later", " ".repeat(2048)));
        assert_eq!(display_title(Some(&padded)), "Meeting");
    }

    #[test]
    fn oversized_fields_keep_complete_links_only() {
        let link = "https://meet.google.com/abc-defg-hij";
        let inspect = |s: String| extract_link(&NSString::from_str(&s));
        let early = format!("{link} {}🍏", " ".repeat(FIELD_UNITS - link.len() - 2));
        assert!(inspect(early).is_some());
        assert!(inspect(format!("{} {link}", "x".repeat(FIELD_UNITS))).is_none());
        let prefix = " ".repeat(FIELD_UNITS - link.len());
        assert!(inspect(format!("{prefix}{link}")).is_some());
        assert!(inspect(format!("{prefix}{link}?authuser=1")).is_none());
    }

    #[test]
    fn query_batches_partition_long_and_boundary_events_once() {
        let from = 100;
        let to = from + 365 * 86_400;
        let ranges = windows(from, to).collect::<Vec<_>>();
        assert_eq!(ranges.len(), 46);
        assert_eq!(ranges.last().unwrap().end, to);
        assert!(ranges.iter().all(|w| w.end - w.start <= WINDOW_SECONDS));
        for start in [
            from - 60,
            from,
            from + WINDOW_SECONDS - 1,
            from + WINDOW_SECONDS,
            to - 1,
        ] {
            assert_eq!(
                ranges.iter().filter(|w| belongs_to(w, from, start)).count(),
                1
            );
        }
        assert!(!ranges.iter().any(|w| belongs_to(w, from, to)));
    }

    #[test]
    fn observer_lifetime_and_flag_coalescing() {
        autoreleasepool(|_| {
            let center = NSNotificationCenter::new();
            let name = NSString::from_str("NeoTestNotification");
            let changed = Arc::new(AtomicBool::new(false));
            let observer = Observer::new(center.clone(), &name, &changed, None);
            // SAFETY: synthetic posts on a private center with no object.
            let post = || unsafe { center.postNotificationName_object(&name, None) };
            post();
            post();
            assert!(changed.swap(false, Ordering::AcqRel));
            assert!(!changed.load(Ordering::Acquire));
            drop(observer);
            post();
            assert!(!changed.load(Ordering::Acquire));
        });
    }

    #[test]
    fn only_full_access_can_read() {
        for (status, expected) in [
            (EKAuthorizationStatus::NotDetermined, Access::Unknown),
            (EKAuthorizationStatus::Restricted, Access::Restricted),
            (EKAuthorizationStatus::Denied, Access::Denied),
            (EKAuthorizationStatus::WriteOnly, Access::WriteOnly),
            (EKAuthorizationStatus::FullAccess, Access::Full),
            (EKAuthorizationStatus(-1), Access::Unavailable),
        ] {
            assert_eq!(authorization(status), expected);
        }
    }
    #[test]
    fn holiday_calendar_names() {
        for name in [
            "US Holidays",
            "Holidays in Canada",
            "Días festivos",
            "Свята в Україні",
            "Birthdays",
        ] {
            assert!(special_name(name));
        }
        assert!(!special_name("Work"));
    }
}
