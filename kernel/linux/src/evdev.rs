// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `/dev/input/eventN`: the input devices (`kernel::input`), as Linux's
//! evdev offers them.
//!
//! Each open file is a client with a queue of events (`struct
//! input_event`: a `timeval` on the client's clock, type, code, value; 24
//! bytes on 64-bit machines). A read returns whole frames only, the
//! events up to the last report. When the queue overflows, what was not
//! read is dropped and replaced by `SYN_DROPPED`, so a program knows to
//! read the state again (`EVIOCGKEY`, `EVIOCGSW`). A write injects events
//! into the device, as if it had sent them. A client that grabs the device
//! (`EVIOCGRAB`) is the only one to get its events.
//!
//! Events are queued and readers woken from the reporting driver's
//! interrupt handler: nothing here sleeps on that path.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use kernel::input::{
    self, AbsInfo, EV_ABS, EV_FF, EV_KEY, EV_LED, EV_MAX, EV_MSC, EV_REL, EV_SND, EV_SW, EV_SYN,
    InputDevice, InputValue, SYN_DROPPED, SYN_REPORT,
};
use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Metadata, Result};

use crate::file::{File, Readiness};

/// The device major of input devices.
pub const INPUT_MAJOR: u32 = 13;
/// The minor of `event0`.
pub const EVDEV_MINOR_BASE: u32 = 64;
/// How many `eventN` there can be.
pub const EVDEV_MINORS: u32 = 32;

/// The size of `struct input_event` on 64-bit machines.
pub const EVENT_SIZE: usize = 24;
/// What `EVIOCGVERSION` reports.
const EV_VERSION: i32 = 0x010001;
/// How many events a client's queue holds at least, Linux's
/// `EVDEV_MIN_BUFFER_SIZE`; one slot stays free, as in Linux's ring.
const MIN_BUFFER_SIZE: usize = 64;
/// And how many of the device's frames, `EVDEV_BUF_PACKETS`.
const BUFFER_PACKETS: usize = 8;

/// The ioctl requests with a fixed size.
pub const EVIOCGVERSION: u32 = 0x8004_4501;
pub const EVIOCGID: u32 = 0x8008_4502;
pub const EVIOCGREP: u32 = 0x8008_4503;
pub const EVIOCSREP: u32 = 0x4008_4503;
pub const EVIOCGKEYCODE: u32 = 0x8008_4504;
pub const EVIOCGKEYCODE_V2: u32 = 0x8028_4504;
pub const EVIOCSKEYCODE: u32 = 0x4008_4504;
pub const EVIOCSKEYCODE_V2: u32 = 0x4028_4504;
pub const EVIOCRMFF: u32 = 0x4004_4581;
pub const EVIOCGEFFECTS: u32 = 0x8004_4584;
pub const EVIOCGRAB: u32 = 0x4004_4590;
pub const EVIOCREVOKE: u32 = 0x4004_4591;
pub const EVIOCSCLOCKID: u32 = 0x4004_45a0;

/// The numbers of the requests whose size is the caller's buffer.
const NR_GNAME: u32 = 0x06;
const NR_GPHYS: u32 = 0x07;
const NR_GUNIQ: u32 = 0x08;
const NR_GPROP: u32 = 0x09;
const NR_GMTSLOTS: u32 = 0x0a;
const NR_GKEY: u32 = 0x18;
const NR_GLED: u32 = 0x19;
const NR_GSND: u32 = 0x1a;
const NR_GSW: u32 = 0x1b;
const NR_GBIT: u32 = 0x20;
const NR_GABS: u32 = 0x40;
const NR_SABS: u32 = 0xc0;

/// The highest code of each type, for the size of its bitmap.
const ABS_MAX: usize = 0x3f;
const FF_MAX: usize = 0x7f;
const INPUT_PROP_MAX: usize = 0x1f;

/// Whether `request` is `EVIOCGMTSLOTS`, of any size.
pub fn is_mt_request(request: u32) -> bool {
    request & 0xc000_ffff == 0x8000_0000 | u32::from(b'E') << 8 | NR_GMTSLOTS
}

