// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of what a driver's table says. Drivers at work are with the tests
//! of the hubs, which have devices to plug in.

use super::*;
use crate::usb::ch9::InterfaceDescriptor;

#[test]
fn an_identity_says_what_has_to_be_the_same() {
    let device = |class| DeviceDescriptor {
        bcdUSB: 0x0200,
        bDeviceClass: class,
        bDeviceSubClass: 1,
        bDeviceProtocol: 2,
        bMaxPacketSize0: 64,
        idVendor: 0x1234,
        idProduct: 0x5678,
        bcdDevice: 0x0150,
        iManufacturer: 0,
        iProduct: 0,
        iSerialNumber: 0,
        bNumConfigurations: 1,
    };
    let interface = HostInterface {
        desc: InterfaceDescriptor {
            bInterfaceNumber: 4,
            bAlternateSetting: 0,
            bNumEndpoints: 0,
            bInterfaceClass: 3,
            bInterfaceSubClass: 5,
            bInterfaceProtocol: 6,
            iInterface: 0,
        },
        endpoints: Vec::new(),
        extra: Vec::new(),
    };
    let (vendor, product) = (0x1234, 0x5678);
    let these = [
        DeviceId::from_id(vendor, product),
        DeviceId::from_device_ver(vendor, product, 0x0150, 0x0150),
        DeviceId::from_device_info(0, 1, 2),
        DeviceId::from_interface_info(3, 5, 6),
        DeviceId::from_device_interface_class(vendor, product, 3),
        DeviceId::from_device_interface_protocol(vendor, product, 6),
        DeviceId::from_device_interface_number(vendor, product, 4),
        DeviceId::from_device_and_interface_info(vendor, product, 3, 5, 6),
    ];
    for id in these {
        assert!(id.matches(&device(0), &interface), "{id:?}");
    }
    let others = [
        DeviceId::from_id(vendor, 1),
        DeviceId::from_id(1, product),
        DeviceId::from_device_ver(vendor, product, 0x0151, 0x0200),
        DeviceId::from_device_ver(vendor, product, 0x0100, 0x014f),
        DeviceId::from_device_info(0, 1, 3),
        DeviceId::from_interface_info(4, 5, 6),
        DeviceId::from_interface_info(3, 6, 6),
        DeviceId::from_interface_info(3, 5, 5),
        DeviceId::from_device_interface_class(vendor, product, 4),
        DeviceId::from_device_interface_protocol(vendor, product, 5),
        DeviceId::from_device_interface_number(vendor, product, 0),
        DeviceId::from_device_and_interface_info(vendor, 1, 3, 5, 6),
    ];
    for id in others {
        assert!(!id.matches(&device(0), &interface), "{id:?}");
    }
    // What a vendor calls its own is not what the class means.
    let own = device(0xff);
    assert!(!these[3].matches(&own, &interface));
    assert!(these[7].matches(&own, &interface));
}
