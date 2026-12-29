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
    set_inputs: bool,
    toggle_teams: bool,
}

impl Reading {
    // When controls disagree the first press always mutes. Never infer
    // permission to unmute a live meeting from a partially muted setup.
    fn plan(self) -> Option<Plan> {
        let mute = matches!(self.inputs, Inputs::Live | Inputs::Mixed) || self.state == State::Live;
        let set_inputs = match self.inputs {
            Inputs::Unavailable => false,
            Inputs::Live | Inputs::Mixed => mute,
            Inputs::Muted | Inputs::PartialMuted => !mute,
        };
        let toggle_teams = matches!(
            (mute, self.state),
            (true, State::Live) | (false, State::Muted)
        );
        (set_inputs || toggle_teams).then_some(Plan {
            mute,
            set_inputs,
            toggle_teams,
        })
    }
}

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
}

pub fn run(controller: &Controller, rx: Receiver<Press>, stop: &AtomicBool) {
    let enabled = enabled();
    let mut gate = Gate::default();
    while !stop.load(Ordering::Relaxed) {
        let state = native::state(enabled);
        let actual = Reading {
            state,
            generation: native::generation(),
            inputs: audio::state(),
            devices: audio::generation(),
        };
        *controller.reading.lock().unwrap() = gate.update(actual, Instant::now());
        let delay = if gate.pending.is_some() { 100 } else { 400 };
        if let Ok(press) = rx.recv_timeout(Duration::from_millis(delay))
            && !stop.load(Ordering::Relaxed)
            && gate.accept(press, actual)
            && let Some(plan) = actual.plan()
        {
            // Only a physical press triggers writes. Outside changes are
            // reflected on the display without propagating an unmute.
            if !plan.mute
                && (native::state(enabled) != state || native::generation() != actual.generation)
            {
                eprintln!("Meeting state changed. Unmute cancelled.");
                continue;
            }
            *controller.reading.lock().unwrap() = Reading::default();
            if plan.set_inputs && !audio::set(actual.inputs, plan.mute) {
                eprintln!("Could not confirm all microphone controls. Check --doctor.");
                if !plan.mute {
                    continue;
                }
            }
            if enabled && plan.toggle_teams {
                if native::toggle(state) {
                    gate.pending = Some((actual, Instant::now() + Duration::from_secs(3)));
                } else {
                    eprintln!("Teams control unavailable or changed. No retry.");
                }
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
                        set_inputs: true,
                        toggle_teams: false
                    })
                );
            }
        }
    }
    #[test]
    fn sync_teams_without_flipping_a_control_already_at_target() {
        for (inputs, state, mute, set_inputs, toggle_teams) in [
            (Inputs::Live, State::Live, true, true, true),
            (Inputs::Muted, State::Muted, false, true, true),
            (Inputs::Live, State::Muted, true, true, false),
            (Inputs::Muted, State::Live, true, false, true),
            (Inputs::Mixed, State::Muted, true, true, false),
        ] {
            let r = Reading {
                inputs,
                ..reading(state)
            };
            assert_eq!(
                r.plan(),
                Some(Plan {
                    mute,
                    set_inputs,
                    toggle_teams
                })
            );
        }
    }
    #[test]
    fn disabled_states_do_not_queue_and_active_presses_are_bounded() {
        let (ctl, rx) = Controller::new();
        for state in [State::Idle, State::Closed, State::Unknown] {
            ctl.press(reading(state));
        }
        assert!(rx.try_recv().is_err());
        for _ in 0..10 {
            ctl.press(reading(State::Muted));
        }
        assert_eq!(rx.try_iter().count(), 1);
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