/// The clocks a client's event times can be on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Clock {
    Realtime,
    Monotonic,
    Boottime,
}

/// What a client has queued.
struct Queue {
    /// Events, oldest first, as `struct input_event`.
    events: VecDeque<[u8; EVENT_SIZE]>,
    /// How many of them form whole frames, which a read may return.
    packet: usize,
    /// How many there can be.
    size: usize,
    clock: Clock,
    revoked: bool,
}

/// An open `/dev/input/eventN`.
pub struct EvdevFile {
    /// Which client it is, for the grab.
    id: u64,
    key: usize,
    /// N.
    number: u32,
    device: Arc<InputDevice>,
    queue: SpinLock<Queue>,
}

/// The open clients, by the device's index.
static CLIENTS: SpinLock<BTreeMap<u32, Vec<Weak<EvdevFile>>>> = SpinLock::new(BTreeMap::new());
/// The client that grabbed each device, by the device's index.
static GRABS: SpinLock<BTreeMap<u32, u64>> = SpinLock::new(BTreeMap::new());
static NEXT_CLIENT: AtomicU64 = AtomicU64::new(1);
/// The devices that are registered, by the N of their `eventN`: the lowest
/// that is free, while an index is never used again.
static PRESENT: SpinLock<BTreeMap<u32, Arc<InputDevice>>> = SpinLock::new(BTreeMap::new());

/// What to call when a device came or went.
static LISTENER: SpinLock<Option<fn()>> = SpinLock::new(None);

struct Evdev;

static EVDEV: Evdev = Evdev;

/// Receive the input devices' events.
pub fn init() {
    input::register_handler(&EVDEV);
}

/// Have `listener` called on the system work queue whenever a device came or
/// went.
pub fn set_listener(listener: fn()) {
    *LISTENER.lock() = Some(listener);
}

fn changed() {
    // Whoever reports the change may not wait.
    if let Some(listener) = *LISTENER.lock()
        && kernel::workqueue::system()
            .try_spawn(kernel::alloc::flags::GFP_KERNEL, listener)
            .is_err()
    {
        kestrel_core::warn!("evdev: no memory to tell of a change");
    }
}

/// The N of `device`'s `eventN`, if it has one.
pub fn number(device: &InputDevice) -> Option<u32> {
    let present = PRESENT.lock();
    let mut entries = present.iter();
    entries
        .find(|(_, other)| other.index() == device.index())
        .map(|(number, _)| *number)
}

/// The numbers of the devices that have an `eventN`.
pub fn devices() -> Vec<u32> {
    PRESENT.lock().keys().copied().collect()
}

