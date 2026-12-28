// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of what needs no device.

use super::*;
use crate::usb::ch9::InterfaceDescriptor;

#[test]
fn a_string_is_as_long_as_it_says() {
    let of = |bytes: &[u8]| text(bytes);
    assert_eq!(of(&[6, 3, b'O', 0, b'K', 0]).as_deref(), Some("OK"));
    // More came than belongs to it, or less, or half a letter.
    assert_eq!(of(&[4, 3, b'O', 0, b'K', 0]).as_deref(), Some("O"));
    assert_eq!(of(&[40, 3, b'O', 0, b'K']).as_deref(), Some("O"));
    // No letters: a lone half of a pair, and the end of a line.
    assert_eq!(of(&[6, 3, 0x00, 0xd8, b'\n', 0]).as_deref(), Some("??"));
    for nothing in [&[][..], &[2], &[2, 3], &[0, 3, 65, 0], &[4, 2, 65, 0]] {
        assert_eq!(of(nothing), None);
    }
}

#[test]
fn a_configuration_is_chosen_by_use_and_power() {
    let config = |value, class, max_power| HostConfig {
        value,
        attributes: 0,
        max_power,
        interfaces: vec![vec![HostInterface {
            desc: InterfaceDescriptor {
                bInterfaceNumber: 0,
                bAlternateSetting: 0,
                bNumEndpoints: 0,
                bInterfaceClass: class,
                bInterfaceSubClass: 0,
                bInterfaceProtocol: 0,
                iInterface: 0,
            },
            endpoints: Vec::new(),
            extra: Vec::new(),
        }]],
    };
    let all = [
        config(1, USB_CLASS_VENDOR_SPEC, 50),
        config(2, 3, 100),
        config(3, 3, 50),
    ];
    let chosen = |speed, current| choose(&all, speed, current).map(|config| config.value);
    assert_eq!(chosen(Speed::High, 500), Some(2));
    assert_eq!(chosen(Speed::High, 199), Some(3));
    assert_eq!(chosen(Speed::High, 99), None);
    // The units of a SuperSpeed device are larger.
    assert_eq!(chosen(Speed::Super, 400), Some(3));
    assert_eq!(chosen(Speed::Super, 399), None);
    let only = choose(&all[..1], Speed::High, 100);
    assert_eq!(only.map(|config| config.value), Some(1));
}
