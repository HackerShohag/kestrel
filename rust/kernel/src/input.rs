// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Input devices: keys, buttons and switches, as Linux's input core
//! (`drivers/input/input.c`) offers them.
//!
//! Linux's Rust crate has no input API; this one is Kestrel's, shaped like
//! Linux's C one. A driver describes its device ([`InputDev`]: name, IDs,
//! the events it can send), registers it, and reports events from its
//! interrupt handler: [`InputDevice::report_key`], then
//! [`InputDevice::sync`] to end the frame. The core drops what changes
//! nothing (a key reported down twice) and passes each frame to the
//! handlers, such as the Linux ABI's `/dev/input/eventN`
//! (`kestrel_linux::evdev`), with the time it was made.
//!
//! Absolute axes have their parameters and values (`struct
//! input_absinfo`) and are filtered as Linux filters them (`fuzz`). A touch
//! screen reports each finger in a slot of its own ([`mt`]). Held
//! keys repeat if the device says so ([`InputDev::enable_autorepeat`]).
//! Force feedback is not supported.

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::error::{EINVAL, Result};
use crate::str::{CStr, CStrExt, CString};
use crate::sync::SpinLock;

pub mod mt;
mod repeat;

/// Event types (`include/uapi/linux/input-event-codes.h`).
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const EV_MSC: u16 = 0x04;
pub const EV_SW: u16 = 0x05;
pub const EV_LED: u16 = 0x11;
pub const EV_SND: u16 = 0x12;
pub const EV_REP: u16 = 0x14;

/// The time a key is held before it repeats, a code of [`EV_REP`].
pub const REP_DELAY: u16 = 0x00;
/// The time between repeats.
pub const REP_PERIOD: u16 = 0x01;
pub const EV_FF: u16 = 0x15;
pub const EV_PWR: u16 = 0x16;
pub const EV_MAX: u16 = 0x1f;
pub const EV_CNT: usize = EV_MAX as usize + 1;

/// Synchronization events.
pub const SYN_REPORT: u16 = 0;
pub const SYN_CONFIG: u16 = 1;
pub const SYN_MT_REPORT: u16 = 2;
pub const SYN_DROPPED: u16 = 3;

/// Keys and buttons this kernel's drivers send; the device tree names the
/// others by number (`linux,code`).
pub const KEY_VOLUMEDOWN: u16 = 114;
pub const KEY_VOLUMEUP: u16 = 115;
pub const KEY_POWER: u16 = 116;
/// The first button of a mouse: right, middle, side and extra follow.
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_TOOL_PEN: u16 = 0x140;
pub const BTN_TOOL_FINGER: u16 = 0x145;
pub const BTN_TOOL_QUINTTAP: u16 = 0x148;
pub const BTN_TOUCH: u16 = 0x14a;
pub const BTN_TOOL_DOUBLETAP: u16 = 0x14d;
pub const BTN_TOOL_TRIPLETAP: u16 = 0x14e;
pub const BTN_TOOL_QUADTAP: u16 = 0x14f;
pub const KEY_MAX: u16 = 0x2ff;
pub const KEY_CNT: usize = KEY_MAX as usize + 1;

/// Absolute axes.
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_PRESSURE: u16 = 0x18;
pub const ABS_DISTANCE: u16 = 0x19;
pub const ABS_SND_PROFILE: u16 = 0x22;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_FIRST: u16 = 0x30;
pub const ABS_MT_TOUCH_MAJOR: u16 = 0x30;
pub const ABS_MT_TOUCH_MINOR: u16 = 0x31;
pub const ABS_MT_ORIENTATION: u16 = 0x34;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TOOL_TYPE: u16 = 0x37;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;
pub const ABS_MT_PRESSURE: u16 = 0x3a;
pub const ABS_MT_DISTANCE: u16 = 0x3b;
pub const ABS_MT_LAST: u16 = 0x3d;
pub const ABS_MAX: u16 = 0x3f;
pub const ABS_CNT: usize = ABS_MAX as usize + 1;