/// `struct input_event` for `value` at `time` on `clock`.
fn encode(value: InputValue, time: Duration) -> [u8; EVENT_SIZE] {
    let mut event = [0u8; EVENT_SIZE];
    event[0..8].copy_from_slice(&(time.as_secs() as i64).to_le_bytes());
    event[8..16].copy_from_slice(&i64::from(time.subsec_micros()).to_le_bytes());
    event[16..18].copy_from_slice(&value.r#type.to_le_bytes());
    event[18..20].copy_from_slice(&value.code.to_le_bytes());
    event[20..24].copy_from_slice(&value.value.to_le_bytes());
    event
}

fn decode(event: &[u8]) -> InputValue {
    InputValue {
        r#type: u16::from_le_bytes([event[16], event[17]]),
        code: u16::from_le_bytes([event[18], event[19]]),
        value: i32::from_le_bytes([event[20], event[21], event[22], event[23]]),
    }
}

/// The time `monotonic` on `clock`.
fn on_clock(clock: Clock, monotonic: Duration) -> Duration {
    match clock {
        Clock::Realtime => crate::process::realtime_base() + monotonic,
        // No suspend: the boot clock is the monotonic one.
        Clock::Monotonic | Clock::Boottime => monotonic,
    }
}

impl Queue {
    /// `__pass_event`: queue one event; on overflow keep only
    /// `SYN_DROPPED` and the newest.
    fn pass(&mut self, value: InputValue, monotonic: Duration) {
        let time = on_clock(self.clock, monotonic);
        self.events.push_back(encode(value, time));
        if self.events.len() >= self.size {
            let newest = self.events.pop_back();
            self.events.clear();
            let dropped = InputValue {
                r#type: EV_SYN,
                code: SYN_DROPPED,
                value: 0,
            };
            self.events.push_back(encode(dropped, time));
            self.events.extend(newest);
            self.packet = 0;
        }
        if value.r#type == EV_SYN && value.code == SYN_REPORT {
            self.packet = self.events.len();
        }
    }

    /// `__evdev_flush_queue`: drop the queued events of `type`, and the
    /// reports that end frames left empty.
    fn flush(&mut self, r#type: u16) {
        let mut kept = VecDeque::new();
        let mut num = 0;
        self.packet = 0;
        for event in self.events.drain(..) {
            let value = decode(&event);
            let is_report = value.r#type == EV_SYN && value.code == SYN_REPORT;
            if value.r#type == r#type || (is_report && num == 0) {
                continue;
            }
            kept.push_back(event);
            num += 1;
            if is_report {
                num = 0;
                self.packet = kept.len();
            }
        }
        self.events = kept;
    }

    /// `evdev_queue_syn_dropped`, as a clock change does it.
    fn queue_syn_dropped(&mut self) {
        let dropped = InputValue {
            r#type: EV_SYN,
            code: SYN_DROPPED,
            value: 0,
        };
        let time = on_clock(self.clock, kestrel_core::time::now());
        self.events.clear();
        self.events.push_back(encode(dropped, time));
        self.packet = self.events.len();
    }
}

impl input::Handler for Evdev {
    fn connect(&self, device: &Arc<InputDevice>) {
        {
            let mut present = PRESENT.lock();
            let free = (0..EVDEV_MINORS).find(|number| !present.contains_key(number));
            let Some(number) = free else {
                return;
            };
            present.insert(number, device.clone());
        }
        changed();
    }

    fn disconnect(&self, device: &Arc<InputDevice>) {
        PRESENT
            .lock()
            .retain(|_, other| other.index() != device.index());
        GRABS.lock().remove(&device.index());
        CLIENTS.lock().remove(&device.index());
        crate::poll::notify();
        changed();
    }

    fn events(&self, device: &InputDevice, frame: &[InputValue], time: Duration) {
        let grab = GRABS.lock().get(&device.index()).copied();
        let clients: Vec<Arc<EvdevFile>> = CLIENTS
            .lock()
            .get(&device.index())
            .map(|clients| clients.iter().filter_map(Weak::upgrade).collect())
            .unwrap_or_default();
        let clients: Vec<Arc<EvdevFile>> = clients
            .into_iter()
            .filter(|client| grab.is_none_or(|id| id == client.id))
            .collect();
        for client in &clients {
            let mut queue = client.queue.lock();
            for value in frame {
                queue.pass(*value, time);
            }
            drop(queue);
            crate::poll::notify_on(client.key);
        }
    }
}

/// Open `/dev/input/event<number>`.
pub fn open(number: u32) -> Result<Arc<dyn File>> {
    let device = PRESENT.lock().get(&number).cloned().ok_or(Errno::ENODEV)?;
    // evdev_compute_buffer_size.
    let size = (device.events_per_packet() * BUFFER_PACKETS)
        .max(MIN_BUFFER_SIZE)
        .next_power_of_two();
    let client = Arc::new(EvdevFile {
        id: NEXT_CLIENT.fetch_add(1, Ordering::Relaxed),
        key: crate::poll::new_key(),
        number,
        device,
        queue: SpinLock::new(Queue {
            events: VecDeque::new(),
            packet: 0,
            size,
            clock: Clock::Realtime,
            revoked: false,
        }),
    });
    let mut clients = CLIENTS.lock();
    let list = clients.entry(client.device.index()).or_default();
    list.retain(|client| client.strong_count() > 0);
    list.push(Arc::downgrade(&client));
    Ok(client)
}

