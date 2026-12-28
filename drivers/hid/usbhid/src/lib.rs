// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! USB keyboards and mice, translated from Linux 7.3.5's simple drivers for
//! them onto `kestrel-rfl`, one module per Linux file.
//!
//! They speak the boot protocol, which the standard made for firmware: every
//! keyboard and mouse knows it, but it has no media keys and no touch pads.
//! Linux normally uses its full HID driver, which Kestrel does not have.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(test)]
mod tests;
pub mod usbkbd;
pub mod usbmouse;

use alloc::boxed::Box;
use alloc::sync::Arc;

use kernel::device::Core;
use kernel::input::{self, BUS_USB, InputDev, InputDevice, InputId};
use kernel::prelude::*;
use kernel::str::CString;
use kernel::usb::ch9::{USB_ENDPOINT_XFER_INT, USB_RECIP_INTERFACE, USB_TYPE_CLASS};
use kernel::usb::hcd::Outcome;
use kernel::usb::{Interface, Urb};

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&usbkbd::THIS_MODULE, &usbmouse::THIS_MODULE];

/// `USB_INTERFACE_CLASS_HID` and `USB_INTERFACE_SUBCLASS_BOOT`.
const CLASS_HID: u8 = 3;
const SUBCLASS_BOOT: u8 = 1;

/// `HID_REQ_SET_IDLE` and `HID_REQ_SET_PROTOCOL`.
const SET_IDLE: u8 = 0x0a;
const SET_PROTOCOL: u8 = 0x0b;

/// The longest report of the boot protocol.
const REPORT: usize = 8;

/// The interrupt endpoint of a boot device: its address, and how much is
/// read at once.
fn endpoint(interface: &Interface<Core<'_>>) -> Result<(u8, u32)> {
    let [endpoint] = interface.settings()[0].endpoints[..] else {
        return Err(ENODEV);
    };
    let desc = endpoint.desc;
    if !desc.dir_in() || desc.xfer_type() != USB_ENDPOINT_XFER_INT {
        return Err(ENODEV);
    }
    Ok((
        desc.bEndpointAddress,
        u32::from(desc.maxp()).min(REPORT as u32),
    ))
}

/// An input device with the name and the identity of `interface`'s device;
/// `kind` is for one that has no name.
fn input_device(interface: &Interface<Core<'_>>, kind: &str) -> Result<InputDev> {
    let (device, strings) = (interface.descriptor(), interface.strings());
    let name = match (&strings.manufacturer, &strings.product) {
        (Some(maker), Some(product)) => CString::try_from_fmt(fmt!("{maker} {product}")),
        (Some(name), None) | (None, Some(name)) => CString::try_from_fmt(fmt!("{name}")),
        (None, None) => CString::try_from_fmt(fmt!(
            "USB HIDBP {kind} {:04x}:{:04x}",
            device.idVendor,
            device.idProduct
        )),
    }?;
    let mut input = InputDev::new();
    input.set_name(&name)?;
    input.set_phys(&interface.phys()?)?;
    input.set_id(InputId {
        bustype: BUS_USB,
        vendor: device.idVendor,
        product: device.idProduct,
        version: device.bcdDevice,
    });
    Ok(input)
}

/// Have the device speak the boot protocol, and only when something
/// changes. Linux's simple drivers leave out the first, and rely on the
/// firmware or on the device.
fn begin(interface: &Interface<Core<'_>>) {
    let device = interface.usb_device();
    let number = interface.settings()[0].desc.bInterfaceNumber.into();
    let kind = USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    // One that refuses may do it anyway.
    for request in [SET_PROTOCOL, SET_IDLE] {
        let _ = device.control_out(kind, request, 0, number, &[]);
    }
}

/// Read reports from `interface` for as long as its driver is bound, and
/// give each to `report`.
fn read_reports(
    interface: &Interface<Core<'_>>,
    input: Arc<InputDevice>,
    report: impl Fn(&InputDevice, &[u8; REPORT]) + Send + Sync + 'static,
) -> Result<Urb> {
    let (address, len) = endpoint(interface)?;
    let buffer = interface.usb_device().hcd.buffer(REPORT)?;
    let complete = move |urb: &Urb, outcome: Outcome| {
        match outcome.status {
            Ok(()) => {
                let mut bytes = [0; REPORT];
                let got = (outcome.actual as usize).min(REPORT);
                // An empty report says nothing, not that all was let go.
                if got > 0 && urb.buffer().read_slice(0, &mut bytes[..got]).is_ok() {
                    report(&input, &bytes);
                }
            }
            // It was stopped or unplugged.
            Err(ESHUTDOWN | ENODEV) => return,
            Err(_) => {}
        }
        if let Err(error) = urb.submit(None, len)
            && error != EPERM
        {
            pr_err!("can't resubmit intr, status {:?}\n", error);
        }
    };
    let urb = Urb::new(interface, address, buffer, Box::new(complete));
    urb.submit(None, len)?;
    Ok(urb)
}

/// What the drivers keep for a bound interface.
pub struct Hid {
    // Stopped before the input device goes.
    _reports: Urb,
    _input: input::Registration,
}