/// Switches.
pub const SW_LID: u16 = 0x00;
pub const SW_MAX: u16 = 0x10;
pub const SW_CNT: usize = SW_MAX as usize + 1;

pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_WHEEL: u16 = 0x08;
pub const REL_MAX: u16 = 0x0f;
pub const REL_CNT: usize = REL_MAX as usize + 1;
pub const MSC_MAX: u16 = 0x07;
pub const MSC_CNT: usize = MSC_MAX as usize + 1;
pub const LED_MAX: u16 = 0x0f;
pub const LED_CNT: usize = LED_MAX as usize + 1;
pub const SND_MAX: u16 = 0x07;
pub const SND_CNT: usize = SND_MAX as usize + 1;

/// What kind of device it is (`EVIOCGPROP`).
pub const INPUT_PROP_POINTER: u16 = 0x00;
pub const INPUT_PROP_DIRECT: u16 = 0x01;
pub const INPUT_PROP_SEMI_MT: u16 = 0x03;
pub const INPUT_PROP_CNT: usize = 0x20;

/// Bus types for [`InputId`].
pub const BUS_USB: u16 = 0x03;
pub const BUS_HOST: u16 = 0x19;
pub const BUS_RMI: u16 = 0x1d;

/// A device's identity, Linux's `struct input_id`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputId {
    pub bustype: u16,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
}

/// One event, Linux's `struct input_value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputValue {
    pub r#type: u16,
    pub code: u16,
    pub value: i32,
}

/// An absolute axis: its value and range, Linux's `struct
/// input_absinfo`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AbsInfo {
    pub value: i32,
    pub minimum: i32,
    pub maximum: i32,
    /// Changes smaller than this are noise, filtered out.
    pub fuzz: i32,
    pub flat: i32,
    pub resolution: i32,
}

impl AbsInfo {
    /// Its size in the ABI.
    pub const SIZE: usize = 24;

    /// As `EVIOCGABS` gives it.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        let fields = [
            self.value,
            self.minimum,
            self.maximum,
            self.fuzz,
            self.flat,
            self.resolution,
        ];
        for (chunk, field) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
            *chunk = field.to_le_bytes();
        }
        bytes
    }

    /// From what `EVIOCSABS` was given: the fields `bytes` does not cover
    /// are 0.
    pub fn from_bytes(bytes: &[u8]) -> AbsInfo {
        let mut fields = [0i32; 6];
        for (field, chunk) in fields.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *field = i32::from_le_bytes(*chunk);
        }
        let [value, minimum, maximum, fuzz, flat, resolution] = fields;
        AbsInfo {
            value,
            minimum,
            maximum,
            fuzz,
            flat,
            resolution,
        }
    }
}

/// `input_defuzz_abs_event`: a value close to the old one is taken as the
/// old one, or as a mean weighted towards it.
fn defuzz(value: i32, old: i32, fuzz: i32) -> i32 {
    if fuzz != 0 {
        let (value, old, fuzz) = (i64::from(value), i64::from(old), i64::from(fuzz));
        let near = |distance: i64| value > old - distance && value < old + distance;
        // The results lie between old and value, so they fit.
        if near(fuzz / 2) {
            return old as i32;
        }
        if near(fuzz) {
            return ((old * 3 + value) / 4) as i32;
        }
        if near(fuzz * 2) {
            return ((old + value) / 2) as i32;
        }
        return value as i32;
    }
    value
}

/// A set of event codes, as Linux's `unsigned long` bitmaps hold them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bitmap(Vec<u64>);

impl Bitmap {
    fn new(bits: usize) -> Bitmap {
        Bitmap(rust_alloc::vec![0; bits.div_ceil(64)])
    }

    /// Whether `bit` is set.
    pub fn test(&self, bit: u16) -> bool {
        let bit = usize::from(bit);
        self.0
            .get(bit / 64)
            .is_some_and(|word| word & 1 << (bit % 64) != 0)
    }

