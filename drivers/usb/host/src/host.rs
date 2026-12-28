// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What the USB core asks of the driver, answered with the rest of this
//! crate (where Linux has the functions of `xhci_hc_driver`).

use alloc::boxed::Box;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use kernel::dma::DmaDevice;
use kernel::error::code::{EINVAL, ENODEV, ESHUTDOWN, ETIMEDOUT};
use kernel::prelude::*;
use kernel::sync::SpinLock;
use kernel::usb::ch9::{USB_DIR_IN, USB_ENDPOINT_NUMBER_MASK};
use kernel::usb::config::HostEndpoint;
use kernel::usb::hcd::{HostOps, Hub, Place, PortStatus, Registration, Transfer};

use crate::context::CONTROL_ENDPOINT;
use crate::ctrl::{Ctrl, Listener};
use crate::device::Device;
use crate::hub::Ports;
use crate::transfer::{control, normal};
use crate::trb::Trb;

/// A controller that the USB core uses.
pub struct Host {
    ctrl: Arc<Ctrl>,
    ports: Ports,
    /// By slot; the first is none.
    devices: SpinLock<Vec<Option<Arc<Device>>>>,
    /// What the core gave for it, until it is let go. It leads back here.
    core: SpinLock<Option<Arc<Registration>>>,
}

/// The identifier of the endpoint with address `address`.
fn identifier(address: u8) -> Result<u8> {
    let number = address & USB_ENDPOINT_NUMBER_MASK;
    match (address & !(USB_ENDPOINT_NUMBER_MASK | USB_DIR_IN), number) {
        (0, 0) => Ok(CONTROL_ENDPOINT),
        (0, _) => Ok(number * 2 + u8::from(address & USB_DIR_IN != 0)),
        _ => Err(EINVAL),
    }
}

impl Host {
    /// Offer the running controller `ctrl` to the USB core.
    pub fn register(ctrl: Arc<Ctrl>) -> Result<Arc<Host>> {
        Host::register_as(ctrl, Registration::new)
    }

    /// The same as `register` has it with the core.
    pub(crate) fn register_as(
        ctrl: Arc<Ctrl>,
        register: impl FnOnce(&DmaDevice, Arc<dyn HostOps>) -> Result<Registration>,
    ) -> Result<Arc<Host>> {
        let slots = usize::from(ctrl.registers.layout.slots) + 1;
        let host = Arc::new(Host {
            ports: Ports::new(ctrl.clone())?,
            devices: SpinLock::__new((0..slots).map(|_| None).collect()),
            core: SpinLock::__new(None),
            ctrl,
        });
        let core = Arc::new(register(host.ctrl.dma(), host.clone())?);
        *host.core.lock() = Some(core.clone());
        let listener = Events(Arc::downgrade(&host));
        host.ctrl.set_listener(Some(Arc::new(listener)));
        core.start();
        Ok(host)
    }

    /// Stop the controller, and end all that the core has with it.
    pub fn stop(&self) {
        // First, or it could still write to the transfers' memory.
        self.ctrl.stop();
        let core = self.core.lock().take();
        drop(core);
        let devices: Vec<_> = {
            let mut devices = self.devices.lock();
            devices.iter_mut().filter_map(Option::take).collect()
        };
        for device in devices {
            device.release();
        }
    }

    pub fn core(&self) -> Option<Arc<Registration>> {
        self.core.lock().clone()
    }

    fn device(&self, slot: u8) -> Result<Arc<Device>> {
        let devices = self.devices.lock();
        let device = devices.get(usize::from(slot)).cloned().flatten();
        device.ok_or(ENODEV)
    }
}

/// Takes the controller's events to where they belong.
struct Events(Weak<Host>);

impl Listener for Events {
    fn port(&self, port: u8) {
        if let Some(core) = self.0.upgrade().and_then(|host| host.core()) {
            core.port_changed(port);
        }
    }

