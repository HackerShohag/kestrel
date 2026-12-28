// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 Intel Corp.

// Translated in part from Linux 7.3.5's drivers/usb/host (GPL-2.0-only), onto
// kestrel-rfl.

//! Contexts: what the controller is told about a device and its endpoints,
//! and what it says of them (the context half of `xhci-mem.c`).
//!
//! A device context holds the slot's context and those of up to 31
//! endpoints. The controller alone writes to it. The driver asks for changes
//! with an input context, which has one more at the start that says which of
//! the others count.

use kernel::dma::{Coherent, DmaDevice};
use kernel::error::code::EINVAL;
use kernel::prelude::*;
use kernel::usb::ch9::{
    EndpointDescriptor, Speed, USB_ENDPOINT_XFER_BULK, USB_ENDPOINT_XFER_CONTROL,
    USB_ENDPOINT_XFER_INT,
};

/// The endpoints of a device, in both directions, and the slot.
const CONTEXTS: usize = 32;
/// The words of a context the driver and the controller share; the rest is
/// the controller's.
const WORDS: usize = 5;
/// The identifier of the control endpoint that every device has.
pub const CONTROL_ENDPOINT: u8 = 1;

/// Where a device is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Place {
    pub speed: Speed,
    /// The port of the controller, counted from 1.
    pub root_port: u8,
    /// The ports of the hubs on the way, 4 bits each, the first in the
    /// lowest.
    pub route: u32,
    /// For a slow device behind a fast hub: what translates for it.
    pub translator: Option<Translator>,
}

/// The transaction translator of a high-speed hub.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Translator {
    /// The hub's slot.
    pub slot: u8,
    pub port: u8,
    /// The hub has one for each port.
    pub multi: bool,
}

/// What a hub is, for the devices behind it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Hub {
    pub ports: u8,
    pub multi: bool,
    /// How long the translator thinks, 0 to 3.
    pub think_time: u8,
}

/// `struct xhci_slot_ctx`.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Slot(pub [u32; 4]);

impl Slot {
    /// Of a device at `place` of which only the control endpoint is known
    /// (`xhci_setup_addressable_virt_dev`).
    pub fn new(place: &Place) -> Result<Slot> {
        if place.root_port == 0 || place.route > 0xf_ffff {
            return Err(EINVAL);
        }
        let speed = match place.speed {
            Speed::Full => 1,
            Speed::Low => 2,
            Speed::High => 3,
            Speed::Super => 4,
            Speed::Unknown => return Err(EINVAL),
        };
        let mut slot = Slot([
            place.route | speed << 20,
            u32::from(place.root_port) << 16,
            0,
            0,
        ]);
        slot.set_last(CONTROL_ENDPOINT);
        if let Some(translator) = place.translator {
            slot.0[0] |= u32::from(translator.multi) << 25;
            slot.0[2] = u32::from(translator.slot) | u32::from(translator.port) << 8;
        }
        Ok(slot)
    }

    /// The highest endpoint in use (`LAST_CTX`).
    pub fn set_last(&mut self, endpoint: u8) {
        self.0[0] = self.0[0] & !(0x1f << 27) | u32::from(endpoint & 0x1f) << 27;
    }

    /// The device is a hub (`xhci_update_hub_device`).
    pub fn set_hub(&mut self, hub: &Hub, speed: Speed) {
        self.0[0] |= 1 << 26;
        // A full-speed hub has no translator.
        if speed == Speed::High {
            self.0[0] = self.0[0] & !(1 << 25) | u32::from(hub.multi) << 25;
            self.0[2] |= u32::from(hub.think_time & 3) << 16;
        }
        self.0[1] = self.0[1] & !(0xff << 24) | u32::from(hub.ports) << 24;
    }

    /// The address the controller gave the device.
    pub fn address(&self) -> u8 {
        self.0[3] as u8
    }
}

/// The state of an endpoint (`EP_STATE_*`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Disabled,
    Running,
    Halted,
    Stopped,
    Error,
    /// None the specification knows.
    Unknown,
}

/// `struct xhci_ep_ctx`.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Endpoint(pub [u32; 5]);

