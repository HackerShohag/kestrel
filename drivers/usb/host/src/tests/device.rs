// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of devices: what the controller is told of them, and when.

use std::sync::Arc;

use kernel::error::code::{EINVAL, ENODEV, ENOENT, ENOMEM, ENOSPC, EPROTO, ESHUTDOWN, ETIMEDOUT};
use kernel::sync::SpinLock;
use kernel::usb::ch9::{EndpointDescriptor, Speed};
use kernel::usb::config::HostEndpoint;

use super::fake::{Bound, Quirks, controller};
use crate::context::{Hub, Place, Translator};
use crate::device::Device;
use crate::transfer::{Outcome, normal};
use crate::trb::{Code, Trb, flag, kind};

fn place(speed: Speed) -> Place {
    Place {
        speed,
        root_port: 2,
        route: 0,
        translator: None,
    }
}

fn device(speed: Speed) -> (Bound, Arc<Device>) {
    let bound = controller(Quirks::default());
    let device = Device::new(bound.ctrl().clone(), place(speed)).unwrap();
    (bound, device)
}

fn bulk(address: u8) -> HostEndpoint {
    HostEndpoint {
        desc: EndpointDescriptor {
            bEndpointAddress: address,
            bmAttributes: 2,
            wMaxPacketSize: 512,
            bInterval: 0,
        },
        companion: None,
    }
}

/// The commands since the last time.
fn commands(bound: &Bound) -> Vec<u8> {
    let seen = core::mem::take(&mut bound.fake.state.lock().seen);
    seen.iter().map(Trb::kind).collect()
}

/// Start a transfer on endpoint `endpoint`, which says where it ends.
fn submit(device: &Device, endpoint: u8) -> Arc<SpinLock<Option<Outcome>>> {
    let ended = Arc::new(SpinLock::__new(None));
    let told = ended.clone();
    let trbs = normal(&[(0x10_0000, 512)], true, 512, 0x100).unwrap();
    let done = Box::new(move |outcome| *told.lock() = Some(outcome));
    let pipe = device.pipe(endpoint).unwrap();
    pipe.submit(0, &trbs, done).unwrap();
    ended
}

const SHUT_DOWN: Option<Outcome> = Some(Outcome {
    status: Err(ESHUTDOWN),
    actual: 0,
});

#[test]
fn a_device_is_asked_first_and_gets_its_address_then() {
    let (bound, device) = device(Speed::Full);
    assert_eq!(device.slot(), 1);
    assert_eq!(device.address(false), Ok(0));
    assert!(bound.fake.state.lock().seen[1].has(flag::NO_ADDRESS));
    // The control endpoint works; what it does moves the ring on.
    submit(&device, 1);
    assert!(bound.fake.trb(1, 1).is_some());
    device.set_packet(8).unwrap();
    device.set_packet(8).unwrap();
    let evaluate = kind::EVALUATE_CONTEXT;
    let first = [kind::ENABLE_SLOT, kind::ADDRESS_DEVICE, evaluate];
    assert_eq!(commands(&bound), first, "once is enough");
    let context = bound.fake.state.lock().context(1);
    let packet = move || kernel::dma::fake::device_read(context + 32 + 6, 2).unwrap();
    assert_eq!(packet(), [8, 0]);

    // The port is reset in between; the controller has nothing to forget.
    device.reset().unwrap();
    assert_eq!(device.address(true), Ok(0x11));
    assert_eq!(packet(), [64, 0]);
    // It goes on where the ring is, and not at its start.
    submit(&device, 1);
    assert!(bound.fake.trb(1, 1).is_some());
    assert!(
        bound.fake.trb(1, 1).is_none(),
        "the old one is not there again"
    );

    for bytes in [0, 9, 512] {
        assert_eq!(device.set_packet(bytes), Err(EINVAL));
    }
}

