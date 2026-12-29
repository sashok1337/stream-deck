use crate::{
    claude, codex,
    device::{self, Frame, Latest},
    forecast,
    model::{Limits, Metrics},
    render::{self, Fonts},
    teams,
};
use anyhow::{Context, Result, ensure};
use chrono::{Local, Timelike};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};
use sysinfo::System;

fn dashboard(
    fonts: Fonts,
    latest: Latest,
    limits: Arc<Mutex<Limits>>,
    stop: &AtomicBool,
    controller: &teams::Controller,
) {
    let mut system = System::new();
    let mut metrics = Metrics::default();
    let mut last = None;
    let mut minute = None;
    let mut codex = render::CodexKey::default();
    while !stop.load(Ordering::Relaxed) {
        let now = Local::now();
        let wall = SystemTime::now();
        // Skip deltas that span a sleep or the initial CPU baseline.
        system.refresh_cpu_usage();
        system.refresh_memory();
        let interval = last.and_then(|prev| wall.duration_since(prev).ok());
        if interval.is_none_or(|d| d > Duration::from_secs(2)) {
            metrics = Metrics::default();
        } else if interval.is_some_and(|d| d >= sysinfo::MINIMUM_CPU_UPDATE_INTERVAL) {
            let percent = system.global_cpu_usage();
            if percent.is_finite() && !system.cpus().is_empty() {
                metrics.cpu.push(percent);
            }
        }
        last = Some(wall);
        metrics.memory(system.used_memory(), system.total_memory());
        let local = now.naive_local();
        let marker = (local.date(), local.hour(), local.minute());
        let clock = if minute == Some(marker) {
            latest.lock().unwrap().clock.clone()
        } else {
            minute = Some(marker);
            render::clock(&fonts, local)
        };
        let snapshot = *limits.lock().unwrap();
        let mut keys = render::keys(&fonts, &metrics, snapshot, now.timestamp(), &mut codex);
        let teams = *controller.reading.lock().unwrap();
        keys[4] = render::microphone(&fonts, teams.state, teams.inputs);
        *latest.lock().unwrap() = Arc::new(Frame { keys, clock, teams });
        // Align samples and clock updates with local second boundaries.
        let nanos = Local::now().timestamp_subsec_nanos();
        thread::park_timeout(
            Duration::from_secs(1).saturating_sub(Duration::from_nanos(nanos.into())),
        );
    }
}

pub fn run() -> Result<()> {
    let brightness = std::env::var("NEO_BRIGHTNESS")
        .unwrap_or_else(|_| "45".into())
        .parse::<u8>()
        .context("NEO_BRIGHTNESS must be 0–100")?;
    ensure!(brightness <= 100, "NEO_BRIGHTNESS must be 0–100");
    let fonts = Fonts::load()?;
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))?;
    let cfg = forecast::Config::load()?;
    let initial = Limits {
        forecast: if cfg.enabled {
            forecast::Reading::Missing
        } else {
            forecast::Reading::Disabled
        },
        ..Limits::default()
    };
    let limits = Arc::new(Mutex::new(initial));
    let refresh_requested = AtomicBool::new(false);
    let (controller, rx) = teams::Controller::new();
    let now = Local::now();
    let latest = Arc::new(Mutex::new(Arc::new(Frame {
        keys: render::keys(
            &fonts,
            &Metrics::default(),
            initial,
            now.timestamp(),
            &mut render::CodexKey::default(),
        ),
        clock: render::clock(&fonts, now.naive_local()),
        teams: teams::Reading::default(),
    })));
    eprintln!("Neo main running. Press Ctrl-C to stop.");
    thread::scope(|s| {
        let worker =
            s.spawn(|| dashboard(fonts, latest.clone(), limits.clone(), &stop, &controller));
        let cache = s.spawn(|| claude::monitor(&stop, &limits));
        s.spawn(|| teams::run(&controller, rx, &stop));
        s.spawn(|| codex::run(stop.clone(), limits.clone(), &refresh_requested));
        let forecast = cfg
            .enabled
            .then(|| s.spawn(|| forecast::run(cfg, &stop, &limits, &refresh_requested)));
        device::run(latest.clone(), &stop, brightness, &controller);
        worker.thread().unpark();
        cache.thread().unpark();
        if let Some(worker) = forecast {
            worker.thread().unpark();
        }
    });
    Ok(())
}
