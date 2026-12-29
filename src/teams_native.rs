//! Read only Teams windows. No activation, app launch, key events or AX prompts.
use crate::teams::State;
use core_foundation_sys::{
    array::{CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex},
    base::{CFEqual, CFGetTypeID, CFRange, CFRelease, CFRetain, CFTypeID, CFTypeRef},
    number::{CFBooleanGetTypeID, CFBooleanGetValue},
    runloop::{CFRunLoopRunInMode, kCFRunLoopDefaultMode},
    string::{
        CFStringGetBytes, CFStringGetLength, CFStringGetTypeID, CFStringRef, kCFStringEncodingUTF8,
    },
};
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSRunningApplication;
use objc2_foundation::{NSString, ns_string};
use std::{
    cell::{Cell, RefCell},
    ptr,
    time::{Duration, Instant},
};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementSetMessagingTimeout(element: CFTypeRef, seconds: f32) -> i32;
    fn AXUIElementGetTypeID() -> CFTypeID;
    fn AXUIElementGetPid(element: CFTypeRef, pid: *mut i32) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: CFTypeRef,
        attr: CFStringRef,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementCopyActionNames(element: CFTypeRef, actions: *mut CFTypeRef) -> i32;
    fn AXUIElementPerformAction(element: CFTypeRef, action: CFStringRef) -> i32;
}

// AppKit updates running application snapshots on the main run loop.
pub fn pump() {
    // SAFETY: the default mode is a system constant. Zero seconds runs one pass.
    autoreleasepool(|_| unsafe {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0., 0);
    });
}

fn teams_pid() -> Result<Option<i32>, ()> {
    autoreleasepool(|_| {
        let mut found = None;
        for bundle in [
            ns_string!("com.microsoft.teams2"),
            ns_string!("com.microsoft.teams"),
        ] {
            let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(bundle);
            for app in apps.iter() {
                let pid = app.processIdentifier();
                if pid <= 0
                    || found.replace(pid).is_some()
                    || NSRunningApplication::runningApplicationWithProcessIdentifier(pid).as_deref()
                        != Some(&*app)
                {
                    return Err(());
                }
            }
        }
        Ok(found)
    })
}

