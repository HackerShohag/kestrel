// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of binding drivers to controllers and of choosing endpoints.

use super::super::ch9::*;
use super::fake::Udc;
use super::*;

/// A driver that counts what happens to it.
struct Counter {
    name: String,
    log: SpinLock<Vec<&'static str>>,
    fails: bool,
}

impl Counter {
    fn new(name: &str, fails: bool) -> Arc<Counter> {
        Arc::new(Counter {
            name: name.into(),
            log: SpinLock::__new(Vec::new()),
            fails,
        })
    }

    fn log(&self) -> Vec<&'static str> {
        core::mem::take(&mut self.log.lock())
    }
}

impl GadgetDriver for Counter {
    fn function(&self) -> &str {
        &self.name
    }
    fn max_speed(&self) -> Speed {
        Speed::Super
    }
    fn bind(self: Arc<Self>, _gadget: &Arc<Gadget>) -> Result {
        self.log.lock().push("bind");
        if self.fails { Err(EINVAL) } else { Ok(()) }
    }
    fn unbind(&self, _gadget: &Arc<Gadget>) {
        self.log.lock().push("unbind");
    }
    fn setup(&self, _gadget: &Arc<Gadget>, _request: &CtrlRequest) -> Result<SetupStage> {
        self.log.lock().push("setup");
        Err(EOPNOTSUPP)
    }
    fn disconnect(&self, _gadget: &Arc<Gadget>) {
        self.log.lock().push("disconnect");
    }
}

#[test]
fn a_driver_waits_for_its_controller_and_comes_back_to_it() {
    let driver = Counter::new("waits", false);
    let registration = register_driver(driver.clone(), Some("udc.waits"), false).unwrap();
    assert!(driver.log().is_empty());
    let mut udc = Udc::new("udc.waits");
    assert_eq!(driver.log(), ["bind"]);
    assert!(udc.is_pulled_up());
    udc.remove();
    assert!(!udc.is_pulled_up());
    assert_eq!(driver.log(), ["disconnect", "unbind"]);
    // A new one of that name gets the same driver.
    let udc = Udc::new("udc.waits");
    assert_eq!(driver.log(), ["bind"]);
    // Taken, so a second driver waits, until the first goes.
    let second = Counter::new("second", false);
    let _second = register_driver(second.clone(), Some("udc.waits"), false).unwrap();
    assert!(second.log().is_empty());
    drop(registration);
    assert_eq!(driver.log(), ["disconnect", "unbind"]);
    assert_eq!(second.log(), ["bind"]);
    assert!(udc.is_pulled_up());
}

#[test]
fn a_driver_that_will_not_wait_is_told_and_forgotten() {
    let refused = Counter::new("refused", false);
    let result = register_driver(refused.clone(), Some("udc.now"), true);
    assert_eq!(result.err(), Some(EBUSY));
    let udc = Udc::new("udc.now");
    assert!(refused.log().is_empty() && !udc.is_pulled_up());
    let driver = Counter::new("now", false);
    let _registration = register_driver(driver.clone(), Some("udc.now"), true).unwrap();
    assert_eq!(driver.log(), ["bind"]);
    let result = register_driver(refused.clone(), Some("udc.now"), true);
    assert_eq!(result.err(), Some(EBUSY));
}

#[test]
fn a_driver_that_fails_to_bind_leaves_the_controller_free() {
    let udc = Udc::new("udc.fails");
    let bad = Counter::new("bad", true);
    let _bad = register_driver(bad.clone(), Some("udc.fails"), false).unwrap();
    assert_eq!(bad.log(), ["bind"]);
    assert!(!udc.is_pulled_up());
    let good = Counter::new("good", false);
    let _good = register_driver(good.clone(), Some("udc.fails"), false).unwrap();
    assert_eq!(good.log(), ["bind"]);
    assert!(udc.is_pulled_up());
}

