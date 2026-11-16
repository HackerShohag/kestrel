// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for PCI: enumeration, function handles and what they refuse.
//! They use QEMU's `edu` device, a PCI test device that `xtask` adds to the
//! machine; without one they say so and pass.

use alloc::string::String;
use core::time::Duration;

use kestrel_core::io::{IoError, IoMem};
use kestrel_core::pci::{self, COMMAND, COMMAND_BUS_MASTER, FunctionInfo, PciFunction};
use kestrel_domain::Domain;

use super::wait_until;

/// QEMU's `edu` device and its registers.
pub(super) mod edu {
    pub const VENDOR: u16 = 0x1234;
    pub const DEVICE: u16 = 0x11E8;
    pub const IDENTIFICATION: usize = 0x00;
    pub const LIVENESS: usize = 0x04;
    pub const FACTORIAL: usize = 0x08;
    pub const STATUS: usize = 0x20;
    pub const STATUS_COMPUTING: u32 = 1;
}

pub(super) fn find_edu() -> Option<&'static FunctionInfo> {
    let found = pci::find(edu::VENDOR, edu::DEVICE);
    if found.is_none() {
        kestrel_core::kprintln!("        (no edu device on this machine; not exercised)");
    }
    found
}

pub fn functions_are_found_and_guarded() -> Result<(), String> {
    let Some(info) = find_edu() else {
        return Ok(());
    };
    let bar = info.bars[0].ok_or("the edu device has no BAR 0")?;
    let function = PciFunction::claim(info.address)
        .map_err(|error| alloc::format!("claiming {}: {error:?}", info.address))?;
    check!(
        PciFunction::claim(info.address).err() == Some(IoError::Busy),
        "a function could be claimed twice"
    );
    check!(
        function.read16(0) == edu::VENDOR && function.read16(2) == edu::DEVICE,
        "configuration space does not identify the device"
    );

    // What a driver may not do: move a BAR, reach the registers past the
    // function, or let the device master the bus.
    check!(
        function.write32(0x10, 0).err() == Some(IoError::Reserved),
        "a BAR could be moved"
    );
    check!(
        IoMem::claim(bar.address as usize, 0x1000).err() == Some(IoError::Reserved),
        "the device's registers could be claimed without its function"
    );
    let command = function.read16(COMMAND);
    check!(
        function
            .write16(COMMAND, command | COMMAND_BUS_MASTER)
            .is_ok()
            && function.read16(COMMAND) & COMMAND_BUS_MASTER == 0,
        "the device could be made to master the bus"
    );

    // What it may: talk to the device.
    let registers = function
        .bar(0)
        .map_err(|error| alloc::format!("claiming BAR 0: {error:?}"))?;
    check!(
        registers.read32(edu::IDENTIFICATION) & 0xFFFF == 0x00ED,
        "the device identifies as {:#x}",
        registers.read32(edu::IDENTIFICATION)
    );
    registers.write32(edu::LIVENESS, 0x1234_5678);
    check!(
        registers.read32(edu::LIVENESS) == !0x1234_5678,
        "the device is not alive"
    );
    registers.write32(edu::FACTORIAL, 5);
    check!(
        wait_until(Duration::from_secs(1), || registers.read32(edu::STATUS)
            & edu::STATUS_COMPUTING
            == 0),
        "the device never finished computing"
    );
    check!(
        registers.read32(edu::FACTORIAL) == 120,
        "5! is {}",
        registers.read32(edu::FACTORIAL)
    );
    Ok(())
}

pub fn functions_end_with_their_domain() -> Result<(), String> {
    let Some(info) = find_edu() else {
        return Ok(());
    };
    let address = info.address;
    let domain = Domain::new("edu driver");
    let claimed = domain.call(move || {
        let Ok(function) = PciFunction::claim(address) else {
            return false;
        };
        let Ok(registers) = function.bar(0) else {
            return false;
        };
        core::mem::forget(registers);
        core::mem::forget(function);
        true
    });
    check!(
        matches!(claimed, Ok(true)),
        "the driver could not claim its device"
    );
    check!(
        PciFunction::claim(address).err() == Some(IoError::Busy),
        "the driver's claim is not held"
    );
    let _ = domain.call(|| panic!("the driver fails"));
    let again = PciFunction::claim(address);
    check!(
        again.is_ok(),
        "the function stayed claimed after its driver ended: {:?}",
        again.as_ref().err()
    );
    let registers = again.map_err(|_| String::new())?.bar(0);
    check!(
        registers.is_ok(),
        "the registers stayed claimed after the driver ended: {:?}",
        registers.as_ref().err()
    );
    Ok(())
}
