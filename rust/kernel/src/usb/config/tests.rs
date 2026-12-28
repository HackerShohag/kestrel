// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of reading descriptors, good ones and others.

use super::*;

/// A configuration with `parts` in it, and the right total length.
fn config(parts: &[&[u8]]) -> Vec<u8> {
    let mut bytes = vec![9, 2, 0, 0, 1, 1, 0, 0xa0, 50];
    bytes.extend(parts.concat());
    let total = (bytes.len() as u16).to_le_bytes();
    bytes[2..4].copy_from_slice(&total);
    bytes
}

fn interface(number: u8, setting: u8, class: u8) -> [u8; 9] {
    [9, 4, number, setting, 1, class, 1, 1, 0]
}

fn endpoint(address: u8, kind: u8, packet: u16, interval: u8) -> [u8; 7] {
    let [low, high] = packet.to_le_bytes();
    [7, 5, address, kind, low, high, interval]
}

/// The endpoint that is made of one in a device with `speed`: its type,
/// packet size and interval.
fn repaired(speed: Speed, kind: u8, packet: u16, interval: u8) -> (u8, u16, u8) {
    let parts: [&[u8]; 2] = [&interface(0, 0, 3), &endpoint(0x81, kind, packet, interval)];
    let read = configuration(&config(&parts), speed).unwrap();
    let desc = read.interfaces[0][0].endpoints[0].desc;
    (desc.bmAttributes, desc.wMaxPacketSize, desc.bInterval)
}

#[test]
fn a_device_descriptor_is_read_as_it_was_written() {
    let descriptor = DeviceDescriptor {
        bcdUSB: 0x0210,
        bDeviceClass: 9,
        bDeviceSubClass: 1,
        bDeviceProtocol: 2,
        bMaxPacketSize0: 64,
        idVendor: 0x1234,
        idProduct: 0x5678,
        bcdDevice: 0x0102,
        iManufacturer: 3,
        iProduct: 4,
        iSerialNumber: 5,
        bNumConfigurations: 1,
    };
    let bytes = descriptor.to_bytes();
    assert_eq!(device(&bytes), Ok(descriptor));
    assert_eq!(device(&bytes[..17]), Err(EINVAL));
    for (at, value) in [(0, 17), (1, 2)] {
        let mut wrong = bytes;
        wrong[at] = value;
        assert_eq!(device(&wrong), Err(EINVAL));
    }
}

#[test]
fn a_keyboard_is_understood() {
    // The one QEMU has.
    let hid = [9, 0x21, 0x11, 1, 0, 1, 0x22, 0x3f, 0];
    let bytes = config(&[
        &interface(0, 0, 3),
        &hid,
        &endpoint(0x81, 3, 8, 7),
        // This one is about the endpoint.
        &[3, 0x25, 1],
    ]);
    let read = configuration(&bytes, Speed::High).unwrap();
    assert_eq!((read.value, read.attributes, read.max_power), (1, 0xa0, 50));
    let [setting] = read.interface(0).unwrap() else {
        panic!("one setting")
    };
    assert_eq!(setting.desc.bInterfaceClass, 3);
    assert_eq!(setting.extra, hid);
    let desc = setting.endpoints[0].desc;
    assert_eq!((desc.num(), desc.dir_in(), desc.maxp()), (1, true, 8));
    assert_eq!(setting.endpoints[0].companion, None);
    assert!(read.interface(1).is_none());
}

#[test]
fn settings_are_kept_together() {
    let parts: [&[u8]; 8] = [
        &interface(1, 0, 8),
        &endpoint(0x81, 2, 512, 0),
        &interface(0, 0, 3),
        &endpoint(0x82, 3, 8, 7),
        &interface(1, 1, 8),
        // Another setting of the same interface may have the same endpoint.
        &endpoint(0x81, 2, 512, 0),
        // The second time does not count, nor what belongs to it.
        &interface(1, 1, 9),
        &endpoint(0x04, 2, 512, 0),
    ];
    let read = configuration(&config(&parts), Speed::High).unwrap();
    assert_eq!(read.interfaces.len(), 2);
    let settings = read.interface(1).unwrap();
    let seen: Vec<_> = settings
        .iter()
        .map(|it| {
            (
                it.desc.bAlternateSetting,
                it.desc.bInterfaceClass,
                it.desc.bNumEndpoints,
            )
        })
        .collect();
    assert_eq!(seen, [(0, 8, 1), (1, 8, 1)]);
}