#[test]
fn the_packets_of_a_control_endpoint_depend_on_the_speed() {
    for (speed, good) in [(Speed::Low, 8), (Speed::High, 64), (Speed::Super, 512)] {
        let (_bound, device) = device(speed);
        device.address(true).unwrap();
        assert_eq!(device.set_packet(good), Ok(()));
        for bytes in [8, 64, 512].into_iter().filter(|bytes| *bytes != good) {
            assert_eq!(device.set_packet(bytes), Err(EINVAL));
        }
    }
}

#[test]
fn endpoints_come_and_go() {
    let (bound, device) = device(Speed::High);
    device.address(true).unwrap();
    commands(&bound);
    // 0x81 is 3, 0x02 is 4.
    device.configure(&[], &[bulk(0x81), bulk(0x02)]).unwrap();
    submit(&device, 4);
    let ended = submit(&device, 3);
    assert!(bound.fake.trb(1, 3).is_some());
    // One goes, one is replaced.
    device.configure(&[3, 4], &[bulk(0x81)]).unwrap();
    assert_eq!(*ended.lock(), SHUT_DOWN);
    assert_eq!(device.pipe(4).err(), Some(ENOENT));
    submit(&device, 3);
    assert!(bound.fake.trb(1, 3).is_some());
    device.configure(&[3], &[]).unwrap();
    assert_eq!(commands(&bound), [kind::CONFIGURE_ENDPOINT; 3]);

    // What makes no sense is not asked for.
    device.configure(&[], &[]).unwrap();
    device.configure(&[], &[bulk(0x81)]).unwrap();
    for (drop, add) in [
        (&[4][..], &[][..]),
        (&[1], &[]),
        (&[32], &[]),
        (&[], &[bulk(0x81)]),
        (&[], &[bulk(0x82), bulk(0x82)]),
        (&[], &[bulk(0x00)]),
    ] {
        assert_eq!(device.configure(drop, add), Err(EINVAL));
    }
    assert_eq!(commands(&bound), [kind::CONFIGURE_ENDPOINT]);
}

#[test]
fn a_change_that_is_refused_changes_nothing() {
    let (bound, device) = device(Speed::High);
    device.address(true).unwrap();
    device.configure(&[], &[bulk(0x81)]).unwrap();
    let ended = submit(&device, 3);
    for (code, error) in [
        (Code::BANDWIDTH_ERROR, ENOSPC),
        (Code::SECONDARY_BANDWIDTH_ERROR, ENOSPC),
        (Code::RESOURCE_ERROR, ENOMEM),
        (Code::INCOMPATIBLE_DEVICE, ENODEV),
        (Code::TRB_ERROR, EINVAL),
    ] {
        bound.fake.state.lock().fail = vec![code];
        assert_eq!(device.configure(&[3], &[bulk(0x02)]), Err(error));
    }
    bound.fake.state.lock().mute = true;
    assert_eq!(device.configure(&[3], &[bulk(0x02)]), Err(ETIMEDOUT));
    assert!(device.pipe(3).is_ok() && device.pipe(4).is_err());
    assert_eq!(*ended.lock(), None);
    // The controller still agrees with the driver about what there is.
    device.configure(&[], &[bulk(0x02)]).unwrap();
}

#[test]
fn a_device_that_does_not_answer_needs_a_new_slot() {
    let (bound, silent) = device(Speed::High);
    bound.fake.state.lock().fail = vec![Code::TRANSACTION_ERROR];
    assert_eq!(silent.address(true), Err(EPROTO));
    silent.release();
    assert!(bound.fake.state.lock().slots.is_empty());
    let next = Device::new(bound.ctrl().clone(), place(Speed::High)).unwrap();
    assert_eq!(next.address(true), Ok(0x11));
}

