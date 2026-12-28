// SPDX-License-Identifier: GPL-2.0-only

// (C) Copyright 2005 Greg Kroah-Hartman <gregkh@suse.de>
// (C) Copyright Linus Torvalds 1999
// (C) Copyright Johannes Erdfelt 1999-2001
// (C) Copyright Andreas Gal 1999
// (C) Copyright Gregory P. Smith 1999
// (C) Copyright Deti Fliegl 1999
// (C) Copyright Randy Dunlap 2000
// (C) Copyright David Brownell 2000-2004
// (C) Copyright Yggdrasil Computing, Inc. 2000
// (C) Copyright Greg Kroah-Hartman 2002-2003

// Translated in part from Linux 7.3.5's drivers/usb/core/generic.c, whose
// copyright lines these are, and message.c, which has none (GPL-2.0-only).

//! A device that is plugged in, as the core sees it (`struct usb_device`),
//! and the requests every device understands (`message.c`).

use core::sync::atomic::{AtomicBool, Ordering};

use rust_alloc::string::String;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use super::ch9::{
    CtrlRequest, DeviceDescriptor, Speed, USB_CLASS_VENDOR_SPEC, USB_DIR_IN, USB_DT_CONFIG,
    USB_DT_DEVICE, USB_DT_STRING, USB_ENDPOINT_HALT, USB_RECIP_ENDPOINT, USB_RECIP_INTERFACE,
    USB_REQ_CLEAR_FEATURE, USB_REQ_GET_DESCRIPTOR, USB_REQ_GET_STATUS, USB_REQ_SET_CONFIGURATION,
    USB_REQ_SET_INTERFACE,
};
use super::config::{self, CONFIG_LEN, DEVICE_LEN, HostConfig, HostInterface};
use super::hcd::{Buffer, Hcd, Place};
use crate::error::{EINVAL, EMSGSIZE, ENODEV, Result};
use crate::sync::SpinLock;
use crate::time::Delta;

#[cfg(test)]
mod tests;

/// `USB_CTRL_GET_TIMEOUT` and `USB_CTRL_SET_TIMEOUT`.
pub const CTRL_TIMEOUT: Delta = Delta::from_secs(5);

/// The language strings are asked in if the device does not say
/// (US English).
const ENGLISH: u16 = 0x0409;

/// What a device says about itself in words.
#[derive(Clone, PartialEq, Eq, Default, Debug)]
pub struct Strings {
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
}

/// A device in a slot of its controller.
pub struct UsbDevice {
    pub hcd: Arc<Hcd>,
    pub slot: u8,
    pub place: Place,
    /// Where it is, as in Linux's names: `1-2.4`.
    pub path: String,
    /// How many hubs are above it, the root hub included.
    pub level: u8,
    gone: AtomicBool,
    /// The settings its interfaces are in, by their place in the
    /// configuration.
    settings: SpinLock<Vec<u8>>,
}

impl UsbDevice {
    pub fn new(hcd: Arc<Hcd>, slot: u8, place: Place, path: String, level: u8) -> UsbDevice {
        UsbDevice {
            hcd,
            slot,
            place,
            path,
            level,
            gone: AtomicBool::new(false),
            settings: SpinLock::__new(Vec::new()),
        }
    }

    pub fn speed(&self) -> Speed {
        self.place.speed
    }

