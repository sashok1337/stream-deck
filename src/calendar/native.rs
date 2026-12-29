//! EventKit objects and synchronous fetches stay on the calendar worker.
//! Callbacks may run on any queue and only set atomic flags.
use super::{
    Access, Agenda, Calendar, Config, Event, links,
    schedule::{Projection, normalized_title},
};
use block2::RcBlock;
use objc2::{
    available, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{Bool, NSObjectProtocol, ProtocolObject},
};
use objc2_app_kit::{NSWorkspace, NSWorkspaceDidWakeNotification};
use objc2_event_kit::{
    EKAuthorizationStatus, EKCalendar, EKCalendarType, EKEntityType, EKEvent, EKEventAvailability,
    EKEventStatus, EKEventStore, EKEventStoreChangedNotification, EKParticipantStatus,
    EKSourceType,
};
use objc2_foundation::{
    NSArray, NSDate, NSError, NSNotification, NSNotificationCenter, NSString,
    NSSystemTimeZoneDidChangeNotification,
};
use std::{
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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

struct Observer {
    center: Retained<NSNotificationCenter>,
    token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl Observer {
    fn new(
        center: Retained<NSNotificationCenter>,
        name: &NSString,
        flag: &Arc<AtomicBool>,
    ) -> Self {
        let signal = Arc::clone(flag);
        let callback = RcBlock::new(move |_: NonNull<NSNotification>| {
            signal.store(true, Ordering::Release);
        });
        // SAFETY: no queue or object filter. The copied block owns its Send + Sync flag.
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &callback)
        };
        Self { center, token }
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        // SAFETY: the retained token is removed from its registering center.
        unsafe { self.center.removeObserver((*self.token).as_ref()) }
    }
}

pub struct Store {
    _observers: [Observer; 3],
    changed: Arc<AtomicBool>,
    woke: Arc<AtomicBool>,
    events: Retained<EKEventStore>,
}

impl Store {
    pub fn new() -> Self {
        // SAFETY: these are the AppKit singleton and its notification center.
        // EventKit and Foundation use the default center instead.
        autoreleasepool(|_| unsafe {
            let events = EKEventStore::new();
            let center = NSWorkspace::sharedWorkspace().notificationCenter();
            let changed = Arc::new(AtomicBool::new(false));
            let woke = Arc::new(AtomicBool::new(false));
            let observers = [
                Observer::new(
                    NSNotificationCenter::defaultCenter(),
                    EKEventStoreChangedNotification,
                    &changed,
                ),
                Observer::new(
                    NSNotificationCenter::defaultCenter(),
                    NSSystemTimeZoneDidChangeNotification,
                    &changed,
                ),
                Observer::new(center, NSWorkspaceDidWakeNotification, &woke),
            ];
            Self {
                _observers: observers,
                changed,
                woke,
                events,
            }
        })
    }

