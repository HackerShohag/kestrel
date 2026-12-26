// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of USB device mode, on a machine that has it (the phone).
//! Whether a computer is at the other end of the cable is not the
//! kernel's to say, so that is only reported.

use alloc::string::String;

use kernel::usb::gadget;

/// The serial gadget is on the USB device controller, with its port, and
/// its configuration fits the controller's endpoints.
pub fn the_serial_gadget_is_on_the_controller() -> Result<(), String> {
    if !cfg!(CONFIG_USB_G_SERIAL) {
        kestrel_core::kprintln!("        (CONFIG_USB_G_SERIAL is off; not exercised)");
        return Ok(());
    }
    let present = kestrel_core::boot::device_tree()
        .is_some_and(|tree| tree.compatible("qcom,sdm845-dwc3").is_some());
    let gadgets = gadget::gadgets();
    if !present && gadgets.is_empty() {
        kestrel_core::kprintln!("        (no USB device controller; not exercised)");
        return Ok(());
    }
    let gadget = gadgets.first().ok_or("the controller did not bind")?;
    kestrel_core::kprintln!(
        "        {}: {:?}, {:?}",
        gadget.name(),
        gadget.state(),
        gadget.speed()
    );
    let port = kernel::serial::ports()
        .into_iter()
        .any(|port| port.name() == "ttyGS0");
    check!(port, "there is no ttyGS0");
    // The function took its three endpoints: notifications and data both
    // ways.
    let taken = gadget.eps().iter().filter(|ep| ep.address() != 0).count();
    check!(taken >= 3, "the gadget has {taken} endpoints");
    Ok(())
}