#[test]
fn a_reset_leaves_only_the_control_endpoint() {
    let (bound, device) = device(Speed::High);
    // Nothing is known of it yet.
    device.reset().unwrap();
    assert_eq!(commands(&bound), [kind::ENABLE_SLOT]);
    device.address(true).unwrap();
    device.configure(&[], &[bulk(0x81), bulk(0x02)]).unwrap();
    let ended = submit(&device, 3);
    device.reset().unwrap();
    assert_eq!(*ended.lock(), SHUT_DOWN);
    assert!(device.pipe(1).is_ok() && device.pipe(3).is_err());
    assert_eq!(device.address(true), Ok(0x11));
    device.configure(&[], &[bulk(0x81)]).unwrap();

    bound.fake.state.lock().fail = vec![Code::TRB_ERROR];
    assert_eq!(device.reset(), Err(EINVAL));
    assert!(device.pipe(3).is_ok());
}

#[test]
fn the_controller_is_told_of_hubs() {
    let (bound, hub) = device(Speed::High);
    hub.address(true).unwrap();
    hub.configure(&[], &[bulk(0x81)]).unwrap();
    hub.set_hub(&Hub {
        ports: 4,
        multi: true,
        think_time: 1,
    })
    .unwrap();
    let slot = |slot| {
        let context = bound.fake.state.lock().context(slot);
        let bytes = kernel::dma::fake::device_read(context, 12).unwrap();
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        [word(0), word(4), word(8)]
    };
    let is_hub = 3 << 27 | 1 << 26 | 1 << 25 | 3 << 20;
    assert_eq!(slot(1), [is_hub, 4 << 24 | 2 << 16, 1 << 16]);
    // It stays one when its endpoints change.
    hub.configure(&[], &[bulk(0x02)]).unwrap();
    assert_eq!(slot(1)[0], is_hub + (1 << 27));

    let mut behind = place(Speed::Low);
    behind.route = 3;
    behind.translator = Some(Translator {
        slot: hub.slot(),
        port: 3,
        multi: true,
    });
    let mouse = Device::new(bound.ctrl().clone(), behind).unwrap();
    assert_eq!(mouse.address(true), Ok(0x12));
    assert_eq!(
        slot(2),
        [1 << 27 | 1 << 25 | 2 << 20 | 3, 2 << 16, 3 << 8 | 1]
    );
}

#[test]
fn a_device_that_is_released_leaves_nothing() {
    let (bound, device) = device(Speed::High);
    device.address(true).unwrap();
    device.configure(&[], &[bulk(0x81)]).unwrap();
    let ended = submit(&device, 3);
    device.release();
    assert_eq!(*ended.lock(), SHUT_DOWN);
    assert!(device.pipe(1).is_err());
    let state = bound.fake.state.lock();
    assert!(state.slots.is_empty());
    assert_eq!(state.context(1), 0);
    drop(state);
    assert!(!bound.ctrl().is_dead());
}

#[test]
fn a_slot_that_is_not_given_back_stops_the_controller() {
    let (bound, device) = device(Speed::High);
    device.address(true).unwrap();
    device.configure(&[], &[bulk(0x81)]).unwrap();
    let ended = submit(&device, 3);
    bound.fake.state.lock().fail = vec![Code::TRB_ERROR];
    device.release();
    // It could have written to the transfer's memory.
    assert!(bound.ctrl().is_dead());
    assert_eq!(bound.fake.state.lock().command & 1, 0);
    assert_eq!(*ended.lock(), SHUT_DOWN);
    let next = Device::new(bound.ctrl().clone(), place(Speed::High));
    assert_eq!(next.err(), Some(ESHUTDOWN));
}

#[test]
fn a_place_that_cannot_be_takes_no_slot() {
    let bound = controller(Quirks::default());
    for speed in [Speed::Unknown, Speed::High] {
        let mut nowhere = place(speed);
        nowhere.root_port = u8::from(speed == Speed::Unknown);
        let device = Device::new(bound.ctrl().clone(), nowhere);
        assert_eq!(device.err(), Some(EINVAL));
    }
    assert_eq!(commands(&bound), []);
}