    pub fn request(&self) {
        if !matches!(access(), Access::Unknown | Access::WriteOnly) {
            return;
        }
        let changed = self.changed.clone();
        let reply = RcBlock::new(move |_: Bool, _: *mut NSError| {
            // The worker rechecks authorization. Don't retain or log NSError.
            changed.store(true, Ordering::Release);
        });
        // SAFETY: EventKit copies the completion block for asynchronous use.
        // The pre-Sonoma selector is only sent on systems that require it.
        autoreleasepool(|_| unsafe {
            if available!(macos = 14.0) {
                self.events
                    .requestFullAccessToEventsWithCompletion(RcBlock::as_ptr(&reply));
            } else {
                #[allow(deprecated)]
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

    pub fn woke(&self) -> bool {
        self.woke.swap(false, Ordering::AcqRel)
    }

    pub fn fetch(
        &self,
        from: i64,
        to: i64,
        cfg: &Config,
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
                let info = calendar(&object);
                if !info.excluded && (cfg.ids.is_empty() || cfg.ids.contains(&info.id)) {
                    selected.push(object);
                }
                calendars.push(info);
            }
            if selected.is_empty() || from >= to {
                require_access()?;
                return Ok((calendars, Agenda::default()));
            }
            let predicate = self
                .events
                .predicateForEventsWithStartDate_endDate_calendars(
                    &NSDate::dateWithTimeIntervalSince1970(from as f64),
                    &NSDate::dateWithTimeIntervalSince1970(to as f64),
                    Some(&NSArray::from_retained_slice(&selected)),
                );
            // Apple's header documents a possible nil result despite the
            // nonnull annotation. Keep failure distinct from an empty agenda.
            let rows: Option<Retained<NSArray<EKEvent>>> =
                msg_send![&*self.events, eventsMatchingPredicate: &*predicate];
            require_access()?;
            let rows = rows.ok_or(Access::Unavailable)?;
            let mut projection = Projection::new(&calendars, cfg, from, to);
            for row in rows.iter() {
                project(&row, &mut projection);
            }
            require_access()?;
            let agenda = projection.finish();
            Ok((calendars, agenda))
        })
    }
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

fn calendar(row: &EKCalendar) -> Calendar {
    // SAFETY: only read properties of a calendar from calendarsForEntityType.
    unsafe {
        let name = row.title().to_string();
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
        Calendar {
            id: row.calendarIdentifier().to_string(),
            excluded: row.r#type() == EKCalendarType::Birthday
                || source == Some(EKSourceType::Birthdays)
                || special_name(&name),
            name,
            account: account.into(),
        }
    }
}

// Drain temporary conversions per occurrence. Each string slice is consumed
// inside its pool, and the projection keeps only the final owned values.
fn project(row: &EKEvent, projection: &mut Projection<'_>) {
    // SAFETY: row belongs to this fetch, title may be absent, and to_str
    // receives the innermost pool for the lifetime of the borrowed NSString.
    autoreleasepool(|pool| unsafe {
        let Some(event) = event(row) else { return };
        let extract = |s: Retained<NSString>| links::extract(s.to_str(pool));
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

fn display_title(title: Option<&NSString>) -> String {
    // Decode on demand to avoid allocating UTF-8 for the entire title.
    let units = title
        .into_iter()
        .flat_map(|s| (0..s.len_utf16()).map(|i| s.characterAtIndex(i)));
    normalized_title(char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)))
}

fn event(row: &EKEvent) -> Option<Event> {
    // SAFETY: row belongs to this fetch. Dates may be absent on
    // incomplete records. Copy values only, never EventKit object references.
    unsafe {
        let calendar_id = row.calendar()?.calendarIdentifier().to_string();
        let start: Option<Retained<NSDate>> = msg_send![row, startDate];
        let end: Option<Retained<NSDate>> = msg_send![row, endDate];
        let declined = row.attendees().is_some_and(|attendees| {
            attendees.iter().any(|a| {
                a.isCurrentUser() && a.participantStatus() == EKParticipantStatus::Declined
            })
        });
        Some(Event {
            id: row.calendarItemIdentifier().to_string(),
            calendar_id,
            start: start?.timeIntervalSince1970().floor() as i64,
            end: end?.timeIntervalSince1970().ceil() as i64,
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
    fn native_titles_preserve_surrogate_pairs_at_the_cutoff() {
        let prefix = "A".repeat(255);
        let title = NSString::from_str(&format!("{prefix}🍏B"));
        assert_eq!(display_title(Some(&title)), format!("{prefix}🍏"));
        assert_eq!(display_title(None), "Meeting");
    }

    #[test]
    fn observer_lifetime_and_flag_coalescing() {
        autoreleasepool(|_| {
            let center = NSNotificationCenter::new();
            let name = NSString::from_str("NeoTestNotification");
            let changed = Arc::new(AtomicBool::new(false));
            let observer = Observer::new(center.clone(), &name, &changed);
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