    fn assign(&mut self, bit: u16, on: bool) -> bool {
        let bit = usize::from(bit);
        match self.0.get_mut(bit / 64) {
            Some(word) => {
                if on {
                    *word |= 1 << (bit % 64);
                } else {
                    *word &= !(1 << (bit % 64));
                }
                true
            }
            None => false,
        }
    }

    /// The bits as bytes, least significant first (Linux's layout on a
    /// little-endian machine).
    pub fn to_bytes(&self) -> Vec<u8> {
        self.0.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    /// The set bits.
    pub fn iter(&self) -> impl Iterator<Item = u16> + '_ {
        (0..self.0.len() * 64)
            .filter(|&bit| self.test(bit as u16))
            .map(|bit| bit as u16)
    }
}

/// An input device before it is registered, Linux's `struct input_dev`
/// from `input_allocate_device`.
pub struct InputDev {
    name: Option<CString>,
    phys: Option<CString>,
    id: InputId,
    evbit: Bitmap,
    keybit: Bitmap,
    relbit: Bitmap,
    absbit: Bitmap,
    /// The axes' parameters, once one is declared
    /// (`input_alloc_absinfo`).
    absinfo: Option<Vec<AbsInfo>>,
    mscbit: Bitmap,
    ledbit: Bitmap,
    sndbit: Bitmap,
    swbit: Bitmap,
    propbit: Bitmap,
    /// The slots, if it reports fingers in slots.
    mt: Option<mt::Slots>,
    /// How held keys repeat, with `EV_REP`.
    repeat: repeat::Repeat,
}

impl Default for InputDev {
    fn default() -> InputDev {
        InputDev::new()
    }
}

impl InputDev {
    /// A device that sends nothing yet, `input_allocate_device`.
    pub fn new() -> InputDev {
        let mut evbit = Bitmap::new(EV_CNT);
        // Every device sends synchronization events.
        evbit.assign(EV_SYN, true);
        InputDev {
            name: None,
            phys: None,
            id: InputId::default(),
            evbit,
            keybit: Bitmap::new(KEY_CNT),
            relbit: Bitmap::new(REL_CNT),
            absbit: Bitmap::new(ABS_CNT),
            absinfo: None,
            mscbit: Bitmap::new(MSC_CNT),
            ledbit: Bitmap::new(LED_CNT),
            sndbit: Bitmap::new(SND_CNT),
            swbit: Bitmap::new(SW_CNT),
            propbit: Bitmap::new(INPUT_PROP_CNT),
            mt: None,
            repeat: repeat::Repeat::default(),
        }
    }

    /// Its name, as `EVIOCGNAME` reports it.
    pub fn set_name(&mut self, name: &CStr) -> Result {
        self.name = Some(name.to_cstring()?);
        Ok(())
    }

    /// Where it is connected (`EVIOCGPHYS`).
    pub fn set_phys(&mut self, phys: &CStr) -> Result {
        self.phys = Some(phys.to_cstring()?);
        Ok(())
    }

    /// Its identity (`EVIOCGID`).
    pub fn set_id(&mut self, id: InputId) {
        self.id = id;
    }