/// `bits_to_user`: the bitmap up to bit `max`, cut to `size` bytes.
fn bits(bytes: Vec<u8>, max: usize, size: usize) -> Vec<u8> {
    let len = (max + 1).div_ceil(64) * 8;
    let mut bytes = bytes;
    bytes.resize(len, 0);
    bytes.truncate(size);
    bytes
}

/// `str_to_user`: the string with its terminating NUL, cut to `size`
/// bytes; `ENOENT` if there is none.
fn string(text: Option<&kernel::str::CStr>, size: usize) -> Result<Vec<u8>> {
    let mut bytes = text.ok_or(Errno::ENOENT)?.to_bytes_with_nul().to_vec();
    bytes.truncate(size);
    Ok(bytes)
}

impl EvdevFile {
    /// The N of `eventN`.
    pub fn number(&self) -> u32 {
        self.number
    }

    fn exists(&self) -> bool {
        PRESENT
            .lock()
            .get(&self.number)
            .is_some_and(|device| Arc::ptr_eq(device, &self.device))
            && !self.queue.lock().revoked
    }

    /// Let go of the device if this client grabbed it.
    fn ungrab(&self) -> bool {
        let mut grabs = GRABS.lock();
        let number = self.device.index();
        if grabs.get(&number) == Some(&self.id) {
            grabs.remove(&number);
            true
        } else {
            false
        }
    }

