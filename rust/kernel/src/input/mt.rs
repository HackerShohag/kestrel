// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2008-2010 Henrik Rydberg

// Translated from Linux 7.3.5's drivers/input/input-mt.c and
// include/linux/input/mt.h (GPL-2.0), as part of Kestrel's input core.

//! Fingers on a touch screen or touch pad: the multi-touch protocol with
//! slots.
//!
//! Each finger has a slot for as long as it touches, and an identifier in
//! it (`ABS_MT_TRACKING_ID`, -1 when it lifts). A driver selects a slot
//! ([`InputDevice::mt_slot`]), says whether a finger is there
//! ([`InputDevice::mt_report_slot_state`]), reports its axes, and after the
//! last slot ends the frame ([`InputDevice::mt_sync_frame`]). Only what
//! changed reaches who reads. The oldest finger is also reported as a
//! single pointer (`ABS_X`, `ABS_Y`, `BTN_TOUCH`), for programs that know
//! nothing of slots.
//!
//! Which finger is in which slot is the hardware's business: Linux's
//! in-kernel tracking (`INPUT_MT_TRACK`) is not here.

use core::ops::BitOr;

use rust_alloc::vec::Vec;

use super::*;

/// The highest identifier of a finger.
pub const TRKID_MAX: i32 = 0xffff;
const TRKID_SGN: i32 = (TRKID_MAX + 1) >> 1;

/// What touches (`ABS_MT_TOOL_TYPE`).
pub const MT_TOOL_FINGER: i32 = 0x00;
pub const MT_TOOL_PEN: i32 = 0x01;
pub const MT_TOOL_PALM: i32 = 0x02;
pub const MT_TOOL_MAX: i32 = 0x0f;

/// What the core does for the driver, `INPUT_MT_*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flags(u32);

impl Flags {
    /// Points at something else, as a touch pad.
    pub const POINTER: Flags = Flags(0x0001);
    /// Touches what it shows, as a touch screen.
    pub const DIRECT: Flags = Flags(0x0002);
    /// A finger that a frame says nothing about has lifted.
    pub const DROP_UNUSED: Flags = Flags(0x0004);
    /// Knows only the rectangle around the fingers.
    pub const SEMI_MT: Flags = Flags(0x0010);
    /// The pointer's pressure is that of all fingers together.
    pub const TOTAL_FORCE: Flags = Flags(0x0020);

    fn has(self, other: Flags) -> bool {
        self.0 & other.0 != 0
    }
}

impl BitOr for Flags {
    type Output = Flags;
    fn bitor(self, other: Flags) -> Flags {
        Flags(self.0 | other.0)
    }
}

const AXES: usize = (ABS_MT_LAST - ABS_MT_FIRST) as usize + 1;

/// One slot, `struct input_mt_slot`.
#[derive(Clone)]
struct Slot {
    abs: [i32; AXES],
    /// The last frame in which the driver spoke of it.
    frame: u32,
}

impl Slot {
    fn get(&self, code: u16) -> i32 {
        self.abs[usize::from(code - ABS_MT_FIRST)]
    }

    fn is_active(&self) -> bool {
        self.get(ABS_MT_TRACKING_ID) >= 0
    }
}

/// A device's slots, `struct input_mt`.
pub(super) struct Slots {
    slots: Vec<Slot>,
    /// The slot that events are for.
    slot: usize,
    flags: Flags,
    /// The next finger's identifier.
    trkid: i32,
    frame: u32,
}

impl Slots {
    pub(super) fn len(&self) -> usize {
        self.slots.len()
    }

    /// Events are for slot `slot` from now on; one there is not is ignored.
    pub(super) fn select(&mut self, slot: i32) {
        if let Ok(slot) = usize::try_from(slot)
            && slot < self.slots.len()
        {
            self.slot = slot;
        }
    }

    pub(super) fn selected(&self) -> i32 {
        self.slot as i32
    }

    /// Axis `code`, a multi-touch one, in the selected slot.
    pub(super) fn value_mut(&mut self, code: u16) -> &mut i32 {
        &mut self.slots[self.slot].abs[usize::from(code - ABS_MT_FIRST)]
    }
}

