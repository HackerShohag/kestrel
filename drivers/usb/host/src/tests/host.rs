// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of the whole way from what the USB core asks for to the
//! controller and back.

use std::sync::Arc;

use kernel::error::code::{EINVAL, ENODEV, ENOENT, EPIPE, ESHUTDOWN, ETIMEDOUT};
use kernel::sync::SpinLock;
use kernel::usb::ch9::{CtrlRequest, EndpointDescriptor, Speed};
use kernel::usb::config::HostEndpoint;
use kernel::usb::hcd::{Buffer, Event, Hcd, Hub, Outcome, Place, Registration, change};

use super::fake::{Bound, PORTS, Quirks, SLOTS, controller};
use crate::host::Host;
use crate::transfer::REPAIRS;
use crate::trb::{Code, kind};

struct Setup {
    // Dropped after the rest, as the driver would.
    host: Arc<Host>,
    hcd: Arc<Hcd>,
    events: Arc<SpinLock<Vec<Event>>>,
    bound: Bound,
}

impl Drop for Setup {
    fn drop(&mut self) {
        self.host.stop();
    }
}

type Ended = Arc<SpinLock<Vec<Outcome>>>;

fn setup() -> Setup {
    let bound = controller(Quirks::default());
    let events = Arc::new(SpinLock::__new(Vec::new()));
    let heard = events.clone();
    let host = Host::register_as(bound.ctrl().clone(), |dma, ops| {
        Registration::with(dma, ops, |_| {
            Box::new(move |event| heard.lock().push(event))
        })
    });
    let host = host.unwrap();
    let hcd = host.core().unwrap().hcd().unwrap();
    Setup {
        host,
        hcd,
        events,
        bound,
    }
}

fn place(speed: Speed) -> Place {
    Place {
        speed,
        root_port: 2,
        route: 0,
        translator: None,
    }
}

fn endpoint(address: u8, kind: u8, packet: u16) -> HostEndpoint {
    HostEndpoint {
        desc: EndpointDescriptor {
            bEndpointAddress: address,
            bmAttributes: kind,
            wMaxPacketSize: packet,
            bInterval: 4,
        },
        companion: None,
    }
}

fn read(length: u16) -> Option<CtrlRequest> {
    Some(CtrlRequest {
        bRequestType: 0x80,
        bRequest: 6,
        wValue: 0x0100,
        wIndex: 0,
        wLength: length,
    })
}

impl Setup {
    /// A device with an address, in the slot this gives.
    fn device(&self) -> u8 {
        let slot = self.hcd.ask(|ops| ops.enable(place(Speed::High)));
        let slot = slot.unwrap().unwrap();
        self.hcd
            .ask(move |ops| ops.address(slot, true))
            .unwrap()
            .unwrap();
        slot
    }

    fn submit(
        &self,
        slot: u8,
        endpoint: u8,
        request: Option<CtrlRequest>,
        data: Option<(&Buffer, u32)>,
    ) -> (kernel::error::Result<u64>, Ended) {
        let ended = Arc::new(SpinLock::__new(Vec::new()));
        let told = ended.clone();
        let done = Box::new(move |outcome| told.lock().push(outcome));
        (self.hcd.submit(slot, endpoint, request, data, done), ended)
    }
}

fn over(status: kernel::error::Result, actual: u32) -> Outcome {
    Outcome { status, actual }
}

#[test]
fn a_descriptor_is_read_from_a_device() {
    let setup = setup();
    let fake = &setup.bound.fake;
    let slot = setup.device();
    let buffer = setup.hcd.buffer(64).unwrap();
    let (id, ended) = setup.submit(slot, 0, read(18), Some((&buffer, 18)));
    id.unwrap();
    let kinds: Vec<_> = (0..3).map(|_| fake.trb(slot, 1).unwrap()).collect();
    assert_eq!(kinds[1].1.parameter, buffer.dma_address());
    fake.transferred(slot, 1, kinds[1].0, Code::SHORT_PACKET, 10);
    assert!(ended.lock().is_empty());
    fake.transferred(slot, 1, kinds[2].0, Code::SUCCESS, 0);
    assert_eq!(*ended.lock(), [over(Ok(()), 8)]);

    // The device refuses, and goes on with the next one.
    let (_, ended) = setup.submit(slot, 0, read(0), None);
    let (address, _) = fake.trb(slot, 1).unwrap();
    fake.transferred(slot, 1, address, Code::STALL, 0);
    REPAIRS.run_held();
    assert_eq!(*ended.lock(), [over(Err(EPIPE), 0)]);
    setup.submit(slot, 0, read(0), None).0.unwrap();
    assert!(fake.trb(slot, 1).is_some());
}