    fn bits_mut(&mut self, r#type: u16) -> Option<&mut Bitmap> {
        Some(match r#type {
            EV_KEY => &mut self.keybit,
            EV_REL => &mut self.relbit,
            EV_ABS => {
                self.absinfo
                    .get_or_insert_with(|| rust_alloc::vec![AbsInfo::default(); ABS_CNT]);
                &mut self.absbit
            }
            EV_MSC => &mut self.mscbit,
            EV_LED => &mut self.ledbit,
            EV_SND => &mut self.sndbit,
            EV_SW => &mut self.swbit,
            _ => return None,
        })
    }

    /// Say that it can send event `code` of `type`,
    /// `input_set_capability`. Types this core does not support are
    /// refused with a message, as Linux refuses unknown ones.
    pub fn set_capability(&mut self, r#type: u16, code: u16) {
        let known = match self.bits_mut(r#type) {
            Some(bits) => bits.assign(code, true),
            None => r#type == EV_PWR,
        };
        if !known {
            crate::pr_err!(
                "input_set_capability: unknown type {} (code {})\n",
                r#type,
                code
            );
            return;
        }
        self.evbit.assign(r#type, true);
    }

    /// Declare absolute axis `axis` with its range, noise and dead zone,
    /// `input_set_abs_params`.
    pub fn set_abs_params(&mut self, axis: u16, minimum: i32, maximum: i32, fuzz: i32, flat: i32) {
        if usize::from(axis) >= ABS_CNT {
            crate::pr_err!("input_set_abs_params: axis {} out of range\n", axis);
            return;
        }
        self.set_capability(EV_ABS, axis);
        if let Some(info) = self
            .absinfo
            .as_mut()
            .and_then(|infos| infos.get_mut(usize::from(axis)))
        {
            *info = AbsInfo {
                minimum,
                maximum,
                fuzz,
                flat,
                ..*info
            };
        }
    }

    /// How many units of `axis` are a millimetre, `input_abs_set_res`.
    /// Nothing happens if no axis was declared.
    pub fn set_abs_res(&mut self, axis: u16, resolution: i32) {
        if let Some(info) = self
            .absinfo
            .as_mut()
            .and_then(|infos| infos.get_mut(usize::from(axis)))
        {
            info.resolution = resolution;
        }
    }

    /// Say what kind of device it is, one of `INPUT_PROP_*`.
    pub fn set_property(&mut self, property: u16) {
        self.propbit.assign(property, true);
    }

    /// How many events a frame has at most, as far as one can say
    /// (`input_estimate_events_per_packet`).
    fn estimate_events_per_packet(&self) -> usize {
        let slots = match &self.mt {
            Some(mt) => mt.len(),
            None if self.absbit.test(ABS_MT_TRACKING_ID) => {
                let info = self
                    .absinfo
                    .as_ref()
                    .map(|infos| infos[usize::from(ABS_MT_TRACKING_ID)]);
                info.map_or(2, |info| {
                    let ids = i64::from(info.maximum) - i64::from(info.minimum) + 1;
                    ids.clamp(2, 32) as usize
                })
            }
            None if self.absbit.test(ABS_MT_POSITION_X) => 2,
            None => 0,
        };
        // The reports, the axes, then room for keys.
        let axes = self.absbit.iter().map(|axis| match axis {
            ABS_MT_SLOT..=ABS_MT_LAST => slots,
            _ => 1,
        });
        slots + 1 + axes.sum::<usize>() + self.relbit.iter().count() + 7
    }

    /// Register it, `input_register_device`; it is unregistered when the
    /// registration is dropped.
    pub fn register(mut self) -> Result<Registration> {
        if self.name.is_none() {
            return Err(EINVAL);
        }
        let events_per_packet = self.estimate_events_per_packet();
        let device = Arc::new(InputDevice {
            index: NEXT_INDEX.fetch_add(1, Ordering::Relaxed),
            state: SpinLock::__new(State {
                key: Bitmap::new(KEY_CNT),
                led: Bitmap::new(LED_CNT),
                snd: Bitmap::new(SND_CNT),
                sw: Bitmap::new(SW_CNT),
                abs: self.absinfo.clone(),
                mt: self.mt.take(),
                repeat: self.repeat,
                vals: Vec::new(),
                registered: true,
            }),
            events_per_packet,
            order: SpinLock::__new(()),
            dev: self,
        });
        if device.dev.evbit.test(EV_REP) {
            repeat::start();
        }
        DEVICES.lock().push(device.clone());
        for handler in handlers() {
            handler.connect(&device);
        }
        Ok(Registration { device })
    }
}

