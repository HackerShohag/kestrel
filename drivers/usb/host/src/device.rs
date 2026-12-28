// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 Intel Corp.

// Translated in part from Linux 7.3.5's drivers/usb/host/xhci.c and
// xhci-mem.c (GPL-2.0-only), onto kestrel-rfl.

//! Devices: the slot each one has with the controller, its address and its
//! endpoints.
//!
//! The controller gives out the addresses. It has to be told of every change
//! before the device is: which endpoints there are, how large the packets of
//! the control endpoint are, that the device is a hub.

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::error::code::{EINVAL, ENODEV, ENOENT, ENOMEM, ENOSPC, EPROTO, ETIMEDOUT};
use kernel::prelude::*;
use kernel::sync::{Mutex, SpinLock};
use kernel::usb::ch9::{EndpointDescriptor, Speed};

use crate::context::{
    CONTROL_ENDPOINT, Companion, DeviceContext, Endpoint, Hub, InputContext, Place, Slot,
    identifier,
};
use crate::ctrl::Ctrl;
use crate::transfer::Pipe;
use crate::trb::{Code, Trb, flag, kind};

/// One more than the highest identifier of an endpoint.
const ENDPOINTS: usize = 32;

/// What the controller is asked for, one change at a time.
struct Setup {
    input: InputContext,
    /// The slot's context as it was last asked for.
    slot: Slot,
    /// The controller has seen it.
    known: bool,
}

/// A device in its slot (`struct xhci_virt_device`).
pub struct Device {
    ctrl: Arc<Ctrl>,
    slot: u8,
    place: Place,
    context: Arc<DeviceContext>,
    setup: Mutex<Setup>,
    /// The endpoints in use, by identifier.
    pipes: SpinLock<[Option<Arc<Pipe>>; ENDPOINTS]>,
}

/// An endpoint to be used from now on.
#[derive(Clone, Copy, Debug)]
pub struct NewEndpoint {
    pub descriptor: EndpointDescriptor,
    pub companion: Option<Companion>,
}

impl Device {
    /// Get a slot for a device at `place` (`xhci_alloc_dev`). It has only its
    /// control endpoint, and no address.
    pub fn new(ctrl: Arc<Ctrl>, place: Place) -> Result<Arc<Device>> {
        let large = ctrl.registers.layout.large_contexts;
        let wanted = Slot::new(&place)?;
        let context = Arc::new(DeviceContext::new(ctrl.dma(), large)?);
        let input = InputContext::new(ctrl.dma(), large)?;
        let slot = ctrl.enable_slot()?;
        let translated = place.translator.is_some();
        let control = Pipe::new(
            ctrl.clone(),
            slot,
            CONTROL_ENDPOINT,
            context.clone(),
            translated,
        )
        .and_then(|control| {
            ctrl.set_context(slot, context.dma_address())?;
            Ok(control)
        });
        let control = match control {
            Ok(control) => control,
            Err(error) => {
                // It has not been used, so there is nothing to wait for.
                let _ = ctrl.disable_slot(slot);
                return Err(error);
            }
        };
        let mut pipes = [const { None }; ENDPOINTS];
        pipes[usize::from(CONTROL_ENDPOINT)] = Some(control);
        Ok(Arc::new(Device {
            ctrl,
            slot,
            place,
            context,
            setup: Mutex::__new(Setup {
                input,
                slot: wanted,
                known: false,
            }),
            pipes: SpinLock::__new(pipes),
        }))
    }

    pub fn slot(&self) -> u8 {
        self.slot
    }

    pub fn place(&self) -> &Place {
        &self.place
    }

    /// The endpoint with identifier `endpoint`, if it is in use.
    pub fn pipe(&self, endpoint: u8) -> Result<Arc<Pipe>> {
        let pipes = self.pipes.lock();
        let pipe = pipes.get(usize::from(endpoint)).cloned().flatten();
        pipe.ok_or(ENOENT)
    }

