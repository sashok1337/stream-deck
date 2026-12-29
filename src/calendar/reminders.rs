use super::Config;
use crate::{cache, render::IDLE_LED};
use std::{
    io::{Read, Write},
    path::PathBuf,
};
use tempfile::NamedTempFile;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Led {
    #[default]
    Default,
    Yellow,
    OrangePulse,
    GreenPulse,
    Green,
}

impl Led {
    pub(super) fn at(seconds: i64, cfg: &Config) -> Self {
        if !cfg.led || seconds > cfg.upcoming || seconds <= -120 {
            Self::Default
        } else if seconds <= 0 {
            Self::Green
        } else if seconds < 60 {
            Self::GreenPulse
        } else if seconds < cfg.imminent {
            Self::OrangePulse
        } else {
            Self::Yellow
        }
    }

    pub fn color(self, elapsed: f32) -> [u8; 3] {
        let color = match self {
            Self::Default => IDLE_LED,
            Self::Yellow => [243, 201, 105],
            Self::OrangePulse => [255, 138, 66],
            Self::GreenPulse | Self::Green => [52, 199, 89],
        };
        if matches!(self, Self::GreenPulse | Self::OrangePulse) {
            let gain = 0.8 + 0.2 * (elapsed * std::f32::consts::TAU / 4.).cos();
            color.map(|x| (x as f32 * gain).round() as u8)
        } else {
            color
        }
    }
}

// One chronological watermark for the single visible InfoBar. No event IDs,
// titles or links are persisted. A missed threshold expires after five seconds.
#[derive(Default, Clone)]
pub(super) struct History {
    dirty: bool,
    dir: Option<PathBuf>,
    last: i64,
    active: Option<(i64, i64)>,
}

impl History {
    pub fn load() -> Self {
        cache::directory()
            .and_then(Self::in_dir)
            .unwrap_or_else(|_| {
                eprintln!("Calendar reminder cache unavailable. Using memory only.");
                Self::default()
            })
    }

    pub(super) fn in_dir(dir: PathBuf) -> anyhow::Result<Self> {
        cache::create_dir(&dir)?;
        let last = if let Some(mut file) = cache::open_optional(&dir.join("calendar-reminder"))? {
            anyhow::ensure!(
                file.metadata()?.len() == 8,
                "invalid calendar reminder cache"
            );
            let mut bytes = [0; 8];
            file.read_exact(&mut bytes)?;
            i64::from_be_bytes(bytes)
        } else {
            0
        };
        Ok(Self {
            dirty: false,
            dir: Some(dir),
            last,
            active: None,
        })
    }

    pub fn pending(&mut self) -> Option<Self> {
        std::mem::take(&mut self.dirty).then(|| self.clone())
    }

    pub fn save(&self) -> std::io::Result<()> {
        if let Some(dir) = &self.dir {
            cache::open_dir(dir)?;
            let mut tmp = NamedTempFile::new_in(dir)?;
            tmp.write_all(&self.last.to_be_bytes())?;
            tmp.persist(dir.join("calendar-reminder"))?;
        }
        Ok(())
    }

    pub fn tick(&mut self, start: Option<i64>, now: i64, cfg: &Config) -> Option<(i64, i64)> {
        // A corrupt watermark or a corrected clock must not silence future reminders.
        if self.last > now {
            self.last = 0;
            self.active = None;
        }
        self.active = self
            .active
            .filter(|&(s, end)| start == Some(s) && now < end && now < s);
        if cfg.infobar
            && let Some(s) = start
            && now < s
        {
            for threshold in &cfg.reminders {
                let due = s - threshold;
                if due > self.last && (0..5).contains(&(now - due)) {
                    self.last = due;
                    self.active = Some((s, now + cfg.duration));
                    self.dirty = true;
                    break;
                }
            }
        }
        self.active
    }
}
