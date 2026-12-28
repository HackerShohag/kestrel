// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 1999-2001 Vojtech Pavlik

// Translated from Linux 7.3.5's drivers/hid/usbhid/usbkbd.c
// (GPL-2.0-or-later).

//! Keyboards with the boot protocol.

use kernel::device::Core;
use kernel::input::{EV_KEY, InputDevice};
use kernel::prelude::*;
use kernel::sync::SpinLock;
use kernel::usb;

use crate::{CLASS_HID, Hid, REPORT, SUBCLASS_BOOT, begin, input_device, read_reports};

/// The key for each code of the HID usage page 7, 0 for none.
#[rustfmt::skip]
static KEYCODE: [u8; 256] = [
    0, 0, 0, 0, 30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38,
    50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44, 2, 3,
    4, 5, 6, 7, 8, 9, 10, 11, 28, 1, 14, 15, 57, 12, 13, 26,
    27, 43, 43, 39, 40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64,
    65, 66, 67, 68, 87, 88, 99, 70, 119, 110, 102, 104, 111, 107, 109, 106,
    105, 108, 103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77, 71,
    72, 73, 82, 83, 86, 127, 116, 117, 183, 184, 185, 186, 187, 188, 189, 190,
    191, 192, 193, 194, 134, 138, 130, 132, 128, 129, 131, 137, 133, 135, 136, 113,
    115, 114, 0, 0, 0, 121, 0, 89, 93, 124, 92, 94, 95, 0, 0, 0,
    122, 123, 90, 91, 85, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    29, 42, 56, 125, 97, 54, 100, 126, 164, 166, 165, 163, 161, 115, 114, 113,
    150, 158, 159, 128, 136, 177, 178, 176, 142, 152, 173, 140, 0, 0, 0, 0,
];

/// Codes up to this are none, or say that too many keys are held.
const LAST_ERROR: u8 = 3;
/// The first of the eight modifiers, which have a bit each.
const MODIFIERS: usize = 224;

/// Report what differs between the keys held in `old` and `new`
/// (`usb_kbd_irq`).
fn report(input: &InputDevice, old: &[u8; REPORT], new: &[u8; REPORT]) {
    for bit in 0..8 {
        let code = KEYCODE[MODIFIERS + bit];
        input.report_key(code.into(), i32::from(new[0] >> bit & 1));
    }
    let change = |from: &[u8], to: &[u8], value| {
        for &held in &from[2..] {
            if held <= LAST_ERROR || to[2..].contains(&held) {
                continue;
            }
            match KEYCODE[usize::from(held)] {
                0 => pr_info!("Unknown key (scancode {:#x})\n", held),
                code => input.report_key(code.into(), value),
            }
        }
    };
    change(old, new, 0);
    change(new, old, 1);
    input.sync();
}

/// The driver.
pub struct UsbKbd;

kernel::usb_device_table!(
    USB_TABLE,
    <UsbKbd as usb::Driver>::IdInfo,
    // `USB_INTERFACE_PROTOCOL_KEYBOARD`.
    [(
        usb::DeviceId::from_interface_info(CLASS_HID, SUBCLASS_BOOT, 1),
        ()
    )]
);

impl usb::Driver for UsbKbd {
    type IdInfo = ();
    type Data<'bound> = Hid;
    const ID_TABLE: usb::IdTable<()> = &USB_TABLE;

    /// `usb_kbd_probe`.
    fn probe<'bound>(
        interface: &'bound usb::Interface<Core<'_>>,
        _id: &usb::DeviceId,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Hid, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || {
            crate::endpoint(interface)?;
            let mut input = input_device(interface, "Keyboard")?;
            for code in KEYCODE.into_iter().filter(|code| *code != 0) {
                input.set_capability(EV_KEY, code.into());
            }
            input.enable_autorepeat();
            begin(interface);
            let input = input.register()?;
            let old = SpinLock::__new([0; REPORT]);
            let reports = read_reports(interface, input.device().clone(), move |input, new| {
                let mut old = old.lock();
                // Too many keys: which ones it cannot say.
                if new[2..].iter().all(|code| (1..=LAST_ERROR).contains(code)) {
                    return;
                }
                report(input, &old, new);
                *old = *new;
            })?;
            Ok(Hid {
                _reports: reports,
                _input: input,
            })
        })
    }

    fn disconnect(_: &usb::Interface<Core<'_>>, _: Pin<&Hid>) {}
}

kernel::module_usb_driver! {
    type: UsbKbd,
    name: "usbkbd",
    authors: ["Vojtech Pavlik <vojtech@ucw.cz>"],
    description: "USB HID Boot Protocol keyboard driver",
    license: "GPL",
}