#[test]
fn an_endpoint_belongs_to_one_interface() {
    let parts: [&[u8]; 11] = [
        &interface(0, 0, 8),
        &endpoint(0x03, 2, 512, 0),
        &endpoint(0x81, 2, 512, 0),
        &endpoint(0x81, 3, 8, 1),
        &endpoint(0x01, 2, 512, 0),
        // The control endpoint is the device's, whichever way.
        &endpoint(0x80, 2, 512, 0),
        &interface(1, 0, 8),
        &endpoint(0x01, 2, 512, 0),
        // A control endpoint takes both directions.
        &endpoint(0x83, 0, 64, 0),
        &endpoint(0x01 | 0x70, 2, 512, 0),
        &endpoint(0x02 | 0x70, 2, 512, 0),
    ];
    let read = configuration(&config(&parts), Speed::High).unwrap();
    let addresses = |number| -> Vec<u8> {
        let endpoints = &read.interface(number).unwrap()[0].endpoints;
        endpoints
            .iter()
            .map(|it| it.desc.bEndpointAddress)
            .collect()
    };
    assert_eq!(addresses(0), [0x03, 0x81, 0x01]);
    assert_eq!(addresses(1), [0x02], "without the reserved bits");
}

#[test]
fn values_that_cannot_be_are_replaced() {
    const INT: u8 = USB_ENDPOINT_XFER_INT;
    const BULK: u8 = USB_ENDPOINT_XFER_BULK;
    // Intervals: 32 ms given as such, none, and good ones.
    assert_eq!(repaired(Speed::High, INT, 8, 32).2, 9);
    assert_eq!(repaired(Speed::High, INT, 8, 255).2, 11);
    assert_eq!(repaired(Speed::High, INT, 8, 0).2, 7);
    assert_eq!(repaired(Speed::Super, INT, 8, 16).2, 16);
    assert_eq!(repaired(Speed::Full, INT, 8, 0).2, 10);
    assert_eq!(repaired(Speed::Full, INT, 8, 255).2, 255);
    assert_eq!(repaired(Speed::High, 1, 8, 17).2, 7);
    assert_eq!(repaired(Speed::Full, 1, 8, 0).2, 4);
    assert_eq!(repaired(Speed::High, BULK, 512, 0).2, 0);
    // Packets.
    for (speed, kind, most) in [
        (Speed::Low, INT, 8),
        (Speed::Low, 1, 0),
        (Speed::Full, INT, 64),
        (Speed::Full, BULK, 64),
        (Speed::Full, 1, 1023),
        (Speed::High, 0, 64),
        (Speed::High, BULK, 512),
        (Speed::High, INT, 1024),
        (Speed::Super, 0, 512),
        (Speed::Super, BULK, 1024),
    ] {
        assert_eq!(repaired(speed, kind, 0x7ff, 1).1, most, "{speed:?} {kind}");
        assert_eq!(repaired(speed, kind, 0, 1).1, 0);
    }
    // More of them in a microframe, where that is allowed.
    assert_eq!(
        repaired(Speed::High, INT, 2 << 11 | 1024, 1).1,
        2 << 11 | 1024
    );
    assert_eq!(repaired(Speed::High, INT, 3 << 11 | 1024, 1).1, 1024);
    assert_eq!(repaired(Speed::High, BULK, 1 << 11 | 512, 1).1, 512);
    assert_eq!(repaired(Speed::Full, INT, 1 << 11 | 64, 1).1, 64);
    // A low-speed device cannot have bulk endpoints.
    assert_eq!(repaired(Speed::Low, BULK, 64, 0), (INT, 8, 1));
}

#[test]
fn superspeed_endpoints_have_a_companion() {
    let companion = |kind, packet, said: &[u8]| {
        let parts: [&[u8]; 3] = [&interface(0, 0, 8), &endpoint(0x81, kind, packet, 1), said];
        let read = configuration(&config(&parts), Speed::Super).unwrap();
        let found = read.interfaces[0][0].endpoints[0].companion.unwrap();
        (found.max_burst, found.bytes_per_interval)
    };
    assert_eq!(companion(2, 1024, &[6, 0x30, 15, 0, 0, 0]), (15, 0));
    assert_eq!(companion(2, 1024, &[6, 0x30, 99, 0, 0, 0]), (15, 0));
    assert_eq!(companion(0, 512, &[6, 0x30, 3, 0, 0, 0]), (0, 0));
    assert_eq!(companion(3, 1024, &[6, 0x30, 1, 0, 0, 6]), (1, 0x600));
    // More than fits, and less than a packet.
    assert_eq!(companion(3, 1024, &[6, 0x30, 1, 0, 0xff, 0xff]), (1, 2048));
    assert_eq!(companion(3, 1024, &[6, 0x30, 0, 0, 8, 0]), (0, 1024));
    // To the device, less than a packet is what it says.
    let out: [&[u8]; 3] = [
        &interface(0, 0, 8),
        &endpoint(0x01, 3, 1024, 1),
        &[6, 0x30, 0, 0, 8, 0],
    ];
    let read = configuration(&config(&out), Speed::Super).unwrap();
    let found = read.interfaces[0][0].endpoints[0].companion.unwrap();
    assert_eq!(found.bytes_per_interval, 8);
    // None, a short one, and one that is not the endpoint's.
    assert_eq!(companion(3, 64, &[]), (0, 64));
    assert_eq!(companion(3, 64, &[5, 0x30, 1, 0, 0]), (0, 64));
    assert_eq!(companion(2, 1024, &[2, 0x41, 6, 0x30, 1, 0, 0, 0]), (0, 0));

    // On another bus it means nothing.
    let bulk = endpoint(0x81, 2, 512, 0);
    let bytes = config(&[&interface(0, 0, 8), &bulk, &[6, 0x30, 15, 0, 0, 0]]);
    let read = configuration(&bytes, Speed::High).unwrap();
    assert_eq!(read.interfaces[0][0].endpoints[0].companion, None);
}

