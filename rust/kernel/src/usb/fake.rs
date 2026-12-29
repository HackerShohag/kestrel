// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! For tests on the host: a USB controller with one port, and devices to
//! plug into it that a test makes up.
//!
//! As the hubs' queue and the list of drivers are one for all, only one
//! [`Port`] exists at a time; making a second one waits.

use core::sync::atomic::{AtomicBool, Ordering};

use rust_alloc::boxed::Box;
use rust_alloc::collections::{BTreeMap, BTreeSet};
use rust_alloc::sync::Arc;
use rust_alloc::vec;
use rust_alloc::vec::Vec;

use super::ch9::{
    CtrlRequest, DeviceDescriptor, Speed, USB_DT_CONFIG, USB_DT_DEVICE, USB_DT_STRING,
};
use super::config::HostEndpoint;
use super::hcd::{HostOps, Hub, Place, PortStatus, Registration, Transfer, change};
use super::hub::HUB_WQ;
use crate::dma::fake::{self, device_read, device_write};
use crate::error::{ENOENT, EPIPE, EPROTO, ETIMEDOUT, Error, Result};
use crate::sync::SpinLock;

/// Whether there is a port.
static TAKEN: AtomicBool = AtomicBool::new(false);

/// What a device does with a transfer.
#[derive(Clone, Debug)]
pub enum Reply {
    /// It sends this.
    Data(Vec<u8>),
    /// It takes this many bytes.
    Taken(usize),
    /// `EPIPE`: the endpoint refuses, and does so until it is cleared.
    Fail(Error),
    /// Nothing yet: see [`Port::deliver`].
    Later,
}

/// A USB 2 device whose interfaces say what it is.
pub fn about() -> DeviceDescriptor {
    DeviceDescriptor {
        bcdUSB: 0x0200,
        bDeviceClass: 0,
        bDeviceSubClass: 0,
        bDeviceProtocol: 0,
        bMaxPacketSize0: 64,
        idVendor: 0x1234,
        idProduct: 0x5678,
        bcdDevice: 0x0100,
        iManufacturer: 1,
        iProduct: 2,
        iSerialNumber: 0,
        bNumConfigurations: 1,
    }
}

/// A device.
pub trait Function: Send {
    /// What it says it is.
    fn about(&self) -> DeviceDescriptor {
        about()
    }

    /// Its strings, from number 1 on.
    fn strings(&self) -> Vec<&'static str> {
        vec!["Maker", "Thing"]
    }

    /// The descriptors of its interfaces, without the configuration's own.
    fn interfaces(&self) -> Vec<u8>;

    /// Answer a request that is not of the standard. `data` is what came
    /// with it.
    fn control(&mut self, _request: CtrlRequest, _data: &[u8]) -> Result<Vec<u8>> {
        Err(EPIPE)
    }

    /// An endpoint was told to go on (`CLEAR_FEATURE(ENDPOINT_HALT)`).
    fn cleared(&mut self, _endpoint: u8) {}

    /// A transfer on another endpoint: `data` for the device, or room for
    /// `len` bytes from it.
    fn transfer(&mut self, endpoint: u8, data: &[u8], len: usize) -> Reply;
}

struct State {
    speed: Speed,
    device: Option<Box<dyn Function>>,
    enabled: bool,
    changes: u16,
    slots: BTreeSet<u8>,
    /// Endpoints that refuse.
    halted: BTreeSet<u8>,
    /// Transfers that wait: number and memory by endpoint.
    waiting: BTreeMap<u8, (u64, u64, u32)>,
}

struct Controller {
    state: SpinLock<State>,
    core: SpinLock<Option<Arc<Registration>>>,
}