    /// Answer `request`: `input` is what the program passed for a request
    /// that writes, `argument` the request's argument itself (`EVIOCGRAB`
    /// and `EVIOCREVOKE` take a value, not a pointer). Gives what to copy
    /// back and the call's result.
    pub fn ioctl(&self, request: u32, input: &[u8], argument: u64) -> Result<(Vec<u8>, u64)> {
        if !self.exists() {
            return Err(Errno::ENODEV);
        }
        let device = &self.device;
        let int = |input: &[u8]| -> Result<i32> {
            Ok(i32::from_le_bytes(
                input
                    .get(..4)
                    .ok_or(Errno::EFAULT)?
                    .try_into()
                    .map_err(|_| Errno::EFAULT)?,
            ))
        };
        match request {
            EVIOCGVERSION => return Ok((EV_VERSION.to_le_bytes().to_vec(), 0)),
            EVIOCGID => {
                let id = device.id();
                let bytes = [id.bustype, id.vendor, id.product, id.version]
                    .iter()
                    .flat_map(|field| field.to_le_bytes())
                    .collect();
                return Ok((bytes, 0));
            }
            EVIOCGREP => {
                let (delay, period) = device.autorepeat().ok_or(Errno::ENOSYS)?;
                let times = [delay.to_le_bytes(), period.to_le_bytes()];
                return Ok((times.concat(), 0));
            }
            EVIOCSREP => {
                device.autorepeat().ok_or(Errno::ENOSYS)?;
                let period = int(input.get(4..).ok_or(Errno::EFAULT)?)?;
                device
                    .set_autorepeat(int(input)?, period)
                    .map_err(|_| Errno::ENOSYS)?;
                return Ok((Vec::new(), 0));
            }
            // No keymap or force feedback.
            EVIOCGKEYCODE | EVIOCGKEYCODE_V2 | EVIOCSKEYCODE | EVIOCSKEYCODE_V2 | EVIOCRMFF => {
                return Err(Errno::EINVAL);
            }
            EVIOCGEFFECTS => return Ok((0i32.to_le_bytes().to_vec(), 0)),
            EVIOCGRAB => {
                if argument == 0 {
                    return match self.ungrab() {
                        true => Ok((Vec::new(), 0)),
                        false => Err(Errno::EINVAL),
                    };
                }
                let mut grabs = GRABS.lock();
                if grabs.contains_key(&device.index()) {
                    return Err(Errno::EBUSY);
                }
                grabs.insert(device.index(), self.id);
                return Ok((Vec::new(), 0));
            }
            EVIOCREVOKE => {
                if argument != 0 {
                    return Err(Errno::EINVAL);
                }
                self.ungrab();
                self.queue.lock().revoked = true;
                crate::poll::notify();
                return Ok((Vec::new(), 0));
            }
            EVIOCSCLOCKID => {
                let clock = match int(input)? {
                    0 => Clock::Realtime,
                    1 => Clock::Monotonic,
                    7 => Clock::Boottime,
                    _ => return Err(Errno::EINVAL),
                };
                let mut queue = self.queue.lock();
                if queue.clock != clock {
                    queue.clock = clock;
                    // Times on two clocks must not mix in one queue.
                    if !queue.events.is_empty() {
                        queue.queue_syn_dropped();
                    }
                }
                return Ok((Vec::new(), 0));
            }
            _ => {}
        }
        let size = (request >> 16 & 0x3fff) as usize;
        let nr = request & 0xff;
        if request >> 8 & 0xff != u32::from(b'E') {
            return Err(Errno::EINVAL);
        }
        // An axis, `EVIOCGABS(axis)` and `EVIOCSABS(axis)`: as much of
        // `struct input_absinfo` as the caller's size covers.
        let axis = (nr & ABS_MAX as u32) as u16;
        match (request >> 30, nr & !(ABS_MAX as u32)) {
            (2, NR_GABS) => {
                let info = device.abs_info(axis).ok_or(Errno::EINVAL)?;
                let bytes = info.to_bytes();
                return Ok((bytes[..size.min(bytes.len())].to_vec(), 0));
            }
            (1, NR_SABS) => {
                let given = input.get(..size.min(AbsInfo::SIZE)).ok_or(Errno::EFAULT)?;
                let mut info = AbsInfo::from_bytes(given);
                if size < AbsInfo::SIZE {
                    info.resolution = 0;
                }
                device.set_abs_info(axis, info).map_err(|_| Errno::EINVAL)?;
                return Ok((Vec::new(), 0));
            }
            _ => {}
        }
        // The requests whose size is the caller's buffer.
        if request >> 30 != 2 {
            return Err(Errno::EINVAL);
        }
        let reply = |bytes: Vec<u8>| -> Result<(Vec<u8>, u64)> {
            let len = bytes.len() as u64;
            Ok((bytes, len))
        };
        let state = |r#type: u16| -> Result<(Vec<u8>, u64)> {
            // evdev_handle_get_val: what is reported must not be
            // contradicted by what is still queued.
            let bitmap = device.state(r#type).ok_or(Errno::EINVAL)?;
            self.queue.lock().flush(r#type);
            let max = match r#type {
                EV_KEY => usize::from(input::KEY_MAX),
                EV_LED => usize::from(input::LED_MAX),
                EV_SND => usize::from(input::SND_MAX),
                _ => usize::from(input::SW_MAX),
            };
            reply(bits(bitmap.to_bytes(), max, size))
        };
        match nr {
            NR_GNAME => reply(string(Some(device.name()), size)?),
            NR_GPHYS => reply(string(device.phys(), size)?),
            NR_GUNIQ => reply(string(None, size)?),
            NR_GPROP => reply(bits(device.properties().to_bytes(), INPUT_PROP_MAX, size)),
            // evdev_handle_mt_request: `code`, then a value for each slot.
            NR_GMTSLOTS => {
                let code = input.get(..4).ok_or(Errno::EINVAL)?;
                let values = u16::try_from(int(code)?)
                    .ok()
                    .and_then(|code| device.mt_values(code))
                    .ok_or(Errno::EINVAL)?;
                let mut bytes = code.to_vec();
                bytes.extend(
                    values
                        .iter()
                        .take((size - 4) / 4)
                        .flat_map(|value| value.to_le_bytes()),
                );
                Ok((bytes, 0))
            }
            NR_GKEY => state(EV_KEY),
            NR_GLED => state(EV_LED),
            NR_GSND => state(EV_SND),
            NR_GSW => state(EV_SW),
            nr if (NR_GBIT..=NR_GBIT + u32::from(EV_MAX)).contains(&nr) => {
                let r#type = (nr - NR_GBIT) as u16;
                let (bytes, max) = match r#type {
                    0 => (device.capabilities(EV_SYN), usize::from(EV_MAX)),
                    EV_KEY => (device.capabilities(EV_KEY), usize::from(input::KEY_MAX)),
                    EV_REL => (device.capabilities(EV_REL), usize::from(input::REL_MAX)),
                    EV_ABS => (device.capabilities(EV_ABS), ABS_MAX),
                    EV_MSC => (device.capabilities(EV_MSC), usize::from(input::MSC_MAX)),
                    EV_LED => (device.capabilities(EV_LED), usize::from(input::LED_MAX)),
                    EV_SND => (device.capabilities(EV_SND), usize::from(input::SND_MAX)),
                    EV_FF => (None, FF_MAX),
                    EV_SW => (device.capabilities(EV_SW), usize::from(input::SW_MAX)),
                    _ => return Err(Errno::EINVAL),
                };
                reply(bits(
                    bytes.map(|bits| bits.to_bytes()).unwrap_or_default(),
                    max,
                    size,
                ))
            }
            _ => Err(Errno::EINVAL),
        }
    }

    /// Take whole events from the frames queued, as many as fit.
    fn take(&self, buffer: &mut [u8]) -> Result<usize> {
        if !buffer.is_empty() && buffer.len() < EVENT_SIZE {
            return Err(Errno::EINVAL);
        }
        if !self.exists() {
            return Err(Errno::ENODEV);
        }
        let mut queue = self.queue.lock();
        if queue.packet == 0 {
            return Err(Errno::EAGAIN);
        }
        let mut read = 0;
        while read + EVENT_SIZE <= buffer.len() && queue.packet > 0 {
            let Some(event) = queue.events.pop_front() else {
                break;
            };
            queue.packet -= 1;
            buffer[read..read + EVENT_SIZE].copy_from_slice(&event);
            read += EVENT_SIZE;
        }
        Ok(read)
    }

    fn readable(&self) -> bool {
        self.queue.lock().packet > 0
    }
}

