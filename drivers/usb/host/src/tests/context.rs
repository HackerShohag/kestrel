// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of contexts: the words are those of the xHCI specification's
//! section 6.2.

use kernel::dma::fake::{device, device_read, device_write};
use kernel::usb::ch9::{EndpointDescriptor, Speed};

use crate::context::{
    CONTROL_ENDPOINT, Companion, DeviceContext, Endpoint, Hub, InputContext, Place, Slot, State,
    Translator, identifier,
};

const RING: u64 = 0x1_2345_6780 | 1;

fn descriptor(address: u8, kind: u8, packet: u16, interval: u8) -> EndpointDescriptor {
    EndpointDescriptor {
        bEndpointAddress: address,
        bmAttributes: kind,
        wMaxPacketSize: packet,
        bInterval: interval,
    }
}

fn place(speed: Speed) -> Place {
    Place {
        speed,
        root_port: 5,
        route: 0,
        translator: None,
    }
}

/// The interval, type, burst, packet size and payload of an endpoint.
fn parts(endpoint: &Endpoint) -> (u32, u32, u32, u32, u32) {
    let [info, info2, low, high, transfer] = endpoint.0;
    assert_eq!(u64::from(low) | u64::from(high) << 32, RING);
    assert_eq!(info2 >> 1 & 3, 3, "three tries");
    assert_eq!(transfer >> 16, transfer & 0xffff);
    (
        info >> 16,
        info2 >> 3 & 7,
        info2 >> 8 & 0xff,
        info2 >> 16,
        transfer >> 16,
    )
}

#[test]
fn a_slot_says_where_the_device_is() {
    let slot = Slot::new(&place(Speed::High)).unwrap();
    assert_eq!(slot.0, [1 << 27 | 3 << 20, 5 << 16, 0, 0]);

    // A mouse at port 2 of a hub, itself at port 3 of another.
    let mut behind = place(Speed::Low);
    behind.route = 0x23;
    behind.translator = Some(Translator {
        slot: 7,
        port: 2,
        multi: true,
    });
    let slot = Slot::new(&behind).unwrap();
    assert_eq!(
        slot.0,
        [1 << 27 | 1 << 25 | 2 << 20 | 0x23, 5 << 16, 0x207, 0]
    );

    for wrong in [
        place(Speed::Unknown),
        Place {
            root_port: 0,
            ..place(Speed::High)
        },
        Place {
            route: 0x10_0000,
            ..place(Speed::High)
        },
    ] {
        assert!(Slot::new(&wrong).is_err());
    }
}

#[test]
fn a_slot_says_what_a_hub_is() {
    let hub = Hub {
        ports: 8,
        multi: true,
        think_time: 2,
    };
    let mut slot = Slot::new(&place(Speed::High)).unwrap();
    slot.set_last(3);
    slot.set_hub(&hub, Speed::High);
    assert_eq!(
        slot.0,
        [
            3 << 27 | 1 << 26 | 1 << 25 | 3 << 20,
            8 << 24 | 5 << 16,
            2 << 16,
            0
        ]
    );
    // Only a high-speed hub translates.
    let mut slot = Slot::new(&place(Speed::Full)).unwrap();
    slot.set_hub(&hub, Speed::Full);
    assert_eq!(
        slot.0,
        [1 << 27 | 1 << 26 | 1 << 20, 8 << 24 | 5 << 16, 0, 0]
    );
}

#[test]
fn a_control_endpoint_has_the_packets_of_its_speed() {
    for (speed, packet) in [
        (Speed::Low, 8),
        (Speed::Full, 64),
        (Speed::High, 64),
        (Speed::Super, 512),
    ] {
        let mut endpoint = Endpoint::control(speed, RING).unwrap();
        assert_eq!(
            endpoint.0,
            [0, packet << 16 | 4 << 3 | 3 << 1, 0x2345_6781, 1, 8]
        );
        // As a full-speed device may say later.
        endpoint.set_packet(16);
        assert_eq!(endpoint.0[1], 16 << 16 | 4 << 3 | 3 << 1);
    }
    assert!(Endpoint::control(Speed::Unknown, RING).is_err());
}

