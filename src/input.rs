use std::{
    path::Path,
    process::{Command, Stdio},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum App {
    Monitor,
    Terminal,
    Codex,
}

impl App {
    fn info(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Monitor => (
                "com.apple.ActivityMonitor",
                "Activity Monitor",
                "/System/Applications/Utilities/Activity Monitor.app",
            ),
            Self::Terminal => ("com.googlecode.iterm2", "iTerm", "/Applications/iTerm.app"),
            Self::Codex => ("com.openai.codex", "Codex", "/Applications/Codex.app"),
        }
    }

    pub fn open(self) {
        let (bundle, name, _) = self.info();
        for args in [["-b", bundle], ["-a", name]] {
            let status = Command::new("/usr/bin/open")
                .args(args)
                .stderr(Stdio::null())
                .status();
            if status.is_ok_and(|s| s.success()) {
                return;
            }
        }
        eprintln!("Could not open {name}. Check installation.");
    }

    pub fn diagnose(self) {
        let (id, name, path) = self.info();
        let mut paths = vec![path];
        if self == App::Codex {
            paths.push("/Applications/ChatGPT.app");
        }
        let found = paths.into_iter().find(|p| {
            let plist = Path::new(p).join("Contents/Info.plist");
            plist.exists()
                && Command::new("/usr/bin/plutil")
                    .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
                    .arg(plist)
                    .output()
                    .is_ok_and(|o| {
                        o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == id
                    })
        });
        println!(
            "{name}: {}",
            found.unwrap_or("not found in standard locations")
        );
    }
}

#[derive(Default)]
pub struct Buttons([bool; 5]);

impl Buttons {
    /// Dispatch app launches and report the independent Teams key's rising edge.
    pub fn update(&mut self, report: &[bool], mut launch: impl FnMut(App)) -> bool {
        let apps = [App::Monitor, App::Monitor, App::Terminal, App::Codex];
        for ((last, down), app) in self.0.iter_mut().zip(report).zip(apps) {
            if *down && !*last {
                launch(app);
            }
            *last = *down;
        }
        let down = report.get(4).copied().unwrap_or(false);
        let pressed = down && !self.0[4];
        self.0[4] = down;
        pressed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn teams_edge_ignores_hold_and_touch() {
        let mut keys = Buttons::default();
        let mut report = [false; 10];
        report[4] = true;
        assert!(keys.update(&report, |_| panic!()));
        report[8] = true;
        assert!(!keys.update(&report, |_| panic!()));
        report[4] = false;
        assert!(!keys.update(&report, |_| panic!()));
    }
    #[test]
    fn only_rising_edges_on_top_row() {
        let mut buttons = Buttons::default();
        let mut launches = vec![];
        for i in 0..10 {
            let mut keys = [false; 10];
            keys[i] = true;
            for report in [keys, keys, [false; 10]] {
                buttons.update(&report, |app| launches.push(app));
            }
        }
        buttons.update(&[false, false, true, true], |app| launches.push(app));
        assert_eq!(
            launches,
            [
                App::Monitor,
                App::Monitor,
                App::Terminal,
                App::Codex,
                App::Terminal,
                App::Codex
            ]
        );
    }
}
