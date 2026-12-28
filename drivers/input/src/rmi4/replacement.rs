// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Touch controllers of replacement screens that stand in for a Synaptics
//! S3706B, as in repaired OnePlus 6 phones.
//!
//! Such a chip is made for one driver, the one the phone came with. It has
//! no RMI4 registers: it knows the few addresses that driver reads, and a
//! read of any other goes on where the last one ended. Its function table
//! has the registers' bases, but neither the functions' numbers nor their
//! interrupt sources. For each interrupt it has one packet, which is read
//! in the order that driver reads it:
//!
//! | From | Bytes | |
//! | --- | --- | --- |
//! | F01 data 0 | 2 | device status, interrupt status |
//! | F12 data 15 | 2 | a bit for each finger that is there |
//! | F12 data 1 | 8 a finger | up to the last finger that is there |
//!
//! So this asks for these registers, in this order, and for no others; and
//! writes only the two that driver writes at its start, device control and
//! interrupt enable. There is no reset by command, which such a chip does
//! not know: it starts when its supplies are switched on.
//!
//! What the driver of the phone reads is from OnePlus's kernel for it
//! (`synaptics_driver_s3320.c`, GPL-2.0-only). That such chips exist, and
//! where they keep their name, was found out by the authors of the patch
//! series "Input: synaptics-rmi4 - add quirks for third party touchscreen
//! controllers" for Linux.

use alloc::string::String;
use alloc::sync::Arc;

use kernel::device::property::FwNode;
use kernel::input::{InputDev, InputDevice};
use kernel::prelude::*;
use kernel::sync::Mutex;

use super::Transport;
use super::driver::Attention;
use super::f12::{DATA1_BYTES_PER_OBJ, parse_object};
use super::sensor_2d::{AbsObject, Sensor};

/// Where the table has F01 and F12 of an S3706B.
const F01_ENTRY: u16 = 0xe3;
const F12_ENTRY: u16 = 0xdd;
/// The name, in F01's queries.
const PRODUCT_ID: u16 = 11;
const PRODUCT_ID_LENGTH: usize = 8;
/// F12's data register 15, after data register 1, in an S3706B.
const OBJECT_ATTENTION: u16 = 3;
const FINGERS: usize = 10;
/// How often to begin with a packet. It has to be read before the next one
/// comes, 16 ms later, which takes its place.
const READS: usize = 3;

const CTRL0_CONFIGURED: u8 = 1 << 7;
const IRQ_ENABLE_ALL: u8 = 0x7f;
const STATUS_UNCONFIGURED: u8 = 1 << 7;
/// F12 has the third interrupt source, after F34 and F01.
const IRQ_TOUCH: u8 = 1 << 2;

/// Where its registers are.
#[derive(Clone, Copy, Debug)]
pub(super) struct Registers {
    f01_control: u16,
    f01_data: u16,
    f12_control: u16,
    f12_data: u16,
}

/// Whether the chip is one of these, and its name. To be asked if its table
/// has no F01, which every RMI4 chip has.
pub(super) fn find(transport: &Transport) -> Result<Option<(Registers, String)>> {
    // The order is that of the phone's driver, too.
    let mut f12 = [0; 4];
    transport.read_block(F12_ENTRY, &mut f12)?;
    let mut f01 = [0; 4];
    transport.read_block(F01_ENTRY, &mut f01)?;
    let [f01_query, _, f01_control, f01_data] = f01.map(u16::from);
    let [_, _, f12_control, f12_data] = f12.map(u16::from);

    let mut name = [0; PRODUCT_ID_LENGTH];
    transport.read_block(f01_query + PRODUCT_ID, &mut name)?;
    if !name.starts_with(b"S3706") {
        return Ok(None);
    }
    let name = name
        .iter()
        .take_while(|byte| byte.is_ascii_graphic())
        .map(|&byte| char::from(byte))
        .collect();
    Ok(Some((
        Registers {
            f01_control,
            f01_data,
            f12_control,
            f12_data,
        },
        name,
    )))
}

