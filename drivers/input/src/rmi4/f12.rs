// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2012-2016 Synaptics Incorporated

// Translated from Linux 7.3.5's drivers/input/rmi4/rmi_f12.c
// (GPL-2.0-only), onto kestrel-rfl.

//! F12, touch: what is on the sensor and where, up to a number of objects
//! the chip gives, eight bytes each.
//!
//! The function describes its own registers. All its data registers are
//! read together at each interrupt, and data register 1 has the objects.
//!
//! Difference from Linux: relative motion (data register 9), which Linux
//! declares but never reports for this function, is not declared.

use alloc::vec::Vec;

use kernel::device::property::FwNode;
use kernel::input::InputDev;
use kernel::input::mt::{MT_TOOL_FINGER, MT_TOOL_PALM, MT_TOOL_PEN};
use kernel::prelude::*;
use kernel::sync::Mutex;

use super::Transport;
use super::driver::{FunctionDescriptor, IrqBits, RegisterDescriptor, Shared};
use super::sensor_2d::{AbsObject, ObjectType, Sensor};

const OBJECT_FINGER: u8 = 0x01;
const OBJECT_STYLUS: u8 = 0x02;
const OBJECT_PALM: u8 = 0x03;
const OBJECT_UNCLASSIFIED: u8 = 0x04;

pub(super) const DATA1_BYTES_PER_OBJ: usize = 8;
const QUERY_RESOLUTION: u16 = 29;
/// The register with the sensor's size, and the most it may have.
const CONTROL_SENSOR_TUNING: u16 = 8;
const SENSOR_TUNING_MAX: usize = 15;

fn le16(bytes: &[u8], at: usize) -> u16 {
    match bytes.get(at..at + 2) {
        Some(&[low, high]) => u16::from_le_bytes([low, high]),
        _ => 0,
    }
}

/// The function, `struct f12_data`.
pub(super) struct F12 {
    data_base: u16,
    sensor: Sensor,
    /// Where data register 1 is in what is read, and how many objects it
    /// has room for.
    objects: Option<(usize, usize)>,
    /// What is read at each interrupt.
    packet: Mutex<Vec<u8>>,
    /// The source for touches, and the one for relative motion.
    abs_irq: IrqBits,
    rel_irq: IrqBits,
}

impl F12 {
    /// `rmi_f12_probe`. Of the chip's `irq_registers` status registers the
    /// function's sources start at `first_source`; `input` gets the axes.
    pub(super) fn probe(
        transport: &Transport,
        entry: &FunctionDescriptor,
        node: Option<&FwNode>,
        (irq_registers, first_source): (usize, usize),
        input: &mut InputDev,
    ) -> Result<F12> {
        let dev = transport.dev();
        let general = transport.read(entry.query_base).map_err(|error| {
            dev_err!(dev, "Failed to read general info register: {:?}\n", error);
            ENODEV
        })?;
        if general & 1 == 0 {
            dev_err!(
                dev,
                "Behavior of F12 without register descriptors is undefined.\n"
            );
            return Err(ENODEV);
        }
        let descriptor = |index: u16, name: &str| {
            RegisterDescriptor::read(transport, entry.query_base + 1 + 3 * index).inspect_err(
                |error| {
                    dev_err!(
                        dev,
                        "Failed to read the {} Register Descriptor: {:?}\n",
                        name,
                        error
                    );
                },
            )
        };
        let query = descriptor(0, "Query")?;
        let control = descriptor(1, "Control")?;
        let data = descriptor(2, "Data")?;

        let packet_size = usize::try_from(data.size())
            .ok()
            .filter(|&size| size <= usize::from(u16::MAX))
            .ok_or_else(|| {
                dev_err!(dev, "Invalid data packet size: {}\n", data.size());
                EINVAL
            })?;
        let mut sensor = Sensor::of_probe(node);
        read_sensor_tuning(transport, entry, &query, &control, &mut sensor)?;

        let mut offset = 0;
        let mut objects = None;
        for item in data.items() {
            if item.register == 1 {
                if item.subpackets() > 255 {
                    dev_err!(dev, "Too many fingers declared: {}\n", item.subpackets());
                    return Err(EINVAL);
                }
                objects = Some((offset, item.subpackets()));
            }
            offset += item.size as usize;
        }
        if let Some((_, fingers)) = objects {
            sensor.configure_input(input, fingers)?;
        }
        Ok(F12 {
            data_base: entry.data_base,
            sensor,
            objects,
            packet: Mutex::__new(alloc::vec![0; packet_size]),
            abs_irq: IrqBits::new(irq_registers, first_source, 1),
            rel_irq: IrqBits::new(irq_registers, first_source + 1, 1),
        })
    }