impl InputDev {
    fn copy_abs(&mut self, to: u16, from: u16) {
        if self.absbit.test(from)
            && let Some(infos) = self.absinfo.as_mut()
        {
            infos[usize::from(to)] = AbsInfo {
                fuzz: 0,
                ..infos[usize::from(from)]
            };
            self.absbit.assign(to, true);
        }
    }

    /// Give the device `num_slots` slots, `input_mt_init_slots`. Its
    /// multi-touch axes have to be declared before.
    pub fn mt_init_slots(&mut self, num_slots: usize, flags: Flags) -> Result {
        if num_slots == 0 {
            return Ok(());
        }
        if let Some(mt) = &self.mt {
            return if mt.len() == num_slots {
                Ok(())
            } else {
                Err(EINVAL)
            };
        }
        // Arbitrary limit for avoiding too large memory allocation.
        if num_slots > 1024 {
            return Err(EINVAL);
        }
        self.set_abs_params(ABS_MT_SLOT, 0, num_slots as i32 - 1, 0, 0);
        self.set_abs_params(ABS_MT_TRACKING_ID, 0, TRKID_MAX, 0, 0);
        if flags.has(Flags::POINTER | Flags::DIRECT) {
            self.set_capability(EV_KEY, BTN_TOUCH);
            self.copy_abs(ABS_X, ABS_MT_POSITION_X);
            self.copy_abs(ABS_Y, ABS_MT_POSITION_Y);
            self.copy_abs(ABS_PRESSURE, ABS_MT_PRESSURE);
        }
        if flags.has(Flags::POINTER) {
            for (fingers, code) in FINGER_COUNTS {
                // Two fingers are always claimed.
                if num_slots >= fingers || fingers == 2 {
                    self.set_capability(EV_KEY, code);
                }
            }
            self.set_property(INPUT_PROP_POINTER);
        }
        if flags.has(Flags::DIRECT) {
            self.set_property(INPUT_PROP_DIRECT);
        }
        if flags.has(Flags::SEMI_MT) {
            self.set_property(INPUT_PROP_SEMI_MT);
        }
        let mut abs = [0; AXES];
        abs[usize::from(ABS_MT_TRACKING_ID - ABS_MT_FIRST)] = -1;
        self.mt = Some(Slots {
            slots: rust_alloc::vec![Slot { abs, frame: 0 }; num_slots],
            slot: 0,
            flags,
            trkid: 0,
            // No slot was used in it.
            frame: 1,
        });
        Ok(())
    }
}

/// The keys that say how many fingers are on a touch pad.
const FINGER_COUNTS: [(usize, u16); 5] = [
    (1, BTN_TOOL_FINGER),
    (2, BTN_TOOL_DOUBLETAP),
    (3, BTN_TOOL_TRIPLETAP),
    (4, BTN_TOOL_QUADTAP),
    (5, BTN_TOOL_QUINTTAP),
];

impl InputDevice {
    /// What follows is about slot `slot`, `input_mt_slot`.
    pub fn mt_slot(&self, slot: usize) {
        self.event(EV_ABS, ABS_MT_SLOT, slot as i32);
    }

    /// Whether something touches in the selected slot, and what
    /// (`MT_TOOL_*`), `input_mt_report_slot_state`. Gives `active` back,
    /// false for a device without slots.
    pub fn mt_report_slot_state(&self, tool_type: i32, active: bool) -> bool {
        let id = {
            let mut state = self.state.lock();
            let Some(mt) = state.mt.as_mut() else {
                return false;
            };
            let frame = mt.frame;
            let slot = &mut mt.slots[mt.slot];
            slot.frame = frame;
            if !active {
                -1
            } else if slot.is_active() {
                slot.get(ABS_MT_TRACKING_ID)
            } else {
                let id = mt.trkid;
                mt.trkid = (id + 1) & TRKID_MAX;
                id
            }
        };
        self.event(EV_ABS, ABS_MT_TRACKING_ID, id);
        if active {
            self.event(EV_ABS, ABS_MT_TOOL_TYPE, tool_type);
        }
        active
    }

