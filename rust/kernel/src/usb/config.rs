// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) the authors of Linux's drivers/usb/core/config.c, which carries no copyright line of its own

// Translated in part from that file of Linux 7.3.5 (GPL-2.0-only).

//! What a device says about itself: its descriptors, read by the host.
//!
//! Anything can be plugged in, so nothing here is believed. Lengths are
//! checked, counts are limited, and what makes no sense is left out or
//! corrected the way Linux does it, as many devices that work well elsewhere
//! get some of it wrong.

use rust_alloc::vec::Vec;

use super::ch9::{
    DeviceDescriptor, EndpointDescriptor, InterfaceDescriptor, Speed, USB_DT_CONFIG, USB_DT_DEVICE,
    USB_DT_ENDPOINT, USB_DT_INTERFACE, USB_ENDPOINT_DIR_MASK, USB_ENDPOINT_MAXP_MASK,
    USB_ENDPOINT_NUMBER_MASK, USB_ENDPOINT_XFER_BULK, USB_ENDPOINT_XFER_CONTROL,
    USB_ENDPOINT_XFER_INT, USB_ENDPOINT_XFER_ISOC,
};
use crate::error::{EINVAL, Result};

/// The length of a device descriptor.
pub const DEVICE_LEN: usize = 18;
/// The length of the first part of a configuration, which tells that of all.
pub const CONFIG_LEN: usize = 9;
/// `USB_DT_SS_ENDPOINT_COMP`.
const USB_DT_SS_ENDPOINT_COMP: u8 = 0x30;
/// `USB_EP_MAXP_MULT_MASK`: more packets in a microframe.
const MULT_MASK: u16 = 3 << 11;

const MAX_INTERFACES: usize = 32;
const MAX_ALTERNATES: usize = 128;

/// What a SuperSpeed endpoint says beyond its descriptor
/// (`struct usb_ss_ep_comp_descriptor`).
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Companion {
    /// Packets in a burst, less one.
    pub max_burst: u8,
    pub bytes_per_interval: u16,
}

/// An endpoint of a setting (`struct usb_host_endpoint`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HostEndpoint {
    pub desc: EndpointDescriptor,
    /// For a SuperSpeed device.
    pub companion: Option<Companion>,
}

/// One way an interface can be set (`struct usb_host_interface`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct HostInterface {
    /// `bNumEndpoints` is how many are in `endpoints`.
    pub desc: InterfaceDescriptor,
    pub endpoints: Vec<HostEndpoint>,
    /// Descriptors of the class or the vendor that came before the first
    /// endpoint's.
    pub extra: Vec<u8>,
}

/// A configuration (`struct usb_host_config`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct HostConfig {
    /// What to ask the device for to get it.
    pub value: u8,
    pub attributes: u8,
    /// In units of 2 mA, or 8 mA of a SuperSpeed device.
    pub max_power: u8,
    /// The settings of each interface, at least one each.
    pub interfaces: Vec<Vec<HostInterface>>,
}

/// Read a device descriptor.
pub fn device(bytes: &[u8]) -> Result<DeviceDescriptor> {
    let bytes: &[u8; DEVICE_LEN] = bytes.first_chunk().ok_or(EINVAL)?;
    if usize::from(bytes[0]) < DEVICE_LEN || bytes[1] != USB_DT_DEVICE {
        return Err(EINVAL);
    }
    let word = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
    Ok(DeviceDescriptor {
        bcdUSB: word(2),
        bDeviceClass: bytes[4],
        bDeviceSubClass: bytes[5],
        bDeviceProtocol: bytes[6],
        bMaxPacketSize0: bytes[7],
        idVendor: word(8),
        idProduct: word(10),
        bcdDevice: word(12),
        iManufacturer: bytes[14],
        iProduct: bytes[15],
        iSerialNumber: bytes[16],
        bNumConfigurations: bytes[17],
    })
}

/// How long a configuration is with all that belongs to it, from its first
/// [`CONFIG_LEN`] bytes.
pub fn total_length(bytes: &[u8]) -> Result<u16> {
    let head: &[u8; CONFIG_LEN] = bytes.first_chunk().ok_or(EINVAL)?;
    let total = u16::from_le_bytes([head[2], head[3]]);
    let sound = head[1] == USB_DT_CONFIG && usize::from(head[0]) >= CONFIG_LEN;
    if sound && total >= head[0].into() {
        Ok(total)
    } else {
        Err(EINVAL)
    }
}