impl File for EvdevFile {
    fn wait_key(&self) -> usize {
        self.key
    }

    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        loop {
            match self.take(buffer) {
                Err(Errno::EAGAIN) => {}
                result => return result,
            }
            if crate::family::interrupted() {
                return Err(Errno::EINTR);
            }
            crate::poll::wait_on(&[self.key], None, || {
                self.readable() || !self.exists() || crate::family::interrupted()
            });
        }
    }

    fn try_read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.take(buffer)
    }

    /// Inject whole events into the device, `evdev_write`.
    fn write(&self, data: &[u8]) -> Result<usize> {
        if !data.is_empty() && data.len() < EVENT_SIZE {
            return Err(Errno::EINVAL);
        }
        if !self.exists() {
            return Err(Errno::ENODEV);
        }
        let mut written = 0;
        for event in data.as_chunks::<EVENT_SIZE>().0 {
            let value = decode(event);
            self.device.event(value.r#type, value.code, value.value);
            written += EVENT_SIZE;
        }
        Ok(written)
    }

    fn metadata(&self) -> Metadata {
        crate::file::device_metadata(INPUT_MAJOR, EVDEV_MINOR_BASE + self.number())
    }

    fn readiness(&self) -> Readiness {
        let gone = !self.exists();
        Readiness {
            readable: self.readable() || gone,
            writable: !gone,
            hangup: gone,
        }
    }

    fn evdev(&self) -> Option<&EvdevFile> {
        Some(self)
    }

    fn describe(&self, _vfs: &kestrel_vfs::Vfs) -> String {
        alloc::format!("/dev/input/event{}", self.number())
    }
}

impl Drop for EvdevFile {
    fn drop(&mut self) {
        self.ungrab();
    }
}