// One +1 reference from Create, Copy or CFRetain. Never sent across threads.
struct Owned(CFTypeRef);
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: Owned holds a non-null +1 reference released exactly once.
        unsafe { CFRelease(self.0) }
    }
}
impl Owned {
    fn text(&self) -> Result<String, ()> {
        // AX labels can contain embedded NUL. Convert the complete CFString
        // or reject it so a prefix alone cannot authorize an action.
        let mut bytes = [0; 511];
        let mut used = 0;
        // SAFETY: self owns the CF object. Check its type before using the
        // string APIs, and pass the exact writable capacity for conversion.
        unsafe {
            if CFGetTypeID(self.0) != CFStringGetTypeID() {
                return Err(());
            }
            let value = self.0.cast();
            let length = CFStringGetLength(value);
            let capacity = isize::try_from(bytes.len()).map_err(|_| ())?;
            if length > capacity
                || CFStringGetBytes(
                    value,
                    CFRange::init(0, length),
                    kCFStringEncodingUTF8,
                    0,
                    0,
                    bytes.as_mut_ptr(),
                    capacity,
                    &mut used,
                ) != length
            {
                return Err(());
            }
        }
        let bytes = bytes
            .get(..usize::try_from(used).map_err(|_| ())?)
            .ok_or(())?;
        if bytes.contains(&0) {
            return Err(());
        }
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| ())
    }
    fn attr(&self, key: &NSString) -> Result<Option<Self>, ()> {
        let mut value = ptr::null();
        // SAFETY: self retains the AX object and the borrowed NSString is
        // toll-free bridged to CFString. A successful copy transfers ownership.
        match unsafe {
            AXUIElementCopyAttributeValue(self.0, ptr::from_ref(key).cast(), &mut value)
        } {
            0 if !value.is_null() => Ok(Some(Self(value))),
            -25205 | -25212 => Ok(None), // unsupported attribute or no value
            _ => Err(()),
        }
    }
    fn children(&self, key: &NSString) -> Result<Vec<Self>, ()> {
        let Some(list) = self.attr(key)? else {
            return if key == ns_string!("AXWindows") {
                Err(())
            } else {
                Ok(vec![])
            };
        };
        // SAFETY: type and bounds checked, each retained element outlives the array.
        unsafe {
            if CFGetTypeID(list.0) != CFArrayGetTypeID() {
                return Err(());
            }
            let count = CFArrayGetCount(list.0.cast());
            if count > 1200 {
                return Err(());
            }
            (0..count)
                .map(|i| {
                    let child = CFArrayGetValueAtIndex(list.0.cast(), i);
                    if child.is_null() || CFGetTypeID(child) != AXUIElementGetTypeID() {
                        return Err(());
                    }
                    Ok(Self(CFRetain(child)))
                })
                .collect()
        }
    }
    fn role(&self) -> Result<String, ()> {
        self.attr(ns_string!("AXRole"))?.ok_or(())?.text()
    }
    fn control(&self) -> Result<Control, ()> {
        let mut labels = Vec::new();
        for key in [
            ns_string!("AXTitle"),
            ns_string!("AXDescription"),
            ns_string!("AXHelp"),
        ] {
            if let Some(value) = self.attr(key)? {
                labels.push(value.text()?);
            }
        }
        classify(labels.iter().map(String::as_str))
    }
    fn available(&self, pid: i32) -> Result<bool, ()> {
        let enabled = self.attr(ns_string!("AXEnabled"))?.ok_or(())?;
        let mut owner = 0;
        let mut actions = ptr::null();
        // SAFETY: AXEnabled must be a CFBoolean. The copied action names
        // are CFStrings owned by the returned array.
        unsafe {
            if AXUIElementGetPid(self.0, &mut owner) != 0
                || owner != pid
                || CFGetTypeID(enabled.0) != CFBooleanGetTypeID()
                || !CFBooleanGetValue(enabled.0.cast())
                || AXUIElementCopyActionNames(self.0, &mut actions) != 0
                || actions.is_null()
            {
                return Ok(false);
            }
            let actions = Owned(actions);
            Ok((0..CFArrayGetCount(actions.0.cast())).any(|i| {
                let action = CFArrayGetValueAtIndex(actions.0.cast(), i);
                !action.is_null()
                    && CFEqual(action, ptr::from_ref(ns_string!("AXPress")).cast()) != 0
            }))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control {
    Mic(State),
    Leave,
    Other,
}

// Match action verbs, never substrings or a participant's name. Unqualified
// "Mute" is ambiguous (e.g. chat notifications) without the meeting shortcut.
fn classify<'a>(labels: impl Iterator<Item = &'a str>) -> Result<Control, ()> {
    let mut result = Control::Other;
    let mut uncertain = false;
    let mut unqualified = None;
    for label in labels {
        let label = label.trim().to_ascii_lowercase();
        let (action, hint) = label
            .split_once(" (")
            .map_or((label.as_str(), None), |(action, hint)| {
                (action, Some(hint))
            });
        let mic_key = hint
            .and_then(|h| h.strip_suffix(')'))
            .is_some_and(|shortcut| {
                matches!(
                    shortcut.replace(['+', ' '], "").as_str(),
                    "⌘shiftm" | "shift⌘m" | "⇧⌘m" | "⌘⇧m" | "commandshiftm" | "shiftcommandm"
                )
            });
        let control = match action {
            "mute mic" | "mute microphone" | "mute your microphone" => Control::Mic(State::Live),
            "unmute mic" | "unmute microphone" | "unmute your microphone" => {
                Control::Mic(State::Muted)
            }
            "mute" if mic_key => Control::Mic(State::Live),
            "unmute" if mic_key => Control::Mic(State::Muted),
            "leave" | "leave meeting" | "leave call" | "hang up" => Control::Leave,
            "mute" | "unmute" if hint.is_some() => return Err(()),
            "mute" | "unmute" => {
                let state = if action == "mute" {
                    State::Live
                } else {
                    State::Muted
                };
                if unqualified.replace(state).is_some_and(|s| s != state) {
                    return Err(());
                }
                continue;
            }
            "mic" | "microphone" => {
                uncertain = true;
                continue;
            }
            _ => continue,
        };
        if matches!(control, Control::Mic(_)) && hint.is_some() && !mic_key {
            return Err(());
        }
        if result != Control::Other && result != control {
            return Err(());
        }
        result = control;
    }
    if unqualified.is_some_and(|s| result != Control::Mic(s))
        || (uncertain && result == Control::Other)
    {
        return Err(());
    }
    Ok(result)
}

struct Target {
    pid: i32,
    window: Owned,
    mic: Owned,
    state: State,
}

impl Target {
    fn same_control(&self, other: &Self) -> bool {
        self.pid == other.pid
            // SAFETY: both Targets retain their AX elements for the entire comparison.
            && unsafe {
                CFEqual(self.window.0, other.window.0) != 0 && CFEqual(self.mic.0, other.mic.0) != 0
            }
    }
    fn valid(&self) -> bool {
        self.mic.available(self.pid) == Ok(true)
            && self.mic.control() == Ok(Control::Mic(self.state))
    }
}

pub const SCAN_BUDGET: Duration = Duration::from_millis(650);

fn trusted() -> bool {
    // SAFETY: the status-only AX trust query takes no arguments.
    unsafe { AXIsProcessTrusted() != 0 }
}

fn scan(pid: i32) -> Result<Option<Target>, ()> {
    // No AX operations unless opted in and the app is running.
    if !trusted() {
        return Err(());
    }
    // SAFETY: pid is a running application ID. Check the created reference before use.
    let app = unsafe { AXUIElementCreateApplication(pid) };
    if app.is_null() {
        return Err(());
    }
    let app = Owned(app);
    let deadline = Instant::now() + SCAN_BUDGET;
    let mut budget = 1200;
    let mut target = None;
    let mut saw_web_area = false;
    // SAFETY: app owns the AX application reference and the timeout is positive.
    if unsafe { AXUIElementSetMessagingTimeout(app.0, 0.08) } != 0 {
        return Err(());
    }
    for window in app.children(ns_string!("AXWindows"))? {
        // SAFETY: window owns a checked AX element. The stack owns this extra retain.
        let mut stack = vec![Owned(unsafe { CFRetain(window.0) })];
        let mut leave = false;
        let mut candidate = None;
        while let Some(node) = stack.pop() {
            if budget == 0
                || Instant::now() >= deadline
                // SAFETY: the stack only contains retained, type-checked AX elements.
                || unsafe { AXUIElementSetMessagingTimeout(node.0, 0.08) } != 0
            {
                return Err(());
            }
            budget -= 1;
            match node.role()?.as_str() {
                "AXButton" | "AXMenuButton" | "AXPopUpButton" => match node.control()? {
                    Control::Mic(state) => {
                        if candidate.is_some() {
                            return Err(());
                        }
                        candidate = Some((node, state));
                    }
                    Control::Leave if !leave => leave = true,
                    Control::Leave => return Err(()),
                    Control::Other => {}
                },
                "AXStaticText" | "AXImage" | "AXTextField" | "AXTextArea" | "AXLink" => {}
                role => {
                    let children = node.children(ns_string!("AXChildren"))?;
                    saw_web_area |= role == "AXWebArea" && !children.is_empty();
                    if children.len() + stack.len() > budget {
                        return Err(());
                    }
                    stack.extend(children);
                }
            }
        }
        match (candidate, leave) {
            (Some((mic, state)), true) if target.is_none() => {
                target = Some(Target {
                    pid,
                    window,
                    mic,
                    state,
                })
            }
            (None, false) => {}
            _ => return Err(()),
        }
    }
    if target.as_ref().map_or(!saw_web_area, |t| !t.valid()) || Instant::now() >= deadline {
        return Err(());
    }
    Ok(target)
}

thread_local! {
    static LAST: RefCell<Option<Target>> = const { RefCell::new(None) };
    static GENERATION: Cell<u64> = const { Cell::new(0) };
    static ARMED: Cell<bool> = const { Cell::new(false) };
}

pub fn generation() -> u64 {
    GENERATION.get()
}

pub fn diagnose(enabled: bool) {
    let pid = teams_pid();
    let status = match resolve(pid, enabled, |pid| Ok(scan(pid)?.map(|t| t.state))) {
        State::Closed => "closed",
        State::Idle => "running, idle",
        State::Live => "verified meeting, live",
        State::Muted => "verified meeting, muted",
        State::Unknown if pid.is_err() => "ambiguous process",
        State::Unknown if !enabled => "running, sync disabled (NEO_TEAMS_AX=1 to enable)",
        State::Unknown if !trusted() => "running, Accessibility permission missing",
        State::Unknown => "running, meeting controls could not be verified",
    };
    println!("Teams: {status}");
}

// The frontmost app is deliberately irrelevant. NSWorkspace supplies running
// processes even when their windows are minimized or another app has focus.
fn resolve(
    pid: Result<Option<i32>, ()>,
    enabled: bool,
    inspect: impl FnOnce(i32) -> Result<Option<State>, ()>,
) -> State {
    let pid = match pid {
        Ok(None) => return State::Closed,
        Ok(Some(pid)) if enabled => pid,
        _ => return State::Unknown,
    };
    match inspect(pid) {
        Ok(None) => State::Idle,
        Ok(Some(state)) => state,
        Err(()) => State::Unknown,
    }
}

pub fn reset() {
    ARMED.set(false);
    LAST.take();
}

pub fn state(enabled: bool) -> State {
    live_state(enabled, teams_pid)
}

fn live_state(enabled: bool, discover: impl FnOnce() -> Result<Option<i32>, ()>) -> State {
    ARMED.set(false);
    let old = LAST.take();
    if !enabled {
        return State::Unknown;
    }
    resolve(discover(), enabled, |pid| {
        Ok(scan(pid)?.map(|target| {
            if old.is_none_or(|prev| !prev.same_control(&target)) {
                GENERATION.set(generation().wrapping_add(1));
            }
            let state = target.state;
            LAST.set(Some(target));
            ARMED.set(true);
            state
        }))
    })
}

// Each observation can authorize at most one press. Check the same application,
// window, control and current action again immediately before dispatch.
pub fn toggle(expected: State, still_valid: impl FnOnce() -> bool) -> bool {
    if !ARMED.replace(false) {
        return false;
    }
    let Some(last) = LAST.take() else {
        return false;
    };
    if last.state != expected || teams_pid() != Ok(Some(last.pid)) {
        return false;
    }
    let Ok(Some(now)) = scan(last.pid) else {
        return false;
    };
    if now.state != expected || !last.same_control(&now) || !still_valid() {
        return false;
    }
    LAST.set(Some(last));
    let press = ns_string!("AXPress");
    // SAFETY: now and press retain the verified AX control and action string.
    unsafe { AXUIElementPerformAction(now.mic.0, ptr::from_ref(press).cast()) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn label_decoding_never_recognizes_a_truncated_action() {
        let decode = |label: &str| {
            let value = NSString::from_str(label);
            // SAFETY: NSString bridges to CFString and Owned takes this extra retain.
            let owned = Owned(unsafe { CFRetain(ptr::from_ref(&*value).cast()) });
            owned.text().ok()
        };
        assert_eq!(decode("Mute (⇧⌘M)").as_deref(), Some("Mute (⇧⌘M)"));
        assert_eq!(decode("Mute mic\0 participant"), None);
        assert_eq!(decode(&"x".repeat(511)), Some("x".repeat(511)));
        assert_eq!(decode(&"x".repeat(512)), None);
        assert_eq!(decode(&"é".repeat(256)), None);
    }

    #[test]
    fn malformed_or_conflicting_mic_hints_do_not_authorize_an_action() {
        for label in [
            "Mute mic (",
            "Mute (⇧⌘M",
            "Mute (⇧⌘M))",
            "Mute (participant)",
        ] {
            assert!(
                classify(["Mute mic", label].into_iter()).is_err(),
                "{label}"
            );
        }
    }
    #[test]
    fn closed_disabled_and_denied_do_not_report_mute() {
        assert_eq!(resolve(Ok(None), true, |_| panic!()), State::Closed);
        assert_eq!(resolve(Ok(Some(7)), false, |_| panic!()), State::Unknown);
        assert_eq!(resolve(Ok(Some(7)), true, |_| Err(())), State::Unknown);
        assert_eq!(resolve(Err(()), true, |_| panic!()), State::Unknown);
    }
    #[test]
    fn running_background_application_tracks_external_mute_changes() {
        let background = Ok(Some(17));
        assert_eq!(resolve(background, true, |_| Ok(None)), State::Idle);
        for (title, state) in [
            ("Mute mic", State::Live),
            ("Unmute mic", State::Muted),
            ("Mute mic", State::Live),
        ] {
            assert_eq!(
                resolve(background, true, |pid| {
                    assert_eq!(pid, 17);
                    let Control::Mic(current) = classify([title].into_iter())? else {
                        return Err(());
                    };
                    Ok(Some(current))
                }),
                state
            );
        }
    }
    #[test]
    fn checks_action_not_substrings() {
        for (label, state) in [
            ("Unmute mic", State::Muted),
            ("Mute (⌘+Shift+M)", State::Live),
            ("Unmute (⇧⌘M)", State::Muted),
            ("Mute microphone", State::Live),
        ] {
            assert_eq!(
                classify(["Mic", label].into_iter()),
                Ok(Control::Mic(state))
            );
        }
        for label in [
            "Mute chat",
            "Unmute participant",
            "Unmute everyone",
            "Mic muted",
            "Reactions",
        ] {
            assert_eq!(classify([label].into_iter()), Ok(Control::Other));
        }
    }
    #[test]
    fn ambiguous_and_conflicting_actions_are_rejected() {
        assert!(classify(["Unmute"].into_iter()).is_err());
        assert!(classify(["Unmute mic (participant)"].into_iter()).is_err());
        assert!(classify(["Mute", "Unmute mic"].into_iter()).is_err());
        assert!(classify(["Mute mic", "Unmute microphone"].into_iter()).is_err());
        assert!(classify(["Leave", "Mute mic"].into_iter()).is_err());
        assert_eq!(classify(["Hang up"].into_iter()), Ok(Control::Leave));
    }
    #[test]
    fn disabled_live_worker_skips_app_discovery_and_disarms() {
        ARMED.set(true);
        assert_eq!(
            live_state(false, || panic!("disabled app lookup")),
            State::Unknown
        );
        assert!(!ARMED.get());
        assert!(LAST.take().is_none());
        assert_eq!(live_state(true, || Ok(None)), State::Closed);
    }
}
