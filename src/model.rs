use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub const SAMPLES: usize = 60;
const STALE_AFTER: i64 = 15 * 60;

#[derive(Clone, Copy)]
pub enum Period {
    Session,
    Week,
}

impl Period {
    pub fn accepts(self, window: &Window) -> bool {
        // Allow one minute for provider rounding and clock skew. Compare to
        // the observation, so a bad cached reset cannot age into validity.
        const TOLERANCE: i64 = 60;
        let duration = match self {
            Self::Session => 5 * 3600,
            Self::Week => 7 * 86400,
        };
        match window.reset {
            Some(reset) => {
                reset <= window.observed_ms / 1000 + duration + TOLERANCE
                    && Window::new(window.used, reset, window.observed_ms).is_some()
            }
            None => matches!(self, Self::Session) && window.used == 0. && window.observed_ms > 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct Window {
    pub used: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset: Option<i64>,
    pub observed_ms: i64,
}

impl Window {
    pub fn new(used: f64, reset: i64, observed_ms: i64) -> Option<Self> {
        ((0.0..=100.0).contains(&used)
            && observed_ms > 0
            && reset > observed_ms / 1000
            && reset <= 253402300799)
            .then_some(Self {
                used,
                reset: Some(reset),
                observed_ms,
            })
    }
    // Claude sometimes explicitly shows zero use before a session has begun.
    // No reset exists yet. Discard this observation after two polling periods.
    pub fn inactive_session(observed_ms: i64) -> Self {
        Self {
            used: 0.,
            reset: None,
            observed_ms,
        }
    }
    pub fn observed_by(self, now: i64) -> bool {
        self.observed_ms > 0 && self.observed_ms / 1000 <= now + 5
    }
    pub fn current(self, now: i64) -> bool {
        self.observed_by(now)
            && self.reset.map_or_else(
                || self.used == 0. && now - self.observed_ms / 1000 < 2 * STALE_AFTER,
                |reset| reset > now,
            )
    }
    pub fn stale(self, now: i64) -> bool {
        now - self.observed_ms / 1000 >= STALE_AFTER
    }
}

pub fn countdown(seconds: i64) -> String {
    match seconds {
        ..=0 => "--".into(),
        1..60 => "<1m".into(),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h {}m", seconds / 3600, seconds / 60 % 60),
        _ => format!("{}d {}h", seconds / 86400, seconds / 3600 % 24),
    }
}

#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Claude {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_hour: Option<Window>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seven_day: Option<Window>,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct Limits {
    pub claude: Claude,
    pub codex: Option<Window>,
    pub forecast: crate::forecast::Reading,
}

#[derive(Default)]
pub struct History(VecDeque<f32>);
impl History {
    pub fn push(&mut self, value: f32) {
        if self.0.len() == SAMPLES {
            self.0.pop_front();
        }
        self.0.push_back(value.clamp(0., 100.));
    }
    pub fn samples(&self) -> &VecDeque<f32> {
        &self.0
    }
}

#[derive(Default)]
pub struct Metrics {
    pub cpu: History,
    pub ram: History,
    pub used: Option<u64>,
}
impl Metrics {
    pub fn memory(&mut self, used: u64, total: u64) {
        self.used = (total > 0 && used <= total).then_some(used);
        if self.used.is_some() {
            self.ram.push((100.0 * used as f64 / total as f64) as f32);
        }
    }

    pub fn ram_text(&self) -> (String, String) {
        match (self.used, self.ram.samples().back()) {
            (Some(bytes), Some(percent)) => (
                format!("RAM {percent:.0}%"),
                format!("{:.1} GB", bytes as f64 / 1e9),
            ),
            _ => ("RAM".into(), "--".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn countdown_units_and_rollovers() {
        for (seconds, expected) in [
            (-1, "--"),
            (0, "--"),
            (1, "<1m"),
            (59, "<1m"),
            (60, "1m"),
            (3599, "59m"),
            (3600, "1h 0m"),
            (12780, "3h 33m"),
            (57780, "16h 3m"),
            (86399, "23h 59m"),
            (86400, "1d 0h"),
            (453600, "5d 6h"),
        ] {
            assert_eq!(countdown(seconds), expected);
        }
    }
    #[test]
    fn memory_uses_measured_total_and_decimal_gb() {
        let mut metrics = Metrics::default();
        for (used, total, heading, value) in [
            (20_200_000_000, 36_000_000_000, "RAM 56%", "20.2 GB"),
            (20_200_000_000, 40_400_000_000, "RAM 50%", "20.2 GB"),
            (510_000_000_000, 510_000_000_000, "RAM 100%", "510.0 GB"),
            (0, 1, "RAM 0%", "0.0 GB"),
            (0, 0, "RAM", "--"),
            (5, 4, "RAM", "--"),
        ] {
            metrics.memory(used, total);
            assert_eq!(metrics.ram_text(), (heading.into(), value.into()));
        }
    }
}