/// A running chip.
pub(super) struct Replacement {
    transport: Transport,
    registers: Registers,
    sensor: Sensor,
    input: Arc<InputDevice>,
    /// One packet at a time.
    reading: Mutex<()>,
}

/// What `transport` has at `registers`, for `input` to declare. `node`
/// describes the sensor.
pub(super) fn sensor(
    transport: &Transport,
    registers: &Registers,
    node: Option<&FwNode>,
    input: &mut InputDev,
) -> Result<Sensor> {
    let mut size = [0; 4];
    transport.read_block(registers.f12_control, &mut size)?;
    let mut sensor = Sensor::of_probe(node);
    sensor.max_x = u16::from_le_bytes([size[0], size[1]]);
    sensor.max_y = u16::from_le_bytes([size[2], size[3]]);
    if sensor.max_x == 0 || sensor.max_y == 0 {
        dev_err!(transport.dev(), "a sensor without a size\n");
        return Err(ENODEV);
    }
    sensor.configure_input(input, FINGERS)?;
    Ok(sensor)
}

impl Replacement {
    pub(super) fn new(
        transport: Transport,
        registers: Registers,
        sensor: Sensor,
        input: Arc<InputDevice>,
    ) -> Replacement {
        Replacement {
            transport,
            registers,
            sensor,
            input,
            reading: Mutex::__new(()),
        }
    }

    /// Read the packet of an interrupt, and report its fingers.
    fn read_packet(&self) -> Result {
        let _one = self.reading.lock();
        for _ in 0..READS {
            if self.try_packet()? {
                return Ok(());
            }
        }
        Err(EIO)
    }

    /// False if a new packet took the place of the one being read.
    fn try_packet(&self) -> Result<bool> {
        let registers = &self.registers;
        let mut status = [0; 2];
        self.transport.read_block(registers.f01_data, &mut status)?;
        let [status, irqs] = status;
        // It has started again, or, before the first touch, has no packet:
        // then these are other bytes.
        if status & STATUS_UNCONFIGURED != 0 {
            return self.configure().map(|()| true);
        }
        if irqs & IRQ_TOUCH == 0 {
            return Ok(true);
        }
        let mut there = [0; 2];
        self.transport
            .read_block(registers.f12_data + OBJECT_ATTENTION, &mut there)?;
        let there = u16::from_le_bytes(there);
        let count = (u16::BITS - there.leading_zeros()) as usize;
        if count > FINGERS {
            // The start of the next packet: its interrupt status.
            return Ok(false);
        }
        let mut packet = [0; FINGERS * DATA1_BYTES_PER_OBJ];
        if count != 0 {
            let packet = &mut packet[..count * DATA1_BYTES_PER_OBJ];
            self.transport.read_block(registers.f12_data, packet)?;
        }
        let (objects, _) = packet.as_chunks::<DATA1_BYTES_PER_OBJ>();
        for (slot, object) in objects.iter().enumerate() {
            let object = if there & (1 << slot) != 0 {
                parse_object(object)
            } else {
                AbsObject::NONE
            };
            self.sensor.abs_report(&self.input, object, slot);
        }
        self.input.mt_sync_frame();
        self.input.sync();
        Ok(true)
    }
}

impl Attention for Replacement {
    fn transport(&self) -> &Transport {
        &self.transport
    }

    fn configure(&self) -> Result {
        let control = self.registers.f01_control;
        self.transport.write(control, CTRL0_CONFIGURED)?;
        self.transport.write(control + 1, IRQ_ENABLE_ALL)
    }

    fn process_interrupts(&self) -> Result {
        self.read_packet().inspect_err(|error| {
            dev_err!(
                self.transport.dev(),
                "Failed to read a packet: {:?}\n",
                error
            );
        })
    }
}
