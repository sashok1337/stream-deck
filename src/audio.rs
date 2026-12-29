//! Core Audio HAL input mute controls only. Never starts audio I/O, changes a
//! volume or default device, or sends a property to the output scope.
use core_foundation_sys::base::{CFEqual, CFRelease, CFTypeRef};
use objc2::rc::Retained;
use objc2_foundation::{NSString, ns_string};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    ffi::c_void,
    ptr,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant, SystemTime},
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
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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

type Listener = extern "C" fn(u32, u32, *const Address, *mut c_void) -> i32;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectAddPropertyListener(
        id: u32,
        addr: &Address,
        listener: Listener,
        context: *mut c_void,
    ) -> i32;
    fn AudioObjectRemovePropertyListener(
        id: u32,
        addr: &Address,
        listener: Listener,
        context: *mut c_void,
    ) -> i32;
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
    Cancelled,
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
    fn apply(self, mute: bool, still_valid: impl FnOnce() -> bool) -> Write {
        let current = Self::inspect(self.device, self.element);
        // The HAL checks above can block, even across a sleep.
        if !still_valid() {
            return Write::Cancelled;
        }
        let Some(current) = current else {
            return Write::Failed;
        };
        if current.muted == mute {
            return Write::Unchanged;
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
        Self::discover(|_, _| {}).0
    }

    fn discover(mut watch: impl FnMut(u32, Address)) -> (Self, usize) {
        let mut result = Self::default();
        let mut ignored = 0;
        let Some(devices) = ids(SYSTEM, Address::new(b"dev#", GLOBAL, 0)) else {
            result.unknown = 1;
            return (result, ignored);
        };
        for device in devices {
            let streams = ids(device, Address::new(b"stm#", INPUT, 0));
            // An output-only device can acquire an input without changing dev#.
            watch(device, Address::new(b"stm#", INPUT, 0));
            if streams.as_ref().is_some_and(Vec::is_empty) {
                continue;
            }
            if ignored_input(scalar(device, &Address::new(b"tran", GLOBAL, 0)), || {
                device_name(device)
            }) {
                ignored += 1;
                continue;
            }
            watch(device, Address::new(b"livn", GLOBAL, 0));
            watch(device, Address::new(b"ctrl", GLOBAL, 0));
            if let Some(streams) = &streams {
                for &stream in streams {
                    watch(stream, Address::new(b"schn", GLOBAL, 0));
                    watch(stream, Address::new(b"sfmt", GLOBAL, 0));
                }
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

// The single live microphone worker owns all registrations. HAL may call
// back during teardown, so never pass it a pointer into worker state.
static CHANGED: AtomicBool = AtomicBool::new(false);

extern "C" fn changed(_: u32, _: u32, _: *const Address, _: *mut c_void) -> i32 {
    CHANGED.store(true, Ordering::Release);
    0
}

// A service restart invalidates HAL registrations. A device-list change
// can also recycle IDs before we next observe the list. Neither callback
// touches worker memory or calls back into HAL.
static INVALIDATED: AtomicBool = AtomicBool::new(false);

extern "C" fn invalidated(_: u32, _: u32, _: *const Address, _: *mut c_void) -> i32 {
    INVALIDATED.store(true, Ordering::Release);
    0
}

pub fn current() -> bool {
    !INVALIDATED.load(Ordering::Acquire)
}

type Property = (u32, Address);

fn register((id, addr): Property, add: bool) -> bool {
    let callback: Listener = if id == SYSTEM { invalidated } else { changed };
    // SAFETY: HAL copies the address. Both callbacks have static lifetime,
    // with the same null client data for registration and removal.
    unsafe {
        let update = if add {
            AudioObjectAddPropertyListener
        } else {
            AudioObjectRemovePropertyListener
        };
        update(id, &addr, callback, ptr::null_mut()) == 0
    }
}

#[derive(Default)]
struct Subscriptions {
    active: BTreeSet<Property>,
    failed: BTreeMap<Property, Instant>,
}

impl Subscriptions {
    fn sync(
        &mut self,
        wanted: &BTreeSet<Property>,
        now: Instant,
        mut update: impl FnMut(Property, bool) -> bool,
    ) -> bool {
        self.active.retain(|&pair| {
            if wanted.contains(&pair) {
                return true;
            }
            // A disconnected device may already be gone.
            update(pair, false);
            false
        });
        self.failed.retain(|p, _| wanted.contains(p));
        for &pair in wanted {
            if self.active.contains(&pair) || self.failed.get(&pair).is_some_and(|at| now < *at) {
                continue;
            }
            if update(pair, true) {
                self.active.insert(pair);
                self.failed.remove(&pair);
                // Close the discovery/registration race on the next tick.
                CHANGED.store(true, Ordering::Release);
            } else {
                if self.failed.is_empty() {
                    eprintln!("Core Audio notification unavailable. Using full microphone scans.");
                }
                self.failed.insert(pair, now + Duration::from_secs(30));
            }
        }
        self.failed.is_empty()
    }
}

#[derive(Default)]
pub struct Watcher {
    listeners: Subscriptions,
    verified: Option<(SystemTime, u64, State)>,
}

impl Watcher {
    fn invalidate(&mut self, update: impl FnMut(Property, bool) -> bool) {
        self.listeners
            .sync(&BTreeSet::new(), Instant::now(), update);
        self.verified = None;
        reset();
    }

    fn recheck(
        &self,
        now: SystemTime,
        read_mute: impl Fn(&Control) -> Option<u32>,
    ) -> Option<State> {
        let (start, devices, state) = self.verified?;
        // Do not renew a muted indication indefinitely from known controls.
        // Leave headroom for the next one-second display frame.
        let ttl = match state {
            State::Muted | State::PartialMuted => Duration::from_millis(800),
            _ => Duration::from_secs(4),
        };
        if devices != generation() || now.duration_since(start).ok()? >= ttl {
            return None;
        }
        // Even a driver that silently drops a mute event must not leave the
        // displayed state stale. Only skip topology and identity discovery.
        LAST.with_borrow(|last| {
            last.as_ref()?
                .controls
                .iter()
                .all(|c| read_mute(c) == Some(u32::from(c.muted)))
                .then_some(state)
        })
    }

    pub fn poll(&mut self, force: bool) -> State {
        let now = SystemTime::now();
        // Consume before scanning so events during a scan survive to the next tick.
        if INVALIDATED.swap(false, Ordering::AcqRel) {
            self.invalidate(register);
        }
        let dirty = CHANGED.swap(false, Ordering::AcqRel);
        if !dirty
            && !force
            && let Some(state) = self.recheck(now, |c| scalar(c.device, &Address::mute(c.element)))
        {
            return state;
        }
        let mut wanted = BTreeSet::from([
            (SYSTEM, Address::new(b"srst", GLOBAL, 0)),
            (SYSTEM, Address::new(b"dev#", GLOBAL, 0)),
        ]);
        let (snapshot, _) = Snapshot::discover(|id, addr| {
            wanted.insert((id, addr));
        });
        wanted.extend(
            snapshot
                .controls
                .iter()
                .map(|c| (c.device, Address::mute(c.element))),
        );
        let enumerated = !snapshot.inputs.is_empty() || snapshot.unknown == 0;
        let armed = enumerated && self.listeners.sync(&wanted, Instant::now(), register);
        let state = observe(snapshot);
        // If a driver rejects a listener, keep the original full scan cadence.
        self.verified = armed.then_some((now, generation(), state));
        state
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.listeners
            .sync(&BTreeSet::new(), Instant::now(), register);
    }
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
    let (snapshot, ignored) = Snapshot::discover(|_, _| {});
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
        if !still_valid() {
            return false;
        }
        let write = control.apply(mute, || {
            // Validate the device identity after the blocking control lookup,
            // as close as possible to the actual unmute.
            let authorized = mute
                || before.inputs.iter().any(|i| {
                    i.device == control.device
                        && i.uid.is_some()
                        && i.uid == Uid::get(control.device)
                });
            authorized && still_valid()
        });
        if write == Write::Cancelled {
            return false;
        }
        writes.push(write);
    }
    readback(
        &before,
        mute,
        &writes,
        still_valid,
        || thread::sleep(READBACK_DELAY),
        Snapshot::collect,
    )
}

fn readback(
    before: &Snapshot,
    mute: bool,
    writes: &[Write],
    still_valid: impl Fn() -> bool,
    mut wait: impl FnMut(),
    mut collect: impl FnMut() -> Snapshot,
) -> bool {
    // Drivers may apply writes asynchronously. Only read back; never reissue.
    if !still_valid() {
        return false;
    }
    for remaining in (0..6).rev() {
        wait();
        if !still_valid() {
            return false;
        }
        let after = collect();
        if !still_valid() {
            return false;
        }
        if after.confirmed(before, mute) {
            observe(after);
            return !writes.contains(&Write::Failed);
        }
        if remaining == 0 && mute && after.partial_mute(before, writes) {
            PARTIAL.set(Some(after));
        }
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
    fn subscription_failure_backs_off_and_recovery_clears_the_deadline() {
        let mut subscriptions = Subscriptions::default();
        let now = Instant::now();
        let wanted = BTreeSet::from([(42, Address::mute(0))]);
        assert!(!subscriptions.sync(&wanted, now, |_, add| !add));
        assert!(!subscriptions.sync(&wanted, now + Duration::from_secs(29), |_, _| panic!()));
        assert!(subscriptions.sync(&wanted, now + Duration::from_secs(30), |_, add| add));
        assert!(subscriptions.sync(&wanted, now, |_, _| panic!()));
        assert!(subscriptions.sync(&BTreeSet::new(), now, |_, add| !add));
        assert!(subscriptions.active.is_empty());
    }

    #[test]
    fn restart_rearms_reused_ids_and_forgets_the_old_mute_generation() {
        let start = SystemTime::now();
        let mut watcher = Watcher::default();
        let wanted = BTreeSet::from([(42, Address::mute(0))]);
        watcher.listeners.sync(&wanted, Instant::now(), |_, _| true);
        let state = observe(snapshot(&[true], 0));
        let old = generation();
        watcher.verified = Some((start, old, state));
        watcher.invalidate(|_, add| !add);
        assert!(watcher.verified.is_none());
        assert!(watcher.listeners.active.is_empty());
        assert!(LAST.with_borrow(Option::is_none));
        let mut calls = Vec::new();
        watcher.listeners.sync(&wanted, Instant::now(), |p, add| {
            calls.push((p.0, add));
            true
        });
        assert_eq!(calls, [(42, true)]);
        watcher.invalidate(|_, _| true);
        observe(snapshot(&[true], 0));
        assert_ne!(old, generation());
        reset();
    }

    #[test]
    fn missed_input_or_channel_addition_cannot_extend_muted_confidence() {
        let start = SystemTime::now();
        for unknown in [0, 1] {
            let state = observe(snapshot(&[true], unknown));
            let mut watcher = Watcher::default();
            watcher.verified = Some((start, generation(), state));
            let actual = snapshot(&[true, false], unknown);
            assert_eq!(actual.state(), State::Mixed);
            assert_eq!(
                watcher.recheck(start + Duration::from_millis(400), |_| Some(1)),
                Some(state)
            );
            assert_eq!(
                watcher.recheck(start + Duration::from_millis(800), |_| Some(1)),
                None
            );
            assert!(!LAST.with_borrow(|s| actual.authorized(s.as_ref().unwrap(), state, false)));
            reset();
        }
    }

    #[test]
    fn recheck_requires_fresh_topology_and_matching_mute_values() {
        let start = SystemTime::now();
        let state = observe(snapshot(&[true, false], 0));
        let mut watcher = Watcher::default();
        let same = |c: &Control| Some(u32::from(c.muted));
        assert_eq!(watcher.recheck(start, same), None);
        watcher.verified = Some((start, generation(), state));
        assert_eq!(watcher.recheck(start, same), Some(State::Mixed));
        assert_eq!(watcher.recheck(start, |_| None), None);
        assert_eq!(watcher.recheck(start, |_| Some(1)), None);
        assert_eq!(watcher.recheck(start + Duration::from_secs(4), same), None);
        assert_eq!(watcher.recheck(start - Duration::from_secs(1), same), None);
        observe(snapshot(&[true], 0));
        assert_eq!(watcher.recheck(start, same), None);
        reset();
    }

    #[test]
    #[ignore = "read-only check against the current Mac's Core Audio devices"]
    fn live_listeners() {
        let mut watcher = Watcher::default();
        watcher.poll(false);
        assert!(watcher.verified.is_some());
        let count = watcher.listeners.active.len();
        assert!(count > 0);
        watcher.poll(false);
        let start = watcher.verified.unwrap().0;
        assert_eq!(watcher.listeners.active.len(), count);
        thread::sleep(Duration::from_millis(20));
        watcher.poll(false);
        assert_eq!(watcher.verified.unwrap().0, start);
        changed(0, 0, ptr::null(), ptr::null_mut());
        watcher.poll(false);
        assert!(watcher.verified.unwrap().0 > start);
        let previous = generation();
        invalidated(0, 0, ptr::null(), ptr::null_mut());
        assert!(!current());
        watcher.poll(false);
        assert!(watcher.verified.is_some());
        assert_ne!(generation(), previous);
        assert_eq!(watcher.listeners.active.len(), count);
        eprintln!(
            "Verified {count} Core Audio listeners, including re-registration after simulated invalidation"
        );
    }

    #[test]
    fn cancelled_readback_stops_before_hal_poll_or_publication() {
        let before = snapshot(&[false], 0);
        for cancel_while_waiting in [true, false] {
            reset();
            let valid = Cell::new(true);
            assert!(!readback(
                &before,
                true,
                &[Write::Sent],
                || valid.get(),
                || valid.set(!cancel_while_waiting),
                || {
                    assert!(valid.replace(false), "polled after cancellation");
                    snapshot(&[true], 0)
                }
            ));
            assert!(LAST.take().is_none());
            assert!(PARTIAL.take().is_none());
        }
    }

    #[test]
    fn partial_readback_uses_the_last_delayed_sample() {
        reset();
        let mut reads = 0;
        assert!(!readback(
            &snapshot(&[false, false], 0),
            true,
            &[Write::Sent, Write::Failed],
            || true,
            || {},
            || {
                reads += 1;
                snapshot(&[reads == 6, false], 0)
            }
        ));
        assert_eq!(reads, 6);
        assert!(PARTIAL.take().is_some());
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
