use crate::{
    calendar::{Led, Monitor, Target},
    input::{Buttons, Launcher, MeetingButton},
    render::{Keys, ORANGE},
    teams::{Controller, MicTransition, Sample},
    teams_native,
};
use anyhow::{Context, Result};
use elgato_streamdeck::{
    StreamDeck, StreamDeckInput, images::convert_image_with_format, info::Kind, list_devices,
    new_hidapi,
};
use image::RgbImage;
use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant, SystemTime},
};

fn encode(pixels: &RgbImage, lcd: bool) -> image::ImageResult<Vec<u8>> {
    let format = if lcd {
        Kind::Neo.lcd_image_format().expect("Neo InfoBar")
    } else {
        Kind::Neo.key_image_format()
    };
    convert_image_with_format(format, pixels.clone().into())
}

pub fn proof(pixels: &RgbImage, lcd: bool) -> image::ImageResult<RgbImage> {
    // Undo the wire orientation for upright inspection only.
    Ok(image::load_from_memory(&encode(pixels, lcd)?)?
        .rotate180()
        .into_rgb8())
}

pub struct Frame {
    pub session: u64,
    pub sampled: SystemTime,
    pub keys: Keys,
    pub clock: Arc<RgbImage>,
    pub teams: Sample,
    pub target: Target,
    pub led: Led,
    pub reminder: bool,
}
pub type Latest = Arc<Mutex<Arc<Frame>>>;

fn discover(connect: bool) -> Result<Option<StreamDeck>> {
    let api = new_hidapi()?;
    let Some((kind, serial)) = list_devices(&api)
        .into_iter()
        .find(|(kind, _)| *kind == Kind::Neo)
    else {
        anyhow::bail!("Neo not detected")
    };
    if !connect {
        return Ok(None);
    }
    Ok(Some(StreamDeck::connect(&api, kind, &serial).context(
        "Neo unavailable. Quit Elgato Stream Deck and OpenDeck if busy",
    )?))
}

pub fn diagnose() {
    match discover(false) {
        Ok(_) => println!("Neo: detected (USB not opened)"),
        Err(e) => println!("Neo: {e}"),
    }
}

fn paint(deck: &StreamDeck, frame: &Frame, old: Option<&Frame>, brightness: u8) -> Result<()> {
    if old.is_none() {
        deck.set_brightness(brightness)?;
        let [r, g, b] = ORANGE;
        deck.set_touchpoint_color(0, r, g, b)?;
    }
    let mut dirty = false;
    for (i, key) in frame.keys.iter().enumerate() {
        if old.is_none_or(|o| o.keys[i] != *key) {
            deck.write_image(i as u8, &encode(key, false)?)?;
            dirty = true;
        }
    }
    if dirty {
        deck.flush()?;
    }
    if old.is_none_or(|o| o.clock != frame.clock) {
        deck.write_lcd_fill(&encode(&frame.clock, true)?)?;
    }
    Ok(())
}

struct RightLed {
    last: Option<[u8; 3]>,
    phase: Led,
    since: Instant,
    from: [u8; 3],
    next: Instant,
}

impl RightLed {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            last: None,
            phase: Led::Default,
            since: now,
            from: ORANGE,
            next: now,
        }
    }

    fn update(&mut self, phase: Led, now: Instant) -> Option<[u8; 3]> {
        if self.phase != phase {
            self.since = now;
            self.from = self.last.unwrap_or(ORANGE);
            self.phase = phase;
        } else if now < self.next {
            return None;
        }
        self.next = now + Duration::from_millis(95);
        let t = now.duration_since(self.since).as_secs_f32();
        let to = phase.color(t);
        let color = std::array::from_fn(|i| {
            let a = self.from[i] as f32;
            (a + (to[i] as f32 - a) * (t / 0.55).min(1.)).round() as u8
        });
        (self.last.replace(color) != Some(color)).then_some(color)
    }
}