    fn transfer(&self, event: &Trb) {
        let Some(host) = self.0.upgrade() else {
            return;
        };
        let pipe = host
            .device(event.slot())
            .and_then(|device| device.pipe(event.endpoint()));
        // Otherwise it is late, about a device that is gone.
        if let Ok(pipe) = pipe {
            pipe.event(event);
        }
    }
}

impl HostOps for Host {
    fn ports(&self) -> u8 {
        self.ports.count()
    }

    fn is_super_speed(&self, port: u8) -> Option<bool> {
        self.ports.is_super_speed(port)
    }

    fn port_status(&self, port: u8) -> Result<PortStatus> {
        self.ports.status(port)
    }

    fn acknowledge(&self, port: u8, changes: u16) -> Result {
        self.ports.acknowledge(port, changes)
    }

    fn set_power(&self, port: u8, on: bool) -> Result {
        self.ports.set_power(port, on)
    }

    fn reset_port(&self, port: u8, warm: bool) -> Result {
        self.ports.reset(port, warm)
    }

    fn disable_port(&self, port: u8) -> Result {
        self.ports.disable(port)
    }

    fn enable(&self, place: Place) -> Result<u8> {
        if place.root_port > self.ports.count() {
            return Err(EINVAL);
        }
        let device = Device::new(self.ctrl.clone(), place)?;
        let slot = device.slot();
        let old = self.devices.lock()[usize::from(slot)].replace(device);
        // The controller would not give out a slot that is in use.
        drop(old);
        Ok(slot)
    }

    fn address(&self, slot: u8, assign: bool) -> Result<u8> {
        self.device(slot)?.address(assign)
    }

    fn set_packet(&self, slot: u8, bytes: u16) -> Result {
        self.device(slot)?.set_packet(bytes)
    }

    fn configure(&self, slot: u8, drop: &[u8], add: &[HostEndpoint]) -> Result {
        let drop = drop
            .iter()
            .map(|address| identifier(*address))
            .collect::<Result<Vec<_>>>()?;
        self.device(slot)?.configure(&drop, add)
    }

    fn set_hub(&self, slot: u8, hub: Hub) -> Result {
        self.device(slot)?.set_hub(&hub)
    }

    fn reset_device(&self, slot: u8) -> Result {
        self.device(slot)?.reset()
    }

    fn release(&self, slot: u8) {
        let device = self
            .devices
            .lock()
            .get_mut(usize::from(slot))
            .and_then(Option::take);
        if let Some(device) = device {
            device.release();
        }
    }

    fn submit(&self, transfer: Transfer) -> Result {
        let device = self.device(transfer.slot)?;
        let endpoint = identifier(transfer.endpoint)?;
        let pipe = device.pipe(endpoint)?;
        let version = self.ctrl.registers.layout.version;
        let trbs = match (&transfer.request, endpoint) {
            (Some(request), CONTROL_ENDPOINT) => {
                // The core sees to it that it is as long as the request says.
                let data = transfer.data.first().map_or(0, |piece| piece.0);
                control(request, data, version)
            }
            (None, 2..) => {
                let dir_in = transfer.endpoint & USB_DIR_IN != 0;
                normal(&transfer.data, dir_in, device.packet(endpoint)?, version)?
            }
            _ => return Err(EINVAL),
        };
        let core = self.core.lock().as_ref().map(Arc::downgrade);
        let core = core.ok_or(ESHUTDOWN)?;
        let id = transfer.id;
        let done = Box::new(move |outcome: crate::transfer::Outcome| {
            if let Some(core) = core.upgrade() {
                // The core has given it up if it does not know it.
                let _ = core.complete(id, outcome.status, outcome.actual);
            }
        });
        pipe.submit(id, &trbs, done)
    }

    fn cancel(&self, slot: u8, endpoint: u8, id: u64) -> Result {
        let pipe = self.device(slot)?.pipe(identifier(endpoint)?)?;
        pipe.cancel(id, ETIMEDOUT)
    }
}
