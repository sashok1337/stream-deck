//! Core Audio HAL input mute controls only. Never starts audio I/O, changes a
//! volume or default device, or sends a property to the output scope.
use core_foundation_sys::base::{CFEqual, CFRelease, CFTypeRef};
use objc2::rc::Retained;
use objc2_foundation::{NSString, ns_string};
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    ptr, thread,
    time::Duration,
};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum State {
    Muted,
    PartialMuted,
    Live,
    Mixed,
    Unavailable,
}

// AudioHardware.h and AudioHardwareBase.h. Element zero is the whole scope.
const SYSTEM: u32 = 1;
const INPUT: u32 = u32::from_be_bytes(*b"inpt");
const GLOBAL: u32 = u32::from_be_bytes(*b"glob");
#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}
impl Address {
    fn new(selector: &[u8; 4], scope: u32, element: u32) -> Self {
        Self {
            selector: u32::from_be_bytes(*selector),
            scope,
            element,
        }
    }
    fn mute(element: u32) -> Self {
        Self::new(b"mute", INPUT, element)
    }
}

// AudioStreamBasicDescription from CoreAudioBaseTypes.h.
#[derive(Copy, Clone, Default)]
#[repr(C)]
struct Format {
    sample_rate: f64,
    format_id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        id: u32,
        addr: &Address,
        qsize: u32,
        qualifier: *const c_void,
        size: &mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        id: u32,
        addr: &Address,
        qsize: u32,
        qualifier: *const c_void,
        size: &mut u32,
        data: *mut c_void,
    ) -> i32;
    fn AudioObjectIsPropertySettable(id: u32, addr: &Address, writable: &mut u8) -> i32;
    fn AudioObjectSetPropertyData(
        id: u32,
        addr: &Address,
        qsize: u32,
        qualifier: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> i32;
}

/// Reject truncation, including a device list that shrank between calls.
///
/// # Safety
/// The property must use the C layout of `T` and every bit pattern must be
/// valid for `T`, including after a partial write on error. The caller must
/// honor the ownership rules for any returned object references.
unsafe fn read<T: Copy>(id: u32, addr: &Address, out: &mut [T]) -> Option<()> {
    let bytes = u32::try_from(size_of_val(out)).ok()?;
    let mut size = bytes;
    // SAFETY: the aligned writable slice covers the byte count passed to HAL.
    let status = unsafe {
        AudioObjectGetPropertyData(id, addr, 0, ptr::null(), &mut size, out.as_mut_ptr().cast())
    };
    (status == 0 && size == bytes).then_some(())
}

fn ids(id: u32, addr: Address) -> Option<Vec<u32>> {
    let mut bytes = 0;
    // SAFETY: the address and writable size are live and no qualifier is required.
    if unsafe { AudioObjectGetPropertyDataSize(id, &addr, 0, ptr::null(), &mut bytes) } != 0
        || !bytes.is_multiple_of(4)
        || bytes > 65536
    {
        return None;
    }
    let mut ids = vec![0; bytes as usize / 4];
    if !ids.is_empty() {
        // SAFETY: device and stream lists are arrays of UInt32 object IDs.
        unsafe { read(id, &addr, &mut ids)? }
    }
    Some(ids)
}

fn scalar(id: u32, addr: &Address) -> Option<u32> {
    let mut out = [0u32];
    // SAFETY: flags, transport types and starting channels are UInt32 values.
    unsafe { read(id, addr, &mut out)? }
    Some(out[0])
}

// Identify the Teams loopback by its exact Core Audio name and transport.
// A physical microphone with a similar display name must still be checked.
const VIRTUAL: u32 = u32::from_be_bytes(*b"virt");
const TEAMS_AUDIO: &str = "Microsoft Teams Audio";