impl State {
    fn control(&mut self, request: CtrlRequest, data: &[u8]) -> Result<Vec<u8>> {
        let device = self.device.as_mut().ok_or(EPROTO)?;
        let kind = (request.wValue >> 8) as u8;
        let number = usize::from(request.wValue & 0xff);
        let mut bytes = match (request.bRequestType, request.bRequest) {
            (0x80, 6) if kind == USB_DT_DEVICE => device.about().to_bytes().to_vec(),
            (0x80, 6) if kind == USB_DT_CONFIG => {
                let interfaces = device.interfaces();
                let len = 9 + interfaces.len() as u8;
                // Each interface descriptor is 9 bytes of type 4.
                let mut count = 0;
                let mut at = 0;
                while at < interfaces.len() {
                    count += u8::from(interfaces[at + 1] == 4);
                    at += usize::from(interfaces[at]);
                }
                [&[9, 2, len, 0, count, 1, 0, 0x80, 50][..], &interfaces].concat()
            }
            (0x80, 6) if kind == USB_DT_STRING && number == 0 => vec![4, 3, 9, 4],
            (0x80, 6) if kind == USB_DT_STRING => {
                let strings = device.strings();
                let text = strings.get(number - 1).ok_or(EPIPE)?;
                let text: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
                [&[text.len() as u8 + 2, 3][..], &text].concat()
            }
            // It has no others.
            (0x80, 6) => return Err(EPIPE),
            (0x80, 0) => vec![0, 0],
            // SET_CONFIGURATION and SET_ISOCH_DELAY.
            (0x00, 9 | 0x31) => vec![],
            // The endpoint goes on.
            (0x02, 1) => {
                let endpoint = request.wIndex as u8;
                self.halted.remove(&endpoint);
                device.cleared(endpoint);
                vec![]
            }
            _ => device.control(request, data)?,
        };
        bytes.truncate(request.wLength.into());
        Ok(bytes)
    }
}

impl Controller {
    fn complete(&self, id: u64, status: Result, actual: usize) {
        let core = self.core.lock().clone();
        if let Some(core) = core {
            let _ = core.complete(id, status, actual as u32);
        }
    }

    /// Give a transfer what the device sent.
    fn give(&self, id: u64, address: u64, len: u32, bytes: &[u8]) {
        assert!(bytes.len() <= len as usize, "more than there is room for");
        assert!(bytes.is_empty() || device_write(address, bytes));
        self.complete(id, Ok(()), bytes.len());
    }
}

impl HostOps for Controller {
    fn ports(&self) -> u8 {
        1
    }
    fn is_super_speed(&self, _port: u8) -> Option<bool> {
        Some(self.state.lock().speed == Speed::Super)
    }
    fn port_status(&self, _port: u8) -> Result<PortStatus> {
        let state = self.state.lock();
        Ok(PortStatus {
            device: state.device.as_ref().map(|_| state.speed),
            enabled: state.enabled,
            resetting: false,
            powered: true,
            over_current: false,
            needs_warm_reset: false,
            changes: state.changes,
        })
    }
    fn acknowledge(&self, _port: u8, changes: u16) -> Result {
        self.state.lock().changes &= !changes;
        Ok(())
    }
    fn set_power(&self, _port: u8, _on: bool) -> Result {
        Ok(())
    }
    fn reset_port(&self, _port: u8, _warm: bool) -> Result {
        let mut state = self.state.lock();
        state.enabled = state.device.is_some();
        state.changes |= change::RESET;
        Ok(())
    }
    fn disable_port(&self, _port: u8) -> Result {
        self.state.lock().enabled = false;
        Ok(())
    }
    fn enable(&self, _place: Place) -> Result<u8> {
        let mut state = self.state.lock();
        let slot = (1..).find(|slot| !state.slots.contains(slot)).unwrap();
        state.slots.insert(slot);
        Ok(slot)
    }
    fn address(&self, slot: u8, _assign: bool) -> Result<u8> {
        Ok(slot)
    }
    fn set_packet(&self, _slot: u8, _bytes: u16) -> Result {
        Ok(())
    }
    fn configure(&self, _slot: u8, _drop: &[u8], _add: &[HostEndpoint]) -> Result {
        Ok(())
    }
    fn set_hub(&self, _slot: u8, _hub: Hub) -> Result {
        Ok(())
    }
    fn reset_device(&self, _slot: u8) -> Result {
        Ok(())
    }
    fn release(&self, slot: u8) {
        self.state.lock().slots.remove(&slot);
    }
    fn submit(&self, transfer: Transfer) -> Result {
        let id = transfer.id;
        let (address, len) = transfer.data.first().copied().unwrap_or((0, 0));
        let dir_in = match transfer.request {
            Some(request) => request.bRequestType & 0x80 != 0,
            None => transfer.endpoint & 0x80 != 0,
        };
        // All of it, whatever pieces it is in.
        let mut data = Vec::new();
        if !dir_in {
            for &(address, len) in &transfer.data {
                data.extend(device_read(address, len as usize).expect("mapped"));
            }
        }
        let room: u32 = transfer.data.iter().map(|piece| piece.1).sum();
        let reply = {
            let mut state = self.state.lock();
            let endpoint = transfer.endpoint;
            match transfer.request {
                Some(request) => match state.control(request, &data) {
                    Ok(_) if !dir_in => Reply::Taken(data.len()),
                    Ok(bytes) => Reply::Data(bytes),
                    Err(error) => Reply::Fail(error),
                },
                None if state.halted.contains(&endpoint) => Reply::Fail(EPIPE),
                None => {
                    let reply = match &mut state.device {
                        Some(device) => device.transfer(endpoint, &data, room as usize),
                        None => Reply::Fail(EPROTO),
                    };
                    match reply {
                        Reply::Fail(EPIPE) => {
                            state.halted.insert(endpoint);
                        }
                        Reply::Later => {
                            let old = state.waiting.insert(endpoint, (id, address, len));
                            assert!(old.is_none(), "asked twice");
                        }
                        _ => {}
                    }
                    reply
                }
            }
        };
        match reply {
            Reply::Data(bytes) => {
                assert!(dir_in, "data against the direction");
                let mut rest = &bytes[..];
                for &(address, len) in &transfer.data {
                    let (now, later) = rest.split_at(rest.len().min(len as usize));
                    assert!(now.is_empty() || device_write(address, now));
                    rest = later;
                }
                assert!(rest.is_empty(), "more than there is room for");
                self.complete(id, Ok(()), bytes.len());
            }
            Reply::Taken(count) => self.complete(id, Ok(()), count),
            Reply::Fail(error) => self.complete(id, Err(error), 0),
            Reply::Later => {}
        }
        Ok(())
    }
    fn cancel(&self, _slot: u8, endpoint: u8, id: u64) -> Result {
        {
            let mut state = self.state.lock();
            if state.waiting.get(&endpoint).is_none_or(|wait| wait.0 != id) {
                return Err(ENOENT);
            }
            state.waiting.remove(&endpoint);
        }
        self.complete(id, Err(ETIMEDOUT), 0);
        Ok(())
    }
}

