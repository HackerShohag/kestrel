// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2011-2016 Synaptics Incorporated
// Copyright (c) 2011 Unixphere

// Translated from Linux 7.3.5's drivers/input/rmi4/rmi_i2c.c and
// rmi_bus.c (GPL-2.0-only), onto kestrel-rfl.

//! Touch screens and touch pads that speak Synaptics' RMI4, on I2C.
//!
//! An RMI4 chip is a set of *functions*, each with its registers and
//! interrupt sources: F01 controls the device, F12 reports touches. A
//! table in the chip lists them (`driver`). Registers have 16-bit
//! addresses; the upper byte is a page, chosen by writing it to register
//! 0xff of any page.
//!
//! The controllers of some replacement screens only look like such a chip;
//! `replacement` is for them.
//!
//! Differences from Linux: the functions are parts of one driver, not
//! devices on a bus of their own with an interrupt each, and only F01 and
//! F12 are supported. The others (F34 updates the firmware, F54 is for
//! diagnosis) are left alone. The device's attributes are in
//! `/sys/bus/rmi4/devices/rmi4-NN/`, a plain directory. The initial reset
//! is waited for asleep. A device tree that describes no trigger for the
//! interrupt gets the controller's default, not a low level. There is no
//! suspend.

pub mod driver;
mod f01;
mod f12;
mod replacement;
mod sensor_2d;
#[cfg(test)]
mod tests;

use alloc::vec::Vec;

use core::sync::atomic::{AtomicU32, Ordering};

use kernel::device::property::FwNode;
use kernel::device::{Core, Device};
use kernel::i2c::{self, I2C_FUNC_I2C, I2cClient, I2cMsg};
use kernel::of;
use kernel::prelude::*;
use kernel::regulator::{Enabled, Regulator};
use kernel::sync::Mutex;
use kernel::sync::aref::ARef;
use kernel::time::delay;

const PAGE_SELECT_REGISTER: u8 = 0xff;

/// The way to the chip's registers, `struct rmi_i2c_xport`.
pub(crate) struct Transport {
    client: ARef<I2cClient>,
    /// The page the chip is at; unknown after a failed change.
    page: Mutex<Option<u8>>,
}

impl Transport {
    fn new(client: ARef<I2cClient>) -> Transport {
        Transport {
            client,
            page: Mutex::__new(None),
        }
    }

    /// The device messages are about.
    pub(crate) fn dev(&self) -> &Device {
        (*self.client).as_ref()
    }

    /// `rmi_set_page`, with the page locked.
    fn set_page(&self, current: &mut Option<u8>, page: u8) -> Result {
        if *current == Some(page) {
            return Ok(());
        }
        *current = None;
        let result = match self.client.master_send(&[PAGE_SELECT_REGISTER, page]) {
            Ok(2) => Ok(()),
            Ok(_) => Err(EIO),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            dev_err!(self.dev(), "set page failed: {:?}\n", error);
            return Err(error);
        }
        *current = Some(page);
        Ok(())
    }

    /// Fill `buf` from register `addr` on, `rmi_read_block`.
    pub(crate) fn read_block(&self, addr: u16, buf: &mut [u8]) -> Result {
        if buf.len() > usize::from(u16::MAX) {
            return Err(EINVAL);
        }
        let [page, offset] = addr.to_be_bytes();
        let mut current = self.page.lock();
        self.set_page(&mut current, page)?;
        let chip = self.client.addr();
        let mut offset = [offset];
        let mut msgs = [
            I2cMsg::write(chip, 0, &mut offset),
            I2cMsg::read(chip, 0, buf),
        ];
        match self.client.adapter().transfer(&mut msgs)? {
            2 => Ok(()),
            _ => Err(EIO),
        }
    }

    /// Write `data` from register `addr` on, `rmi_write_block`.
    pub(crate) fn write_block(&self, addr: u16, data: &[u8]) -> Result {
        if data.len() >= usize::from(u16::MAX) {
            return Err(EINVAL);
        }
        let [page, offset] = addr.to_be_bytes();
        let mut message = Vec::with_capacity(data.len() + 1);
        message.push(offset);
        message.extend_from_slice(data);
        let mut current = self.page.lock();
        self.set_page(&mut current, page)?;
        if self.client.master_send(&message)? == message.len() {
            Ok(())
        } else {
            Err(EIO)
        }
    }

