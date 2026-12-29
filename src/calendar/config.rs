use anyhow::{Result, bail, ensure};

#[derive(Clone)]
pub struct Config {
    pub enabled: bool,
    pub days: i64,
    pub interval: i64,
    pub all_day: bool,
    pub declined: bool,
    pub free: bool,
    pub require_link: bool,
    pub titles: bool,
    pub browser: String,
    pub native_teams: bool,
    pub native_zoom: bool,
    pub ids: Vec<String>,
    pub priority: Vec<String>,
    pub led: bool,
    pub infobar: bool,
    pub duration: i64,
    pub reminders: Vec<i64>,
    pub upcoming: i64,
    pub imminent: i64,
}

impl Config {
    pub fn visible_seconds(&self) -> i64 {
        self.days * 86_400
    }

    /// Polls count from completion. Include both fetches and the time between
    /// them so even a full-day reminder on a one-day display is available.
    pub fn fetch_seconds(&self) -> i64 {
        self.visible_seconds() + self.interval + 2 * super::worker::FETCH_GRACE + 1
    }

    pub fn load() -> Result<Self> {
        Self::parse(|name| std::env::var_os(name).map(|s| s.to_string_lossy().into_owned()))
    }

    pub(super) fn parse(read: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let get = |key: &str| read(&format!("NEO_CALENDAR_{key}"));
        let flag = |key: &str, default| -> Result<bool> {
            match get(key).as_deref() {
                Some("true" | "1") => Ok(true),
                Some("false" | "0") => Ok(false),
                None => Ok(default),
                _ => bail!("NEO_CALENDAR_{key} must be true, false, 1 or 0"),
            }
        };
        let number = |key: &str, default, min, max| -> Result<i64> {
            let Some(s) = get(key) else {
                return Ok(default);
            };
            match s.parse() {
                Ok(n) if (min..=max).contains(&n) => Ok(n),
                _ => bail!("NEO_CALENDAR_{key} must be an integer from {min} to {max}"),
            }
        };
        let list = |key: &str, default: &str| -> Vec<String> {
            get(key)
                .as_deref()
                .unwrap_or(default)
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        };
        let enabled = flag("ENABLED", true)?;
        let notify = flag("REMINDERS_ENABLED", true)?;
        let upcoming = number("UPCOMING_THRESHOLD_MINUTES", 15, 1, 60)? * 60;
        let imminent = number("IMMINENT_THRESHOLD_MINUTES", 5, 1, 60)? * 60;
        ensure!(
            imminent <= upcoming,
            "Calendar imminent threshold exceeds upcoming threshold"
        );
        let mut reminders = vec![];
        for value in list("REMINDER_MINUTES", "5,1") {
            match value.parse::<i64>() {
                Ok(n @ 1..=1440) => reminders.push(n * 60),
                _ => bail!(
                    "NEO_CALENDAR_REMINDER_MINUTES needs comma-separated minutes from 1 to 1440"
                ),
            }
        }
        reminders.sort_unstable();
        reminders.dedup();
        let browser = get("PREFERRED_BROWSER").unwrap_or_else(|| "default".into());
        ensure!(
            browser == "default"
                || (browser.contains('.')
                    && browser
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.'))),
            "NEO_CALENDAR_PREFERRED_BROWSER must be default or a browser bundle ID"
        );
        Ok(Self {
            enabled,
            days: number("LOOKAHEAD_DAYS", 7, 1, 365)?,
            interval: number("REFRESH_INTERVAL_SECONDS", 60, 10, 86400)?,
            all_day: flag("INCLUDE_ALL_DAY", false)?,
            declined: flag("INCLUDE_DECLINED", false)?,
            free: flag("INCLUDE_FREE_EVENTS", false)?,
            require_link: flag("REQUIRE_MEETING_LINK", true)?,
            titles: flag("SHOW_MEETING_TITLE", true)?,
            browser,
            native_teams: flag("PREFER_NATIVE_TEAMS", true)?,
            native_zoom: flag("PREFER_NATIVE_ZOOM", true)?,
            ids: list("IDS", ""),
            priority: list("PRIORITY", ""),
            led: notify && flag("LED_ENABLED", true)?,
            infobar: notify && flag("INFOBAR_ENABLED", true)?,
            duration: number("INFOBAR_DURATION_SECONDS", 5, 1, 60)?,
            reminders,
            upcoming,
            imminent,
        })
    }
}