#[test]
fn lengths_are_not_believed() {
    let good = config(&[&interface(0, 0, 8), &endpoint(0x81, 2, 512, 0)]);
    assert_eq!(total_length(&good), Ok(25));
    assert_eq!(total_length(&good[..8]), Err(EINVAL));
    for (at, value) in [(0, 8), (1, 4), (2, 8)] {
        let mut wrong = good.clone();
        wrong[at] = value;
        assert_eq!(total_length(&wrong), Err(EINVAL));
        assert_eq!(configuration(&wrong, Speed::High), Err(EINVAL));
    }
    // The head says that it is longer than all there is.
    let mut wrong = good.clone();
    (wrong[0], wrong[2]) = (200, 200);
    assert_eq!(configuration(&wrong, Speed::High), Err(EINVAL));

    let endpoints = |bytes: &[u8]| {
        let read = configuration(bytes, Speed::High).unwrap();
        read.interfaces
            .iter()
            .flatten()
            .map(|it| it.endpoints.len())
            .sum::<usize>()
    };
    assert_eq!(endpoints(&good), 1);
    // The device sent less than it said, or says less than it sent.
    assert_eq!(endpoints(&good[..24]), 0);
    let mut less = good.clone();
    less[2] = 18;
    assert_eq!(endpoints(&less), 0);
    // Descriptors that do not end, or end after what is there.
    for length in [0, 1, 8, 255] {
        let mut wrong = good.clone();
        wrong[18] = length;
        assert_eq!(endpoints(&wrong), 0, "length {length}");
    }
    // Too short for what they are.
    let short = config(&[&[8, 4, 0, 0, 1, 8, 1, 1], &endpoint(0x81, 2, 512, 0)]);
    assert!(
        configuration(&short, Speed::High)
            .unwrap()
            .interfaces
            .is_empty()
    );
    let short = config(&[&interface(0, 0, 8), &[6, 5, 0x81, 2, 0, 2]]);
    assert_eq!(endpoints(&short), 0);
}

#[test]
fn there_is_a_limit_to_everything() {
    let mut parts = Vec::new();
    for number in 0..=255 {
        parts.push(interface(number, 0, 8));
    }
    for setting in 1..=255 {
        parts.push(interface(3, setting, 8));
    }
    let parts: Vec<&[u8]> = parts.iter().map(|part| part.as_slice()).collect();
    let read = configuration(&config(&parts), Speed::High).unwrap();
    assert_eq!(read.interfaces.len(), MAX_INTERFACES);
    assert_eq!(read.interface(3).unwrap().len(), MAX_ALTERNATES);
}

#[test]
fn no_bytes_do_harm() {
    let hid = [9, 0x21, 0x11, 1, 0, 1, 0x22, 0x3f, 0];
    let good = config(&[
        &interface(0, 0, 3),
        &hid,
        &endpoint(0x81, 3, 8, 7),
        &[6, 0x30, 1, 0, 8, 0],
        &interface(0, 1, 3),
        &endpoint(0x02, 2, 512, 0),
    ]);
    let mut state = 1u32;
    let mut random = || {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (state >> 16) as usize
    };
    for _ in 0..20_000 {
        let mut bytes = good.clone();
        for _ in 0..1 + random() % 4 {
            let at = random() % bytes.len();
            bytes[at] = random() as u8;
        }
        bytes.truncate(random() % (bytes.len() + 1));
        for speed in [Speed::Low, Speed::Full, Speed::High, Speed::Super] {
            let _ = device(&bytes);
            let Ok(read) = configuration(&bytes, speed) else {
                continue;
            };
            for setting in read.interfaces.iter().flatten() {
                assert_eq!(
                    usize::from(setting.desc.bNumEndpoints),
                    setting.endpoints.len()
                );
                for endpoint in &setting.endpoints {
                    assert!(endpoint.desc.num() != 0 && endpoint.desc.maxp() <= 1024);
                }
            }
        }
    }
}