    /// Register `addr`, `rmi_read`.
    pub(crate) fn read(&self, addr: u16) -> Result<u8> {
        let mut byte = [0];
        self.read_block(addr, &mut byte)?;
        Ok(byte[0])
    }

    /// Set register `addr`, `rmi_write`.
    pub(crate) fn write(&self, addr: u16, value: u8) -> Result {
        self.write_block(addr, &[value])
    }
}

/// An optional number of a node, 0 if it is not there,
/// `rmi_of_property_read_u32`.
fn property_u32(node: Option<&FwNode>, name: &CStr) -> u32 {
    node.map_or(0, |node| node.property_read::<u32>(name).or(0))
}

/// The number of the next chip, for its name.
static TRANSPORT_DEVICES: AtomicU32 = AtomicU32::new(0);

/// A bound chip. Dropped in this order: what the core has, then the
/// supplies.
pub struct RmiI2c<'bound> {
    rmi: driver::RmiDevice<'bound>,
    _vio: Regulator<Enabled>,
    _vdd: Regulator<Enabled>,
}

impl RmiI2c<'_> {
    /// The chip.
    pub fn rmi(&self) -> &driver::RmiDevice<'_> {
        &self.rmi
    }
}

/// `rmi_i2c_probe`.
fn rmi_i2c_probe<'bound>(client: &'bound I2cClient<Core<'_>>) -> Result<RmiI2c<'bound>> {
    let dev: &'bound Device<Core<'_>> = client.as_ref();
    let irq = client.irq()?;
    if client.adapter().functionality() & I2C_FUNC_I2C != I2C_FUNC_I2C {
        dev_err!(dev, "adapter does not support required functionality\n");
        return Err(ENODEV);
    }
    let vdd = Regulator::<Enabled>::get(dev, c"vdd")?;
    let vio = Regulator::<Enabled>::get(dev, c"vio")?;
    delay::msleep(property_u32(dev.fwnode(), c"syna,startup-delay-ms"));

    let transport = Transport::new(client.into());
    // Setting the page to zero will (a) make sure the PSR is in a known
    // state, and (b) make sure we can talk to the device.
    transport
        .set_page(&mut transport.page.lock(), 0)
        .inspect_err(|_| {
            dev_err!(dev, "Failed to set page select to 0\n");
        })?;
    dev_info!(dev, "registering I2C-connected sensor\n");
    let number = TRANSPORT_DEVICES.fetch_add(1, Ordering::Relaxed);
    let rmi = driver::RmiDevice::probe(transport, irq, dev.fwnode(), number)?;
    Ok(RmiI2c {
        rmi,
        _vio: vio,
        _vdd: vdd,
    })
}

kernel::of_device_table!(
    RMI_I2C_OF_MATCH,
    (),
    [(of::DeviceId::new(c"syna,rmi4-i2c"), ())]
);
kernel::i2c_device_table!(RMI_ID, (), [(i2c::DeviceId::new(c"rmi4_i2c"), ())]);

struct RmiI2cDriver;

impl i2c::Driver for RmiI2cDriver {
    type IdInfo = ();
    type Data<'bound> = RmiI2c<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&RMI_I2C_OF_MATCH);
    const I2C_ID_TABLE: Option<i2c::IdTable<()>> = Some(&RMI_ID);

    fn probe<'bound>(
        client: &'bound I2cClient<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<RmiI2c<'bound>, Error> + 'bound {
        rmi_i2c_probe(client)
    }
}

kernel::module_i2c_driver! {
    type: RmiI2cDriver,
    name: "rmi4_i2c",
    authors: ["Christopher Heiny <cheiny@synaptics.com>", "Andrew Duggan <aduggan@synaptics.com>"],
    description: "RMI I2C driver",
    license: "GPL",
}