#[test]
fn a_deactivated_device_is_hidden() {
    let udc = Udc::new("udc.hidden");
    let driver = Counter::new("hidden", false);
    let _registration = register_driver(driver.clone(), Some("udc.hidden"), false).unwrap();
    let gadget = udc.gadget();
    gadget.deactivate().unwrap();
    assert!(!udc.is_pulled_up());
    // Only remembered while deactivated.
    gadget.disconnect().unwrap();
    gadget.connect().unwrap();
    assert!(!udc.is_pulled_up());
    gadget.activate().unwrap();
    assert!(udc.is_pulled_up());
    gadget.vbus_changed(false).unwrap();
    assert!(!udc.is_pulled_up());
    gadget.vbus_changed(true).unwrap();
    assert!(udc.is_pulled_up());
}

#[test]
fn endpoints_are_claimed_once_and_fit_their_descriptor() {
    let udc = Udc::new("udc.endpoints");
    let gadget = udc.gadget();
    let bulk_in = EndpointDescriptor {
        bEndpointAddress: USB_DIR_IN,
        bmAttributes: USB_ENDPOINT_XFER_BULK,
        wMaxPacketSize: 0,
        bInterval: 0,
    };
    let mut first = bulk_in;
    let ep = gadget.ep_autoconfig(&mut first).unwrap();
    assert_eq!((ep.name(), first.bEndpointAddress), ("ep1in", 0x81));
    assert_eq!(first.wMaxPacketSize, 64);
    let mut second = bulk_in;
    assert_eq!(gadget.ep_autoconfig(&mut second).unwrap().name(), "ep2in");
    let mut too_big = bulk_in;
    too_big.wMaxPacketSize = 1025;
    assert!(gadget.ep_autoconfig(&mut too_big).is_none());
    let mut control = bulk_in;
    control.bmAttributes = USB_ENDPOINT_XFER_CONTROL;
    assert!(gadget.ep_autoconfig(&mut control).is_none());
    gadget.ep_autoconfig_reset();
    let mut again = bulk_in;
    assert_eq!(gadget.ep_autoconfig(&mut again).unwrap().name(), "ep1in");
}

#[test]
fn requests_come_back_with_what_happened() {
    let udc = Udc::new("udc.requests");
    let gadget = udc.gadget();
    let mut desc = EndpointDescriptor {
        bEndpointAddress: USB_DIR_OUT,
        bmAttributes: USB_ENDPOINT_XFER_BULK,
        wMaxPacketSize: 512,
        bInterval: 0,
    };
    let ep = gadget.ep_autoconfig(&mut desc).unwrap();
    let done: Arc<SpinLock<Vec<Box<Request>>>> = Arc::new(SpinLock::__new(Vec::new()));
    let seen = done.clone();
    let complete: Complete = Arc::new(move |_, request| seen.lock().push(request));
    let request = ep.alloc_request(512, complete.clone()).unwrap();
    // Not before the endpoint works.
    let back = ep.queue(request).unwrap_err();
    assert_eq!(back.error, ESHUTDOWN);
    assert_eq!(ep.enable(), Err(EINVAL));
    desc.wMaxPacketSize = 512;
    ep.set_desc(Some(desc));
    ep.enable().unwrap();
    let mut request = back.request;
    request.length = 513;
    let back = ep.queue(request).unwrap_err();
    assert_eq!(back.error, EINVAL);
    let mut request = back.request;
    request.length = 512;
    ep.queue(request).unwrap();
    assert!(udc.write(desc.bEndpointAddress, b"hello"));
    assert!(!udc.write(desc.bEndpointAddress, b"nobody asked"));
    let request = done.lock().pop().unwrap();
    assert_eq!(
        (request.status, request.received()),
        (Ok(()), &b"hello"[..])
    );
    // Taken back, and by the endpoint's end.
    let id = request.id();
    ep.queue(request).unwrap();
    ep.dequeue(id).unwrap();
    assert_eq!(ep.dequeue(id), Err(EINVAL));
    let request = done.lock().pop().unwrap();
    assert_eq!(request.status, Err(crate::error::ECONNRESET));
    ep.queue(request).unwrap();
    ep.disable().unwrap();
    assert_eq!(done.lock().pop().unwrap().status, Err(ESHUTDOWN));
}