// These are the only displays that may retain a private or misleading status.
// Try each operation even if the previous one failed, including during unwind.
#[derive(Debug, PartialEq)]
enum Clear {
    Key(u8),
    Flush,
    Led,
    Reminder,
}

struct StatusGuard<F: FnMut(Clear) -> Result<()>> {
    send: F,
    reminder: bool,
}

impl<F: FnMut(Clear) -> Result<()>> StatusGuard<F> {
    fn clear(&mut self) {
        for action in [Clear::Key(4), Clear::Key(5), Clear::Flush, Clear::Led]
            .into_iter()
            .chain(self.reminder.then_some(Clear::Reminder))
        {
            let _ = (self.send)(action);
        }
    }
}

impl<F: FnMut(Clear) -> Result<()>> Drop for StatusGuard<F> {
    fn drop(&mut self) {
        self.clear();
    }
}

fn fresh(sampled: SystemTime, now: SystemTime) -> bool {
    now.duration_since(sampled)
        .is_ok_and(|age| age <= Duration::from_secs(2))
}

// Frame freshness says nothing about the age of reports in the HID queue.
// Consume transitions without firing actions until an idle read on a fresh
// frame. Keep the latches set for any keys still held at that point.
struct Reports<T> {
    buttons: Buttons,
    meeting: MeetingButton<T>,
    draining: bool,
    mic: MicTransition,
    changing_meeting: bool,
}

impl<T: Clone> Reports<T> {
    fn new() -> Self {
        Self {
            buttons: Buttons::default(),
            meeting: MeetingButton::new(),
            draining: true,
            mic: MicTransition::Stable,
            changing_meeting: false,
        }
    }

    fn disconnect(&mut self) {
        self.draining = true;
        self.meeting.cancel();
    }

    // HID reports have no timestamp. A down edge buffered during a paint
    // could refer to either tile. Suppress only new edges on changed actions
    // until an idle read. Keep any target already captured on key-down.
    fn transition(&mut self, mic: MicTransition, meeting: bool) {
        self.mic = self.mic.max(mic);
        self.changing_meeting |= meeting;
    }

    fn timeout(&self) -> Duration {
        let ms = if self.mic != MicTransition::Stable || self.changing_meeting {
            8
        } else if self.meeting.held() || self.draining {
            40
        } else {
            // Reads still return immediately on input. Idle wakes service
            // the main run loop, new frames and the 95 ms LED animation.
            100
        };
        Duration::from_millis(ms)
    }

    fn read(
        &mut self,
        report: StreamDeckInput,
        interrupted: bool,
        target: &T,
        at: Instant,
        launch: impl FnMut(crate::input::App),
    ) -> (bool, Option<(T, bool)>) {
        if matches!(report, StreamDeckInput::NoData) {
            self.mic = MicTransition::Stable;
            self.changing_meeting = false;
        }
        if interrupted || self.draining {
            self.meeting.cancel();
            self.draining = interrupted || !matches!(report, StreamDeckInput::NoData);
            if let StreamDeckInput::ButtonStateChange(keys) = report {
                self.buttons.update(&keys, |_| {});
                self.meeting.suppress(keys.get(5).copied());
            }
            return (false, None);
        }
        let (mic, down) = if let StreamDeckInput::ButtonStateChange(keys) = report {
            (self.buttons.update(&keys, launch), keys.get(5).copied())
        } else {
            (false, None)
        };
        if self.changing_meeting && down == Some(true) && !self.meeting.held() {
            self.meeting.suppress(down);
        }
        (
            mic && self.mic != MicTransition::Blocked,
            self.meeting.update(down, target, at),
        )
    }
}