    /// Axis `code` in every slot (`EVIOCGMTSLOTS`); `None` if the device
    /// has no slots or `code` is no multi-touch axis.
    pub fn mt_values(&self, code: u16) -> Option<Vec<i32>> {
        if !(ABS_MT_FIRST..=ABS_MT_LAST).contains(&code) {
            return None;
        }
        let state = self.state.lock();
        let mt = state.mt.as_ref()?;
        Some(mt.slots.iter().map(|slot| slot.get(code)).collect())
    }

    /// `__input_mt_drop_unused`: lift the fingers this frame said nothing
    /// about.
    fn mt_drop_unused(&self) {
        let _order = self.in_order();
        let mut frames = Vec::new();
        {
            let mut state = self.state.lock();
            for index in 0..state.mt.as_ref().map_or(0, Slots::len) {
                let unused = state.mt.as_ref().is_some_and(|mt| {
                    let slot = &mt.slots[index];
                    slot.is_active() && slot.frame != mt.frame
                });
                if unused {
                    for (code, value) in [(ABS_MT_SLOT, index as i32), (ABS_MT_TRACKING_ID, -1)] {
                        frames.extend(self.handle(&mut state, EV_ABS, code, value));
                    }
                }
            }
        }
        for frame in frames {
            self.pass(&frame);
        }
    }

    fn mt_next_frame(&self) {
        if let Some(mt) = self.state.lock().mt.as_mut() {
            mt.frame = mt.frame.wrapping_add(1);
        }
    }

    /// The frame has said all it has to about the slots,
    /// `input_mt_sync_frame`: lift unused ones if the core is to, and
    /// report the pointer. [`InputDevice::sync`] then sends it all.
    pub fn mt_sync_frame(&self) {
        let Some(flags) = self.state.lock().mt.as_ref().map(|mt| mt.flags) else {
            return;
        };
        if flags.has(Flags::DROP_UNUSED) {
            self.mt_drop_unused();
        }
        self.mt_report_pointer_emulation(flags.has(Flags::POINTER) && !flags.has(Flags::SEMI_MT));
        self.mt_next_frame();
    }

    /// The oldest finger as a pointer, and with `use_count` how many there
    /// are, `input_mt_report_pointer_emulation`.
    pub fn mt_report_pointer_emulation(&self, use_count: bool) {
        let has = |axis| self.dev.absbit.test(axis);
        let (oldest, mut count, pressure) = {
            let state = self.state.lock();
            let Some(mt) = state.mt.as_ref() else {
                return;
            };
            let mut oldest = None;
            let mut oldid = mt.trkid;
            let mut count = 0;
            let mut pressure = 0;
            for slot in mt.slots.iter().filter(|slot| slot.is_active()) {
                let id = slot.get(ABS_MT_TRACKING_ID);
                if (id - oldid) & TRKID_SGN != 0 {
                    oldest = Some((slot.get(ABS_MT_POSITION_X), slot.get(ABS_MT_POSITION_Y)));
                    oldid = id;
                }
                if mt.flags.has(Flags::TOTAL_FORCE) {
                    pressure += slot.get(ABS_MT_PRESSURE);
                } else if oldid == id {
                    pressure = slot.get(ABS_MT_PRESSURE);
                }
                count += 1;
            }
            (oldest, count, pressure)
        };
        self.event(EV_KEY, BTN_TOUCH, i32::from(count > 0));
        if use_count {
            // A device that knows of a finger near it, but not which: one.
            if count == 0
                && !has(ABS_MT_DISTANCE)
                && has(ABS_DISTANCE)
                && self
                    .abs_info(ABS_DISTANCE)
                    .is_some_and(|info| info.value != 0)
            {
                count = 1;
            }
            for (fingers, code) in FINGER_COUNTS {
                self.event(EV_KEY, code, i32::from(count == fingers));
            }
        }
        if let Some((x, y)) = oldest {
            self.event(EV_ABS, ABS_X, x);
            self.event(EV_ABS, ABS_Y, y);
        }
        if has(ABS_MT_PRESSURE) {
            let pressure = if oldest.is_some() { pressure } else { 0 };
            self.event(EV_ABS, ABS_PRESSURE, pressure);
        }
    }
}
