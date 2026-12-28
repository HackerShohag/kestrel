// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests with a simulated keyboard and mouse.

use alloc::vec;
use alloc::vec::Vec;
use std::sync::Once;

use kernel::error::code::*;
use kernel::input::{self, EV_KEY, EV_REL, EV_REP, EV_SYN, Handler, InputDevice, InputValue};
use kernel::sync::SpinLock;
use kernel::usb::ch9::{CtrlRequest, Speed};
use kernel::usb::fake::{Function, Port, Reply};

use super::*;

/// What the devices reported.
static SEEN: SpinLock<Vec<(u16, u16, i32)>> = SpinLock::__new(Vec::new());

/// The requests of the class, and their index.
static ASKED: SpinLock<Vec<(u8, u8, u16, u16)>> = SpinLock::__new(Vec::new());

struct Recorder;

impl Handler for Recorder {
    fn connect(&self, _: &Arc<InputDevice>) {}
    fn disconnect(&self, _: &Arc<InputDevice>) {}
    fn events(&self, _: &InputDevice, frame: &[InputValue], _: core::time::Duration) {
        SEEN.lock().extend(
            frame
                .iter()
                .map(|value| (value.r#type, value.code, value.value)),
        );
    }
}

fn seen() -> Vec<(u16, u16, i32)> {
    core::mem::take(&mut *SEEN.lock())
}

/// Protocol 1 is a keyboard, 2 a mouse.
struct Boot {
    protocol: u8,
    names: Vec<&'static str>,
    endpoint: [u8; 7],
}

impl Boot {
    fn new(protocol: u8) -> Boot {
        Boot {
            protocol,
            names: vec!["Maker", "Thing"],
            endpoint: [7, 5, 0x81, 3, 8, 0, 10],
        }
    }
}

impl Function for Boot {
    fn strings(&self) -> Vec<&'static str> {
        self.names.clone()
    }
    fn interfaces(&self) -> Vec<u8> {
        let hid = [9, 0x21, 0x11, 1, 0, 1, 0x22, 63, 0];
        [
            &[9, 4, 0, 0, 1, 3, 1, self.protocol, 0][..],
            &hid,
            &self.endpoint,
        ]
        .concat()
    }
    fn control(&mut self, request: CtrlRequest, _: &[u8]) -> Result<Vec<u8>> {
        let what = (request.bRequestType, request.bRequest);
        ASKED
            .lock()
            .push((what.0, what.1, request.wValue, request.wIndex));
        // Many refuse the second.
        if request.bRequest == SET_IDLE {
            Err(EPIPE)
        } else {
            Ok(vec![])
        }
    }
    fn transfer(&mut self, endpoint: u8, _: &[u8], len: usize) -> Reply {
        assert_eq!((endpoint, len), (0x81, 8));
        Reply::Later
    }
}

fn port() -> Port {
    static START: Once = Once::new();
    START.call_once(|| {
        kernel::module::init(MODULES);
        input::register_handler(&Recorder);
    });
    let port = Port::new(Speed::Full);
    seen();
    ASKED.lock().clear();
    port
}

const SYN: (u16, u16, i32) = (EV_SYN, 0, 0);

#[test]
fn keys_go_down_and_up() {
    let port = port();
    port.plug(Boot::new(1));
    assert_eq!(*ASKED.lock(), [(0x21, 0x0b, 0, 0), (0x21, 0x0a, 0, 0)]);
    let devices = input::devices();
    let [keyboard] = &devices[..] else {
        panic!("one input device");
    };
    assert_eq!(keyboard.name().to_str().unwrap(), "Maker Thing");
    let phys = keyboard.phys().unwrap().to_str().unwrap();
    assert!(phys.ends_with("/input0"), "{phys}");
    let id = keyboard.id();
    assert_eq!((id.bustype, id.vendor, id.product), (3, 0x1234, 0x5678));
    assert!(
        keyboard
            .capabilities(0)
            .is_some_and(|types| types.test(EV_REP))
    );
    let keys = keyboard.capabilities(EV_KEY).unwrap();
    // A, the right "Windows" key, and none for no key.
    assert!(keys.test(30) && keys.test(126) && !keys.test(0));

    // Shift and A.
    assert!(port.deliver(0x81, &[2, 0, 4, 0, 0, 0, 0, 0]));
    assert_eq!(seen(), [(EV_KEY, 42, 1), (EV_KEY, 30, 1), SYN]);
    // B too, and A is in another place.
    assert!(port.deliver(0x81, &[2, 0, 5, 4, 0, 0, 0, 0]));
    assert_eq!(seen(), [(EV_KEY, 48, 1), SYN]);
    // Too many keys: nothing changes.
    assert!(port.deliver(0x81, &[2, 0, 1, 1, 1, 1, 1, 1]));
    assert!(port.deliver(0x81, &[]));
    assert_eq!(seen(), []);
    // A goes up, and one comes that nobody knows.
    assert!(port.deliver(0x81, &[2, 0, 5, 0x95, 0, 0, 0, 0]));
    assert_eq!(seen(), [(EV_KEY, 30, 0), SYN]);
    // The right one of the modifiers.
    assert!(port.deliver(0x81, &[0x80, 0, 0, 0, 0, 0, 0, 0]));
    assert_eq!(
        seen(),
        [(EV_KEY, 42, 0), (EV_KEY, 126, 1), (EV_KEY, 48, 0), SYN]
    );
    // An error is not the end.
    assert!(port.fail(0x81, EPROTO));
    assert!(port.deliver(0x81, &[0; 8]));
    assert_eq!(seen(), [(EV_KEY, 126, 0), SYN]);

    port.unplug();
    assert!(input::devices().is_empty());
    assert_eq!(port.waits(0x81), None);
}

#[test]
fn a_mouse_moves_and_clicks() {
    let port = port();
    let mut mouse = Boot::new(2);
    mouse.names = vec!["", ""];
    port.plug(mouse);
    let devices = input::devices();
    assert_eq!(devices.len(), 1);
    assert_eq!(
        devices[0].name().to_str().unwrap(),
        "USB HIDBP Mouse 1234:5678"
    );
    assert!(port.deliver(0x81, &[0b10001, 5, 0xfb]));
    assert_eq!(
        seen(),
        [
            (EV_KEY, 0x110, 1),
            (EV_KEY, 0x114, 1),
            (EV_REL, 0, 5),
            (EV_REL, 1, -5),
            SYN
        ]
    );
    assert!(port.deliver(0x81, &[0, 0, 0, 0xff]));
    assert_eq!(
        seen(),
        [(EV_KEY, 0x110, 0), (EV_KEY, 0x114, 0), (EV_REL, 8, -1), SYN]
    );
}

#[test]
fn what_is_no_boot_device_is_left_alone() {
    let port = port();
    // Bulk, to the device, and of another protocol.
    for (protocol, address, kind) in [(1, 0x81, 2), (2, 0x01, 3), (3, 0x81, 3)] {
        let mut device = Boot::new(protocol);
        device.endpoint[2] = address;
        device.endpoint[3] = kind;
        port.plug(device);
        assert!(input::devices().is_empty());
        port.unplug();
    }
}