/// The descriptors in `bytes`, up to the first with an impossible length.
fn descriptors(mut bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    core::iter::from_fn(move || {
        let length = usize::from(*bytes.first()?);
        if length < 2 {
            return None;
        }
        let (first, rest) = bytes.split_at_checked(length)?;
        bytes = rest;
        Some(first)
    })
}

/// Read a configuration of a device with `speed`, with all that belongs to
/// it (`usb_parse_configuration`).
pub fn configuration(bytes: &[u8], speed: Speed) -> Result<HostConfig> {
    let total = usize::from(total_length(bytes)?).min(bytes.len());
    let head = usize::from(bytes[0]);
    let rest = bytes.get(head..total).ok_or(EINVAL)?;
    let mut config = HostConfig {
        value: bytes[5],
        attributes: bytes[7],
        max_power: bytes[8],
        interfaces: Vec::new(),
    };
    // The setting that what comes next belongs to; `None` while it is one
    // that is left out.
    let mut setting: Option<HostInterface> = None;
    // The last descriptor was that of an endpoint that is used.
    let mut after_endpoint = false;
    for descriptor in descriptors(rest) {
        let was_endpoint = core::mem::replace(&mut after_endpoint, false);
        match descriptor[1] {
            USB_DT_INTERFACE => {
                config.take(setting.take());
                setting = interface(descriptor).filter(|new| config.has_room(&new.desc));
            }
            USB_DT_ENDPOINT => {
                let Some(setting) = &mut setting else {
                    continue;
                };
                let new =
                    endpoint(descriptor, speed).filter(|new| !config.uses(setting, &new.desc));
                if let Some(new) = new {
                    setting.endpoints.push(new);
                    after_endpoint = true;
                }
            }
            USB_DT_SS_ENDPOINT_COMP if was_endpoint && speed == Speed::Super => {
                let last = setting.as_mut().and_then(|it| it.endpoints.last_mut());
                if let (Some(last), Some(said)) = (last, descriptor.first_chunk::<6>()) {
                    last.companion = Some(companion(&last.desc, said));
                }
            }
            _ => {
                if let Some(setting) = &mut setting
                    && setting.endpoints.is_empty()
                {
                    setting.extra.extend_from_slice(descriptor);
                }
            }
        }
    }
    config.take(setting);
    Ok(config)
}

impl HostConfig {
    /// The settings of interface `number`.
    pub fn interface(&self, number: u8) -> Option<&[HostInterface]> {
        self.interfaces
            .iter()
            .find(|settings| settings[0].desc.bInterfaceNumber == number)
            .map(Vec::as_slice)
    }

    /// Whether a setting with `desc` can be added: it is not there yet, and
    /// there are not too many.
    fn has_room(&self, desc: &InterfaceDescriptor) -> bool {
        match self.interface(desc.bInterfaceNumber) {
            Some(settings) => {
                let same =
                    |old: &HostInterface| old.desc.bAlternateSetting == desc.bAlternateSetting;
                settings.len() < MAX_ALTERNATES && !settings.iter().any(same)
            }
            None => self.interfaces.len() < MAX_INTERFACES,
        }
    }

    /// Add a setting that is complete.
    fn take(&mut self, setting: Option<HostInterface>) {
        let Some(mut setting) = setting else {
            return;
        };
        setting.desc.bNumEndpoints = setting.endpoints.len() as u8;
        let number = setting.desc.bInterfaceNumber;
        let mut known = self.interfaces.iter_mut();
        match known.find(|settings| settings[0].desc.bInterfaceNumber == number) {
            Some(settings) => settings.push(setting),
            None => self.interfaces.push(rust_alloc::vec![setting]),
        }
    }

    /// Whether another interface, or `setting` itself, has an endpoint with
    /// the address of `new` (`config_endpoint_is_duplicate`). Settings of
    /// one interface may share them, as only one is in use. This limits the
    /// endpoints of a setting to 30, too.
    fn uses(&self, setting: &HostInterface, new: &EndpointDescriptor) -> bool {
        let clash = |old: &HostEndpoint| {
            let control = USB_ENDPOINT_XFER_CONTROL;
            old.desc.bEndpointAddress == new.bEndpointAddress
                // One of these is in both directions.
                || (old.desc.xfer_type() == control || new.xfer_type() == control)
                    && old.desc.num() == new.num()
        };
        let number = setting.desc.bInterfaceNumber;
        let others = self.interfaces.iter().flatten();
        others
            .filter(|other| other.desc.bInterfaceNumber != number)
            .chain([setting])
            .flat_map(|setting| &setting.endpoints)
            .any(clash)
    }
}

