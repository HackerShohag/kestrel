// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of the controller's own ports.

use std::sync::Arc;

use kernel::error::code::{EINVAL, ENODEV};
use kernel::sync::SpinLock;
use kernel::usb::ch9::Speed;

use super::fake::{Bound, PORTS, Quirks, controller};
use crate::ctrl::Listener;
use crate::hub::Ports;
use crate::regs::port;
use crate::trb::Trb;

struct Heard(SpinLock<Vec<u8>>);

impl Listener for Heard {
    fn port(&self, port: u8) {
        self.0.lock().push(port);
    }
    fn transfer(&self, _event: &Trb) {}
}

fn ports() -> (Bound, Ports, Arc<Heard>) {
    let bound = controller(Quirks::default());
    let ports = Ports::new(bound.ctrl().clone()).unwrap();
    let heard = Arc::new(Heard(SpinLock::__new(Vec::new())));
    bound.ctrl().set_listener(Some(heard.clone()));
    (bound, ports, heard)
}

impl Heard {
    fn take(&self) -> Vec<u8> {
        core::mem::take(&mut *self.0.lock())
    }
}

#[test]
fn a_port_belongs_to_one_bus() {
    let (bound, ports, _) = ports();
    assert_eq!(ports.count(), PORTS);
    let kinds: Vec<_> = (0..=9).map(|port| ports.is_super_speed(port)).collect();
    let (two, three) = (Some(false), Some(true));
    assert_eq!(
        kinds,
        [None, two, two, two, two, three, three, three, three, None]
    );
    drop(bound);
    let bound = controller(Quirks {
        overlap: true,
        ..Quirks::default()
    });
    let confused = Ports::new(bound.ctrl().clone()).unwrap();
    let kinds: Vec<_> = (3..=5).map(|port| confused.is_super_speed(port)).collect();
    assert_eq!(kinds, [two, None, three]);
}

#[test]
fn a_port_that_is_not_there_is_an_error() {
    let (_bound, ports, _) = ports();
    assert_eq!(ports.status(0), Err(EINVAL));
    assert_eq!(ports.status(9), Err(EINVAL));
    assert_eq!(ports.reset(9, false), Err(EINVAL));
}

#[test]
fn a_reset_tells_how_fast_a_device_is() {
    let (bound, ports, heard) = ports();
    assert_eq!(ports.status(2).unwrap().device, None);
    bound.fake.plug(2, 3);
    assert_eq!(heard.take(), [2]);
    let status = ports.status(2).unwrap();
    assert_eq!(status.device, Some(Speed::Full), "as far as it knows");
    assert!(status.powered && !status.enabled && !status.resetting);
    assert_eq!(status.changes, port::CONNECT_CHANGE);
    ports.acknowledge(2, status.changes).unwrap();
    assert_eq!(ports.status(2).unwrap().changes, 0);

    bound.fake.state.lock().slow_reset = true;
    ports.reset(2, false).unwrap();
    let status = ports.status(2).unwrap();
    assert!(status.resetting && !status.enabled);
    assert_eq!(heard.take(), []);
    bound.fake.finish_reset(2);
    assert_eq!(heard.take(), [2]);
    let status = ports.status(2).unwrap();
    assert_eq!(status.device, Some(Speed::High));
    assert!(status.enabled && !status.resetting);
    assert_eq!(status.changes, port::RESET_CHANGE);

    for (kind, speed) in [(1, Speed::Full), (2, Speed::Low), (7, Speed::Unknown)] {
        bound.fake.plug(1, kind);
        ports.reset(1, false).unwrap();
        bound.fake.finish_reset(1);
        assert_eq!(ports.status(1).unwrap().device, Some(speed));
    }
    for kind in [4, 5] {
        bound.fake.plug(6, kind);
        let status = ports.status(6).unwrap();
        assert_eq!((status.device, status.enabled), (Some(Speed::Super), true));
    }
}

#[test]
fn a_change_leaves_the_rest_of_the_port_alone() {
    let (bound, ports, heard) = ports();
    bound.fake.plug(1, 3);
    ports.reset(1, false).unwrap();
    let both = port::CONNECT_CHANGE | port::RESET_CHANGE;
    assert_eq!(ports.status(1).unwrap().changes, both);
    // Only what was seen, and no port is disabled by it.
    ports
        .acknowledge(1, port::RESET_CHANGE | port::ENABLED)
        .unwrap();
    let status = ports.status(1).unwrap();
    assert_eq!(status.changes, port::CONNECT_CHANGE);
    assert!(status.enabled && status.powered);
    // No event while something waits; the next one after that.
    heard.take();
    bound.fake.unplug(1);
    assert_eq!(heard.take(), []);
    ports.acknowledge(1, port::CONNECT_CHANGE).unwrap();
    bound.fake.plug(1, 3);
    assert_eq!(heard.take(), [1]);

    ports.reset(1, false).unwrap();
    ports.disable(1).unwrap();
    let status = ports.status(1).unwrap();
    assert!(!status.enabled && status.powered && status.device.is_some());
    ports.set_power(1, false).unwrap();
    assert!(!ports.status(1).unwrap().powered);
    ports.set_power(1, true).unwrap();
    assert!(ports.status(1).unwrap().powered);
}

#[test]
fn a_superspeed_link_can_need_a_warm_reset() {
    let (bound, ports, _) = ports();
    bound.fake.plug(5, 4);
    assert!(!ports.status(5).unwrap().needs_warm_reset);
    for link in [port::LINK_INACTIVE, port::LINK_COMPLIANCE] {
        let set = |now| now & !port::LINK_MASK | link;
        bound.fake.set_port(5, set);
        assert!(ports.status(5).unwrap().needs_warm_reset);
        // It says nothing during a reset, and nothing at all on USB 2.
        bound.fake.set_port(5, |now| now | port::RESET);
        assert!(!ports.status(5).unwrap().needs_warm_reset);
        bound.fake.set_port(5, |now| now & !port::RESET);
        bound.fake.set_port(1, set);
        assert!(!ports.status(1).unwrap().needs_warm_reset);
    }
    ports.reset(5, true).unwrap();
    let status = ports.status(5).unwrap();
    assert!(status.enabled && !status.needs_warm_reset);
    assert_eq!(ports.reset(1, true), Err(EINVAL));

    // Such a port cannot be disabled; that is no error.
    ports.disable(5).unwrap();
    assert!(ports.status(5).unwrap().enabled);
}

#[test]
fn a_controller_that_is_gone_has_no_ports() {
    let (bound, ports, _) = ports();
    bound.fake.state.lock().ports[0] = !0;
    assert_eq!(ports.status(1), Err(ENODEV));
    assert_eq!(ports.reset(1, false), Err(ENODEV));
}
