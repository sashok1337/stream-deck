use crate::{
    calendar::{Led, Monitor, Target},
    input::{Buttons, Launcher, MeetingButton},
    notifications::Screens,
    render::{IDLE_LED, Keys},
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
    if (pixels.width() as usize, pixels.height() as usize) != format.size {
        return convert_image_with_format(format, pixels.clone().into());
    }
    // Neo keys mirror both axes and the InfoBar rotates 180 degrees.
    // Both can use a single transform on the native RGB buffer.
    let rotated = image::imageops::rotate180(pixels);
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 90).encode_image(&rotated)?;
    Ok(bytes)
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
// The USB reader can hold a snapshot during I/O without locking the producer.
pub type Latest = Mutex<Option<Arc<Frame>>>;

fn neo_serial(devices: Vec<(Kind, String)>) -> Result<String> {
    devices
        .into_iter()
        .find_map(|(kind, serial)| (kind == Kind::Neo).then_some(serial))
        .context("Neo not detected")
}

fn connect() -> Result<StreamDeck> {
    let api = new_hidapi()?;
    let serial = neo_serial(list_devices(&api))?;
    StreamDeck::connect(&api, Kind::Neo, &serial)
        .context("Neo unavailable. Quit Elgato Stream Deck and OpenDeck if busy")
}

pub fn diagnose() {
    match new_hidapi()
        .map_err(anyhow::Error::from)
        .and_then(|api| neo_serial(list_devices(&api)))
    {
        Ok(_) => println!("Neo: detected (USB not opened)"),
        Err(e) => println!("Neo: {e}"),
    }
}