/// What changes as events arrive.
struct State {
    key: Bitmap,
    led: Bitmap,
    snd: Bitmap,
    sw: Bitmap,
    /// The axes, with their values, if it has any.
    abs: Option<Vec<AbsInfo>>,
    mt: Option<mt::Slots>,
    repeat: repeat::Repeat,
    /// The events of the frame being made.
    vals: Vec<InputValue>,
    registered: bool,
}

impl State {
    /// `input_handle_abs_event`: whether the event passes, with its value
    /// after the filter and the slot to name before it.
    fn abs_event(&mut self, code: u16, value: &mut i32, new_slot: &mut Option<i32>) -> bool {
        let Some(infos) = self.abs.as_mut() else {
            return false;
        };
        if code == ABS_MT_SLOT {
            // Kept until something happens in the slot.
            if let Some(mt) = self.mt.as_mut() {
                mt.select(*value);
            }
            return false;
        }
        let Some(fuzz) = infos.get(usize::from(code)).map(|info| info.fuzz) else {
            return false;
        };
        let named = infos[usize::from(ABS_MT_SLOT)].value;
        let old = match code {
            ABS_MT_FIRST..=ABS_MT_LAST => match self.mt.as_mut() {
                Some(mt) => {
                    if mt.selected() != named {
                        *new_slot = Some(mt.selected());
                    }
                    mt.value_mut(code)
                }
                // Without slots there is nothing to compare with.
                None => return true,
            },
            _ => &mut infos[usize::from(code)].value,
        };
        *value = defuzz(*value, *old, fuzz);
        if *old == *value {
            return false;
        }
        *old = *value;
        if let Some(slot) = *new_slot {
            infos[usize::from(ABS_MT_SLOT)].value = slot;
        }
        true
    }
}

/// A registered input device.
pub struct InputDevice {
    /// Its number, from 0 in registration order (`inputN`, `eventN`).
    index: u32,
    dev: InputDev,
    events_per_packet: usize,
    state: SpinLock<State>,
    /// Held from taking an event to handing it on, if others than the
    /// driver report too: readers see events in the order they were taken.
    order: SpinLock<()>,
}

impl InputDevice {
    /// Its number.
    pub fn index(&self) -> u32 {
        self.index
    }

    /// Its name.
    pub fn name(&self) -> &CStr {
        self.dev.name.as_deref().unwrap_or(c"")
    }

    /// Where it is connected.
    pub fn phys(&self) -> Option<&CStr> {
        self.dev.phys.as_deref()
    }

    /// Its identity.
    pub fn id(&self) -> InputId {
        self.dev.id
    }

    /// What kind of device it is (`EVIOCGPROP`).
    pub fn properties(&self) -> &Bitmap {
        &self.dev.propbit
    }

    /// How many events a frame has at most, for whoever queues them
    /// (`hint_events_per_packet`).
    pub fn events_per_packet(&self) -> usize {
        self.events_per_packet
    }

