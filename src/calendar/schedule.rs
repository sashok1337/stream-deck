use super::{Calendar, Config, Event, Provider, View, links};
use chrono::{DateTime, TimeZone};
use std::collections::HashSet;
use std::sync::Arc;

impl View {
    pub(crate) const PROGRESS_WIDTH: u32 = 84;

    pub(crate) fn progress_px(elapsed: i64, duration: i64) -> u32 {
        let total = duration.max(1);
        ((elapsed.clamp(0, total) * i64::from(Self::PROGRESS_WIDTH) + total / 2) / total) as u32
    }
}

pub(super) struct Meeting {
    pub id: String,
    pub start: i64,
    pub end: i64,
    pub link: Option<links::JoinLink>,
    title: String,
    calendar: String,
    priority: usize,
}

impl Meeting {
    pub(super) fn same_action(&self, other: &Self) -> bool {
        self.start == other.start
            && self.end == other.end
            && self.calendar == other.calendar
            && self.id == other.id
            && self.link == other.link
    }

    pub fn provider(&self) -> Provider {
        self.link
            .as_ref()
            .map_or(Provider::Other, |link| link.provider)
    }

    pub fn view<T: TimeZone>(&self, now: &DateTime<T>, cfg: &Config, in_call: bool) -> View {
        let start = now
            .timezone()
            .timestamp_opt(self.start, 0)
            .single()
            .expect("verified timestamp");
        let delta = self.start - now.timestamp();
        let duration = self.end - self.start;
        // Quantize the countdown label independently of the progress bar.
        let seconds = if delta > cfg.upcoming {
            (delta + 59) / 60 * 60
        } else if delta < 0 && duration + delta < 60 {
            (59 - duration).min(0)
        } else if delta < 0 {
            ((delta + duration + 59) / 60 * 60 - duration).min(0)
        } else {
            delta
        };
        View::Meeting {
            provider: self.provider(),
            title: self.title.clone(),
            local_start: start.naive_local(),
            days: (start.date_naive() - now.date_naive()).num_days().max(0),
            seconds,
            duration,
            progress: View::progress_px(-delta, duration),
            call: in_call && self.provider() == Provider::Teams && delta <= 0,
            upcoming: cfg.upcoming,
            imminent: cfg.imminent,
        }
    }
}

#[derive(Default)]
pub(super) struct Agenda {
    pub meetings: Vec<Arc<Meeting>>,
    pub missing_links: usize,
}

// Collapse whitespace while taking at most 256 Unicode scalar values. Avoid
// building a list of words or scanning the rest of a long title.
pub(super) fn normalized_title(chars: impl Iterator<Item = char>) -> String {
    let mut text = String::new();
    let mut space = false;
    let mut remaining = 256;
    for ch in chars {
        if ch.is_whitespace() {
            space = !text.is_empty();
            continue;
        }
        if space {
            if remaining == 1 {
                break;
            }
            text.push(' ');
            remaining -= 1;
            space = false;
        }
        text.push(ch);
        remaining -= 1;
        if remaining == 0 {
            break;
        }
    }
    if text.is_empty() {
        "Meeting".into()
    } else {
        text
    }
}

pub(super) struct Projection<'a> {
    cfg: &'a Config,
    eligible: HashSet<&'a str>,
    now: i64,
    until: i64,
    agenda: Agenda,
}

impl<'a> Projection<'a> {
    pub fn new(calendars: &'a [Calendar], cfg: &'a Config, now: i64, until: i64) -> Self {
        let eligible = calendars
            .iter()
            .filter(|c| c.selected(cfg))
            .map(|c| c.id.as_str())
            .collect();
        Self {
            cfg,
            eligible,
            now,
            until,
            agenda: Agenda::default(),
        }
    }

    // Read large fields lazily. Neither the raw invitation nor its native
    // object is retained after this call.
    pub fn push(
        &mut self,
        event: Event,
        link: impl FnOnce() -> Option<links::JoinLink>,
        title: impl FnOnce() -> String,
    ) {
        let cfg = self.cfg;
        if !self.eligible.contains(event.calendar_id.as_str())
            || event.cancelled
            || (event.declined && !cfg.declined)
            || (event.all_day && !cfg.all_day)
            || (event.free && !cfg.free)
            || event.end <= self.now
            || event.start >= self.until
            || event.end <= event.start
            // Reserve a day for any local offset when drawing the UTC start.
            || !(DateTime::<chrono::Utc>::MIN_UTC.timestamp() + 86_400
                ..=DateTime::<chrono::Utc>::MAX_UTC.timestamp() - 86_400)
                .contains(&event.start)
            || DateTime::from_timestamp(event.end, 0).is_none()
        {
            return;
        }
        let link = link();
        if link.is_none() {
            self.agenda.missing_links += 1;
            if cfg.require_link {
                return;
            }
        }
        let priority = cfg
            .priority
            .iter()
            .position(|id| id == &event.calendar_id)
            .unwrap_or(usize::MAX);
        self.agenda.meetings.push(Arc::new(Meeting {
            id: event.id,
            title: if cfg.titles { title() } else { String::new() },
            start: event.start,
            end: event.end,
            calendar: event.calendar_id,
            priority,
            link,
        }));
    }

    // Windows arrive in chronological order with all ties in one batch.
    // Once we have an eligible future event beyond this snapshot's maximum
    // lifetime, a later window cannot change the active or next selection.
    pub fn covers_next_poll(&self) -> bool {
        let through = self.now + self.cfg.interval + 2 * super::worker::FETCH_GRACE;
        self.agenda.meetings.iter().any(|m| m.start > through)
    }

    pub fn finish(self) -> Agenda {
        let mut agenda = self.agenda;
        // Keep a joinable copy even when an unlinked copy has higher priority.
        agenda.meetings.sort_by(|a, b| {
            (
                a.start,
                a.link.is_none(),
                a.priority,
                &a.calendar,
                &a.id,
                a.end,
            )
                .cmp(&(
                    b.start,
                    b.link.is_none(),
                    b.priority,
                    &b.calendar,
                    &b.id,
                    b.end,
                ))
        });
        let mut ids = HashSet::new();
        let mut rooms = HashSet::new();
        agenda.meetings.retain(|m| {
            let new_id = m.id.is_empty() || ids.insert((m.start, m.id.clone()));
            let new_room = m
                .link
                .as_ref()
                .is_none_or(|link| rooms.insert((m.start, link.identity())));
            new_id && new_room
        });
        agenda
    }
}

impl Agenda {
    /// The displayed meeting and the next occurrence eligible for reminders.
    pub fn selection(
        &self,
        now: i64,
        cfg: &Config,
    ) -> (Option<&Arc<Meeting>>, Option<&Arc<Meeting>>) {
        let split = self.meetings.partition_point(|m| m.start <= now);
        let (started, future) = self.meetings.split_at(split);
        let next = future
            .first()
            .filter(|m| m.start - now <= cfg.visible_seconds())
            .and_then(|first| {
                future
                    .iter()
                    .take_while(|m| m.start == first.start)
                    .min_by_key(|m| (m.priority, &m.calendar, &m.id))
            });
        if next.is_some_and(|m| m.start - now <= cfg.imminent) {
            return (next, next);
        }
        let active = started
            .iter()
            .filter(|m| now < m.end)
            .min_by_key(|m| (m.priority, std::cmp::Reverse(m.start), &m.calendar, &m.id));
        (active.or(next), next)
    }
}
