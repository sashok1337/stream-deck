use block2::RcBlock;
use objc2::{
    rc::{Retained, autoreleasepool},
    runtime::{NSObjectProtocol, ProtocolObject},
};
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceScreensDidSleepNotification, NSWorkspaceScreensDidWakeNotification,
};
use objc2_core_graphics::{
    CGDisplayIsAsleep, CGEventSource, CGEventSourceStateID, CGEventType, CGMainDisplayID,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSString};
use std::{
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub struct Observer {
    center: Retained<NSNotificationCenter>,
    token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl Observer {
    pub fn new(
        center: Retained<NSNotificationCenter>,
        name: &NSString,
        flag: &Arc<AtomicBool>,
        activity: Option<&Arc<crate::live::Activity>>,
    ) -> Self {
        let signal = Arc::clone(flag);
        let activity = activity.cloned();
        Self::listen(center, name, move || {
            signal.store(true, Ordering::Release);
            if let Some(activity) = &activity {
                activity.notify();
            }
        })
    }

    pub(crate) fn listen(
        center: Retained<NSNotificationCenter>,
        name: &NSString,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let callback = RcBlock::new(move |_: NonNull<NSNotification>| notify());
        // SAFETY: no queue or object filter. The copied block owns its Send + Sync callback.
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &callback)
        };
        Self { center, token }
    }
}

// The feed deadlines use wall time, while condition variable timeouts use
// elapsed time. Re-evaluate on clock corrections and system wake.
pub fn clock_changes(activity: &Arc<crate::live::Activity>) -> [Observer; 2] {
    // SAFETY: both system notification names have static lifetime.
    autoreleasepool(|_| unsafe {
        let clock = activity.clone();
        let wake = activity.clone();
        [
            Observer::listen(
                NSNotificationCenter::defaultCenter(),
                objc2_foundation::NSSystemClockDidChangeNotification,
                move || clock.notify(),
            ),
            Observer::listen(
                NSWorkspace::sharedWorkspace().notificationCenter(),
                objc2_app_kit::NSWorkspaceDidWakeNotification,
                move || wake.notify(),
            ),
        ]
    })
}

impl Drop for Observer {
    fn drop(&mut self) {
        // SAFETY: the retained token is removed from its registering center.
        unsafe { self.center.removeObserver((*self.token).as_ref()) }
    }
}

// Snapshot immediately before pmset, then compare only if macOS has not
// confirmed display sleep. No event tap, key codes or pointer
// coordinates are needed. Neo USB reports are separate from these counters.
pub(crate) type InputCounts = [u32; 7];