    /// `rmi_f12_config`.
    pub(super) fn config(&self, shared: &Shared) -> Result {
        if self.objects.is_some() {
            shared.set_irq_bits(&self.abs_irq)?;
        } else {
            shared.clear_irq_bits(&self.abs_irq)?;
        }
        shared.clear_irq_bits(&self.rel_irq)
    }

    /// Something moved, `rmi_f12_attention`.
    pub(super) fn attention(&self, shared: &Shared) {
        let mut packet = self.packet.lock();
        if let Err(error) = shared.transport.read_block(self.data_base, &mut packet) {
            dev_err!(
                shared.transport.dev(),
                "Failed to read object data. Code: {:?}.\n",
                error
            );
            return;
        }
        if let Some((offset, count)) = self.objects {
            let bytes = packet.get(offset..).unwrap_or(&[]);
            let (objects, _) = bytes.as_chunks::<DATA1_BYTES_PER_OBJ>();
            for (slot, object) in objects.iter().take(count).enumerate() {
                self.sensor
                    .abs_report(&shared.input, parse_object(object), slot);
            }
        }
        shared.input.mt_sync_frame();
    }
}

/// One object of data register 1, from `rmi_f12_process_objects`. Kinds
/// that are not known count as nothing there.
pub(super) fn parse_object(bytes: &[u8; DATA1_BYTES_PER_OBJ]) -> AbsObject {
    let (kind, tool) = match bytes[0] {
        OBJECT_FINGER => (ObjectType::Finger, MT_TOOL_FINGER),
        OBJECT_STYLUS => (ObjectType::Stylus, MT_TOOL_PEN),
        OBJECT_PALM => (ObjectType::Palm, MT_TOOL_PALM),
        OBJECT_UNCLASSIFIED => (ObjectType::Unclassified, MT_TOOL_FINGER),
        _ => (ObjectType::None, MT_TOOL_FINGER),
    };
    AbsObject {
        kind,
        tool,
        x: le16(bytes, 1),
        y: le16(bytes, 3),
        z: bytes[5],
        wx: bytes[6],
        wy: bytes[7],
    }
}

/// How large the sensor is, in its units and in millimetres,
/// `rmi_f12_read_sensor_tuning`.
fn read_sensor_tuning(
    transport: &Transport,
    entry: &FunctionDescriptor,
    query: &RegisterDescriptor,
    control: &RegisterDescriptor,
    sensor: &mut Sensor,
) -> Result {
    let dev = transport.dev();
    let (Some(item), Some(offset)) = (
        control.get(CONTROL_SENSOR_TUNING),
        control.offset(CONTROL_SENSOR_TUNING),
    ) else {
        dev_err!(
            dev,
            "F12 does not have the sensor tuning control register\n"
        );
        return Err(ENODEV);
    };
    let mut buffer = [0; SENSOR_TUNING_MAX];
    let Some(tuning) = buffer.get_mut(..item.size as usize) else {
        dev_err!(
            dev,
            "F12 control8 should be no bigger than {} bytes, not: {}\n",
            SENSOR_TUNING_MAX,
            item.size
        );
        return Err(ENODEV);
    };
    transport.read_block(entry.control_base + offset, tuning)?;

    let mut at = 0;
    if item.has_subpacket(0) {
        sensor.max_x = le16(tuning, at);
        sensor.max_y = le16(tuning, at + 2);
        at += 4;
    }
    let mut pitch = (0, 0);
    if item.has_subpacket(1) {
        pitch = (le16(tuning, at), le16(tuning, at + 2));
        at += 4;
    }
    // The inactive border.
    if item.has_subpacket(2) {
        at += 4;
    }
    // When the device tree has the size, we're done.
    if sensor.x_mm != 0 && sensor.y_mm != 0 {
        return Ok(());
    }
    // The resolution query register has the units in a millimetre.
    let (x_mm, y_mm) = if let Some(offset) = query.offset(QUERY_RESOLUTION) {
        let resolution = transport
            .read(entry.query_base + offset)
            .inspect_err(|error| dev_err!(dev, "Failed to read DPM value: {:?}\n", error))?;
        let resolution = u16::from(resolution);
        (
            sensor.max_x.checked_div(resolution).unwrap_or(0).into(),
            sensor.max_y.checked_div(resolution).unwrap_or(0).into(),
        )
    } else {
        let receivers = if item.has_subpacket(3) {
            let count = |at: usize| tuning.get(at).copied().unwrap_or(0);
            (count(at), count(at + 1))
        } else {
            (0, 0)
        };
        (
            (u32::from(pitch.0) * u32::from(receivers.0)) >> 12,
            (u32::from(pitch.1) * u32::from(receivers.1)) >> 12,
        )
    };
    if sensor.x_mm == 0 {
        sensor.x_mm = x_mm;
    }
    if sensor.y_mm == 0 {
        sensor.y_mm = y_mm;
    }
    Ok(())
}
