// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A simulated device controller with a host plugged into it, for host
//! tests of gadget drivers.
//!
//! The test plays the host: it resets the link, sends control requests and
//! moves packets; the controller does what a real one's driver does in
//! between. Nothing happens on its own, so a test sees every step.

use rust_alloc::boxed::Box;
use rust_alloc::collections::{BTreeMap, VecDeque};
use rust_alloc::string::String;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use super::super::ch9::*;
use super::*;
use crate::error::ECONNRESET;

#[derive(Default)]
struct EpModel {
    queue: VecDeque<Box<Request>>,
    halted: bool,
    /// How often it was enabled.
    enables: u32,
}

#[derive(Default)]
struct Model {
    eps: BTreeMap<String, EpModel>,
    pulled_up: bool,
    selfpowered: bool,
    remote_wakeup: bool,
    address: u16,
    driver: Option<Arc<dyn GadgetDriver>>,
    callbacks: bool,
    speed: Option<Speed>,
    wakeups: u32,
}

/// The hardware, which the endpoints and the gadget share.
struct Hardware(SpinLock<Model>);

impl Hardware {
    fn take(&self, ep: &Ep, matching: impl Fn(&Request) -> bool) -> Vec<Box<Request>> {
        let mut model = self.0.lock();
        let queue = &mut model.eps.entry(ep.name.clone()).or_default().queue;
        let (out, keep): (Vec<_>, Vec<_>) = queue.drain(..).partition(|request| matching(request));
        *queue = keep.into();
        out
    }

    fn fail(&self, ep: &Arc<Ep>, error: Error, matching: impl Fn(&Request) -> bool) -> usize {
        let requests = self.take(ep, matching);
        let count = requests.len();
        for mut request in requests {
            request.status = Err(error);
            request.give_back(ep);
        }
        count
    }
}

impl EpOps for Hardware {
    fn enable(&self, ep: &Arc<Ep>, _desc: &EndpointDescriptor) -> Result {
        let mut model = self.0.lock();
        let ep = model.eps.entry(ep.name.clone()).or_default();
        ep.halted = false;
        ep.enables += 1;
        Ok(())
    }

    fn disable(&self, ep: &Arc<Ep>) -> Result {
        self.fail(ep, ESHUTDOWN, |_| true);
        Ok(())
    }

    fn queue(&self, ep: &Arc<Ep>, request: Box<Request>) -> Result<(), QueueError> {
        let mut model = self.0.lock();
        let ep = model.eps.entry(ep.name.clone()).or_default();
        ep.queue.push_back(request);
        Ok(())
    }

    fn dequeue(&self, ep: &Arc<Ep>, id: u64) -> Result {
        match self.fail(ep, ECONNRESET, |request| request.id() == id) {
            0 => Err(EINVAL),
            _ => Ok(()),
        }
    }

    fn set_halt(&self, ep: &Arc<Ep>, halt: bool) -> Result {
        let mut model = self.0.lock();
        model.eps.entry(ep.name.clone()).or_default().halted = halt;
        Ok(())
    }
}

impl GadgetOps for Hardware {
    fn wakeup(&self) -> Result {
        self.0.lock().wakeups += 1;
        Ok(())
    }

    fn set_remote_wakeup(&self, set: bool) -> Result {
        self.0.lock().remote_wakeup = set;
        Ok(())
    }

    fn set_selfpowered(&self, set: bool) -> Result {
        self.0.lock().selfpowered = set;
        Ok(())
    }

    fn vbus_draw(&self, _milliamperes: u32) -> Result {
        Ok(())
    }

    fn pullup(&self, on: bool) -> Result {
        self.0.lock().pulled_up = on;
        Ok(())
    }

    fn udc_start(&self, _gadget: &Arc<Gadget>, driver: Arc<dyn GadgetDriver>) -> Result {
        self.0.lock().driver = Some(driver);
        Ok(())
    }

    fn udc_stop(&self) {
        self.0.lock().driver = None;
    }

    fn udc_set_speed(&self, speed: Speed) {
        self.0.lock().speed = Some(speed);
    }

    fn udc_async_callbacks(&self, enable: bool) {
        self.0.lock().callbacks = enable;
    }
}

