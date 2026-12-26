// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 David Brownell
// Copyright (C) 2008 Nokia Corporation

// Translated in part from Linux 7.3.5's
// drivers/usb/gadget/legacy/cdc2.c, which is GPL-2.0+.

//! The CDC composite gadget, Linux's `g_cdc`: the machine is a network
//! interface and a serial port to the host. The host sees `usb0` (often
//! renamed by the address, as `enx…`) and `/dev/ttyACM0`; here they are
//! `usb0` and `/dev/ttyGS0`.
//!
//! The network function is NCM, not Linux's older ECM: every system that
//! has a driver for one has it for the other, and Windows only for NCM.
//! The device's numbers are therefore not those of Linux's `g_cdc`, which
//! stand for ECM, but those the Linux Foundation has for devices of
//! several functions.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::error::Result;
use kernel::usb::ch9::*;
use kernel::usb::gadget::DriverRegistration;

use crate::composite::{self, CompositeDriver, Config, DeviceStrings, Function, Functions};
use crate::f_acm::Acm;
use crate::f_ncm::{self, Ncm};

const LINUX_FOUNDATION_VENDOR_ID: u16 = 0x1d6b;
const MULTIFUNCTION_COMPOSITE_GADGET: u16 = 0x0104;
const DEVICE_VERSION: u16 = 0x0100;
const DRIVER_DESC: &str = "CDC Composite Gadget";

/// The parameters of Linux's module.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// The network function's: addresses, name and so on.
    pub ncm: f_ncm::Options,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial_number: Option<String>,
    /// The controller to use; any if not named.
    pub udc: Option<String>,
}

struct Cdc {
    options: Options,
    ncm: Arc<Ncm>,
    acm: Arc<Acm>,
}

impl CompositeDriver for Cdc {
    fn name(&self) -> &'static str {
        "g_cdc"
    }

    fn device(&self) -> DeviceDescriptor {
        DeviceDescriptor {
            // Functions with association descriptors.
            bDeviceClass: USB_CLASS_MISC,
            bDeviceSubClass: 2,
            bDeviceProtocol: 1,
            idVendor: LINUX_FOUNDATION_VENDOR_ID,
            idProduct: MULTIFUNCTION_COMPOSITE_GADGET,
            bcdDevice: DEVICE_VERSION,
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
                .unwrap_or_else(|| DRIVER_DESC.into()),
            serial: options.serial_number.clone().unwrap_or_default(),
        }
    }

    fn configurations(&self) -> Result<Vec<(Config, Functions)>> {
        let config = Config {
            label: "CDC Composite (NCM + ACM)".into(),
            value: 1,
            attributes: USB_CONFIG_ATT_SELFPOWER,
            max_power: 0,
        };
        let functions: Functions = Vec::from([
            self.ncm.clone() as Arc<dyn Function>,
            self.acm.clone() as Arc<dyn Function>,
        ]);
        Ok(Vec::from([(config, functions)]))
    }
}

/// The gadget; dropping it takes the device, its interface and its port
/// away.
pub struct Gadget {
    // Off the controller first, then the functions.
    _registration: DriverRegistration,
    ncm: Arc<Ncm>,
    acm: Arc<Acm>,
}

impl Gadget {
    pub fn ncm(&self) -> &Arc<Ncm> {
        &self.ncm
    }

    pub fn acm(&self) -> &Arc<Acm> {
        &self.acm
    }
}

/// Make the machine a network interface and a serial port, as loading
/// Linux's `g_cdc` does. Both are there at once, controller or not.
pub fn load(options: Options) -> Result<Gadget> {
    let ncm = Ncm::new(&options.ncm)?;
    let acm = Acm::new()?;
    let udc = options.udc.clone();
    let driver = Arc::new(Cdc {
        options,
        ncm: ncm.clone(),
        acm: acm.clone(),
    });
    let registration = composite::register(driver, udc.as_deref())?;
    Ok(Gadget {
        _registration: registration,
        ncm,
        acm,
    })
}
