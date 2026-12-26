// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2003 Al Borchers (alborchers@steinerpoint.com)
// Copyright (C) 2004 David Brownell

// Translated in part from Linux 7.3.5's
// drivers/usb/gadget/legacy/serial.c, which is GPL-2.0+.

//! The serial gadget, Linux's `g_serial`: the machine is a USB device with
//! serial ports, one unless told otherwise. The host sees each as a modem
//! (`/dev/ttyACM0` on Linux), this machine as `/dev/ttyGS0`.
//!
//! Only the CDC ACM form is here (`use_acm=1`, Linux's default), not the
//! vendor-specific one and not OBEX.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::error::{EINVAL, Result};
use kernel::usb::ch9::*;
use kernel::usb::gadget::DriverRegistration;

use crate::composite::{self, CompositeDriver, Config, DeviceStrings, Function};
use crate::f_acm::Acm;

/// The product's number, given to Linux's gadget by NetChip.
const GS_VENDOR_ID: u16 = 0x0525;
const GS_CDC_PRODUCT_ID: u16 = 0xa4a7;
const GS_VERSION_NUM: u16 = 0x2400;
const GS_VERSION_NAME: &str = "Gadget Serial v2.4";

/// The parameters of Linux's module.
#[derive(Clone, Debug)]
pub struct Options {
    /// How many serial ports.
    pub n_ports: usize,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial_number: Option<String>,
    /// The controller to use; any if not named.
    pub udc: Option<String>,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            n_ports: 1,
            manufacturer: None,
            product: None,
            serial_number: None,
            udc: None,
        }
    }
}

struct Serial {
    options: Options,
    /// The ports are there from the start, host or not.
    ports: Vec<Arc<Acm>>,
}

impl CompositeDriver for Serial {
    fn name(&self) -> &'static str {
        "g_serial"
    }

    fn device(&self) -> DeviceDescriptor {
        DeviceDescriptor {
            bDeviceClass: USB_CLASS_COMM,
            idVendor: GS_VENDOR_ID,
            idProduct: GS_CDC_PRODUCT_ID,
            bcdDevice: GS_VERSION_NUM,
            ..DeviceDescriptor::default()
        }
    }

    fn strings(&self) -> DeviceStrings {
        let options = &self.options;
        DeviceStrings {
            manufacturer: options.manufacturer.clone().unwrap_or_default(),
            product: options
                .product
                .clone()
                .unwrap_or_else(|| GS_VERSION_NAME.into()),
            serial: options.serial_number.clone().unwrap_or_default(),
        }
    }

    fn configurations(&self) -> Result<Vec<(Config, Vec<Arc<dyn Function>>)>> {
        let config = Config {
            label: "CDC ACM config".into(),
            value: 2,
            attributes: USB_CONFIG_ATT_SELFPOWER,
            max_power: 0,
        };
        let functions = self
            .ports
            .iter()
            .map(|port| port.clone() as Arc<dyn Function>)
            .collect();
        Ok(Vec::from([(config, functions)]))
    }
}

/// The gadget; dropping it takes the device and its ports away.
pub struct Gadget {
    // Off the controller first, then the ports.
    _registration: DriverRegistration,
    ports: Vec<Arc<Acm>>,
}

impl Gadget {
    /// The functions, one per serial port.
    pub fn ports(&self) -> &[Arc<Acm>] {
        &self.ports
    }
}

/// Make the machine a serial device, as loading Linux's `g_serial` does.
pub fn load(options: Options) -> Result<Gadget> {
    if options.n_ports == 0 || options.n_ports > 8 {
        return Err(EINVAL);
    }
    let ports = (0..options.n_ports)
        .map(|_| Acm::new())
        .collect::<Result<Vec<_>>>()?;
    let udc = options.udc.clone();
    let driver = Arc::new(Serial {
        options,
        ports: ports.clone(),
    });
    let registration = composite::register(driver, udc.as_deref())?;
    Ok(Gadget {
        _registration: registration,
        ports,
    })
}
