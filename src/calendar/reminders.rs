use super::Config;
use crate::render::ORANGE;
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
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
            Self::Default => ORANGE,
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
    path: Option<PathBuf>,
    last: i64,
    active: Option<(i64, i64)>,
}

impl History {
    pub fn load() -> Self {
        let dir = std::env::var_os("NEO_CACHE_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Caches/neo"))
            });
        let Some(dir) = dir.filter(|p| p.is_absolute()) else {
            return Self::default();
        };
        Self::in_dir(dir).unwrap_or_else(|_| {
            eprintln!("Calendar reminder cache unavailable. Using memory only.");
            Self::default()
        })
    }

    pub(super) fn in_dir(dir: PathBuf) -> std::io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let m = dir.symlink_metadata()?;
        // SAFETY: geteuid has no preconditions.
        if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let path = dir.join("calendar-reminder");
        let mut bytes = [0; 8];
        let last = match fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(mut file) if file.metadata()?.is_file() => {
                file.read_exact(&mut bytes)?;
                i64::from_be_bytes(bytes)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            _ => return Err(std::io::ErrorKind::InvalidData.into()),
        };
        Ok(Self {
            dirty: false,
            path: Some(path),
            last,
            active: None,
        })
    }

    pub fn pending(&mut self) -> Option<Self> {
        std::mem::take(&mut self.dirty).then(|| self.clone())
    }

    pub fn save(&self) -> std::io::Result<()> {
        if let Some(path) = &self.path {
            let mut tmp = NamedTempFile::new_in(path.parent().unwrap())?;
            tmp.write_all(&self.last.to_be_bytes())?;
            tmp.persist(path)?;
        }
        Ok(())
    }

    pub fn tick(&mut self, start: Option<i64>, now: i64, cfg: &Config) -> Option<(i64, i64)> {
        self.active = self
            .active
            .filter(|&(s, end)| start == Some(s) && now < end && now < s && now >= self.last);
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
