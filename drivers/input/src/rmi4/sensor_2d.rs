// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2011-2016 Synaptics Incorporated
// Copyright (c) 2011 Unixphere

// Translated from Linux 7.3.5's drivers/input/rmi4/rmi_2d_sensor.c and
// rmi_2d_sensor.h (GPL-2.0-only), onto kestrel-rfl.

//! What the touch functions share: a sensor's axes, and reporting what is
//! on it.
//!
//! Difference from Linux: a coordinate beyond the sensor's end becomes 0
//! when its axis is turned round, instead of wrapping to a huge one.

use kernel::device::property::FwNode;
use kernel::input::mt::{Flags, MT_TOOL_FINGER, MT_TOOL_MAX};
use kernel::input::{
    ABS_MT_ORIENTATION, ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_PRESSURE, ABS_MT_TOOL_TYPE,
    ABS_MT_TOUCH_MAJOR, ABS_MT_TOUCH_MINOR, ABS_X, ABS_Y, InputDev, InputDevice,
};
use kernel::prelude::*;

use super::property_u32;

/// What is at a place, `enum rmi_2d_sensor_object_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ObjectType {
    None,
    Finger,
    Stylus,
    Palm,
    Unclassified,
}

/// Something on the sensor, `struct rmi_2d_sensor_abs_object`.
#[derive(Clone, Copy, Debug)]
pub(super) struct AbsObject {
    pub(super) kind: ObjectType,
    pub(super) tool: i32,
    pub(super) x: u16,
    pub(super) y: u16,
    /// How hard it presses.
    pub(super) z: u8,
    /// How wide it is along each axis.
    pub(super) wx: u8,
    pub(super) wy: u8,
}

impl AbsObject {
    /// Nothing is there.
    pub(super) const NONE: AbsObject = AbsObject {
        kind: ObjectType::None,
        tool: MT_TOOL_FINGER,
        x: 0,
        y: 0,
        z: 0,
        wx: 0,
        wy: 0,
    };
}

/// `rmi_sensor_touchpad` of `enum rmi_sensor_type`.
const SENSOR_TOUCHPAD: u32 = 2;

/// One axis: `struct rmi_2d_axis_alignment` has these for both.
#[derive(Clone, Copy, Default)]
struct Axis {
    flip: bool,
    clip_low: u16,
    clip_high: u16,
    offset: u16,
}

impl Axis {
    fn of_probe(
        node: Option<&FwNode>,
        flip: &CStr,
        clip_low: &CStr,
        clip_high: &CStr,
        offset: &CStr,
    ) -> Axis {
        Axis {
            flip: node.is_some_and(|node| node.property_read_bool(flip)),
            clip_low: property_u32(node, clip_low) as u16,
            clip_high: property_u32(node, clip_high) as u16,
            offset: property_u32(node, offset) as u16,
        }
    }

    /// The offset, then the limits.
    fn align(&self, value: u16, max: u16) -> u16 {
        let value = value.wrapping_add(self.offset).max(self.clip_low);
        if self.clip_high != 0 {
            value.min(max)
        } else {
            value
        }
    }
}

/// A sensor, `struct rmi_2d_sensor`.
pub(super) struct Sensor {
    x: Axis,
    y: Axis,
    swap_axes: bool,
    kind: u32,
    /// The largest coordinates.
    pub(super) max_x: u16,
    pub(super) max_y: u16,
    /// Its size.
    pub(super) x_mm: u32,
    pub(super) y_mm: u32,
}

impl Sensor {
    /// What the device tree says, `rmi_2d_sensor_of_probe`.
    pub(super) fn of_probe(node: Option<&FwNode>) -> Sensor {
        Sensor {
            x: Axis::of_probe(
                node,
                c"touchscreen-inverted-x",
                c"syna,clip-x-low",
                c"syna,clip-x-high",
                c"syna,offset-x",
            ),
            y: Axis::of_probe(
                node,
                c"touchscreen-inverted-y",
                c"syna,clip-y-low",
                c"syna,clip-y-high",
                c"syna,offset-y",
            ),
            swap_axes: node.is_some_and(|node| node.property_read_bool(c"touchscreen-swapped-x-y")),
            kind: property_u32(node, c"syna,sensor-type"),
            max_x: 0,
            max_y: 0,
            x_mm: property_u32(node, c"touchscreen-x-mm"),
            y_mm: property_u32(node, c"touchscreen-y-mm"),
        }
    }