#[test]
fn an_endpoint_is_as_its_descriptor_says() {
    let companion = Companion {
        max_burst: 15,
        bytes_per_interval: 3072,
    };
    let make = |descriptor: &EndpointDescriptor, speed| {
        parts(&Endpoint::new(descriptor, Some(&companion), speed, RING).unwrap())
    };
    // Bulk: both directions; high speed has one packet size, full speed
    // four; only SuperSpeed has bursts.
    let bulk = |packet| descriptor(0x81, 2, packet, 0);
    assert_eq!(make(&bulk(512), Speed::High), (0, 6, 0, 512, 0));
    assert_eq!(make(&bulk(64), Speed::High), (0, 6, 0, 512, 0));
    assert_eq!(make(&bulk(48), Speed::Full), (0, 6, 0, 32, 0));
    assert_eq!(make(&bulk(1023), Speed::Full), (0, 6, 0, 64, 0));
    assert_eq!(make(&bulk(1024), Speed::Super), (0, 6, 15, 1024, 0));
    assert_eq!(make(&descriptor(2, 2, 512, 0), Speed::High).1, 2);

    // Interrupt: the interval is an exponent for the fast ones, and
    // milliseconds, rounded down, for the slow ones.
    let interrupt = |packet, interval| descriptor(0x81, 3, packet, interval);
    assert_eq!(make(&interrupt(8, 4), Speed::High), (3, 7, 0, 8, 8));
    assert_eq!(make(&interrupt(8, 10), Speed::Low), (6, 7, 0, 8, 8));
    assert_eq!(make(&interrupt(8, 1), Speed::Full), (3, 7, 0, 8, 8));
    assert_eq!(make(&interrupt(8, 255), Speed::Full), (10, 7, 0, 8, 8));
    assert_eq!(make(&interrupt(8, 200), Speed::High).0, 15);
    assert_eq!(
        make(&interrupt(1024, 4), Speed::Super),
        (3, 7, 15, 1024, 3072)
    );
    // At least every millisecond, whatever a slow device says.
    assert_eq!(make(&interrupt(8, 0), Speed::Low).0, 3);
    // Three packets in a microframe.
    let triple = interrupt(2 << 11 | 1024, 1);
    assert_eq!(make(&triple, Speed::High), (0, 7, 2, 1024, 3072));
    assert_eq!(make(&descriptor(1, 3, 8, 4), Speed::High).1, 3);
}

#[test]
fn endpoints_that_cannot_be_are_refused() {
    let new = |descriptor: &EndpointDescriptor, speed| {
        Endpoint::new(descriptor, None, speed, RING).is_err()
    };
    assert!(
        new(&descriptor(0x81, 1, 192, 1), Speed::Full),
        "isochronous"
    );
    assert!(new(&descriptor(0x01, 0, 64, 0), Speed::Full), "control");
    assert!(new(&descriptor(0x81, 2, 0, 0), Speed::Full), "no packets");
    assert!(new(&descriptor(0x81, 2, 512, 0), Speed::Unknown));
}

#[test]
fn endpoints_are_numbered_by_direction() {
    assert_eq!(identifier(&descriptor(0, 0, 64, 0)), CONTROL_ENDPOINT);
    assert_eq!(identifier(&descriptor(0x01, 2, 512, 0)), 2);
    assert_eq!(identifier(&descriptor(0x81, 2, 512, 0)), 3);
    assert_eq!(identifier(&descriptor(0x8f, 3, 8, 0)), 31);
}

#[test]
fn contexts_are_where_the_controller_looks_for_them() {
    for (large, size) in [(false, 32), (true, 64)] {
        let dma = device();
        let input = InputContext::new(&dma, large).unwrap();
        let read = |context: u64, word: u64| {
            let at = input.dma_address() + context * size + word * 4;
            u32::from_le_bytes(device_read(at, 4).unwrap().try_into().unwrap())
        };
        // The slot and the control endpoint are never dropped.
        input.set_flags(0xf, 0x9).unwrap();
        input.set_slot(&Slot([1, 2, 3, 4])).unwrap();
        input.set_endpoint(1, &Endpoint([5, 6, 7, 8, 9])).unwrap();
        input
            .set_endpoint(31, &Endpoint([10, 0, 0, 0, 11]))
            .unwrap();
        assert_eq!((read(0, 0), read(0, 1)), (0xc, 0x9));
        assert_eq!((read(1, 0), read(1, 3)), (1, 4));
        assert_eq!((read(2, 0), read(2, 4)), (5, 9));
        assert_eq!((read(32, 0), read(32, 4)), (10, 11));
        assert!(input.set_endpoint(0, &Endpoint::default()).is_err());
        assert!(input.set_endpoint(32, &Endpoint::default()).is_err());

        let output = DeviceContext::new(&dma, large).unwrap();
        let write = |context: u64, word: u64, value: u32| {
            let at = output.dma_address() + context * size + word * 4;
            assert!(device_write(at, &value.to_le_bytes()));
        };
        write(0, 3, 2 << 27 | 9);
        write(3, 0, 2);
        write(3, 2, 0x1001);
        write(3, 3, 1);
        assert_eq!(output.slot().unwrap().address(), 9);
        let endpoint = output.endpoint(3).unwrap();
        assert_eq!(endpoint.state(), State::Halted);
        assert_eq!(endpoint.dequeue(), 0x1_0000_1001);
        assert_eq!(output.endpoint(4).unwrap().state(), State::Disabled);
        assert!(output.endpoint(0).is_err() && output.endpoint(32).is_err());
    }
}