/// A controller with the endpoints 1 to 4 in both directions, and the
/// host's end of its cable.
pub struct Udc {
    hardware: Arc<Hardware>,
    gadget: Arc<Gadget>,
    registration: Option<GadgetRegistration>,
}

impl Udc {
    /// A controller named `name`, added to the ones there are.
    pub fn new(name: &str) -> Udc {
        let hardware = Arc::new(Hardware(SpinLock::__new(Model::default())));
        let control = EpCaps {
            type_control: true,
            dir_in: true,
            dir_out: true,
            ..EpCaps::default()
        };
        let ep0 = Ep::new("ep0", hardware.clone(), control, 64, 0);
        let mut eps = Vec::new();
        for number in 1..=4u8 {
            for dir_in in [false, true] {
                let name = rust_alloc::format!("ep{number}{}", if dir_in { "in" } else { "out" });
                let caps = EpCaps {
                    type_iso: true,
                    type_bulk: true,
                    type_int: true,
                    dir_in,
                    dir_out: !dir_in,
                    ..EpCaps::default()
                };
                eps.push(Ep::new(&name, hardware.clone(), caps, 1024, 0));
            }
        }
        let caps = GadgetCaps {
            max_speed: Speed::High,
            lpm_capable: true,
            wakeup_capable: true,
        };
        let gadget = Gadget::new(name, hardware.clone(), caps, ep0, eps);
        let registration = add_gadget(gadget.clone()).ok();
        assert!(registration.is_some(), "two controllers named {name}");
        Udc {
            hardware,
            gadget,
            registration,
        }
    }

    pub fn gadget(&self) -> &Arc<Gadget> {
        &self.gadget
    }

    /// Take the controller away.
    pub fn remove(&mut self) {
        self.registration = None;
    }

    /// Whether a host sees the device.
    pub fn is_pulled_up(&self) -> bool {
        self.hardware.0.lock().pulled_up
    }

    pub fn is_selfpowered(&self) -> bool {
        self.hardware.0.lock().selfpowered
    }

    /// The address the host gave the device.
    pub fn device_address(&self) -> u16 {
        self.hardware.0.lock().address
    }

    /// How often the device woke the host.
    pub fn wakeups(&self) -> u32 {
        self.hardware.0.lock().wakeups
    }

    /// The driver, if its callbacks are on.
    fn driver(&self) -> Option<Arc<dyn GadgetDriver>> {
        let model = self.hardware.0.lock();
        model.driver.clone().filter(|_| model.callbacks)
    }

    /// The host resets the link and finds the device at `speed`.
    pub fn reset(&self, speed: Speed) {
        let Some(driver) = self.driver() else { return };
        self.hardware.fail(self.gadget.ep0(), ESHUTDOWN, |_| true);
        self.gadget.udc_reset(&driver);
        self.hardware.0.lock().address = 0;
        self.gadget.set_speed(speed);
        self.gadget.ep0().set_maxpacket(64);
    }

    /// The cable is pulled.
    pub fn unplug(&self) {
        if let Some(driver) = self.driver() {
            driver.disconnect(&self.gadget);
        }
        self.gadget.set_speed(Speed::Unknown);
        self.gadget.set_state(DeviceState::NotAttached);
    }

    pub fn suspend(&self) {
        if let Some(driver) = self.driver() {
            driver.suspend(&self.gadget);
        }
    }

    pub fn resume(&self) {
        if let Some(driver) = self.driver() {
            driver.resume(&self.gadget);
        }
    }