impl Endpoint {
    /// The control endpoint of a device, with its ring at `ring`. A
    /// full-speed device's packets are taken to be of 64 bytes until it says
    /// otherwise.
    pub fn control(speed: Speed, ring: u64) -> Result<Endpoint> {
        let packet = match speed {
            Speed::Super => 512,
            Speed::High | Speed::Full => 64,
            Speed::Low => 8,
            Speed::Unknown => return Err(EINVAL),
        };
        let mut endpoint = Endpoint([0, 4 << 3 | 3 << 1, 0, 0, 8]);
        endpoint.set_packet(packet);
        endpoint.set_ring(ring);
        Ok(endpoint)
    }

    /// One a device describes, with its ring at `ring`
    /// (`xhci_endpoint_init`). Isochronous ones are not supported.
    pub fn new(
        descriptor: &EndpointDescriptor,
        companion: Option<&Companion>,
        speed: Speed,
        ring: u64,
    ) -> Result<Endpoint> {
        let kind = match (descriptor.xfer_type(), descriptor.dir_in()) {
            (USB_ENDPOINT_XFER_BULK, false) => 2,
            (USB_ENDPOINT_XFER_INT, false) => 3,
            (USB_ENDPOINT_XFER_BULK, true) => 6,
            (USB_ENDPOINT_XFER_INT, true) => 7,
            _ => return Err(EINVAL),
        };
        let interrupt = descriptor.xfer_type() == USB_ENDPOINT_XFER_INT;
        let packet = match (interrupt, speed, descriptor.maxp()) {
            (_, _, 0) | (_, Speed::Unknown, _) => return Err(EINVAL),
            (false, Speed::High, _) => 512,
            (false, Speed::Full, packet) => (1 << packet.ilog2()).clamp(8, 64),
            (_, _, packet) => packet,
        };
        let companion = companion.copied().unwrap_or_default();
        let burst = match speed {
            Speed::Super => u32::from(companion.max_burst.min(15)),
            Speed::High if interrupt => u32::from(descriptor.maxp_mult()) - 1,
            _ => 0,
        };
        // What it moves at most in an interval, for the bandwidth.
        let payload = match speed {
            _ if !interrupt => 0,
            Speed::Super => u32::from(companion.bytes_per_interval),
            _ => u32::from(descriptor.maxp()) * u32::from(descriptor.maxp_mult()),
        };
        let mut endpoint = Endpoint([
            interval(descriptor, speed) << 16,
            kind << 3 | 3 << 1 | burst << 8,
            0,
            0,
            payload << 16 | payload,
        ]);
        endpoint.set_packet(packet);
        endpoint.set_ring(ring);
        Ok(endpoint)
    }

    pub fn set_packet(&mut self, bytes: u16) {
        self.0[1] = self.0[1] & 0xffff | u32::from(bytes) << 16;
    }

    pub fn packet(&self) -> u16 {
        (self.0[1] >> 16) as u16
    }

    /// The same without what only the controller sets, to ask for it.
    pub fn asked(&self) -> Endpoint {
        let mut endpoint = *self;
        endpoint.0[0] &= !7;
        endpoint
    }

    fn set_ring(&mut self, ring: u64) {
        self.0[2] = ring as u32;
        self.0[3] = (ring >> 32) as u32;
    }

    pub fn state(&self) -> State {
        match self.0[0] & 7 {
            0 => State::Disabled,
            1 => State::Running,
            2 => State::Halted,
            3 => State::Stopped,
            4 => State::Error,
            _ => State::Unknown,
        }
    }

    /// Where the controller goes on in the ring, with the cycle bit it
    /// expects there in bit 0.
    pub fn dequeue(&self) -> u64 {
        (u64::from(self.0[2]) | u64::from(self.0[3]) << 32) & !0xe
    }
}

/// What a SuperSpeed endpoint says beyond its descriptor
/// (`struct usb_ss_ep_comp_descriptor`).
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Companion {
    /// Packets in a burst, less one.
    pub max_burst: u8,
    pub bytes_per_interval: u16,
}