/// The controller's only port.
pub struct Port {
    controller: Arc<Controller>,
}

impl Port {
    /// A port for devices of `speed`, with nothing in it.
    pub fn new(speed: Speed) -> Port {
        while TAKEN.swap(true, Ordering::Acquire) {
            core::hint::spin_loop();
        }
        let controller = Arc::new(Controller {
            state: SpinLock::__new(State {
                speed,
                device: None,
                enabled: false,
                changes: 0,
                slots: BTreeSet::new(),
                halted: BTreeSet::new(),
                waiting: BTreeMap::new(),
            }),
            core: SpinLock::__new(None),
        });
        let core = Arc::new(Registration::new(&fake::device(), controller.clone()).unwrap());
        *controller.core.lock() = Some(core.clone());
        core.start();
        HUB_WQ.run_held();
        Port { controller }
    }

    fn change(&self, device: Option<Box<dyn Function>>) {
        {
            let mut state = self.controller.state.lock();
            // The link of a SuperSpeed device comes up by itself.
            state.enabled = device.is_some() && state.speed == Speed::Super;
            state.device = device;
            state.changes |= change::CONNECTION;
            state.halted.clear();
        }
        let core = self.controller.core.lock().clone();
        core.expect("there until the port is dropped")
            .port_changed(1);
        HUB_WQ.run_held();
    }

    /// Plug `device` in, and let the kernel set it up.
    pub fn plug(&self, device: impl Function + 'static) {
        self.change(Some(Box::new(device)));
    }

    /// Pull the device out.
    pub fn unplug(&self) {
        self.change(None);
    }

    /// The device sends `bytes` to the transfer that waits at `endpoint`.
    /// Whether one did.
    pub fn deliver(&self, endpoint: u8, bytes: &[u8]) -> bool {
        let waiting = self.controller.state.lock().waiting.remove(&endpoint);
        if let Some((id, address, len)) = waiting {
            self.controller.give(id, address, len, bytes);
        }
        waiting.is_some()
    }

    /// The transfer that waits at `endpoint` fails.
    pub fn fail(&self, endpoint: u8, error: Error) -> bool {
        let waiting = self.controller.state.lock().waiting.remove(&endpoint);
        if let Some((id, ..)) = waiting {
            self.controller.complete(id, Err(error), 0);
        }
        waiting.is_some()
    }

    /// Whether a transfer waits at `endpoint`, for how many bytes.
    pub fn waits(&self, endpoint: u8) -> Option<u32> {
        let state = self.controller.state.lock();
        state.waiting.get(&endpoint).map(|wait| wait.2)
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        let core = self.controller.core.lock().take();
        drop(core);
        HUB_WQ.run_held();
        TAKEN.store(false, Ordering::Release);
    }
}