    /// It was unplugged, or its controller is gone.
    pub fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Acquire) || self.hcd.is_gone()
    }

    pub(super) fn leave(&self) {
        self.gone.store(true, Ordering::Release);
    }

    fn check(&self) -> Result {
        if self.is_gone() { Err(ENODEV) } else { Ok(()) }
    }

    /// Transfer the first `len` bytes of `buffer` on the endpoint with
    /// address `endpoint`, and wait for it: how many it were
    /// (`usb_bulk_msg`).
    pub fn transfer(&self, endpoint: u8, buffer: &Buffer, len: u32, timeout: Delta) -> Result<u32> {
        self.check()?;
        let data = Some((buffer, len));
        self.hcd.transfer(self.slot, endpoint, None, data, timeout)
    }

    /// Ask for up to `len` bytes (`usb_control_msg` to the host).
    pub fn control_in(
        &self,
        kind: u8,
        request: u8,
        value: u16,
        index: u16,
        len: u16,
    ) -> Result<Vec<u8>> {
        self.check()?;
        let buffer = self.hcd.buffer(len.max(1).into())?;
        let request = CtrlRequest {
            bRequestType: USB_DIR_IN | kind,
            bRequest: request,
            wValue: value,
            wIndex: index,
            wLength: len,
        };
        let data = Some((&buffer, len.into()));
        let got = self
            .hcd
            .transfer(self.slot, 0, Some(request), data, CTRL_TIMEOUT)?;
        let mut bytes = rust_alloc::vec![0; got as usize];
        buffer.read_slice(0, &mut bytes)?;
        Ok(bytes)
    }

    /// Tell it something (`usb_control_msg` to the device).
    pub fn control_out(
        &self,
        kind: u8,
        request: u8,
        value: u16,
        index: u16,
        bytes: &[u8],
    ) -> Result {
        self.check()?;
        let len = u16::try_from(bytes.len()).map_err(|_| EINVAL)?;
        let request = CtrlRequest {
            bRequestType: kind,
            bRequest: request,
            wValue: value,
            wIndex: index,
            wLength: len,
        };
        let buffer = if bytes.is_empty() {
            None
        } else {
            let buffer = self.hcd.buffer(bytes.len())?;
            buffer.write_slice(0, bytes)?;
            Some(buffer)
        };
        let data = buffer.as_ref().map(|buffer| (buffer, len.into()));
        self.hcd
            .transfer(self.slot, 0, Some(request), data, CTRL_TIMEOUT)
            .map(|_| ())
    }

    /// Up to `len` bytes of a descriptor (`usb_get_descriptor`).
    pub fn descriptor(&self, kind: u8, number: u8, language: u16, len: u16) -> Result<Vec<u8>> {
        let value = u16::from(kind) << 8 | u16::from(number);
        self.control_in(0, USB_REQ_GET_DESCRIPTOR, value, language, len)
    }

    /// `usb_get_device_descriptor`.
    pub fn device_descriptor(&self) -> Result<DeviceDescriptor> {
        let bytes = self.descriptor(USB_DT_DEVICE, 0, 0, DEVICE_LEN as u16)?;
        if bytes.len() != DEVICE_LEN {
            return Err(EMSGSIZE);
        }
        config::device(&bytes)
    }

    /// Configuration number `number` of those it has, counted from 0
    /// (`usb_get_configuration`).
    pub fn configuration(&self, number: u8) -> Result<HostConfig> {
        let head = self.descriptor(USB_DT_CONFIG, number, 0, CONFIG_LEN as u16)?;
        let total = config::total_length(&head)?;
        let bytes = self.descriptor(USB_DT_CONFIG, number, 0, total)?;
        config::configuration(&bytes, self.speed())
    }

    /// Two bytes that tell how `index` of the kind `recipient` is
    /// (`usb_get_std_status`).
    pub fn status(&self, recipient: u8, index: u16) -> Result<u16> {
        let bytes = self.control_in(recipient, USB_REQ_GET_STATUS, 0, index, 2)?;
        let bytes: [u8; 2] = bytes[..].try_into().map_err(|_| EMSGSIZE)?;
        Ok(u16::from_le_bytes(bytes))
    }

    /// The strings that `device` names.
    pub fn strings(&self, device: &DeviceDescriptor) -> Strings {
        let numbers = [device.iManufacturer, device.iProduct, device.iSerialNumber];
        if numbers == [0; 3] {
            return Strings::default();
        }
        // The languages it knows; the first is as good as any.
        let language = match self.descriptor(USB_DT_STRING, 0, 0, 255).as_deref() {
            Ok([length, USB_DT_STRING, low, high, ..]) if *length >= 4 => {
                u16::from_le_bytes([*low, *high])
            }
            _ => ENGLISH,
        };
        let [manufacturer, product, serial] = numbers.map(|number| {
            if number == 0 {
                return None;
            }
            let bytes = self.descriptor(USB_DT_STRING, number, language, 255);
            text(&bytes.ok()?)
        });
        Strings {
            manufacturer,
            product,
            serial,
        }
    }

    /// Set the device to `config`, with the first setting of each interface
    /// (`usb_set_configuration`).
    pub fn configure(&self, config: &HostConfig) -> Result {
        self.check()?;
        let add = config
            .interfaces
            .iter()
            .filter_map(|settings| settings.first())
            .flat_map(|setting| setting.endpoints.iter().copied())
            .collect::<Vec<_>>();
        let slot = self.slot;
        // The controller first: it may not have the time for them.
        self.hcd.ask(move |ops| ops.configure(slot, &[], &add))??;
        self.control_out(0, USB_REQ_SET_CONFIGURATION, config.value.into(), 0, &[])?;
        *self.settings.lock() = config
            .interfaces
            .iter()
            .map(|settings| settings[0].desc.bAlternateSetting)
            .collect();
        Ok(())
    }

    /// Use another setting of an interface (`usb_set_interface`). `number`
    /// is its place in the configuration, `settings` what it has.
    pub fn set_interface(&self, number: usize, settings: &[HostInterface], wanted: u8) -> Result {
        self.check()?;
        let find = |setting: u8| {
            settings
                .iter()
                .find(|at| at.desc.bAlternateSetting == setting)
                .ok_or(EINVAL)
        };
        let now = *self.settings.lock().get(number).ok_or(EINVAL)?;
        let (old, new) = (find(now)?, find(wanted)?);
        let change = |from: &HostInterface, to: &HostInterface| {
            let slot = self.slot;
            let drop: Vec<u8> = from
                .endpoints
                .iter()
                .map(|endpoint| endpoint.desc.bEndpointAddress)
                .collect();
            let add = to.endpoints.clone();
            self.hcd
                .ask(move |ops| ops.configure(slot, &drop, &add))
                .and_then(|result| result)
        };
        change(old, new)?;
        let interface = new.desc.bInterfaceNumber.into();
        let told = self.control_out(
            USB_RECIP_INTERFACE,
            USB_REQ_SET_INTERFACE,
            wanted.into(),
            interface,
            &[],
        );
        if let Err(error) = told {
            // It is as it was.
            let _ = change(new, old);
            return Err(error);
        }
        self.settings.lock()[number] = wanted;
        Ok(())
    }

    /// Have an endpoint that has refused a transfer go on
    /// (`usb_clear_halt`). The driver of the controller has got its side
    /// going when the transfer ended.
    pub fn clear_halt(&self, endpoint: u8) -> Result {
        self.control_out(
            USB_RECIP_ENDPOINT,
            USB_REQ_CLEAR_FEATURE,
            USB_ENDPOINT_HALT,
            endpoint.into(),
            &[],
        )
    }
}