fn interface(bytes: &[u8]) -> Option<HostInterface> {
    let bytes: &[u8; 9] = bytes.first_chunk()?;
    Some(HostInterface {
        desc: InterfaceDescriptor {
            bInterfaceNumber: bytes[2],
            bAlternateSetting: bytes[3],
            bNumEndpoints: bytes[4],
            bInterfaceClass: bytes[5],
            bInterfaceSubClass: bytes[6],
            bInterfaceProtocol: bytes[7],
            iInterface: bytes[8],
        },
        endpoints: Vec::new(),
        extra: Vec::new(),
    })
}

/// `usb_parse_endpoint`: with an interval and a packet size that can be.
fn endpoint(bytes: &[u8], speed: Speed) -> Option<HostEndpoint> {
    let bytes: &[u8; 7] = bytes.first_chunk()?;
    let mut desc = EndpointDescriptor {
        bEndpointAddress: bytes[2] & (USB_ENDPOINT_DIR_MASK | USB_ENDPOINT_NUMBER_MASK),
        bmAttributes: bytes[3],
        wMaxPacketSize: u16::from_le_bytes([bytes[4], bytes[5]]),
        bInterval: bytes[6],
    };
    if desc.num() == 0 {
        return None;
    }
    let fast = speed >= Speed::High;
    // The shortest, the longest, and one to use instead: about 8 ms.
    let (least, most, instead) = match (desc.xfer_type(), fast) {
        // Many give it in milliseconds, as slower devices do.
        (USB_ENDPOINT_XFER_INT, true) => match desc.bInterval {
            0 => (1, 16, 7),
            interval => (1, 16, (u32::from(interval) * 8).ilog2() as u8 + 1),
        },
        (USB_ENDPOINT_XFER_INT, false) => (1, 255, 10),
        (USB_ENDPOINT_XFER_ISOC, true) => (1, 16, 7),
        (USB_ENDPOINT_XFER_ISOC, false) => (1, 16, 4),
        _ => (0, 255, 0),
    };
    if !(least..=most).contains(&desc.bInterval) {
        desc.bInterval = instead;
    }
    // Low-speed devices must not have bulk endpoints. Some do.
    if speed == Speed::Low && desc.xfer_type() == USB_ENDPOINT_XFER_BULK {
        desc.bmAttributes = USB_ENDPOINT_XFER_INT;
        desc.bInterval = 1;
    }
    let kind = desc.xfer_type();
    let periodic = matches!(kind, USB_ENDPOINT_XFER_INT | USB_ENDPOINT_XFER_ISOC);
    let largest = match (speed, kind) {
        (Speed::Low, USB_ENDPOINT_XFER_ISOC) => 0,
        (Speed::Low, _) => 8,
        (Speed::Full, USB_ENDPOINT_XFER_ISOC) => 1023,
        (Speed::Full, _) | (Speed::High, USB_ENDPOINT_XFER_CONTROL) => 64,
        (Speed::High, USB_ENDPOINT_XFER_BULK) | (Speed::Super, USB_ENDPOINT_XFER_CONTROL) => 512,
        _ => 1024,
    };
    let mult = match speed {
        Speed::High if periodic => desc.wMaxPacketSize & MULT_MASK,
        _ => 0,
    };
    // Of the value 3, which is reserved, nothing sensible can be made.
    let mult = if mult == MULT_MASK { 0 } else { mult };
    desc.wMaxPacketSize = (desc.wMaxPacketSize & USB_ENDPOINT_MAXP_MASK).min(largest) | mult;
    // Without a companion descriptor, one packet at a time.
    let companion = (speed == Speed::Super).then_some(Companion {
        max_burst: 0,
        bytes_per_interval: if periodic { desc.maxp() } else { 0 },
    });
    Some(HostEndpoint { desc, companion })
}

/// `usb_parse_ss_endpoint_companion`.
fn companion(endpoint: &EndpointDescriptor, bytes: &[u8; 6]) -> Companion {
    let kind = endpoint.xfer_type();
    let max_burst = match kind {
        USB_ENDPOINT_XFER_CONTROL => 0,
        _ => bytes[2].min(15),
    };
    let mut bytes_per_interval = u16::from_le_bytes([bytes[4], bytes[5]]);
    if kind == USB_ENDPOINT_XFER_INT {
        // 1024 * 16 at most.
        let most = endpoint.maxp() * (u16::from(max_burst) + 1);
        let too_few = endpoint.dir_in() && bytes_per_interval < endpoint.maxp();
        if bytes_per_interval > most || too_few {
            bytes_per_interval = most;
        }
    }
    Companion {
        max_burst,
        bytes_per_interval,
    }
}

#[cfg(test)]
mod tests;