    /// Let the control endpoint work, and give the device an address if
    /// `assign` (`xhci_setup_device`). Without one it is asked at address 0.
    ///
    /// `EPROTO` means that the device did not answer: it needs a new slot.
    pub fn address(&self, assign: bool) -> Result<u8> {
        let mut setup = self.setup.lock();
        let control = self.pipe(CONTROL_ENDPOINT)?;
        let endpoint = Endpoint::control(self.place.speed, control.position())?;
        setup.input.set_slot(&setup.slot)?;
        setup.input.set_endpoint(CONTROL_ENDPOINT, &endpoint)?;
        setup.input.set_flags(0, 1 | 1 << CONTROL_ENDPOINT)?;
        let mut trb = Trb::command(kind::ADDRESS_DEVICE, self.slot, 0);
        if !assign {
            trb.control |= flag::NO_ADDRESS;
        }
        self.change(&setup, trb)?;
        setup.known = true;
        Ok(self.context.slot()?.address())
    }

    /// The control endpoint's packets are of `bytes`, as the device has said
    /// by now (`xhci_check_ep0_maxpacket`).
    pub fn set_packet(&self, bytes: u16) -> Result {
        let sound = match self.place.speed {
            Speed::Super => bytes == 512,
            Speed::High => bytes == 64,
            Speed::Low => bytes == 8,
            _ => matches!(bytes, 8 | 16 | 32 | 64),
        };
        if !sound {
            return Err(EINVAL);
        }
        let setup = self.setup.lock();
        let mut endpoint = self.context.endpoint(CONTROL_ENDPOINT)?;
        if endpoint.packet() == bytes {
            return Ok(());
        }
        endpoint.set_packet(bytes);
        setup
            .input
            .set_endpoint(CONTROL_ENDPOINT, &endpoint.asked())?;
        setup.input.set_flags(0, 1 << CONTROL_ENDPOINT)?;
        self.change(&setup, Trb::command(kind::EVALUATE_CONTEXT, self.slot, 0))
    }

    /// Stop using the endpoints `drop`, given by identifier, and use those
    /// in `add` (`xhci_check_bandwidth`). All of it happens or nothing.
    /// Transfers on the ones that go end with `ESHUTDOWN`.
    pub fn configure(&self, drop: &[u8], add: &[NewEndpoint]) -> Result {
        let mut setup = self.setup.lock();
        let (mut dropped, mut added) = (0u32, 0u32);
        for &endpoint in drop {
            if endpoint <= CONTROL_ENDPOINT || self.pipe(endpoint).is_err() {
                return Err(EINVAL);
            }
            dropped |= 1 << endpoint;
        }
        let mut new = Vec::with_capacity(add.len());
        for wanted in add {
            let endpoint = identifier(&wanted.descriptor);
            let bit = 1 << endpoint;
            let taken = self.pipe(endpoint).is_ok() && dropped & bit == 0;
            if endpoint <= CONTROL_ENDPOINT || taken || added & bit != 0 {
                return Err(EINVAL);
            }
            let pipe = Pipe::new(
                self.ctrl.clone(),
                self.slot,
                endpoint,
                self.context.clone(),
                self.place.translator.is_some(),
            )?;
            let context = Endpoint::new(
                &wanted.descriptor,
                wanted.companion.as_ref(),
                self.place.speed,
                pipe.position(),
            )?;
            setup.input.set_endpoint(endpoint, &context)?;
            added |= bit;
            new.push((endpoint, pipe));
        }
        if dropped | added == 0 {
            return Ok(());
        }
        let used = {
            let pipes = self.pipes.lock();
            let used =
                |bits, (at, pipe): (usize, &Option<_>)| bits | u32::from(pipe.is_some()) << at;
            pipes.iter().enumerate().fold(0, used)
        };
        let mut slot = setup.slot;
        slot.set_last((used & !dropped | added).ilog2() as u8);
        setup.input.set_slot(&slot)?;
        setup.input.set_flags(dropped, added | 1)?;
        self.change(&setup, Trb::command(kind::CONFIGURE_ENDPOINT, self.slot, 0))?;
        setup.slot = slot;
        self.replace(dropped, new);
        Ok(())
    }

