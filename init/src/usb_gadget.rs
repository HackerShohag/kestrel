// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What the machine is to a computer it is plugged into, from the start:
//! one of the gadgets Linux has as modules, as the configuration says. It
//! is Kestrel's device on the machine the device tree names, with the
//! serial number the boot loader passes (Android's do, as
//! `androidboot.serialno`). And the files that programs make others with.

use alloc::string::String;

use kestrel_core::boot;
use kestrel_usb_gadget::{cdc2, configfs, serial};

/// What stays loaded for good.
enum Loaded {
    Serial { _gadget: serial::Gadget },
    Cdc { _gadget: cdc2::Gadget },
}

/// Load the gadget the configuration names, if any, and let programs make
/// some.
pub fn load() {
    static MADE_WITH_FILES: kestrel_core::sync::Once<configfs::GadgetSubsystem> =
        kestrel_core::sync::Once::new();
    if cfg!(CONFIG_USB_CONFIGFS) {
        match configfs::load() {
            Ok(subsystem) => {
                MADE_WITH_FILES.call_once(|| subsystem);
            }
            Err(error) => kestrel_core::warn!("no usb_gadget in configfs: {error:?}"),
        }
    }
    static GADGET: kestrel_core::sync::Once<Loaded> = kestrel_core::sync::Once::new();
    let manufacturer = Some(String::from(crate::NAME));
    let product = boot::device_tree()
        .and_then(|tree| tree.root())
        .and_then(|root| root.string("model"))
        .map(String::from);
    let serial_number = crate::option("androidboot.serialno=").map(String::from);
    let loaded = if cfg!(CONFIG_USB_G_SERIAL) {
        serial::load(serial::Options {
            manufacturer,
            product,
            serial_number,
            ..serial::Options::default()
        })
        .map(|gadget| Loaded::Serial { _gadget: gadget })
    } else if cfg!(CONFIG_USB_CDC_COMPOSITE) {
        let mut options = cdc2::Options {
            manufacturer,
            product,
            serial_number,
            ..cdc2::Options::default()
        };
        let ether = &mut options.ncm.ether;
        ether.dev_addr = address(
            "g_cdc.dev_addr=",
            options.serial_number.as_deref(),
            "device",
        );
        ether.host_addr = address("g_cdc.host_addr=", options.serial_number.as_deref(), "host");
        cdc2::load(options).map(|gadget| Loaded::Cdc { _gadget: gadget })
    } else {
        return;
    };
    match loaded {
        Ok(gadget) => {
            GADGET.call_once(|| gadget);
        }
        Err(error) => kestrel_core::warn!("the USB gadget was not loaded: {error:?}"),
    }
}

/// The hardware address that `option` gives, or one made from the machine's
/// serial number, so that a computer finds the same interface every time.
/// None (a new one each time) without either.
fn address(option: &str, serial_number: Option<&str>, end: &str) -> Option<[u8; 6]> {
    let given = crate::option(option).and_then(|text| {
        let mut parts = text.split(':').map(|part| u8::from_str_radix(part, 16));
        let mut address = [0; 6];
        for byte in &mut address {
            *byte = parts.next()?.ok()?;
        }
        parts.next().is_none().then_some(address)
    });
    given.or_else(|| {
        // FNV-1a.
        let hash = serial_number?
            .bytes()
            .chain(end.bytes())
            .fold(0xcbf2_9ce4_8422_2325, |hash: u64, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
            });
        let mut address = [0; 6];
        address.copy_from_slice(&hash.to_be_bytes()[..6]);
        // Of no maker, and for one device.
        address[0] = address[0] & !1 | 2;
        Some(address)
    })
}
