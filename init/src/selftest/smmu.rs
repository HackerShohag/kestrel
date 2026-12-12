// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests of the phone's SMMU (Arm's MMU-500). The core keeps two
//! devices running behind it with their addresses chosen before it was on:
//! its USB console and the display the boot loader left scanning out of
//! the framebuffer. Each reaches its memory, and only that, through a
//! space of the core's; neither may fault. Elsewhere there is no MMU-500
//! and those tests say so. The buffer test runs wherever DMA does; on the
//! phone, whose SMMU does not snoop the caches, it goes through the
//! uncached pages.

use alloc::string::String;

use kestrel_core::dma::{self, DmaSpace, Stream};

/// The phone's streams for the core's devices (`iommus` in sdm845.dtsi):
/// the first USB controller, and the display controller's two.
const CORE_DEVICES: [(&str, Stream); 3] = [
    ("the USB console", Stream { id: 0x740, mask: 0 }),
    (
        "the display",
        Stream {
            id: 0x880,
            mask: 0x8,
        },
    ),
    (
        "the display",
        Stream {
            id: 0xc80,
            mask: 0x8,
        },
    ),
];

/// Whether the core drives an MMU-500; prints why not if not.
fn have_smmu() -> bool {
    let present = kestrel_core::boot::device_tree()
        .is_some_and(|tree| tree.compatible("arm,mmu-500").is_some());
    if !present || !dma::available() {
        kestrel_core::kprintln!("        (no MMU-500 driven here; not exercised)");
        return false;
    }
    true
}

/// The SMMU recorded no fault from the core's own devices since boot; any
/// other fault (a device the boot loader left running, now blocked) is
/// listed.
pub fn core_devices_do_not_fault() -> Result<(), String> {
    if !have_smmu() {
        return Ok(());
    }
    let faults = dma::faults();
    for fault in &faults {
        kestrel_core::kprintln!(
            "        blocked: stream {:#x} {} {:#x}",
            fault.requester,
            if fault.write { "writing" } else { "reading" },
            fault.address
        );
    }
    for fault in &faults {
        let stream = Stream {
            id: fault.requester,
            mask: 0,
        };
        if let Some((device, _)) = CORE_DEVICES.iter().find(|(_, held)| held.overlaps(stream)) {
            return Err(alloc::format!(
                "{device} faulted at {:#x} (stream {:#x})",
                fault.address,
                fault.requester
            ));
        }
    }
    Ok(())
}

/// A buffer reads back what was written across its pages, and memory a
/// freed buffer held comes back zeroed in the next one.
pub fn buffers_read_back_and_come_back_zeroed() -> Result<(), String> {
    if !dma::available() {
        kestrel_core::kprintln!("        (no IOMMU; not exercised)");
        return Ok(());
    }
    kestrel_core::kprintln!(
        "        (the devices {} the caches)",
        if dma::coherent() {
            "snoop"
        } else {
            "do not snoop"
        }
    );
    let space = DmaSpace::new().map_err(|why| alloc::format!("no space: {why:?}"))?;
    let len = 2 * 4096 + 100;
    let pattern: alloc::vec::Vec<u8> = (0..len).map(|at| (at % 251) as u8 + 1).collect();
    let buffer = space
        .allocate(len, true)
        .map_err(|why| alloc::format!("no buffer: {why:?}"))?;
    buffer.write(0, &pattern);
    let mut back = alloc::vec![0u8; len];
    buffer.read(0, &mut back);
    if back != pattern {
        return Err("the buffer did not read back what was written".into());
    }
    let mut part = [0u8; 16];
    buffer.read(4096 - 8, &mut part);
    if part[..] != pattern[4096 - 8..4096 + 8] {
        return Err("a read across a page boundary went wrong".into());
    }
    drop(buffer);
    let again = space
        .allocate(len, true)
        .map_err(|why| alloc::format!("no second buffer: {why:?}"))?;
    again.read(0, &mut back);
    if back.iter().any(|&byte| byte != 0) {
        return Err("a new buffer was not zeroed".into());
    }
    Ok(())
}

/// The QUP wrapper of the fuel gauge's bus (i2c10), whose engines do DMA
/// through it.
const FUEL_GAUGE_QUP: &str = "geniqup@ac0000";

/// A 32-byte read from the fuel gauge goes through the I2C engine's DMA:
/// its wrapper's streams are attached to a space, the bytes agree with
/// the same registers read through the FIFOs, and the SMMU blocked
/// nothing. Read-only, like the other gauge test.
pub fn a_long_i2c_read_goes_through_the_smmu() -> Result<(), String> {
    if !have_smmu() {
        return Ok(());
    }
    if !dma::masters()
        .iter()
        .any(|path| path.ends_with(FUEL_GAUGE_QUP))
    {
        return Err(alloc::format!(
            "{FUEL_GAUGE_QUP} is not a DMA master: {:?}",
            dma::masters()
        ));
    }
    let adapter = kernel::i2c::I2cAdapter::get(super::qup::FUEL_GAUGE_BUS)
        .map_err(|error| alloc::format!("{error:?}"))?;
    // From Temperature() (0x02) on: 32 bytes, long enough for DMA.
    let mut block = [0u8; 32];
    super::qup::read_registers(&adapter, super::qup::FUEL_GAUGE, 0x02, &mut block)
        .map_err(|error| alloc::format!("the long read: {error:?}"))?;
    let mut word = [0u8; 2];
    super::qup::read_registers(&adapter, super::qup::FUEL_GAUGE, 0x04, &mut word)
        .map_err(|error| alloc::format!("Voltage(): {error:?}"))?;
    let fifo = i32::from(u16::from_le_bytes(word));
    let long = i32::from(u16::from_le_bytes([block[2], block[3]]));
    kestrel_core::kprintln!("        Voltage(): {long} mV by DMA, {fifo} mV through the FIFO");
    let faults = dma::faults();
    if let Some(fault) = faults.first() {
        return Err(alloc::format!(
            "the SMMU blocked stream {:#x} at {:#x}",
            fault.requester,
            fault.address
        ));
    }
    if (long - fifo).abs() > 50 {
        return Err(alloc::format!(
            "the long read says {long} mV, the short one {fifo} mV"
        ));
    }
    Ok(())
}

/// The QUP wrapper of the Bluetooth UART (uart6, `ttyHS1`).
const BLUETOOTH_QUP: &str = "geniqup@8c0000";

/// The Bluetooth UART (`qcom,geni-uart`) receives by DMA: opening it
/// arms the receive DMA through the SMMU and closing it stops the
/// transfer, with nothing blocked. Nothing is sent: the Bluetooth chip
/// on the port is off.
pub fn the_bluetooth_uart_receives_by_dma() -> Result<(), String> {
    if !have_smmu() {
        return Ok(());
    }
    if !dma::masters()
        .iter()
        .any(|path| path.ends_with(BLUETOOTH_QUP))
    {
        return Err(alloc::format!(
            "{BLUETOOTH_QUP} is not a DMA master: {:?}",
            dma::masters()
        ));
    }
    let port = kernel::serial::ports()
        .into_iter()
        .find(|port| port.name() == "ttyHS1")
        .ok_or("no ttyHS1")?;
    port.open(alloc::sync::Arc::new(|_: &[u8]| {}))
        .map_err(|error| alloc::format!("open: {error:?}"))?;
    kestrel_sched::sleep(core::time::Duration::from_millis(20));
    port.close();
    if let Some(fault) = dma::faults().first() {
        return Err(alloc::format!(
            "the SMMU blocked stream {:#x} at {:#x}",
            fault.requester,
            fault.address
        ));
    }
    Ok(())
}