fn paint(deck: &StreamDeck, frame: &Frame, old: Option<&Frame>, brightness: u8) -> Result<()> {
    let mut dirty = false;
    for (i, key) in frame.keys.iter().enumerate() {
        if old.is_none_or(|o| o.keys[i] != *key) {
            deck.write_image(u8::try_from(i)?, &encode(key, false)?)?;
            dirty = true;
        }
    }
    if dirty {
        deck.flush()?;
    }
    if old.is_none_or(|o| o.clock != frame.clock) {
        deck.write_lcd_fill(&encode(&frame.clock, true)?)?;
    }
    if old.is_none() {
        // After sleep, reveal the complete frame in one brightness change.
        deck.set_brightness(brightness)?;
        let [r, g, b] = IDLE_LED;
        deck.set_touchpoint_color(0, r, g, b)?;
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
            from: IDLE_LED,
            next: now,
        }
    }

    fn update(&mut self, phase: Led, now: Instant) -> Option<[u8; 3]> {
        if self.phase != phase {
            self.since = now;
            self.from = self.last.unwrap_or(IDLE_LED);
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

#[derive(Debug, PartialEq)]
enum Clear {
    LightsOff,
    Key(u8),
    Flush,
    Led,
    Reminder,
}

struct StatusGuard<F: FnMut(Clear) -> Result<()>> {
    send: F,
    reminder: bool,
    dark: bool,
}

impl<F: FnMut(Clear) -> Result<()>> StatusGuard<F> {
    fn sleep(&mut self) -> Result<()> {
        if !self.dark {
            (self.send)(Clear::LightsOff)?;
            for key in 0..Kind::Neo.key_count() {
                (self.send)(Clear::Key(key))?;
            }
            (self.send)(Clear::Flush)?;
            (self.send)(Clear::Reminder)?;
            self.reminder = false;
            self.dark = true;
            eprintln!("Neo: displays blanked for screen sleep");
        }
        Ok(())
    }

    // Clear private or misleading status on disconnect and unwind. Never
    // relight the right LED when the deck has already been blanked.
    fn clear(&mut self) -> Result<()> {
        if self.dark {
            return Ok(());
        }
        let mut result = Ok(());
        for action in [Clear::Key(4), Clear::Key(5), Clear::Flush, Clear::Led]
            .into_iter()
            .chain(self.reminder.then_some(Clear::Reminder))
        {
            // Evaluate every write even when retaining an earlier error.
            result = result.and((self.send)(action));
        }
        result
    }
}

impl<F: FnMut(Clear) -> Result<()>> Drop for StatusGuard<F> {
    fn drop(&mut self) {
        let _ = self.clear();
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

    fn discard(&mut self, report: StreamDeckInput) {
        self.disconnect();
        if let StreamDeckInput::ButtonStateChange(keys) = report {
            self.buttons.update(&keys, |_| {});
            self.meeting.suppress(keys.get(5).copied());
        }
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
        launch: impl FnMut(crate::input::Action),
    ) -> (bool, Option<(T, bool)>) {
        if matches!(report, StreamDeckInput::NoData) {
            self.mic = MicTransition::Stable;
            self.changing_meeting = false;
        }
        if interrupted || self.draining {
            if !interrupted && matches!(report, StreamDeckInput::NoData) {
                self.draining = false;
            } else {
                self.discard(report);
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

// These outlive the USB handle. A key release or screen wake can occur
// during discovery, and the previous input baseline must still apply.
struct DeviceState {
    reports: Reports<Target>,
    screens: Screens,
}

fn session(
    state: &mut DeviceState,
    latest: &Latest,
    activity: &crate::live::Activity,
    brightness: u8,
    teams: &Controller,
    calendar: &Arc<Monitor>,
    apps: &Launcher,
) -> Result<()> {
    let deck = connect()?;
    let DeviceState { reports, screens } = state;
    let stop = &activity.stop;
    let blank = encode(&RgbImage::new(96, 96), false)?;
    let blank_lcd = encode(&RgbImage::new(248, 58), true)?;
    let mut status = StatusGuard {
        dark: false,
        // The hardware can still show a reminder from a previous connection.
        reminder: true,
        send: |action| {
            match action {
                Clear::LightsOff => {
                    deck.set_brightness(0)?;
                    deck.set_touchpoint_color(0, 0, 0, 0)?;
                    deck.set_touchpoint_color(1, 0, 0, 0)?;
                }
                Clear::Key(key) => deck.write_image(key, &blank)?,
                Clear::Flush => deck.flush()?,
                Clear::Led => {
                    let [r, g, b] = IDLE_LED;
                    deck.set_touchpoint_color(1, r, g, b)?;
                }
                Clear::Reminder => deck.write_lcd_fill(&blank_lcd)?,
            }
            Ok(())
        },
    };
    let mut active = None;
    let mut previous: Option<Arc<Frame>> = None;
    let mut led = RightLed::new();
    let mut last = SystemTime::now();
    let mut waiting = false;
    while !stop.load(Ordering::Relaxed) {
        teams_native::pump();
        if let Some(deadline) = screens.poll() {
            if active.take().is_some() {
                activity.disconnect();
                reports.disconnect();
                teams.reset();
                calendar.disconnect();
                previous = None;
            }
            status
                .sleep()
                .context("Failed to blank Neo for display sleep")?;
            // Count time spent blanking the deck toward the next wake check.
            // Drain queued releases without firing actions.
            let timeout = deadline.saturating_duration_since(Instant::now());
            reports.discard(deck.read_input(Some(timeout.max(Duration::from_millis(1))))?);
            continue;
        }
        // Never start workers on a dark reconnect. Waking creates a fresh
        // generation, so even a brief sleep invalidates the last frame.
        let session = *active.get_or_insert_with(|| activity.connect());
        let frame = latest.lock().unwrap().clone();
        let now = SystemTime::now();
        // USB can resume before the dashboard. Blank sensitive pixels once,
        // then drain reports until a fresh frame is available.
        let frame = frame.filter(|f| f.session == session && fresh(f.sampled, now));
        let gap = !fresh(last, now);
        if status.dark || gap || (frame.is_none() && !waiting) {
            // A sleeping deck is already clear. Invalidate the paint cache
            // either way so wake restores every surface and the brightness.
            status
                .clear()
                .context("Failed to clear stale Neo displays")?;
            status.dark = false;
            status.reminder = false;
            previous = None;
            led = RightLed::new();
        }
        waiting = frame.is_none();
        last = now;
        if let Some(frame) = &frame {
            if previous.as_ref().is_none_or(|p| !Arc::ptr_eq(frame, p)) {
                if let Some(old) = &previous {
                    reports.transition(
                        MicTransition::between(old.teams.reading, frame.teams.reading),
                        !frame.target.same_action(&old.target),
                    );
                }
                status.reminder |= frame.reminder;
                paint(&deck, frame, previous.as_deref(), brightness)?;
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
        let Some(frame) = frame.filter(|_| !apps.power.asleep()) else {
            reports.discard(report);
            continue;
        };
        let (mic, meeting) = reports.read(
            report,
            gap || !fresh(frame.sampled, SystemTime::now()),
            &frame.target,
            Instant::now(),
            |action| apps.request(action, session),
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
    latest: &Latest,
    activity: &crate::live::Activity,
    brightness: u8,
    teams: &Controller,
    calendar: &Arc<Monitor>,
    apps: &Launcher,
) {
    let stop = &activity.stop;
    // A held key may send no initial report on reconnect. Keep its latch
    // until an observed release instead of treating it as a new press.
    let mut state = DeviceState {
        reports: Reports::new(),
        screens: Screens::new(apps.power.clone()),
    };
    let mut delay = 1;
    let mut previous = String::new();
    while !stop.load(Ordering::Relaxed) {
        let start = SystemTime::now();
        if let Err(err) = session(
            &mut state, latest, activity, brightness, teams, calendar, apps,
        ) {
            state.reports.disconnect();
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
                // A wake while unplugged must also resume release checks.
                if apps.power.asleep() {
                    state.screens.poll();
                }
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
    fn neo_jpegs_match_the_device_library_byte_for_byte() {
        for (lcd, format) in [
            (false, Kind::Neo.key_image_format()),
            (true, Kind::Neo.lcd_image_format().unwrap()),
        ] {
            let (w, h) = format.size;
            let pixels = RgbImage::from_fn(w as u32, h as u32, |x, y| {
                image::Rgb([x as u8, (y * 3) as u8, (x ^ y) as u8])
            });
            let actual = encode(&pixels, lcd).unwrap();
            let expected = convert_image_with_format(format, pixels.into()).unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn display_sleep_blanks_every_surface_once_and_stays_dark_on_exit() {
        let mut writes = Vec::new();
        {
            let mut status = StatusGuard {
                dark: false,
                reminder: true,
                send: |action| {
                    writes.push(action);
                    Ok(())
                },
            };
            status.sleep().unwrap();
            status.sleep().unwrap();
            assert!(status.dark);
            assert!(!status.reminder);
        }
        let mut expected = vec![Clear::LightsOff];
        expected.extend((0..8).map(Clear::Key));
        expected.extend([Clear::Flush, Clear::Reminder]);
        assert_eq!(writes, expected);
    }

    #[test]
    fn held_sleep_button_cannot_put_a_waking_display_back_to_sleep() {
        use StreamDeckInput::{ButtonStateChange, NoData};
        let mut reports = Reports::new();
        let mut actions = Vec::new();
        let press =
            |down| ButtonStateChange(vec![false, false, false, false, false, false, false, down]);
        let mut read = |r: &mut Reports<()>, report| {
            r.read(report, false, &(), Instant::now(), |action| {
                actions.push(action)
            })
        };
        read(&mut reports, NoData);
        read(&mut reports, press(true));
        reports.discard(press(false));
        reports.discard(press(true));
        read(&mut reports, NoData);
        read(&mut reports, press(true));
        read(&mut reports, press(false));
        read(&mut reports, press(true));
        assert_eq!(actions, [crate::input::Action::Sleep; 2]);
    }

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
                dark: false,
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
    fn stale_display_clear_reports_failure_after_attempting_every_write() {
        let mut writes = Vec::new();
        {
            let mut status = StatusGuard {
                dark: false,
                reminder: true,
                send: |action| {
                    let failed = action == Clear::Key(4);
                    writes.push(action);
                    anyhow::ensure!(!failed, "simulated write failure");
                    Ok(())
                },
            };
            assert!(status.clear().is_err());
        }
        // The guard retries during cleanup even if the first write failed.
        let expected = [
            Clear::Key(4),
            Clear::Key(5),
            Clear::Flush,
            Clear::Led,
            Clear::Reminder,
        ];
        assert_eq!(writes.len(), 2 * expected.len());
        assert!(
            writes
                .chunks(expected.len())
                .all(|attempt| attempt == expected)
        );
    }

    #[test]
    fn device_panic_still_attempts_all_cleanup_writes() {
        let mut writes = Vec::new();
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = StatusGuard {
                dark: false,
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