/// How often the controller asks an endpoint, as a power of two of 125 µs
/// (`xhci_get_endpoint_interval`).
fn interval(descriptor: &EndpointDescriptor, speed: Speed) -> u32 {
    let interval = u32::from(descriptor.bInterval);
    match (descriptor.xfer_type(), speed) {
        // How often it may say that it is not ready.
        (USB_ENDPOINT_XFER_BULK | USB_ENDPOINT_XFER_CONTROL, Speed::High) => {
            interval.checked_ilog2().unwrap_or(0)
        }
        (USB_ENDPOINT_XFER_INT, Speed::High | Speed::Super) => interval.clamp(1, 16) - 1,
        // In milliseconds.
        (USB_ENDPOINT_XFER_INT, _) => (interval * 8).checked_ilog2().unwrap_or(0).clamp(3, 10),
        _ => 0,
    }
}

/// The identifier of an endpoint (`xhci_get_endpoint_index`, plus one): the
/// place of its context, and what its doorbell is rung with.
pub fn identifier(descriptor: &EndpointDescriptor) -> u8 {
    match descriptor.xfer_type() {
        USB_ENDPOINT_XFER_CONTROL => descriptor.num() * 2 + 1,
        _ => descriptor.num() * 2 + u8::from(descriptor.dir_in()),
    }
}

/// A device context, or an input context (`struct xhci_container_ctx`).
struct Contexts {
    memory: Coherent<[u8]>,
    /// The size of one.
    size: usize,
}

impl Contexts {
    fn new(dma: &DmaDevice, large: bool, count: usize) -> Result<Contexts> {
        let size = if large { 64 } else { 32 };
        Ok(Contexts {
            memory: dma.zeroed_slice(count * size)?,
            size,
        })
    }

    fn read(&self, index: usize) -> Result<[u32; WORDS]> {
        let mut bytes = [0; WORDS * 4];
        self.memory.read_bytes(index * self.size, &mut bytes)?;
        Ok(core::array::from_fn(|word| {
            let at = word * 4;
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        }))
    }

    fn write(&self, index: usize, words: &[u32]) -> Result {
        for (word, value) in words.iter().enumerate() {
            self.memory
                .write_bytes(index * self.size + word * 4, &value.to_le_bytes())?;
        }
        Ok(())
    }
}

/// What the controller says of a device.
pub struct DeviceContext(Contexts);

impl DeviceContext {
    pub fn new(dma: &DmaDevice, large: bool) -> Result<DeviceContext> {
        Ok(DeviceContext(Contexts::new(dma, large, CONTEXTS)?))
    }

    pub fn dma_address(&self) -> u64 {
        self.0.memory.dma_address()
    }

    pub fn slot(&self) -> Result<Slot> {
        let [a, b, c, d, _] = self.0.read(0)?;
        Ok(Slot([a, b, c, d]))
    }

    /// The endpoint with identifier `endpoint`.
    pub fn endpoint(&self, endpoint: u8) -> Result<Endpoint> {
        Ok(Endpoint(self.0.read(checked(endpoint)?)?))
    }
}

/// A change the driver asks for.
pub struct InputContext(Contexts);

impl InputContext {
    pub fn new(dma: &DmaDevice, large: bool) -> Result<InputContext> {
        Ok(InputContext(Contexts::new(dma, large, CONTEXTS + 1)?))
    }

    pub fn dma_address(&self) -> u64 {
        self.0.memory.dma_address()
    }

    /// Which contexts are to be dropped and which added or changed, a bit
    /// for each identifier; bit 0 is the slot.
    pub fn set_flags(&self, drop: u32, add: u32) -> Result {
        // The slot and the control endpoint cannot be dropped.
        self.0.write(0, &[drop & !3, add])
    }

    pub fn set_slot(&self, slot: &Slot) -> Result {
        self.0.write(1, &slot.0)
    }

    pub fn set_endpoint(&self, endpoint: u8, context: &Endpoint) -> Result {
        self.0.write(checked(endpoint)? + 1, &context.0)
    }
}

fn checked(endpoint: u8) -> Result<usize> {
    match endpoint {
        1..=31 => Ok(endpoint.into()),
        _ => Err(EINVAL),
    }
}