    /// The codes of `type` it can send; for `EV_SYN`, the types.
    pub fn capabilities(&self, r#type: u16) -> Option<&Bitmap> {
        Some(match r#type {
            EV_SYN => &self.dev.evbit,
            EV_KEY => &self.dev.keybit,
            EV_REL => &self.dev.relbit,
            EV_ABS => &self.dev.absbit,
            EV_MSC => &self.dev.mscbit,
            EV_LED => &self.dev.ledbit,
            EV_SND => &self.dev.sndbit,
            EV_SW => &self.dev.swbit,
            _ => return None,
        })
    }

    /// The keys held down (`EVIOCGKEY`), the switches on (`EVIOCGSW`),
    /// the LEDs lit and sounds playing.
    pub fn state(&self, r#type: u16) -> Option<Bitmap> {
        let state = self.state.lock();
        Some(match r#type {
            EV_KEY => state.key.clone(),
            EV_SW => state.sw.clone(),
            EV_LED => state.led.clone(),
            EV_SND => state.snd.clone(),
            _ => return None,
        })
    }

    /// Axis `axis` (`EVIOCGABS`); `None` if it has no axes at all.
    pub fn abs_info(&self, axis: u16) -> Option<AbsInfo> {
        let state = self.state.lock();
        let infos = state.abs.as_ref()?;
        Some(infos.get(usize::from(axis)).copied().unwrap_or_default())
    }

    /// Change axis `axis` (`EVIOCSABS`). A device without axes, an axis
    /// out of range and the multi-touch slot are refused.
    pub fn set_abs_info(&self, axis: u16, info: AbsInfo) -> Result {
        if axis == ABS_MT_SLOT {
            return Err(EINVAL);
        }
        let mut state = self.state.lock();
        let slot = state
            .abs
            .as_mut()
            .and_then(|infos| infos.get_mut(usize::from(axis)))
            .ok_or(EINVAL)?;
        *slot = info;
        Ok(())
    }

    /// Whether `code` of `type` is one it can send.
    fn supports(&self, r#type: u16, code: u16) -> bool {
        self.dev.evbit.test(r#type)
            && self
                .capabilities(r#type)
                .is_some_and(|bits| bits.test(code))
    }

    /// Report an event, `input_event`. Events of types or codes it did
    /// not declare are ignored, as is what changes nothing.
    pub fn event(&self, r#type: u16, code: u16, value: i32) {
        let _order = self.in_order();
        let frame = self.handle(&mut self.state.lock(), r#type, code, value);
        if let Some(frame) = frame {
            self.pass(&frame);
        }
    }

    /// Hold the order of events, for a device whose held keys the core
    /// repeats; the driver is the only one to report otherwise.
    fn in_order(&self) -> Option<impl Drop + '_> {
        self.dev.evbit.test(EV_REP).then(|| self.order.lock())
    }

    /// `input_handle_event`: take the event into the state and the frame.
    /// Gives the frame if it is to be passed on now.
    fn handle(
        &self,
        state: &mut State,
        r#type: u16,
        code: u16,
        mut value: i32,
    ) -> Option<Vec<InputValue>> {
        if !self.dev.evbit.test(r#type) || !state.registered {
            return None;
        }
        // The slot the event is for, if whoever reads has not heard yet.
        let mut new_slot = None;
        // input_get_disposition: (pass to handlers, flush).
        let (pass, flush) = match r#type {
            EV_SYN => match code {
                SYN_REPORT => (true, true),
                SYN_CONFIG | SYN_MT_REPORT => (true, false),
                _ => (false, false),
            },
            EV_KEY if self.supports(EV_KEY, code) => {
                // Autorepeat bypasses state updates.
                if value == 2 {
                    (true, false)
                } else {
                    (
                        state.key.test(code) != (value != 0) && state.key.assign(code, value != 0),
                        false,
                    )
                }
            }
            EV_SW if self.supports(EV_SW, code) => (
                state.sw.test(code) != (value != 0) && state.sw.assign(code, value != 0),
                false,
            ),
            EV_REL => (self.supports(EV_REL, code) && value != 0, false),
            EV_ABS if self.supports(EV_ABS, code) => {
                (state.abs_event(code, &mut value, &mut new_slot), false)
            }
            EV_MSC => (self.supports(EV_MSC, code), false),
            EV_LED if self.supports(EV_LED, code) => (
                state.led.test(code) != (value != 0) && state.led.assign(code, value != 0),
                false,
            ),
            EV_SND if self.supports(EV_SND, code) => {
                let on = value != 0;
                if state.snd.test(code) != on {
                    state.snd.assign(code, on);
                }
                (true, false)
            }
            EV_REP => match state.repeat.rep.get_mut(usize::from(code)) {
                Some(time) if value >= 0 && *time != value => {
                    *time = value;
                    (true, false)
                }
                _ => (false, false),
            },
            EV_PWR => (true, false),
            _ => (false, false),
        };
        // input_event_dispose.
        if pass {
            if let Some(slot) = new_slot {
                state.vals.push(InputValue {
                    r#type: EV_ABS,
                    code: ABS_MT_SLOT,
                    value: slot,
                });
            }
            state.vals.push(InputValue {
                r#type,
                code,
                value,
            });
        }
        if flush {
            // A report that ends an empty frame is not passed on.
            let vals = core::mem::take(&mut state.vals);
            (vals.len() >= 2).then_some(vals)
        } else if state.vals.len() >= self.events_per_packet {
            state.vals.push(InputValue {
                r#type: EV_SYN,
                code: SYN_REPORT,
                value: 1,
            });
            Some(core::mem::take(&mut state.vals))
        } else {
            None
        }
    }

    /// Give a frame to the handlers, with the time it was made.
    fn pass(&self, frame: &[InputValue]) {
        let time = crate::time::now();
        for handler in handlers() {
            handler.events(self, frame, time);
        }
        self.follow_keys(frame, time);
    }

    /// Report key `code` down (`value` not 0) or up, `input_report_key`.
    pub fn report_key(&self, code: u16, value: i32) {
        self.event(EV_KEY, code, i32::from(value != 0));
    }

    /// Report axis `code` at `value`, `input_report_abs`.
    pub fn report_abs(&self, code: u16, value: i32) {
        self.event(EV_ABS, code, value);
    }

    /// Report switch `code` on or off, `input_report_switch`.
    pub fn report_switch(&self, code: u16, value: i32) {
        self.event(EV_SW, code, i32::from(value != 0));
    }

    /// End the frame: the events since the last one form one, read
    /// together (`input_sync`).
    pub fn sync(&self) {
        self.event(EV_SYN, SYN_REPORT, 0);
    }
}

