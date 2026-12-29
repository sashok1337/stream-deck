use crate::{
    audio::{self, State as Inputs},
    teams_native as native,
};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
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

impl Reading {
    fn sample(enabled: bool) -> Self {
        Self {
            state: native::state(enabled),
            generation: native::generation(),
            inputs: audio::state(),
            devices: audio::generation(),
        }
    }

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

#[derive(Clone, Copy)]
pub struct Press(Reading, SystemTime);

pub struct Controller {
    pub reading: Mutex<Reading>,
    tx: SyncSender<Press>,
}

impl Controller {
    pub fn new() -> (Self, Receiver<Press>) {
        let (tx, rx) = mpsc::sync_channel(1);
        (
            Self {
                reading: Mutex::default(),
                tx,
            },
            rx,
        )
    }
    pub fn press(&self, shown: Reading) {
        if shown.plan().is_some() {
            let _ = self.tx.try_send(Press(shown, SystemTime::now()));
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
    fn accept(&self, Press(shown, when): Press, actual: Reading) -> bool {
        self.pending.is_none()
            && actual.plan().is_some()
            && shown == actual
            && when.elapsed().is_ok_and(|d| d < Duration::from_secs(1))
    }

    fn dispatch(
        &mut self,
        controller: &Controller,
        press: Press,
        actual: Reading,
        refresh: impl FnOnce() -> Reading,
        set_inputs: impl FnOnce(Inputs, bool) -> bool,
        toggle: impl FnOnce(State) -> bool,
    ) {
        let Some(plan) = actual.plan() else { return };
        if !self.accept(press, actual) {
            return;
        }
        // The worker may have waited for a press after sampling. Recheck
        // both generations, the states and the age after the AX scan.
        if !plan.mute {
            let fresh = refresh();
            if !self.accept(press, fresh) {
                *controller.reading.lock().unwrap() = fresh;
                eprintln!("Microphone or meeting changed, or press expired. Unmute cancelled.");
                return;
            }
        }
        *controller.reading.lock().unwrap() = Reading::default();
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

pub fn run(controller: &Controller, rx: Receiver<Press>, stop: &AtomicBool) {
    let enabled = enabled();
    let mut gate = Gate::default();
    while !stop.load(Ordering::Relaxed) {
        let actual = Reading::sample(enabled);
        *controller.reading.lock().unwrap() = gate.update(actual, Instant::now());
        let delay = if gate.pending.is_some() { 100 } else { 400 };
        if let Ok(press) = rx.recv_timeout(Duration::from_millis(delay))
            && !stop.load(Ordering::Relaxed)
        {
            gate.dispatch(
                controller,
                press,
                actual,
                || Reading::sample(enabled),
                |inputs, mute| !stop.load(Ordering::Relaxed) && audio::set(inputs, mute),
                |state| {
                    enabled
                        && native::toggle(state, || {
                            !stop.load(Ordering::Relaxed)
                                && (state == State::Live || audio::still_live())
                        })
                },
            );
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
            ctl.press(unavailable);
        }
        assert!(rx.try_recv().is_err());
        for _ in 0..10 {
            ctl.press(reading(State::Muted));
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
            ctl.press(muted);
            Gate::default().dispatch(
                &ctl,
                rx.try_recv().unwrap(),
                muted,
                || fresh,
                |_, _| panic!("stale press wrote to HAL"),
                |_| panic!("stale press toggled Teams"),
            );
            assert_eq!(*ctl.reading.lock().unwrap(), fresh);
        }
    }

    #[test]
    fn only_a_confirmed_input_unmute_can_unmute_teams() {
        let (ctl, rx) = Controller::new();
        let muted = reading(State::Muted);
        for confirmed in [false, true] {
            let mut gate = Gate::default();
            ctl.press(muted);
            gate.dispatch(
                &ctl,
                rx.try_recv().unwrap(),
                muted,
                || muted,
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
        let press = || Press(muted, SystemTime::now());
        let mut gate = Gate::default();
        assert!(!gate.accept(press(), live));
        assert!(!gate.accept(
            press(),
            Reading {
                generation: 2,
                ..muted
            }
        ));
        assert!(!gate.accept(
            Press(muted, SystemTime::now() - Duration::from_secs(2)),
            muted
        ));
        assert!(gate.accept(press(), muted));
        let now = Instant::now();
        gate.pending = Some((muted, now + Duration::from_secs(3)));
        assert_eq!(gate.update(muted, now).state, State::Unknown);
        assert!(!gate.accept(press(), muted));
        assert_eq!(gate.update(live, now), live);
        assert!(gate.accept(Press(live, SystemTime::now()), live));
        gate.pending = Some((live, now));
        assert_eq!(gate.update(live, now).state, State::Unknown);
        assert!(gate.pending.is_none());
    }
}