#[test]
fn endpoints_are_known_by_their_addresses() {
    let setup = setup();
    let fake = &setup.bound.fake;
    let slot = setup.device();
    let configure = |drop: &'static [u8], add: &'static [HostEndpoint]| {
        let asked = setup.hcd.ask(move |ops| ops.configure(slot, drop, add));
        asked.unwrap()
    };
    let both = [endpoint(0x82, 2, 512), endpoint(0x02, 2, 512)];
    configure(&[], Box::leak(Box::new(both))).unwrap();
    let buffer = setup.hcd.buffer(4096).unwrap();
    // To the host is 5, from it 4.
    for (address, identifier) in [(0x82, 5), (0x02, 4)] {
        let (id, ended) = setup.submit(slot, address, None, Some((&buffer, 4096)));
        id.unwrap();
        let (at, trb) = fake.trb(slot, identifier).unwrap();
        assert_eq!((trb.kind(), trb.status & 0x1_ffff), (kind::NORMAL, 4096));
        // It may say so if less comes, not if less goes.
        assert_eq!(trb.has(crate::trb::flag::SHORT_PACKET), address == 0x82);
        fake.transferred(slot, identifier, at, Code::SUCCESS, 96);
        assert_eq!(*ended.lock(), [over(Ok(()), 4000)]);
    }
    configure(&[0x82], &[]).unwrap();
    let data = Some((&buffer, 512));
    assert_eq!(setup.submit(slot, 0x82, None, data).0, Err(ENOENT));
    // What cannot be.
    assert_eq!(configure(&[0x92], &[]), Err(EINVAL));
    assert_eq!(configure(&[0x00], &[]), Err(EINVAL));
    assert_eq!(setup.submit(slot, 0x12, None, data).0, Err(EINVAL));
    assert_eq!(setup.submit(slot, 0x00, None, data).0, Err(EINVAL));
    assert_eq!(setup.submit(slot, 0x02, read(512), data).0, Err(EINVAL));
    for nobody in [0, slot + 1, SLOTS + 1, 255] {
        assert_eq!(setup.submit(nobody, 0, read(0), None).0, Err(ENODEV));
        assert_eq!(
            setup.hcd.ask(move |ops| ops.set_packet(nobody, 64)),
            Ok(Err(ENODEV))
        );
    }
}

#[test]
fn a_transfer_is_cancelled_by_its_number() {
    let setup = setup();
    let slot = setup.device();
    let (first, one) = setup.submit(slot, 0, read(0), None);
    let (second, two) = setup.submit(slot, 0, read(0), None);
    setup.hcd.cancel(slot, 0, second.unwrap());
    assert_eq!(*two.lock(), [over(Err(ETIMEDOUT), 0)]);
    assert!(one.lock().is_empty());
    setup.hcd.cancel(slot, 0, first.unwrap());
    assert_eq!(*one.lock(), [over(Err(ETIMEDOUT), 0)]);
}

#[test]
fn a_device_that_goes_takes_its_transfers_along() {
    let setup = setup();
    let (slot, other) = (setup.device(), setup.device());
    let (_, ended) = setup.submit(slot, 0, read(0), None);
    let (_, stays) = setup.submit(other, 0, read(0), None);
    setup.hcd.ask(move |ops| ops.release(slot)).unwrap();
    // A second time does nothing.
    setup.hcd.ask(move |ops| ops.release(slot)).unwrap();
    assert_eq!(*ended.lock(), [over(Err(ESHUTDOWN), 0)]);
    assert!(stays.lock().is_empty());
    assert_eq!(setup.submit(slot, 0, read(0), None).0, Err(ENODEV));
    // The slot is free for the next.
    assert_eq!(setup.device(), slot);
}

#[test]
fn the_core_has_the_ports() {
    let setup = setup();
    assert_eq!(setup.hcd.ask(|ops| ops.ports()), Ok(PORTS));
    setup.bound.fake.plug(3, 3);
    assert_eq!(*setup.events.lock(), [Event::Started, Event::Port(3)]);
    let status = || setup.hcd.ask(|ops| ops.port_status(3)).unwrap().unwrap();
    assert_eq!(status().changes, change::CONNECTION);
    setup
        .hcd
        .ask(|ops| ops.acknowledge(3, change::CONNECTION))
        .unwrap()
        .unwrap();
    setup
        .hcd
        .ask(|ops| ops.reset_port(3, false))
        .unwrap()
        .unwrap();
    assert_eq!(
        (status().device, status().changes),
        (Some(Speed::High), change::RESET)
    );
    setup.hcd.ask(|ops| ops.disable_port(3)).unwrap().unwrap();
    assert!(!status().enabled);
    let mut nowhere = place(Speed::High);
    nowhere.root_port = PORTS + 1;
    assert_eq!(
        setup.hcd.ask(move |ops| ops.enable(nowhere)),
        Ok(Err(EINVAL))
    );
}

#[test]
fn a_controller_that_stops_leaves_nothing_behind() {
    let setup = setup();
    let slot = setup.device();
    let hub = Hub {
        ports: 4,
        multi: false,
        think_time: 0,
    };
    setup
        .hcd
        .ask(move |ops| ops.set_hub(slot, hub))
        .unwrap()
        .unwrap();
    let buffer = setup.hcd.buffer(8).unwrap();
    let (_, ended) = setup.submit(slot, 0, read(8), Some((&buffer, 8)));
    assert_eq!(Arc::strong_count(&buffer), 2);
    setup.host.stop();
    assert_eq!(*ended.lock(), [over(Err(ESHUTDOWN), 0)]);
    assert_eq!(Arc::strong_count(&buffer), 1);
    assert!(setup.hcd.is_gone());
    assert_eq!(setup.events.lock().last(), Some(&Event::Gone));
    assert!(!setup.bound.fake.is_running());
    // Nothing holds the driver's side but this.
    assert_eq!(Arc::strong_count(&setup.host), 1);
}