    /// Declare the axes of a sensor for `fingers` objects,
    /// `rmi_2d_sensor_configure_input`.
    pub(super) fn configure_input(&mut self, input: &mut InputDev, fingers: usize) -> Result {
        let limit = |max: u16, high: u16| if high != 0 { max.min(high) } else { max };
        self.max_x = limit(self.max_x, self.x.clip_high);
        self.max_y = limit(self.max_y, self.y.clip_high);
        let swap = |x, y| if self.swap_axes { (y, x) } else { (x, y) };

        let (max_x, max_y) = swap(i32::from(self.max_x), i32::from(self.max_y));
        input.set_abs_params(ABS_MT_POSITION_X, 0, max_x, 0, 0);
        input.set_abs_params(ABS_MT_POSITION_Y, 0, max_y, 0, 0);
        if self.x_mm != 0 && self.y_mm != 0 {
            let resolution =
                |max: u16, low: u16, mm: u32| (u32::from(max.saturating_sub(low)) / mm) as i32;
            let (res_x, res_y) = swap(
                resolution(self.max_x, self.x.clip_low, self.x_mm),
                resolution(self.max_y, self.y.clip_low, self.y_mm),
            );
            for (axis, resolution) in [
                (ABS_X, res_x),
                (ABS_Y, res_y),
                (ABS_MT_POSITION_X, res_x),
                (ABS_MT_POSITION_Y, res_y),
            ] {
                input.set_abs_res(axis, resolution);
            }
        }
        input.set_abs_params(ABS_MT_PRESSURE, 0, 0xff, 0, 0);
        input.set_abs_params(ABS_MT_TOUCH_MAJOR, 0, 0x0f, 0, 0);
        input.set_abs_params(ABS_MT_TOUCH_MINOR, 0, 0x0f, 0, 0);
        input.set_abs_params(ABS_MT_ORIENTATION, 0, 1, 0, 0);
        input.set_abs_params(ABS_MT_TOOL_TYPE, 0, MT_TOOL_MAX, 0, 0);
        input.mt_init_slots(
            fingers,
            if self.kind == SENSOR_TOUCHPAD {
                Flags::POINTER
            } else {
                Flags::DIRECT
            },
        )
    }

    /// Where the object is on the input device's axes,
    /// `rmi_2d_sensor_abs_process`.
    fn position(&self, object: &AbsObject) -> (u16, u16) {
        let flip = |axis: &Axis, value: u16, max: u16| {
            if axis.flip {
                max.saturating_sub(value)
            } else {
                value
            }
        };
        let mut x = flip(&self.x, object.x, self.max_x);
        let mut y = flip(&self.y, object.y, self.max_y);
        if self.swap_axes {
            core::mem::swap(&mut x, &mut y);
        }
        (self.x.align(x, self.max_x), self.y.align(y, self.max_y))
    }

    /// Report what is in `slot`, `rmi_2d_sensor_abs_report`.
    pub(super) fn abs_report(&self, input: &InputDevice, object: AbsObject, slot: usize) {
        input.mt_slot(slot);
        let present = object.kind != ObjectType::None;
        input.mt_report_slot_state(object.tool, present);
        if !present {
            return;
        }
        let (x, y) = self.position(&object);
        let (wx, wy) = if self.swap_axes {
            (object.wy, object.wx)
        } else {
            (object.wx, object.wy)
        };
        // A stylus always has a size.
        let least = u8::from(object.kind == ObjectType::Stylus);
        input.report_abs(ABS_MT_POSITION_X, x.into());
        input.report_abs(ABS_MT_POSITION_Y, y.into());
        input.report_abs(ABS_MT_ORIENTATION, i32::from(wx > wy));
        input.report_abs(ABS_MT_PRESSURE, object.z.into());
        input.report_abs(ABS_MT_TOUCH_MAJOR, wx.max(wy).max(least).into());
        input.report_abs(ABS_MT_TOUCH_MINOR, wx.min(wy).max(least).into());
    }
}