fn session(
    reports: &mut Reports<Target>,
    latest: &Latest,
    activity: &crate::live::Activity,
    brightness: u8,
    teams: &Controller,
    calendar: &Arc<Monitor>,
    apps: &Launcher,
) -> Result<()> {
    let deck = discover(true)?.expect("connection requested");
    let stop = &activity.stop;
    let session = activity.connect();
    let blank = encode(&RgbImage::new(96, 96), false)?;
    let mut status = StatusGuard {
        reminder: false,
        send: |action| {
            match action {
                Clear::Key(key) => deck.write_image(key, &blank)?,
                Clear::Flush => deck.flush()?,
                Clear::Led => {
                    let [r, g, b] = ORANGE;
                    deck.set_touchpoint_color(1, r, g, b)?;
                }
                Clear::Reminder => deck.write_lcd_fill(&encode(&RgbImage::new(248, 58), true)?)?,
            }
            Ok(())
        },
    };
    let mut previous: Option<Arc<Frame>> = None;
    let mut led = RightLed::new();
    let mut last = SystemTime::now();
    let mut waiting = false;
    while !stop.load(Ordering::Relaxed) {
        teams_native::pump();
        let frame = latest.lock().unwrap().clone();
        let now = SystemTime::now();
        // USB can resume before the dashboard. Blank sensitive pixels once,
        // then drain reports until a fresh frame is available.
        let stale = frame.session != session || !fresh(frame.sampled, now);
        let gap = !fresh(last, now);
        if gap || (stale && !waiting) {
            // On reconnect, the hardware may still show an old reminder.
            status.reminder |= previous.is_none();
            status.clear();
            previous = None;
            led = RightLed::new();
        }
        waiting = stale;
        last = now;
        if !stale {
            if previous.as_ref().is_none_or(|p| !Arc::ptr_eq(&frame, p)) {
                if let Some(old) = &previous {
                    reports.transition(
                        MicTransition::between(old.teams.reading, frame.teams.reading),
                        !frame.target.same_action(&old.target),
                    );
                }
                status.reminder |= frame.reminder;
                paint(&deck, &frame, previous.as_deref(), brightness)?;
                status.reminder = frame.reminder;
                if previous.is_none() {
                    eprintln!("Neo: main displayed at {brightness}% brightness");
                }
                previous = Some(frame.clone());
            }
            if let Some([r, g, b]) = led.update(frame.led, Instant::now()) {
                deck.set_touchpoint_color(1, r, g, b)?;
            }
        }
        let report = deck.read_input(Some(reports.timeout()))?;
        // Sleep can also span a blocking HID read. Never bind a queued
        // press or an unfinished hold to an outdated invitation.
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let (mic, meeting) = reports.read(
            report,
            gap || stale || !fresh(frame.sampled, SystemTime::now()),
            &frame.target,
            Instant::now(),
            |app| apps.request(app),
        );
        if mic && let Some(shown) = reports.mic.filter(frame.teams) {
            teams.press(shown);
        }
        if let Some((target, long)) = meeting {
            calendar.launch(target, long, stop);
        }
    }
    Ok(())
}