    /// Send a control request with `data`, and return what the device
    /// answers. `EPIPE` if it stalls, `EAGAIN` if it delays the answer.
    pub fn control(&self, request: CtrlRequest, data: &[u8]) -> Result<Vec<u8>> {
        use crate::error::{EAGAIN, EPIPE};
        if (request.bRequestType, request.bRequest) == (0, USB_REQ_SET_ADDRESS) {
            // Controllers do this one themselves.
            self.hardware.0.lock().address = request.wValue;
            self.gadget.set_state(DeviceState::Address);
            return Ok(Vec::new());
        }
        let driver = self.driver().ok_or(ENODEV_NO_DRIVER)?;
        let stage = driver.setup(&self.gadget, &request).map_err(|_| EPIPE)?;
        if stage == SetupStage::Delayed {
            return Err(EAGAIN);
        }
        let ep0 = self.gadget.ep0();
        let mut answers = self.hardware.take(ep0, |_| true);
        assert_eq!(answers.len(), 1, "one answer per control request");
        let Some(mut answer) = answers.pop() else {
            return Err(EPIPE);
        };
        let out = if request.is_in() {
            assert!(answer.length <= usize::from(request.wLength));
            answer.actual = answer.length;
            answer.buf()[..answer.length].to_vec()
        } else {
            let length = data.len().min(answer.length);
            answer.buf_mut()[..length].copy_from_slice(&data[..length]);
            answer.actual = length;
            Vec::new()
        };
        answer.give_back(ep0);
        let halted = {
            let mut model = self.hardware.0.lock();
            // The next SETUP ends endpoint zero's halt.
            core::mem::take(&mut model.eps.entry(ep0.name.clone()).or_default().halted)
        };
        if halted { Err(EPIPE) } else { Ok(out) }
    }

    /// A standard `GET_DESCRIPTOR`, for `length` bytes.
    pub fn descriptor(&self, kind: u8, index: u8, language: u16, length: u16) -> Result<Vec<u8>> {
        self.control(
            CtrlRequest {
                bRequestType: USB_DIR_IN,
                bRequest: USB_REQ_GET_DESCRIPTOR,
                wValue: u16::from(kind) << 8 | u16::from(index),
                wIndex: language,
                wLength: length,
            },
            &[],
        )
    }

    fn ep(&self, address: u8) -> &Arc<Ep> {
        let found = self
            .gadget
            .eps()
            .iter()
            .find(|ep| ep.enabled() && ep.address() == address);
        match found {
            Some(ep) => ep,
            None => panic!("endpoint {address:#04x} is not enabled"),
        }
    }

    /// Whether the endpoint at `address` works.
    pub fn is_enabled(&self, address: u8) -> bool {
        self.gadget
            .eps()
            .iter()
            .any(|ep| ep.enabled() && ep.address() == address)
    }

    /// How many requests the device has queued at `address`.
    pub fn queued(&self, address: u8) -> usize {
        let name = &self.ep(address).name;
        self.hardware.0.lock().eps[name].queue.len()
    }

    /// Fetch a transfer from the device's endpoint at `address`: what it
    /// sent, and whether an empty packet ended it. `None` if it has
    /// nothing to send.
    pub fn read(&self, address: u8) -> Option<(Vec<u8>, bool)> {
        assert!(address & USB_DIR_IN != 0);
        let ep = self.ep(address);
        let mut request = {
            let mut model = self.hardware.0.lock();
            model.eps.get_mut(&ep.name)?.queue.pop_front()?
        };
        request.actual = request.length;
        let data = request.buf()[..request.length].to_vec();
        let empty_packet =
            request.zero && data.len() % usize::from(ep.maxpacket()) == 0 && !data.is_empty();
        request.give_back(ep);
        Some((data, empty_packet))
    }

    /// Send `data`, one packet at most, to the device's endpoint at
    /// `address`. False if the device has no request for it (a NAK).
    pub fn write(&self, address: u8, data: &[u8]) -> bool {
        assert!(data.len() <= usize::from(self.ep(address).maxpacket()));
        self.write_transfer(address, data)
    }

    /// Send `data` in as many packets as it takes, all for one request.
    pub fn write_transfer(&self, address: u8, data: &[u8]) -> bool {
        assert!(address & USB_DIR_IN == 0);
        let ep = self.ep(address);
        let request = {
            let mut model = self.hardware.0.lock();
            model
                .eps
                .get_mut(&ep.name)
                .and_then(|ep| ep.queue.pop_front())
        };
        let Some(mut request) = request else {
            return false;
        };
        let length = data.len().min(request.length);
        request.buf_mut()[..length].copy_from_slice(&data[..length]);
        request.actual = length;
        request.give_back(ep);
        true
    }
}

/// What a request gets when no driver answers.
const ENODEV_NO_DRIVER: Error = crate::error::ENODEV;