/// The text of a string descriptor.
fn text(bytes: &[u8]) -> Option<String> {
    let [length, USB_DT_STRING, ..] = bytes else {
        return None;
    };
    let bytes = bytes.get(2..usize::from(*length).min(bytes.len()))?;
    let (units, _) = bytes.as_chunks::<2>();
    let units = units.iter().map(|unit| u16::from_le_bytes(*unit));
    let text: String = char::decode_utf16(units)
        .map(|unit| unit.unwrap_or('?'))
        // It goes to the log and to files of one line.
        .map(|at| if at.is_control() { '?' } else { at })
        .collect();
    (!text.is_empty()).then_some(text)
}

/// Which of its configurations a device is to be in, if it can have
/// `current` mA (`usb_choose_configuration`): the first with something in it
/// that a driver of a class can use, or else the first.
pub fn choose(configs: &[HostConfig], speed: Speed, current: u32) -> Option<&HostConfig> {
    let unit = if speed >= Speed::Super { 8 } else { 2 };
    let fits = |config: &&HostConfig| u32::from(config.max_power) * unit <= current;
    let general = |config: &&HostConfig| {
        let first = config
            .interfaces
            .first()
            .and_then(|settings| settings.first());
        first.is_some_and(|first| first.desc.bInterfaceClass != USB_CLASS_VENDOR_SPEC)
    };
    let mut fitting = configs.iter().filter(fits);
    fitting.clone().find(general).or(fitting.next())
}