/// A registered device; dropping it unregisters the device, which
/// releases its keys first (`input_unregister_device`).
pub struct Registration {
    device: Arc<InputDevice>,
}

impl Registration {
    /// The device, for the driver's interrupt handler to report to.
    pub fn device(&self) -> &Arc<InputDevice> {
        &self.device
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let device = &self.device;
        // input_dev_release_keys: whoever reads sees every key go up.
        let held: Vec<u16> = device.state.lock().key.iter().collect();
        for code in &held {
            device.event(EV_KEY, *code, 0);
        }
        if !held.is_empty() {
            device.sync();
        }
        device.state.lock().registered = false;
        DEVICES.lock().retain(|other| !Arc::ptr_eq(other, device));
        for handler in handlers() {
            handler.disconnect(device);
        }
    }
}

/// What receives the devices' events, Linux's `struct input_handler`.
/// Its methods must not sleep: [`events`](Handler::events) runs in the
/// reporting driver's interrupt handler.
pub trait Handler: Sync {
    /// A device was registered (or was there when the handler was).
    fn connect(&self, device: &Arc<InputDevice>);
    /// A device was unregistered.
    fn disconnect(&self, device: &Arc<InputDevice>);
    /// A frame of `device`'s events, made at `time` on the monotonic
    /// clock.
    fn events(&self, device: &InputDevice, frame: &[InputValue], time: Duration);
}

static NEXT_INDEX: AtomicU32 = AtomicU32::new(0);
static DEVICES: SpinLock<Vec<Arc<InputDevice>>> = SpinLock::__new(Vec::new());
static HANDLERS: SpinLock<Vec<&'static dyn Handler>> = SpinLock::__new(Vec::new());

fn handlers() -> Vec<&'static dyn Handler> {
    HANDLERS.lock().clone()
}

/// Register `handler` and connect it to every device,
/// `input_register_handler`.
pub fn register_handler(handler: &'static dyn Handler) {
    HANDLERS.lock().push(handler);
    for device in devices() {
        handler.connect(&device);
    }
}

/// The registered devices.
pub fn devices() -> Vec<Arc<InputDevice>> {
    DEVICES.lock().clone()
}

/// The registered device with number `index`.
pub fn get(index: u32) -> Option<Arc<InputDevice>> {
    DEVICES
        .lock()
        .iter()
        .find(|device| device.index == index)
        .cloned()
}

#[cfg(test)]
mod tests;