fn device_name(device: u32) -> Option<Retained<NSString>> {
    let mut name = [ptr::null_mut::<NSString>()];
    // SAFETY: kAudioObjectPropertyName returns a caller-owned CFString,
    // toll-free bridged to NSString. Retained releases it after comparison.
    unsafe {
        read(device, &Address::new(b"lnam", GLOBAL, 0), &mut name)?;
        Retained::from_raw(name[0])
    }
}

fn ignored_input(
    transport: Option<u32>,
    name: impl FnOnce() -> Option<Retained<NSString>>,
) -> bool {
    transport == Some(VIRTUAL)
        && name().is_some_and(|value| {
            // SAFETY: both NSStrings are live, toll-free bridged CFStrings.
            // Compare directly so the polling thread needs no UTF-8 temporaries.
            unsafe {
                CFEqual(
                    Retained::as_ptr(&value).cast(),
                    ptr::from_ref(ns_string!(TEAMS_AUDIO)).cast(),
                ) != 0
            }
        })
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
struct Control {
    device: u32,
    element: u32,
    muted: bool,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Write {
    Unchanged,
    Sent,
    Failed,
}

impl Control {
    fn inspect(device: u32, element: u32) -> Option<Self> {
        let addr = Address::mute(element);
        let mut writable = 0;
        // SAFETY: the mute address and writable Boolean output live through the call.
        if unsafe { AudioObjectIsPropertySettable(device, &addr, &mut writable) } != 0
            || writable == 0
        {
            return None;
        }
        let muted = match scalar(device, &addr)? {
            0 => false,
            1 => true,
            _ => return None,
        };
        Some(Self {
            device,
            element,
            muted,
        })
    }
    fn apply(self, mute: bool, still_valid: &impl Fn() -> bool) -> Write {
        let Some(current) = Self::inspect(self.device, self.element) else {
            return Write::Failed;
        };
        if current.muted == mute {
            return Write::Unchanged;
        }
        // The HAL checks above can block, even across a sleep.
        if !still_valid() {
            return Write::Failed;
        }
        let value = u32::from(mute);
        // SAFETY: kAudioDevicePropertyMute accepts a UInt32, borrowed for this call.
        if unsafe {
            AudioObjectSetPropertyData(
                self.device,
                &Address::mute(self.element),
                0,
                ptr::null(),
                4,
                ptr::from_ref(&value).cast(),
            ) == 0
        } {
            Write::Sent
        } else {
            Write::Failed
        }
    }
}

// Do not expose a device UID in logs or store it on disk. HAL object IDs can
// be recycled after unplugging. Compare the opaque CFStrings before unmuting.
struct Uid(CFTypeRef);
impl Uid {
    fn get(device: u32) -> Option<Self> {
        let mut uid = [ptr::null::<c_void>()];
        // SAFETY: the UID property supplies a CFStringRef released by Uid::drop.
        unsafe { read(device, &Address::new(b"uid ", GLOBAL, 0), &mut uid)? }
        if uid[0].is_null() {
            None
        } else {
            Some(Self(uid[0]))
        }
    }
}
impl PartialEq for Uid {
    fn eq(&self, other: &Self) -> bool {
        // SAFETY: both Uids own non-null CFString references for the comparison.
        unsafe { CFEqual(self.0, other.0) != 0 }
    }
}
impl Drop for Uid {
    fn drop(&mut self) {
        // SAFETY: release the one retained reference transferred by the UID property.
        unsafe { CFRelease(self.0) }
    }
}

#[derive(PartialEq)]
struct Input {
    device: u32,
    uid: Option<Uid>,
    missing: usize,
}

#[derive(Default, PartialEq)]
struct Snapshot {
    inputs: Vec<Input>,
    controls: Vec<Control>,
    // Number of devices with at least one unaccounted-for input channel.
    unknown: usize,
}

impl Snapshot {
    fn collect() -> Self {
        Self::collect_with_exclusions().0
    }

    fn collect_with_exclusions() -> (Self, usize) {
        let mut result = Self::default();
        let mut ignored = 0;
        let Some(devices) = ids(SYSTEM, Address::new(b"dev#", GLOBAL, 0)) else {
            result.unknown = 1;
            return (result, ignored);
        };
        for device in devices {
            let streams = ids(device, Address::new(b"stm#", INPUT, 0));
            if streams.as_ref().is_some_and(Vec::is_empty) {
                continue;
            }
            if ignored_input(scalar(device, &Address::new(b"tran", GLOBAL, 0)), || {
                device_name(device)
            }) {
                ignored += 1;
                continue;
            }
            let missing = match streams {
                Some(streams) if scalar(device, &Address::new(b"livn", GLOBAL, 0)) == Some(1) => {
                    result.inspect(device, streams)
                }
                _ => 1,
            };
            result.inputs.push(Input {
                device,
                uid: Uid::get(device),
                missing,
            });
            result.unknown += usize::from(missing > 0);
        }
        result.inputs.sort_by_key(|input| input.device);
        result
            .controls
            .sort_unstable_by_key(|c| (c.device, c.element));
        result.controls.dedup();
        (result, ignored)
    }

    fn inspect(&mut self, device: u32, streams: Vec<u32>) -> usize {
        if let Some(main) = Control::inspect(device, 0) {
            self.controls.push(main);
            return 0;
        }
        // Some interfaces have no main mute and expose individual channels.
        // Look up each stream's actual starting element rather than assuming
        // stream numbers are one-based channel numbers.
        let mut missing = 0;
        for stream in streams {
            let Some(channels) = channels(stream) else {
                missing += 1;
                continue;
            };
            for element in channels {
                match Control::inspect(device, element) {
                    Some(c) => self.controls.push(c),
                    None => missing += 1,
                }
            }
        }
        missing
    }

    fn state(&self) -> State {
        let total = self.controls.len();
        let muted = self.controls.iter().filter(|c| c.muted).count();
        if total == 0 {
            State::Unavailable
        } else if muted == 0 {
            State::Live
        } else if muted < total {
            State::Mixed
        } else if self.unknown > 0 {
            State::PartialMuted
        } else {
            State::Muted
        }
    }

    fn authorized(&self, shown: &Self, expected: State, mute: bool) -> bool {
        let retrying_partial = expected == State::PartialMuted
            && self.state() == State::Mixed
            && PARTIAL.with_borrow(|p| p.as_ref() == Some(self));
        if expected != self.state() && !retrying_partial {
            return false;
        }
        match (expected, mute) {
            (State::Live | State::Mixed, true) => self == shown,
            (State::Muted | State::PartialMuted, false) => {
                self == shown
                    && self.controls.iter().all(|c| {
                        self.inputs
                            .iter()
                            .any(|i| i.uid.is_some() && i.device == c.device)
                    })
            }
            _ => false,
        }
    }

    fn same_controls(&self, before: &Self) -> bool {
        !self.controls.is_empty()
            && self.controls.len() == before.controls.len()
            && self.unknown == before.unknown
            && self.inputs == before.inputs
            && self
                .controls
                .iter()
                .zip(&before.controls)
                .all(|(after, old)| after.device == old.device && after.element == old.element)
    }

    fn confirmed(&self, before: &Self, mute: bool) -> bool {
        self.same_controls(before) && self.controls.iter().all(|c| c.muted == mute)
    }

    fn partial_mute(&self, before: &Self, writes: &[Write]) -> bool {
        if self.state() != State::Mixed || !self.same_controls(before) {
            return false;
        }
        // Only a change we requested and actually observed can enable undo.
        // An unchanged Mixed result must keep the next action as mute.
        let mut changed = false;
        for (i, (after, old)) in self.controls.iter().zip(&before.controls).enumerate() {
            if after.muted != old.muted {
                if !after.muted || writes.get(i) != Some(&Write::Sent) {
                    return false;
                }
                changed = true;
            }
        }
        changed
    }

    fn same_live_inputs(&self, current: &Self) -> bool {
        self.state() == State::Live && self == current
    }
}

fn channels(stream: u32) -> Option<std::ops::Range<u32>> {
    let first = scalar(stream, &Address::new(b"schn", GLOBAL, 0))?;
    let mut description = [Format::default()];
    // SAFETY: the virtual format is a C AudioStreamBasicDescription composed
    // entirely of f64 and UInt32 fields.
    unsafe { read(stream, &Address::new(b"sfmt", GLOBAL, 0), &mut description)? }
    let count = description[0].channels_per_frame;
    if first == 0 || !(1..=4096).contains(&count) {
        return None;
    }
    Some(first..first.checked_add(count)?)
}

thread_local! {
    static LAST: RefCell<Option<Snapshot>>=const{RefCell::new(None)};
    static GENERATION: Cell<u64>=const{Cell::new(0)};
    // Some virtual drivers report success, yet ignore the write. Only the
    // exact partial result of our own mute may be undone by the next press.
    static PARTIAL: RefCell<Option<Snapshot>>=const{RefCell::new(None)};
}

pub fn generation() -> u64 {
    GENERATION.get()
}

pub fn reset() {
    LAST.take();
    PARTIAL.take();
}

pub fn state() -> State {
    observe(Snapshot::collect())
}

fn observe(now: Snapshot) -> State {
    let state = PARTIAL.with_borrow_mut(|partial| {
        if partial.as_ref() == Some(&now) {
            State::PartialMuted
        } else {
            *partial = None;
            now.state()
        }
    });
    if LAST.take().is_none_or(|old| old != now) {
        GENERATION.set(generation().wrapping_add(1));
    }
    LAST.set(Some(now));
    state
}

// A Teams rescan can take hundreds of milliseconds after HAL readback.
// Require the same live controls and input identities before pressing AX.
pub fn still_live() -> bool {
    let current = Snapshot::collect();
    LAST.with_borrow(|last| {
        last.as_ref()
            .is_some_and(|confirmed| confirmed.same_live_inputs(&current))
    })
}

fn transport(device: u32) -> &'static str {
    match &scalar(device, &Address::new(b"tran", GLOBAL, 0))
        .unwrap_or_default()
        .to_be_bytes()
    {
        b"usb " => "USB",
        b"bltn" => "built-in",
        b"blue" | b"blea" => "Bluetooth",
        b"grup" => "aggregate",
        b"virt" => "virtual",
        b"thun" => "Thunderbolt",
        b"ccwd" | b"ccwl" => "continuity",
        _ => "other",
    }
}

pub fn diagnose() {
    let (snapshot, ignored) = Snapshot::collect_with_exclusions();
    println!(
        "Core Audio: {} monitored, {} unknown or incomplete ({:?})",
        snapshot.inputs.len(),
        snapshot.unknown,
        snapshot.state()
    );
    if ignored > 0 {
        println!("  {TEAMS_AUDIO}: ignored (virtual)");
    }
    for input in snapshot.inputs {
        let controls = snapshot
            .controls
            .iter()
            .filter(|c| c.device == input.device);
        let muted = controls.clone().filter(|c| c.muted).count();
        println!(
            "  {} input: {} writable, {muted} muted, {} unavailable",
            transport(input.device),
            controls.count(),
            input.missing
        );
    }
}

pub const READBACK_DELAY: Duration = Duration::from_millis(40);

pub fn set(expected: State, mute: bool, still_valid: impl Fn() -> bool) -> bool {
    let Some(shown) = LAST.take() else {
        return false;
    };
    let before = Snapshot::collect();
    if !before.authorized(&shown, expected, mute) {
        return false;
    }
    PARTIAL.take();
    // A failing device must not prevent the remaining inputs from being muted.
    let mut writes = Vec::with_capacity(before.controls.len());
    for control in &before.controls {
        if !mute
            && !before.inputs.iter().any(|i| {
                i.device == control.device && i.uid.is_some() && i.uid == Uid::get(control.device)
            })
        {
            return false;
        }
        writes.push(control.apply(mute, &still_valid));
    }
    // Drivers may apply writes asynchronously. Only read back; never reissue.
    for _ in 0..6 {
        thread::sleep(READBACK_DELAY);
        let after = Snapshot::collect();
        if after.confirmed(&before, mute) {
            observe(after);
            return !writes.contains(&Write::Failed);
        }
    }
    let after = Snapshot::collect();
    if mute && after.partial_mute(&before, &writes) {
        PARTIAL.set(Some(after));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    fn snapshot(values: &[bool], unknown: usize) -> Snapshot {
        Snapshot {
            inputs: Vec::new(),
            unknown,
            controls: values
                .iter()
                .enumerate()
                .map(|(i, &muted)| Control {
                    device: i as u32 + 10,
                    element: 0,
                    muted,
                })
                .collect(),
        }
    }
    #[test]
    fn only_teams_virtual_audio_is_excluded() {
        let teams = || Some(NSString::from_str(TEAMS_AUDIO));
        assert!(ignored_input(Some(VIRTUAL), teams));
        assert!(!ignored_input(Some(u32::from_be_bytes(*b"usb ")), teams));
        assert!(!ignored_input(None, teams));
        assert!(!ignored_input(Some(VIRTUAL), || None));
        assert!(!ignored_input(Some(VIRTUAL), || Some(NSString::from_str(
            "Microsoft Teams Audio Backup"
        ))));
    }

    #[test]
    #[ignore = "run alone because peak RSS is process-wide"]
    fn virtual_name_stress() {
        // Darwin reports ru_maxrss in bytes. Run on a worker without an
        // enclosing pool, just like Core Audio polling after the Teams scan.
        fn peak() -> i64 {
            // SAFETY: getrusage initializes the struct on success.
            unsafe {
                let mut usage = std::mem::MaybeUninit::uninit();
                assert_eq!(libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()), 0);
                usage.assume_init().ru_maxrss
            }
        }
        thread::spawn(|| {
            let check = || {
                assert!(!ignored_input(Some(VIRTUAL), || Some(NSString::from_str(
                    "Звуковий пристрій 🎤"
                ))));
            };
            for _ in 0..1_000 {
                check();
            }
            let start = peak();
            for _ in 0..200_000 {
                check();
            }
            let growth = peak() - start;
            println!("peak RSS growth over 200,000 comparisons = {growth} bytes");
            assert!(growth < 8 * 1024 * 1024);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn supported_inputs_do_not_hide_unknowns() {
        assert_eq!(snapshot(&[], 0).state(), State::Unavailable);
        assert_eq!(snapshot(&[], 1).state(), State::Unavailable);
        assert_eq!(snapshot(&[false, false], 0).state(), State::Live);
        assert_eq!(snapshot(&[true, false], 1).state(), State::Mixed);
        assert_eq!(snapshot(&[true, true], 1).state(), State::PartialMuted);
        assert_eq!(snapshot(&[true, true], 0).state(), State::Muted);
    }
    #[test]
    fn refuses_unmute_after_hotplug_or_missing_identity() {
        use core_foundation_sys::string::{CFStringCreateWithCString, kCFStringEncodingUTF8};
        let fake = |uid: &std::ffi::CStr| {
            let mut observed = snapshot(&[true], 0);
            // SAFETY: uid is NUL-terminated and the created string is owned by Uid.
            let name = unsafe {
                CFStringCreateWithCString(ptr::null(), uid.as_ptr(), kCFStringEncodingUTF8)
            };
            assert!(!name.is_null());
            observed.inputs.push(Input {
                device: 10,
                uid: Some(Uid(name.cast())),
                missing: 0,
            });
            observed
        };
        let shown = fake(c"input-a");
        let mut actual = fake(c"input-a");
        assert!(actual.authorized(&shown, State::Muted, false));
        actual.controls[0].device = 42;
        assert!(!actual.authorized(&shown, State::Muted, false));
        actual = fake(c"input-b");
        assert!(!actual.authorized(&shown, State::Muted, false));
        actual.inputs[0].uid = None;
        assert!(!actual.authorized(&actual, State::Muted, false));
        let mixed = snapshot(&[false, true], 0);
        assert!(!mixed.authorized(&mixed, State::Mixed, false));
        assert!(mixed.authorized(&mixed, State::Mixed, true));
        let mut partial = fake(c"input-a");
        partial.controls.push(Control {
            device: 10,
            element: 1,
            muted: false,
        });
        assert!(!partial.authorized(&partial, State::PartialMuted, false));
        PARTIAL.set(Some(partial));
        let mut same = fake(c"input-a");
        same.controls.push(Control {
            device: 10,
            element: 1,
            muted: false,
        });
        assert!(same.authorized(&same, State::PartialMuted, false));
        same.controls[1].element = 2;
        assert!(!same.authorized(&same, State::PartialMuted, false));
        PARTIAL.take();
    }

    #[test]
    fn reconnect_forgets_partial_mute_undo_even_if_the_snapshot_matches() {
        let mixed = || snapshot(&[true, false], 0);
        PARTIAL.set(Some(mixed()));
        assert_eq!(observe(mixed()), State::PartialMuted);
        let previous = generation();
        reset();
        assert_eq!(observe(mixed()), State::Mixed);
        assert_ne!(generation(), previous);
    }

    #[test]
    fn only_a_verified_partial_mute_can_change_the_next_press() {
        use Write::*;
        let mixed = snapshot(&[true, false, false], 0);
        for outcome in [Failed, Sent, Unchanged] {
            assert!(!mixed.partial_mute(&mixed, &[Unchanged, outcome, outcome]));
        }
        let mut partial = snapshot(&[true, true, false], 0);
        let writes = [Unchanged, Sent, Failed];
        assert!(partial.partial_mute(&mixed, &writes));
        assert!(!partial.partial_mute(&mixed, &[Unchanged, Failed, Failed]));
        assert!(!partial.partial_mute(&mixed, &[Unchanged, Unchanged, Failed]));
        partial.controls[1].element += 1;
        assert!(!partial.partial_mute(&mixed, &writes));
        let reversed = snapshot(&[false, true, false], 0);
        assert!(!reversed.partial_mute(&mixed, &writes));
    }

    #[test]
    fn confirmation_requires_same_inputs_and_every_channel() {
        let mut before = snapshot(&[false, false], 1);
        before.controls[1].device = 10;
        before.controls[0].element = 1;
        before.controls[1].element = 2;
        let mut after = snapshot(&[true, true], 1);
        assert!(!after.confirmed(&before, true));
        after.controls = before.controls.clone();
        after.controls[0].muted = true;
        assert!(!after.confirmed(&before, true));
        after.controls[1].muted = true;
        assert!(after.confirmed(&before, true));
        after.unknown += 1;
        assert!(!after.confirmed(&before, true));
    }

    #[test]
    fn teams_unmute_requires_the_exact_live_inputs_after_ax_scan() {
        let confirmed = snapshot(&[false], 0);
        let mut current = snapshot(&[false], 0);
        assert!(confirmed.same_live_inputs(&current));
        current.controls[0].device += 1;
        assert!(!confirmed.same_live_inputs(&current));
        assert!(!confirmed.same_live_inputs(&snapshot(&[false, false], 0)));
        assert!(!confirmed.same_live_inputs(&snapshot(&[true], 0)));
        let muted = snapshot(&[true], 0);
        assert!(!muted.same_live_inputs(&muted));
    }
}