    /// The endpoints with a bit in `dropped` are gone, and `new` are there.
    fn replace(&self, dropped: u32, new: Vec<(u8, Arc<Pipe>)>) {
        let mut old = Vec::new();
        {
            let mut pipes = self.pipes.lock();
            for (endpoint, pipe) in pipes.iter_mut().enumerate() {
                if dropped & 1 << endpoint != 0 {
                    old.extend(pipe.take());
                }
            }
            for (endpoint, pipe) in new {
                pipes[usize::from(endpoint)] = Some(pipe);
            }
        }
        // This ends transfers, and may wait.
        for pipe in old {
            pipe.close();
        }
    }

    /// The device is a hub (`xhci_update_hub_device`).
    pub fn set_hub(&self, hub: &Hub) -> Result {
        let mut setup = self.setup.lock();
        let mut slot = setup.slot;
        slot.set_hub(hub, self.place.speed);
        setup.input.set_slot(&slot)?;
        setup.input.set_flags(0, 1)?;
        // Before version 0.96 the command for it was another.
        let command = if self.ctrl.registers.layout.version > 0x95 {
            kind::CONFIGURE_ENDPOINT
        } else {
            kind::EVALUATE_CONTEXT
        };
        self.change(&setup, Trb::command(command, self.slot, 0))?;
        setup.slot = slot;
        Ok(())
    }

    /// The port of the device was reset, so it has forgotten its address and
    /// its endpoints (`xhci_discover_or_reset_device`). [`Device::address`]
    /// has to follow.
    pub fn reset(&self) -> Result {
        let mut setup = self.setup.lock();
        if !setup.known {
            return Ok(());
        }
        let answer = self
            .ctrl
            .command(Trb::command(kind::RESET_DEVICE, self.slot, 0))?;
        match answer.code() {
            Code::SUCCESS => {}
            // It has no address yet, and nothing else to forget.
            Code::CONTEXT_STATE_ERROR | Code::SLOT_NOT_ENABLED => return Ok(()),
            code => {
                kernel::dev_warn!(
                    self.ctrl.dev(),
                    "slot {}: reset ended with {:?}\n",
                    self.slot,
                    code
                );
                return Err(EINVAL);
            }
        }
        setup.slot.set_last(CONTROL_ENDPOINT);
        self.replace(!0 << (CONTROL_ENDPOINT + 1), Vec::new());
        Ok(())
    }

    /// The device is gone, or is not wanted any more: give the slot back and
    /// end all transfers (`xhci_free_dev`).
    pub fn release(&self) {
        let _setup = self.setup.lock();
        if !self.ctrl.is_dead() && self.ctrl.disable_slot(self.slot).is_err() {
            // It might go on with the transfers, whose memory is free next.
            self.ctrl.give_up();
        }
        self.replace(!0, Vec::new());
    }

    /// Give a command that uses the input context (`xhci_configure_endpoint`
    /// and the end of `xhci_setup_device`).
    fn change(&self, setup: &Setup, mut trb: Trb) -> Result {
        trb.parameter = setup.input.dma_address();
        let answer = self.ctrl.command(trb).inspect_err(|error| {
            if *error == ETIMEDOUT {
                kernel::dev_warn!(self.ctrl.dev(), "slot {}: no answer\n", self.slot);
            }
        })?;
        let (what, error) = match answer.code() {
            Code::SUCCESS => return Ok(()),
            Code::TRANSACTION_ERROR => ("Device not responding", EPROTO),
            Code::INCOMPATIBLE_DEVICE => ("Incompatible device", ENODEV),
            Code::RESOURCE_ERROR => ("Not enough host controller resources", ENOMEM),
            Code::BANDWIDTH_ERROR | Code::SECONDARY_BANDWIDTH_ERROR => {
                ("Not enough bandwidth", ENOSPC)
            }
            _ => ("Unexpected answer", EINVAL),
        };
        kernel::dev_warn!(
            self.ctrl.dev(),
            "slot {}: {} ({:?} to command {})\n",
            self.slot,
            what,
            answer.code(),
            trb.kind()
        );
        Err(error)
    }
}