pub(crate) fn input_counts() -> InputCounts {
    use CGEventType as Event;
    [
        Event::KeyDown,
        Event::FlagsChanged,
        Event::MouseMoved,
        Event::LeftMouseDown,
        Event::RightMouseDown,
        Event::OtherMouseDown,
        Event::ScrollWheel,
    ]
    .map(|kind| CGEventSource::counter_for_event_type(CGEventSourceStateID::HIDSystemState, kind))
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum Power {
    #[default]
    Awake,
    // pmset can take effect without an AppKit notification or a change
    // in the CoreGraphics display flag. A notification alone has no baseline.
    Waiting(Option<InputCounts>),
    Off,
}

impl Power {
    fn sample(self, display_off: bool, counts: impl FnOnce() -> InputCounts) -> Self {
        if display_off {
            return Self::Off;
        }
        match self {
            Self::Waiting(None) => Self::Waiting(Some(counts())),
            Self::Waiting(Some(before)) if before == counts() => self,
            // After a confirmed off state the display alone determines wake.
            _ => Self::Awake,
        }
    }
}

// Shared by the launcher, AppKit callbacks and USB loop. Never hold the
// lock during system calls, USB writes or process startup.
#[derive(Clone, Default)]
pub struct ScreenPower(Arc<Mutex<Power>>);

impl ScreenPower {
    pub fn arm(&self, before: InputCounts) -> bool {
        let mut state = self.0.lock().unwrap();
        if *state != Power::Awake {
            return false;
        }
        *state = Power::Waiting(Some(before));
        true
    }

    pub fn cancel(&self) {
        let mut state = self.0.lock().unwrap();
        if matches!(*state, Power::Waiting(Some(_))) {
            *state = Power::Awake;
        }
    }

    fn notify(&self, asleep: bool) {
        let mut state = self.0.lock().unwrap();
        if !asleep {
            *state = Power::Awake;
        } else if *state == Power::Awake {
            *state = Power::Waiting(None);
        }
    }

    pub fn asleep(&self) -> bool {
        *self.0.lock().unwrap() != Power::Awake
    }
}

const WAKE_INTERVAL: Duration = Duration::from_millis(100);
const IDLE_INTERVAL: Duration = Duration::from_secs(1);

// Keep the observers and wake baseline alive across USB reconnections.
pub struct Screens {
    _observers: [Observer; 2],
    power: ScreenPower,
    next_check: Instant,
    was_dark: bool,
}

impl Screens {
    pub fn new(power: ScreenPower) -> Self {
        autoreleasepool(|_| {
            let center = NSWorkspace::sharedWorkspace().notificationCenter();
            Self::observe(center, power)
        })
    }

    fn observe(center: Retained<NSNotificationCenter>, power: ScreenPower) -> Self {
        let sleep = power.clone();
        let wake = power.clone();
        // SAFETY: AppKit provides both notification names for the life of the process.
        let observers = unsafe {
            [
                Observer::listen(
                    center.clone(),
                    NSWorkspaceScreensDidSleepNotification,
                    move || sleep.notify(true),
                ),
                Observer::listen(center, NSWorkspaceScreensDidWakeNotification, move || {
                    wake.notify(false)
                }),
            ]
        };
        Self {
            _observers: observers,
            power,
            next_check: Instant::now(),
            was_dark: false,
        }
    }

    // Some HID reads return immediately. Use a monotonic deadline to bound
    // system queries even during a burst of reports. None means paint now.
    pub fn poll(&mut self) -> Option<Instant> {
        self.poll_at(
            Instant::now(),
            || CGDisplayIsAsleep(CGMainDisplayID()),
            input_counts,
        )
    }

    fn poll_at(
        &mut self,
        now: Instant,
        display_off: impl FnOnce() -> bool,
        counts: impl FnOnce() -> InputCounts,
    ) -> Option<Instant> {
        let before = *self.power.0.lock().unwrap();
        let dark = before != Power::Awake;
        if now >= self.next_check || dark != self.was_dark {
            let sampled = before.sample(display_off(), counts);
            let mut state = self.power.0.lock().unwrap();
            // A notification or button press during the query takes precedence.
            if *state == before {
                *state = sampled;
            }
            self.was_dark = *state != Power::Awake;
            self.next_check = now
                + if self.was_dark {
                    WAKE_INTERVAL
                } else {
                    IDLE_INTERVAL
                };
        }
        self.was_dark.then_some(self.next_check)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_sleep_and_wake_never_query_input() {
        let off = Power::Waiting(Some([1; 7])).sample(true, || panic!());
        assert_eq!(off, Power::Off);
        assert_eq!(off.sample(true, || panic!()), Power::Off);
        assert_eq!(off.sample(false, || panic!()), Power::Awake);
        assert_eq!(Power::Awake.sample(false, || panic!()), Power::Awake);
    }

    #[test]
    fn first_input_after_arming_can_wake_even_before_first_usb_poll() {
        let idle = [3; 7];
        for index in 0..idle.len() {
            let waiting = Power::Waiting(Some(idle));
            assert_eq!(waiting.sample(false, || idle), waiting);
            let mut active = idle;
            active[index] += 1;
            assert_eq!(waiting.sample(false, || active), Power::Awake);
        }
    }

    #[test]
    fn hid_bursts_are_rate_limited_and_wake_skips_the_next_read() {
        autoreleasepool(|_| {
            let power = ScreenPower::default();
            let mut screens = Screens::observe(NSNotificationCenter::new(), power.clone());
            let start = Instant::now();
            let poll = |ms| start + Duration::from_millis(ms);
            assert_eq!(screens.poll_at(start, || false, || panic!()), None);
            assert!(power.arm([1; 7]));
            assert_eq!(
                screens.poll_at(poll(1), || false, || [1; 7]),
                Some(poll(1) + WAKE_INTERVAL)
            );
            for ms in 2..101 {
                assert!(
                    screens
                        .poll_at(poll(ms), || panic!(), || panic!())
                        .is_some()
                );
            }
            assert_eq!(screens.poll_at(poll(101), || false, || [2; 7]), None);
            assert!(!power.asleep());
            assert_eq!(screens.poll_at(poll(102), || panic!(), || panic!()), None);
        });
    }

    #[test]
    fn wake_during_usb_outage_preserves_the_original_baseline() {
        autoreleasepool(|_| {
            let power = ScreenPower::default();
            let center = NSNotificationCenter::new();
            let mut screens = Screens::observe(center.clone(), power.clone());
            let start = Instant::now();
            assert!(power.arm([1; 7]));
            // SAFETY: synthetic posts on a private center with no object.
            unsafe {
                center.postNotificationName_object(NSWorkspaceScreensDidSleepNotification, None)
            };
            assert!(screens.poll_at(start, || false, || [1; 7]).is_some());
            // No USB loop while disconnected. A single input during the gap suffices.
            assert_eq!(
                screens.poll_at(start + Duration::from_secs(8), || false, || [2; 7]),
                None
            );
            assert!(power.arm([3; 7]));
            // SAFETY: simulate a wake while we have no device handle.
            unsafe {
                center.postNotificationName_object(NSWorkspaceScreensDidWakeNotification, None)
            };
            assert!(!power.asleep());
        });
    }

    #[test]
    fn notification_during_poll_takes_precedence_over_the_sample() {
        autoreleasepool(|_| {
            let power = ScreenPower::default();
            let mut screens = Screens::observe(NSNotificationCenter::new(), power.clone());
            assert!(power.arm([1; 7]));
            assert!(!power.arm([2; 7]));
            let result = screens.poll_at(
                Instant::now(),
                || {
                    power.notify(false);
                    true
                },
                || panic!(),
            );
            assert_eq!(result, None);
            assert!(!power.asleep());
        });
    }
}
