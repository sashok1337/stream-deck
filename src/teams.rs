use crate::{
    audio::{self, State as Inputs},
    teams_native as native,
};
use std::{
    sync::{
        Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant, SystemTime},
};

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    #[default]
    Closed,
    Idle,
    Muted,
    Live,
    Unknown,
}

impl State {
    fn opposite(self) -> Option<Self> {
        match self {
            Self::Muted => Some(Self::Live),
            Self::Live => Some(Self::Muted),
            _ => None,
        }
    }
}

pub fn enabled() -> bool {
    std::env::var("NEO_TEAMS_AX").as_deref() == Ok("1")
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Reading {
    pub state: State,
    pub inputs: Inputs,
    generation: u64,
    devices: u64,
}

impl Default for Reading {
    fn default() -> Self {
        Self {
            state: State::Closed,
            inputs: Inputs::Unavailable,
            generation: 0,
            devices: 0,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Plan {
    mute: bool,
    toggle_teams: bool,
}

// Combine successive redraws by keeping the most restrictive transition
// until the HID queue drains.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MicTransition {
    Stable,
    LocalMute,
    Blocked,
}

impl MicTransition {
    pub fn between(old: Reading, new: Reading) -> Self {
        if old == new {
            Self::Stable
        } else if old.devices == new.devices
            && old.inputs == new.inputs
            && new.plan().is_some_and(|p| p.mute)
        {
            Self::LocalMute
        } else {
            Self::Blocked
        }
    }

    pub fn filter(self, mut shown: Sample) -> Option<Sample> {
        match self {
            Self::Stable => Some(shown),
            Self::LocalMute if shown.reading.plan()?.mute => {
                // Neither the old nor the new Teams control is authorized.
                // Keep the HAL identity and timestamp for Gate::authorize.
                shown.reading.state = State::Unknown;
                Some(shown)
            }
            _ => None,
        }
    }
}

impl Reading {
    // The key shows Core Audio alone. Teams may follow the requested
    // direction, but must never reverse it or make an N/A key actionable.
    fn plan(self) -> Option<Plan> {
        let mute = match self.inputs {
            Inputs::Unavailable => return None,
            Inputs::Live | Inputs::Mixed => true,
            Inputs::Muted | Inputs::PartialMuted => false,
        };
        let toggle_teams = matches!(
            (mute, self.state),
            (true, State::Live) | (false, State::Muted)
        );
        Some(Plan { mute, toggle_teams })
    }
}

// Keep observation time out of Reading equality. A later observation with
// identical device and meeting generations may confirm a displayed reading.
#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub reading: Reading,
    sampled: SystemTime,
}

impl Default for Sample {
    fn default() -> Self {
        Self {
            reading: Reading::default(),
            sampled: SystemTime::UNIX_EPOCH,
        }
    }
}

// Throttle background AX work only. Every unmute still collects a fresh
// reading and native::toggle always validates the target again.
#[derive(Default)]
struct ScanSchedule {
    retry: Option<(SystemTime, Duration)>,
    failures: u8,
    last: State,
}

impl ScanSchedule {
    fn poll(&mut self, now: SystemTime, scan: impl FnOnce() -> State) -> State {
        // Count sleep toward the cache lifetime and discard any reading
        // sampled before a backward clock adjustment.
        if self
            .retry
            .is_some_and(|(start, delay)| now.duration_since(start).is_ok_and(|age| age < delay))
        {
            return self.last;
        }
        let start = Instant::now();
        let state = scan();
        self.completed(state, now, start.elapsed());
        state
    }

    fn delay(&self, now: SystemTime, pending: bool) -> Duration {
        let normal = Duration::from_millis(if pending { 100 } else { 400 });
        self.retry
            .and_then(|(start, ttl)| ttl.checked_sub(now.duration_since(start).ok()?))
            .map_or(normal, |remaining| remaining.min(normal))
    }

    fn completed(&mut self, state: State, start: SystemTime, elapsed: Duration) {
        self.last = state;
        self.retry = if state == State::Unknown {
            self.failures = (self.failures + 1).min(5);
            let delay = Duration::from_secs(1 << (self.failures - 1));
            Some((start, elapsed + delay))
        } else {
            self.failures = 0;
            // Keep a slow but successful result for at most 1.5 s from
            // scan start. Continue sampling local inputs in the meantime.
            if elapsed >= native::SCAN_BUDGET / 2 {
                Some((start, Duration::from_millis(1500)))
            } else if matches!(state, State::Closed | State::Idle) {
                Some((start, Duration::from_secs(1)))
            } else {
                None
            }
        };
    }
}

impl Sample {
    fn collect(scan: impl FnOnce() -> State, inputs: impl FnOnce() -> Inputs) -> Self {
        // Count time blocked in native calls, including a sleep mid-scan.
        let sampled = SystemTime::now();
        let reading = Reading {
            state: scan(),
            generation: native::generation(),
            inputs: inputs(),
            devices: audio::generation(),
        };
        Self { reading, sampled }
    }

    fn fresh(self, now: SystemTime) -> bool {
        now.duration_since(self.sampled)
            .is_ok_and(|age| age <= Duration::from_secs(2))
    }
}

#[derive(Clone, Copy)]
pub struct Press(Sample, SystemTime);

impl Press {
    fn fresh(self, now: SystemTime) -> bool {
        self.0.fresh(now)
            && now
                .duration_since(self.1)
                .is_ok_and(|age| age < Duration::from_secs(1))
    }
}

pub struct Controller {
    // This cache is only assigned whole samples. A panic while holding the
    // lock stops all live workers via StopOnPanic, so propagate poisoning.
    latest: Mutex<Sample>,
    tx: SyncSender<Press>,
}

impl Controller {
    pub fn new() -> (Self, Receiver<Press>) {
        let (tx, rx) = mpsc::sync_channel(1);
        (
            Self {
                latest: Mutex::default(),
                tx,
            },
            rx,
        )
    }

    pub fn current(&self) -> Sample {
        let mut sample = self.latest.lock().unwrap();
        Self::expire(&mut sample, SystemTime::now());
        *sample
    }

    fn expire(sample: &mut Sample, now: SystemTime) {
        // Invalidate permanently so a wall clock correction cannot revive it.
        if !sample.fresh(now) {
            *sample = Sample::default();
        }
    }

    pub fn reset(&self) {
        *self.latest.lock().unwrap() = Sample::default();
    }

    pub fn press(&self, shown: Sample) {
        let now = SystemTime::now();
        if shown.fresh(now) && shown.reading.plan().is_some() {
            let _ = self.tx.try_send(Press(shown, now));
        }
    }
}

// A stale press cannot operate a replacement meeting, even if its mic has
// the same color. Never repeat a press if Teams doesn't confirm a change.
#[derive(Default)]
struct Gate {
    pending: Option<(Reading, Instant)>,
}
impl Gate {
    fn update(&mut self, actual: Reading, now: Instant) -> Reading {
        if let Some((before, deadline)) = self.pending {
            if actual.generation != before.generation || actual.state == State::Closed {
                eprintln!("Teams meeting control changed before confirmation.");
                self.pending = None;
            } else if Some(actual.state) == before.state.opposite() {
                self.pending = None;
            } else {
                if now >= deadline {
                    eprintln!("Teams did not confirm the microphone change.");
                    self.pending = None;
                }
                return Reading {
                    state: State::Unknown,
                    ..actual
                };
            }
        }
        actual
    }
    fn authorize(&self, press: Press, actual: Sample, now: SystemTime) -> Option<Plan> {
        if !press.fresh(now) || !actual.fresh(now) {
            return None;
        }
        let shown = press.0.reading;
        let actual = actual.reading;
        let mut plan = shown.plan()?;
        if shown.inputs != actual.inputs || shown.devices != actual.devices {
            return None;
        }
        // Uncertain Teams state may block an unmute or AX action, but a
        // fresh local mute must work even during pending AX confirmation.
        if self.pending.is_some() || shown != actual {
            if !plan.mute {
                return None;
            }
            plan.toggle_teams = false;
        }
        Some(plan)
    }

    fn dispatch(
        &mut self,
        controller: &Controller,
        press: Press,
        actual: Sample,
        refresh: impl FnOnce() -> Sample,
        set_inputs: impl FnOnce(Inputs, bool) -> bool,
        toggle: impl FnOnce(State) -> bool,
    ) {
        let Some(plan) = self.authorize(press, actual, SystemTime::now()) else {
            return;
        };
        let actual = actual.reading;
        // The worker may have waited for a press after sampling. Recheck
        // both generations, the states and the age after the AX scan.
        if !plan.mute {
            let fresh = refresh();
            let now = SystemTime::now();
            // A synchronized unmute requires another full AX validation
            // after HAL readback. Don't start changing local inputs if a slow
            // first scan has already used up that budget.
            let too_late = plan.toggle_teams
                && !press.fresh(now + audio::READBACK_DELAY + native::SCAN_BUDGET);
            if too_late || self.authorize(press, fresh, now).is_none() {
                // A disconnect can occur during refresh. Publish only from
                // the normal session-checked sampling loop.
                controller.reset();
                eprintln!("Microphone or meeting changed, or press expired. Unmute cancelled.");
                return;
            }
        }
        controller.reset();
        if !set_inputs(actual.inputs, plan.mute) {
            eprintln!("Could not confirm all microphone controls. Check --doctor.");
            if !plan.mute {
                return;
            }
        }
        if plan.toggle_teams {
            if toggle(actual.state) {
                self.pending = Some((actual, Instant::now() + Duration::from_secs(3)));
            } else {
                eprintln!("Teams control unavailable or changed. No retry.");
            }
        }
    }
}

pub fn run(controller: &Controller, rx: Receiver<Press>, activity: &crate::live::Activity) {
    let enabled = enabled();
    while let Some(session) = activity.wait() {
        // Drop registrations while dark or disconnected. Never carry a queued
        // press, pending confirmation or device history into the next session.
        let _ = rx.try_recv();
        let mut gate = Gate::default();
        audio::reset();
        native::reset();
        let mut scans = ScanSchedule::default();
        let mut watcher = audio::Watcher::default();
        let mut pressed = false;
        while activity.current(session) {
            let actual = Sample::collect(
                || {
                    if enabled {
                        scans.poll(SystemTime::now(), || native::state(true))
                    } else {
                        State::Unknown
                    }
                },
                || watcher.poll(pressed || gate.pending.is_some()),
            );
            pressed = false;
            // Updating pending confirmation can write to stderr. Keep that I/O
            // outside the dashboard's sample lock.
            let reading = gate.update(actual.reading, Instant::now());
            {
                let mut latest = controller.latest.lock().unwrap();
                if !activity.current(session) {
                    continue;
                }
                *latest = Sample { reading, ..actual };
            }
            let delay = scans.delay(SystemTime::now(), gate.pending.is_some());
            if let Ok(press) = rx.recv_timeout(delay)
                && activity.current(session)
            {
                pressed = true;
                scans = ScanSchedule::default();
                let still_valid = || {
                    audio::current() && activity.current(session) && press.fresh(SystemTime::now())
                };
                gate.dispatch(
                    controller,
                    press,
                    actual,
                    || Sample::collect(|| native::state(enabled), audio::state),
                    |inputs, mute| still_valid() && audio::set(inputs, mute, still_valid),
                    |state| {
                        enabled
                            && still_valid()
                            && native::toggle(state, || {
                                still_valid()
                                    && (state == State::Live
                                        || (audio::still_live() && still_valid()))
                            })
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn reading(state: State) -> Reading {
        Reading {
            state,
            inputs: Inputs::Muted,
            generation: 1,
            ..Reading::default()
        }
    }
    fn sample(reading: Reading) -> Sample {
        Sample {
            reading,
            sampled: SystemTime::now(),
        }
    }

    #[test]
    fn ambiguous_redraw_can_only_mute_the_same_inputs() {
        use MicTransition::*;
        for inputs in [
            Inputs::Live,
            Inputs::Mixed,
            Inputs::Muted,
            Inputs::PartialMuted,
        ] {
            let old = Reading {
                inputs,
                ..reading(State::Muted)
            };
            assert_eq!(MicTransition::between(old, old), Stable);
            let new = Reading { devices: 1, ..old };
            assert_eq!(MicTransition::between(old, new), Blocked);
            for new in [
                Reading {
                    state: State::Live,
                    ..old
                },
                Reading {
                    generation: 2,
                    ..old
                },
            ] {
                let mode = MicTransition::between(old, new);
                let actual = sample(new);
                if matches!(inputs, Inputs::Live | Inputs::Mixed) {
                    assert_eq!(mode, LocalMute);
                    let shown = mode.filter(actual).unwrap();
                    let press = Press(shown, SystemTime::now());
                    assert_eq!(
                        Gate::default().authorize(press, actual, SystemTime::now()),
                        Some(Plan {
                            mute: true,
                            toggle_teams: false
                        })
                    );
                } else {
                    assert_eq!(mode, Blocked);
                    assert!(mode.filter(actual).is_none());
                }
            }
        }
    }

    #[test]
    fn idle_teams_scans_slow_down_until_a_call_starts() {
        for state in [State::Idle, State::Closed] {
            let mut scans = ScanSchedule::default();
            let start = SystemTime::now();
            scans.completed(state, start, Duration::ZERO);
            assert_eq!(
                scans.poll(start + Duration::from_millis(800), || panic!()),
                state
            );
            let mut tick = start;
            for expected in [400, 400, 200] {
                assert_eq!(scans.poll(tick, || panic!()), state);
                let wait = scans.delay(tick, false);
                assert_eq!(wait, Duration::from_millis(expected));
                tick += wait;
            }
            let later = tick;
            assert_eq!(later, start + Duration::from_secs(1));
            assert_eq!(scans.poll(later, || State::Live), State::Live);
            assert_eq!(scans.poll(later, || State::Muted), State::Muted);
        }
    }

    #[test]
    fn background_scans_back_off_and_recover() {
        let start = SystemTime::now();
        let mut scans = ScanSchedule::default();
        for delay in [1, 2, 4, 8, 16, 16] {
            scans.completed(State::Unknown, start, Duration::ZERO);
            assert_eq!(scans.retry, Some((start, Duration::from_secs(delay))));
            assert_eq!(
                scans.poll(start, || panic!("unexpected AX call")),
                State::Unknown
            );
        }
        scans.completed(State::Live, start, native::SCAN_BUDGET);
        assert_eq!(
            scans.poll(start + Duration::from_secs(1), || panic!()),
            State::Live
        );
        scans.completed(State::Muted, start, Duration::ZERO);
        assert_eq!(scans.retry, None);
        assert_eq!(scans.failures, 0);
    }

    #[test]
    fn cached_teams_controls_expire_on_wake_or_clock_rollback() {
        let start = SystemTime::now();
        for now in [
            start + Duration::from_secs(3600),
            start - Duration::from_secs(1),
        ] {
            let mut scans = ScanSchedule::default();
            scans.completed(State::Live, start, native::SCAN_BUDGET);
            assert_eq!(scans.poll(now, || State::Closed), State::Closed);
        }
    }

    #[test]
    fn system_toggle_without_teams_and_with_ax_disabled() {
        for state in [State::Closed, State::Idle, State::Unknown] {
            for (inputs, mute) in [
                (Inputs::Live, true),
                (Inputs::Muted, false),
                (Inputs::Mixed, true),
                (Inputs::PartialMuted, false),
            ] {
                let r = Reading {
                    inputs,
                    ..reading(state)
                };
                assert_eq!(
                    r.plan(),
                    Some(Plan {
                        mute,
                        toggle_teams: false
                    })
                );
            }
        }
    }
    #[test]
    fn sync_teams_without_flipping_a_control_already_at_target() {
        for (inputs, state, mute, toggle_teams) in [
            (Inputs::Live, State::Live, true, true),
            (Inputs::Muted, State::Muted, false, true),
            (Inputs::Live, State::Muted, true, false),
            (Inputs::Muted, State::Live, false, false),
            (Inputs::Mixed, State::Muted, true, false),
            (Inputs::Mixed, State::Live, true, true),
            (Inputs::PartialMuted, State::Live, false, false),
            (Inputs::PartialMuted, State::Muted, false, true),
        ] {
            let r = Reading {
                inputs,
                ..reading(state)
            };
            assert_eq!(r.plan(), Some(Plan { mute, toggle_teams }));
        }
    }
    #[test]
    fn disabled_states_do_not_queue_and_active_presses_are_bounded() {
        let (ctl, rx) = Controller::new();
        for state in [
            State::Idle,
            State::Closed,
            State::Unknown,
            State::Muted,
            State::Live,
        ] {
            let unavailable = Reading {
                inputs: Inputs::Unavailable,
                ..reading(state)
            };
            assert_eq!(unavailable.plan(), None);
            ctl.press(sample(unavailable));
        }
        assert!(rx.try_recv().is_err());
        for _ in 0..10 {
            ctl.press(sample(reading(State::Muted)));
        }
        assert_eq!(rx.try_iter().count(), 1);
    }

    #[test]
    fn changes_during_wait_cancel_unmute_before_either_write() {
        let (ctl, rx) = Controller::new();
        let muted = reading(State::Muted);
        for fresh in [
            Reading {
                inputs: Inputs::Live,
                devices: 1,
                ..muted
            },
            Reading {
                devices: 1,
                ..muted
            },
            Reading {
                generation: 2,
                ..muted
            },
            Reading {
                state: State::Live,
                ..muted
            },
        ] {
            ctl.press(sample(muted));
            Gate::default().dispatch(
                &ctl,
                rx.try_recv().unwrap(),
                sample(muted),
                || sample(fresh),
                |_, _| panic!("stale press wrote to HAL"),
                |_| panic!("stale press toggled Teams"),
            );
            assert_eq!(ctl.current().reading, Reading::default());
        }
    }

    #[test]
    fn slow_teams_refresh_cancels_before_local_unmute() {
        let (ctl, _) = Controller::new();
        let now = SystemTime::now();
        for state in [State::Muted, State::Closed] {
            let shown = Sample {
                sampled: now - Duration::from_millis(500),
                reading: reading(state),
            };
            let mut wrote = false;
            Gate::default().dispatch(
                &ctl,
                Press(shown, shown.sampled),
                shown,
                || sample(shown.reading),
                |_, _| {
                    wrote = true;
                    true
                },
                |_| panic!("late AX action"),
            );
            assert_eq!(wrote, state == State::Closed);
        }
    }

    #[test]
    fn only_a_confirmed_input_unmute_can_unmute_teams() {
        let (ctl, rx) = Controller::new();
        let muted = reading(State::Muted);
        for confirmed in [false, true] {
            let mut gate = Gate::default();
            ctl.press(sample(muted));
            gate.dispatch(
                &ctl,
                rx.try_recv().unwrap(),
                sample(muted),
                || sample(muted),
                |inputs, mute| {
                    assert_eq!(inputs, Inputs::Muted);
                    assert!(!mute);
                    confirmed
                },
                |state| {
                    assert!(confirmed);
                    assert_eq!(state, State::Muted);
                    true
                },
            );
            assert_eq!(gate.pending.is_some(), confirmed);
        }
    }
    #[test]
    fn confirm_once_reject_stale_wrong_target_and_changed_state() {
        let muted = reading(State::Muted);
        let live = reading(State::Live);
        let mut gate = Gate::default();
        let accepted = |gate: &Gate, shown, actual| {
            let press = Press(sample(shown), SystemTime::now());
            gate.authorize(press, sample(actual), SystemTime::now())
                .is_some()
        };
        assert!(!accepted(&gate, muted, live));
        assert!(!accepted(
            &gate,
            muted,
            Reading {
                generation: 2,
                ..muted
            }
        ));
        assert!(accepted(&gate, muted, muted));
        let now = Instant::now();
        gate.pending = Some((muted, now + Duration::from_secs(3)));
        assert_eq!(gate.update(muted, now).state, State::Unknown);
        assert!(!accepted(&gate, muted, muted));
        assert_eq!(gate.update(live, now), live);
        assert!(accepted(&gate, live, live));
        gate.pending = Some((live, now));
        assert_eq!(gate.update(live, now).state, State::Unknown);
        assert!(gate.pending.is_none());
    }

    #[test]
    fn local_mute_survives_pending_confirmation_process_and_meeting_changes() {
        let (ctl, rx) = Controller::new();
        for (shown, actual, generation, pending) in [
            (State::Unknown, State::Muted, 1, true),
            (State::Live, State::Live, 1, true),
            (State::Closed, State::Unknown, 1, false),
            (State::Live, State::Live, 2, false),
        ] {
            let live = Reading {
                inputs: Inputs::Live,
                ..reading(shown)
            };
            let current = Reading {
                state: actual,
                generation,
                ..live
            };
            let mut gate = Gate::default();
            if pending {
                gate.pending = Some((
                    reading(State::Muted),
                    Instant::now() + Duration::from_secs(3),
                ));
            }
            ctl.press(sample(live));
            let mut writes = 0;
            gate.dispatch(
                &ctl,
                rx.try_recv().unwrap(),
                sample(current),
                || panic!("local mute waited for another Teams scan"),
                |inputs, mute| {
                    assert_eq!(inputs, Inputs::Live);
                    assert!(mute);
                    writes += 1;
                    true
                },
                |_| panic!("uncertain Teams action"),
            );
            assert_eq!(writes, 1);
            assert_eq!(gate.pending.is_some(), pending);
        }
    }

    #[test]
    fn stale_or_changed_microphone_cannot_dispatch_in_either_direction() {
        let (ctl, rx) = Controller::new();
        let gate = Gate::default();
        let now = SystemTime::now();
        for inputs in [
            Inputs::Live,
            Inputs::Mixed,
            Inputs::Muted,
            Inputs::PartialMuted,
        ] {
            let actual = Sample {
                reading: Reading {
                    inputs,
                    ..reading(State::Muted)
                },
                sampled: now,
            };
            let stale = Sample {
                sampled: now - Duration::from_secs(3),
                ..actual
            };
            ctl.press(stale);
            assert!(rx.try_recv().is_err());
            let press = Press(actual, now);
            assert_eq!(gate.authorize(press, stale, now), None);
            assert_eq!(gate.authorize(Press(stale, now), actual, now), None);
            assert_eq!(
                gate.authorize(press, actual, now + Duration::from_secs(1)),
                None
            );
            assert_eq!(
                gate.authorize(press, actual, now - Duration::from_millis(1)),
                None
            );
            let mut changed = actual;
            changed.reading.devices += 1;
            assert_eq!(gate.authorize(press, changed, now), None);
            changed = actual;
            changed.reading.inputs = Inputs::Unavailable;
            assert_eq!(gate.authorize(press, changed, now), None);
        }
    }

    #[test]
    fn stalled_microphone_expires_even_when_display_refreshes() {
        let (controller, _) = Controller::new();
        let muted = sample(reading(State::Muted));
        *controller.latest.lock().unwrap() = Sample {
            sampled: muted.sampled - Duration::from_secs(3),
            ..muted
        };
        assert_eq!(controller.current().reading.inputs, Inputs::Unavailable);
        *controller.latest.lock().unwrap() = muted;
        assert_eq!(controller.current().reading.inputs, Inputs::Muted);
        let limit = muted.sampled + Duration::from_secs(2);
        let mut displayed = muted;
        Controller::expire(&mut displayed, limit);
        assert_eq!(displayed.reading, muted.reading);
        for at in [
            limit + Duration::from_nanos(1),
            muted.sampled - Duration::from_secs(1),
        ] {
            displayed = muted;
            Controller::expire(&mut displayed, at);
            assert_eq!(displayed.reading.inputs, Inputs::Unavailable);
            Controller::expire(&mut displayed, muted.sampled);
            assert_eq!(displayed.reading, Reading::default());
        }
    }
}
