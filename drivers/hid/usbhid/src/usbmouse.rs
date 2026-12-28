// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 1999-2001 Vojtech Pavlik

// Translated from Linux 7.3.5's drivers/hid/usbhid/usbmouse.c
// (GPL-2.0-or-later).

//! Mice with the boot protocol.

use kernel::device::Core;
use kernel::input::{BTN_LEFT, EV_KEY, EV_REL, InputDevice, REL_WHEEL, REL_X, REL_Y};
use kernel::prelude::*;
use kernel::usb;

use crate::{CLASS_HID, Hid, REPORT, SUBCLASS_BOOT, begin, input_device, read_reports};

/// Left, right, middle, side and extra follow each other, as their bits.
const BUTTONS: u16 = 5;

/// `usb_mouse_irq`. The boot protocol has no wheel; those who have one add
/// it as the fourth byte.
fn report(input: &InputDevice, data: &[u8; REPORT]) {
    for button in 0..BUTTONS {
        input.report_key(BTN_LEFT + button, i32::from(data[0] >> button & 1));
    }
    for (axis, moved) in [(REL_X, data[1]), (REL_Y, data[2]), (REL_WHEEL, data[3])] {
        input.event(EV_REL, axis, i32::from(moved.cast_signed()));
    }
    input.sync();
}

/// The driver.
pub struct UsbMouse;

kernel::usb_device_table!(
    USB_TABLE,
    <UsbMouse as usb::Driver>::IdInfo,
    // `USB_INTERFACE_PROTOCOL_MOUSE`.
    [(
        usb::DeviceId::from_interface_info(CLASS_HID, SUBCLASS_BOOT, 2),
        ()
    )]
);

impl usb::Driver for UsbMouse {
    type IdInfo = ();
    type Data<'bound> = Hid;
    const ID_TABLE: usb::IdTable<()> = &USB_TABLE;

    /// `usb_mouse_probe`.
    fn probe<'bound>(
        interface: &'bound usb::Interface<Core<'_>>,
        _id: &usb::DeviceId,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Hid, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || {
            crate::endpoint(interface)?;
            let mut input = input_device(interface, "Mouse")?;
            for button in 0..BUTTONS {
                input.set_capability(EV_KEY, BTN_LEFT + button);
            }
            for axis in [REL_X, REL_Y, REL_WHEEL] {
                input.set_capability(EV_REL, axis);
            }
            begin(interface);
            let input = input.register()?;
            Ok(Hid {
                _reports: read_reports(interface, input.device().clone(), report)?,
                _input: input,
            })
        })
    }

    fn disconnect(_: &usb::Interface<Core<'_>>, _: Pin<&Hid>) {}
}

kernel::module_usb_driver! {
    type: UsbMouse,
    name: "usbmouse",
    authors: ["Vojtech Pavlik <vojtech@ucw.cz>"],
    description: "USB HID Boot Protocol mouse driver",
    license: "GPL",
}
