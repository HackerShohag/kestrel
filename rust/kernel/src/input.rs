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
//! Absolute axes, autorepeat and force feedback are not supported.

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::error::{EINVAL, Result};
use crate::str::{CStr, CStrExt, CString};
use crate::sync::SpinLock;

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
pub const KEY_MAX: u16 = 0x2ff;
pub const KEY_CNT: usize = KEY_MAX as usize + 1;

/// Switches.
pub const SW_LID: u16 = 0x00;
pub const SW_MAX: u16 = 0x10;
pub const SW_CNT: usize = SW_MAX as usize + 1;

pub const REL_MAX: u16 = 0x0f;
pub const REL_CNT: usize = REL_MAX as usize + 1;
pub const MSC_MAX: u16 = 0x07;
pub const MSC_CNT: usize = MSC_MAX as usize + 1;
pub const LED_MAX: u16 = 0x0f;
pub const LED_CNT: usize = LED_MAX as usize + 1;
pub const SND_MAX: u16 = 0x07;
pub const SND_CNT: usize = SND_MAX as usize + 1;
pub const INPUT_PROP_CNT: usize = 0x20;

/// Bus types for [`InputId`].
pub const BUS_HOST: u16 = 0x19;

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
    mscbit: Bitmap,
    ledbit: Bitmap,
    sndbit: Bitmap,
    swbit: Bitmap,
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
            mscbit: Bitmap::new(MSC_CNT),
            ledbit: Bitmap::new(LED_CNT),
            sndbit: Bitmap::new(SND_CNT),
            swbit: Bitmap::new(SW_CNT),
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

    /// Register it, `input_register_device`; it is unregistered when the
    /// registration is dropped.
    pub fn register(self) -> Result<Registration> {
        if self.name.is_none() {
            return Err(EINVAL);
        }
        let device = Arc::new(InputDevice {
            index: NEXT_INDEX.fetch_add(1, Ordering::Relaxed),
            state: SpinLock::__new(State {
                key: Bitmap::new(KEY_CNT),
                led: Bitmap::new(LED_CNT),
                snd: Bitmap::new(SND_CNT),
                sw: Bitmap::new(SW_CNT),
                vals: Vec::new(),
                registered: true,
            }),
            dev: self,
        });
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
    /// The events of the frame being made.
    vals: Vec<InputValue>,
    registered: bool,
}

/// A registered input device.
pub struct InputDevice {
    /// Its number, from 0 in registration order (`inputN`, `eventN`).
    index: u32,
    dev: InputDev,
    state: SpinLock<State>,
}

/// How far a frame grows before it is passed on without its report, as
/// Linux's `max_vals` bounds it.
const MAX_VALS: usize = 64;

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

    /// The codes of `type` it can send; for `EV_SYN`, the types.
    pub fn capabilities(&self, r#type: u16) -> Option<&Bitmap> {
        Some(match r#type {
            EV_SYN => &self.dev.evbit,
            EV_KEY => &self.dev.keybit,
            EV_REL => &self.dev.relbit,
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
        if !self.dev.evbit.test(r#type) {
            return;
        }
        let frame = {
            let mut state = self.state.lock();
            if !state.registered {
                return;
            }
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
                            state.key.test(code) != (value != 0)
                                && state.key.assign(code, value != 0),
                            false,
                        )
                    }
                }
                EV_SW if self.supports(EV_SW, code) => (
                    state.sw.test(code) != (value != 0) && state.sw.assign(code, value != 0),
                    false,
                ),
                EV_REL => (self.supports(EV_REL, code) && value != 0, false),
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
                EV_PWR => (true, false),
                _ => (false, false),
            };
            // input_event_dispose.
            if pass {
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
            } else if state.vals.len() >= MAX_VALS - 2 {
                state.vals.push(InputValue {
                    r#type: EV_SYN,
                    code: SYN_REPORT,
                    value: 0,
                });
                Some(core::mem::take(&mut state.vals))
            } else {
                None
            }
        };
        if let Some(frame) = frame {
            self.pass(&frame);
        }
    }

    /// Give a frame to the handlers, with the time it was made.
    fn pass(&self, frame: &[InputValue]) {
        let time = crate::time::now();
        for handler in handlers() {
            handler.events(self, frame, time);
        }
    }

    /// Report key `code` down (`value` not 0) or up, `input_report_key`.
    pub fn report_key(&self, code: u16, value: i32) {
        self.event(EV_KEY, code, i32::from(value != 0));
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