pub fn run(
    latest: Latest,
    activity: &crate::live::Activity,
    brightness: u8,
    teams: &Controller,
    calendar: &Arc<Monitor>,
    apps: &Launcher,
) {
    let stop = &activity.stop;
    // A held key may send no initial report on reconnect. Keep its latch
    // until an observed release instead of treating it as a new press.
    let mut reports = Reports::new();
    let mut delay = 1;
    let mut previous = String::new();
    while !stop.load(Ordering::Relaxed) {
        let start = SystemTime::now();
        if let Err(err) = session(
            &mut reports,
            &latest,
            activity,
            brightness,
            teams,
            calendar,
            apps,
        ) {
            reports.disconnect();
            activity.disconnect();
            teams.reset();
            calendar.disconnect();
            let message = err.to_string();
            if message != previous || start.elapsed().is_ok_and(|t| t > Duration::from_secs(5)) {
                eprintln!("{message}. Retrying automatically.");
                previous = message;
                delay = 1;
            }
            // No device activity to service. Keep the main run loop alive
            // for workspace notifications, and wake immediately on shutdown.
            for _ in 0..delay {
                teams_native::pump();
                activity.wait_for_retry(Duration::from_secs(1));
                if stop.load(Ordering::Relaxed) {
                    return;
                }
            }
            delay = (2 * delay).min(8);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn queued_edges_during_paint_never_trigger_replacement_actions() {
        use StreamDeckInput::{ButtonStateChange, NoData};
        let keys = |down| ButtonStateChange(vec![down, false, false, false, down, down]);
        let mut reports = Reports::new();
        let mut launched = 0;
        let mut read = |r: &mut Reports<i32>, report, id| {
            r.read(report, false, &id, Instant::now(), |_| launched += 1)
        };
        read(&mut reports, NoData, 1);
        for id in [2, 1] {
            let queued = keys(true);
            reports.transition(MicTransition::Blocked, true);
            // An unrelated repaint before the queue drains cannot rearm it.
            reports.transition(MicTransition::Stable, false);
            assert_eq!(read(&mut reports, queued, id), (false, None));
            assert_eq!(read(&mut reports, NoData, id), (false, None));
            assert_eq!(read(&mut reports, keys(true), id), (false, None));
            assert_eq!(read(&mut reports, keys(false), id), (false, None));
            assert_eq!(read(&mut reports, keys(true), id), (true, None));
            assert_eq!(
                read(&mut reports, keys(false), id),
                (false, Some((id, false)))
            );
        }
        assert_eq!(launched, 4);
    }

    #[test]
    fn teams_only_repaint_preserves_one_local_mute_until_idle() {
        use StreamDeckInput::{ButtonStateChange, NoData};
        let mut before = Sample::default().reading;
        before.inputs = crate::audio::State::Live;
        before.state = crate::teams::State::Muted;
        let mut after = before;
        after.state = crate::teams::State::Live;
        let mut r = Reports::new();
        let press = || ButtonStateChange(vec![false, false, false, false, true]);
        let read = |r: &mut Reports<()>, report| {
            r.read(report, false, &(), Instant::now(), |_| panic!()).0
        };
        read(&mut r, NoData);
        r.transition(MicTransition::between(before, after), false);
        r.transition(MicTransition::Stable, false);
        assert!(read(&mut r, press()));
        assert_eq!(r.mic, MicTransition::LocalMute);
        read(&mut r, NoData);
        assert_eq!(r.mic, MicTransition::Stable);
        assert!(!read(&mut r, press()));
        r.transition(MicTransition::Blocked, false);
        r.transition(MicTransition::LocalMute, false);
        assert_eq!(r.mic, MicTransition::Blocked);
    }

    #[test]
    fn transition_preserves_holds_and_other_keys() {
        use StreamDeckInput::{ButtonStateChange, NoData};
        let mut r = Reports::new();
        let start = Instant::now();
        let keys = |mic, meeting| ButtonStateChange(vec![false, false, false, false, mic, meeting]);
        let read =
            |r: &mut Reports<i32>, report, id| r.read(report, false, &id, start, |_| panic!());
        read(&mut r, NoData, 1);
        r.transition(MicTransition::Blocked, false);
        assert_eq!(read(&mut r, keys(true, true), 1), (false, None));
        read(&mut r, NoData, 1);
        read(&mut r, keys(false, true), 1);
        r.transition(MicTransition::Stable, true);
        assert_eq!(read(&mut r, keys(true, false), 2), (true, Some((1, false))));
        assert_eq!(read(&mut r, keys(false, true), 2), (false, None));
        assert_eq!(read(&mut r, keys(false, false), 2), (false, None));
    }

    #[test]
    fn reconnect_preserves_held_latches_without_an_initial_report() {
        use StreamDeckInput::{ButtonStateChange, NoData};
        let keys = |down| ButtonStateChange(vec![false, false, false, false, down, down]);
        let mut r = Reports::new();
        let read =
            |r: &mut Reports<i32>, report| r.read(report, false, &1, Instant::now(), |_| panic!());
        read(&mut r, NoData);
        assert_eq!(read(&mut r, keys(true)), (true, None));
        r.disconnect();
        read(&mut r, NoData);
        assert_eq!(read(&mut r, keys(true)), (false, None));
        assert_eq!(read(&mut r, keys(false)), (false, None));
        assert_eq!(read(&mut r, keys(true)), (true, None));
        assert_eq!(read(&mut r, keys(false)), (false, Some((1, false))));
    }

    #[test]
    fn drain_queued_taps_and_held_keys_in_both_wake_orders() {
        use StreamDeckInput::{ButtonStateChange, NoData};
        for dashboard_first in [true, false] {
            let mut reports = Reports::new();
            let keys = |down| ButtonStateChange(vec![down, false, false, false, down, down]);
            let mut launches = 0;
            let mut read = |report, interrupted, target| {
                reports.read(report, interrupted, &target, Instant::now(), |_| {
                    launches += 1
                })
            };
            let none = (false, None);
            assert_eq!(read(NoData, false, 1), none);
            // Either a stale frame or a USB gap with a fresh target.
            if !dashboard_first {
                assert_eq!(read(NoData, true, 1), none);
            }
            assert_eq!(read(keys(true), dashboard_first, 2), none);
            assert_eq!(read(keys(false), false, 2), none);
            assert_eq!(read(keys(true), false, 2), none);
            assert_eq!(read(NoData, false, 2), none);
            assert_eq!(read(keys(true), false, 2), none);
            assert_eq!(read(keys(false), false, 2), none);
            assert_eq!(read(keys(true), false, 3), (true, None));
            assert_eq!(read(keys(false), false, 4), (false, Some((3, false))));
            assert_eq!(launches, 1);
        }
    }

    #[test]
    fn wake_discards_old_frames_and_held_presses_until_release() {
        let start = SystemTime::now();
        let wake = start + Duration::from_secs(3600);
        let tick = Instant::now();
        let mut button = MeetingButton::new();
        assert_eq!(button.update(Some(true), &1, tick), None);
        assert!(!fresh(start, wake));
        assert!(!fresh(wake, start));
        button.cancel();
        assert!(!fresh(start, wake + Duration::from_millis(800)));
        button.suppress(Some(true));
        assert!(fresh(wake, wake + Duration::from_secs(1)));
        assert_eq!(
            button.update(Some(true), &2, tick + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            button.update(Some(false), &2, tick + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            button.update(Some(true), &2, tick + Duration::from_secs(2)),
            None
        );
        assert_eq!(
            button.update(Some(false), &2, tick + Duration::from_secs(2)),
            Some((2, false))
        );
    }

    #[test]
    fn sigterm_clears_the_fake_deck() {
        const CHILD: &str = "NEO_TEST_SIGTERM_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Signal only the isolated test process, never the main harness.
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "device::tests::sigterm_clears_the_fake_deck"])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let activity = Arc::new(crate::live::Activity::default());
        crate::live::install_shutdown_handler(&activity).unwrap();
        let parked = activity.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = thread::spawn(move || tx.send(parked.wait()).unwrap());
        assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
        let mut writes = Vec::new();
        {
            let _guard = StatusGuard {
                reminder: true,
                send: |action| {
                    writes.push(action);
                    Ok(())
                },
            };
            // SAFETY: raise targets only the current process with a handled signal.
            assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), None);
            waiter.join().unwrap();
            assert!(activity.stop.load(Ordering::Relaxed));
        }
        assert_eq!(
            writes,
            [
                Clear::Key(4),
                Clear::Key(5),
                Clear::Flush,
                Clear::Led,
                Clear::Reminder
            ]
        );
    }

    #[test]
    fn device_panic_still_attempts_all_cleanup_writes() {
        let mut writes = Vec::new();
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = StatusGuard {
                reminder: false,
                send: |action| {
                    writes.push(action);
                    anyhow::bail!("simulated device error")
                },
            };
            panic!("simulated USB thread panic");
        }));
        assert!(failed.is_err());
        assert_eq!(
            writes,
            [Clear::Key(4), Clear::Key(5), Clear::Flush, Clear::Led]
        );
    }
}
