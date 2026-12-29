use super::MIN_INTERVAL;
use anyhow::{Context, Result, bail, ensure};
use std::env;

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub enabled: bool,
    pub(super) interval: u64,
    pub(super) stale: u64,
    pub(super) timeout: u64,
}

impl Config {
    pub fn load() -> Result<Self> {
        Self::parse(|name| env::var_os(name).map(|s| s.to_string_lossy().into_owned()))
    }

    pub(super) fn parse(read: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let enabled = match read("NEO_FORECAST_ENABLED").as_deref() {
            Some("0" | "false") => false,
            None | Some("1" | "true") => true,
            _ => bail!("NEO_FORECAST_ENABLED must be true, false, 1 or 0"),
        };
        let seconds = |name: &str, default: u64, max: u64| -> Result<u64> {
            let Some(s) = read(name) else {
                return Ok(default);
            };
            let value = s
                .parse::<u64>()
                .with_context(|| format!("{name} must be whole seconds"))?;
            ensure!(
                (1..=max).contains(&value),
                "{name} must be between 1 and {max}"
            );
            Ok(value)
        };
        Ok(Self {
            enabled,
            interval: seconds("NEO_FORECAST_REFRESH_INTERVAL_SECONDS", MIN_INTERVAL, 86400)?
                .max(MIN_INTERVAL),
            stale: seconds("NEO_FORECAST_STALE_AFTER_SECONDS", 600, 600)?,
            timeout: seconds("NEO_FORECAST_REQUEST_TIMEOUT_SECONDS", 10, 120)?,
        })
    }
}
