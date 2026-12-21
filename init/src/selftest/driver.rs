// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of the driver model (`kestrel-driver`): a driver for QEMU's
//! `edu` device written the way every driver will be, with a typed
//! register block, an interrupt from `pci::interrupt`, typed DMA memory,
//! and probing through the registry.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kestrel_core::dma::{self, DmaBuffer, DmaSpace};
use kestrel_core::io::IoMem;
use kestrel_core::irq::IrqLine;
use kestrel_core::pci::PciFunction;
use kestrel_driver::pci::{self, PciDriver, PciMatch};
use kestrel_driver::{DmaArray, dma_layout, registers};

use super::pci::{edu, find_edu};

registers! {
    /// QEMU's edu device (docs/specs/edu.rst in QEMU).
    struct EduRegisters {
        0x00 => ro identification: u32,
        0x04 => rw liveness: u32,
        0x08 => rw factorial: u32,
        /// Bit 0: computing; bit 7: raise an interrupt when done.
        0x20 => rw status: u32,
        0x24 => ro interrupt_status: u32,
        0x60 => wo interrupt_raise: u32,
        0x64 => wo interrupt_acknowledge: u32,
        0x80 => rw dma_source: u64,
        0x88 => rw dma_destination: u64,
        0x90 => rw dma_count: u64,
        0x98 => rw dma_command: u64,
    }
}

const STATUS_INTERRUPT_WHEN_DONE: u32 = 0x80;
/// The interrupt status bit for a finished factorial.
const FACTORIAL_DONE: u32 = 1;

dma_layout! {
    /// Something to send through the device and back.
    struct Record {
        key: u64,
        length: u32,
        flags: u16,
        tag: u16,
    }
}

/// What the driver keeps of a device it drives.
struct Edu {
    registers: EduRegisters<IoMem>,
    interrupt: IrqLine,
    space: DmaSpace,
    /// Held for as long as the driver drives the function.
    _function: PciFunction,
}

struct EduDriver;

static EDU_DRIVER: EduDriver = EduDriver;

impl PciDriver for EduDriver {
    fn name(&self) -> &'static str {
        "edu"
    }

    fn matches(&self) -> &'static [PciMatch] {
        &[PciMatch::Device {
            vendor: edu::VENDOR,
            device: edu::DEVICE,
        }]
    }

    fn probe(&self, function: PciFunction) -> Result<pci::Device, String> {
        let registers = function
            .bar(0)
            .map_err(|e| alloc::format!("BAR 0: {e:?}"))
            .and_then(|io| EduRegisters::new(io).map_err(|e| alloc::format!("{e:?}")))?;
        if registers.identification().read() & 0xFF != 0xED {
            return Err("not an edu device".into());
        }
        // DMA, and MSI (writes the device makes), need a space and bus
        // mastering.
        let space = DmaSpace::new().map_err(|e| alloc::format!("DMA space: {e:?}"))?;
        space
            .attach(&function)
            .map_err(|e| alloc::format!("attach: {e:?}"))?;
        function
            .set_bus_master(true)
            .map_err(|e| alloc::format!("bus master: {e:?}"))?;
        let interrupt =
            pci::interrupt(&function).map_err(|e| alloc::format!("interrupt: {e:?}"))?;
        Ok(Arc::new(Edu {
            registers,
            interrupt,
            space,
            _function: function,
        }))
    }
}

impl Edu {
    /// n! by the device, waiting for its interrupt.
    fn factorial(&self, n: u32) -> u32 {
        self.registers.status().write(STATUS_INTERRUPT_WHEN_DONE);
        self.registers.factorial().write(n);
        loop {
            self.interrupt.wait();
            let status = self.registers.interrupt_status().read();
            self.registers.interrupt_acknowledge().write(status);
            if status & FACTORIAL_DONE != 0 {
                return self.registers.factorial().read();
            }
        }
    }

    /// Copy `count` bytes between memory and the device's buffer.
    fn copy(&self, source: u64, destination: u64, count: u64, to_memory: bool) -> bool {
        self.registers.dma_source().write(source);
        self.registers.dma_destination().write(destination);
        self.registers.dma_count().write(count);
        let direction = if to_memory { edu::DMA_TO_MEMORY } else { 0 };
        self.registers
            .dma_command()
            .write(edu::DMA_START | direction);
        super::wait_until(core::time::Duration::from_secs(2), || {
            self.registers.dma_command().read() & edu::DMA_START == 0
        })
    }
}

pub fn a_driver_drives_edu() -> Result<(), String> {
    let Some(info) = find_edu() else {
        return Ok(());
    };
    if !dma::available() {
        kestrel_core::kprintln!("        (no IOMMU on this machine; not exercised)");
        return Ok(());
    }
    check!(
        pci::probe(&[&EDU_DRIVER]) == 1,
        "the driver was not bound to the device"
    );
    check!(
        pci::bound().contains(&("edu", info.address)),
        "the registry does not list the device"
    );
    check!(
        PciFunction::claim(info.address).is_err(),
        "a bound function could be claimed again"
    );
    check!(
        pci::probe(&[&EDU_DRIVER]) == 0,
        "a bound function was offered again"
    );
    let result = exercise(info.address);
    check!(pci::unbind(info.address), "the device could not be unbound");
    result?;
    check!(
        PciFunction::claim(info.address).is_ok(),
        "the function stayed claimed after its driver let go"
    );
    Ok(())
}

fn exercise(address: kestrel_core::pci::PciAddress) -> Result<(), String> {
    let device = pci::bound_device(address)
        .ok_or("the bound device is not lent out")?
        .downcast::<Edu>()
        .map_err(|_| String::from("the bound device is not the driver's"))?;
    // Liveness: the device inverts what it is given.
    device.registers.liveness().write(0x1234_5678);
    check!(
        device.registers.liveness().read() == !0x1234_5678,
        "the liveness register did not invert"
    );
    for (n, expected) in [(5, 120), (10, 3_628_800), (1, 1)] {
        let value = device.factorial(n);
        check!(value == expected, "{n}! came back as {value}");
    }
    // The same interrupt as a future.
    device.registers.interrupt_raise().write(2);
    let count = kestrel_async::block_on(pci::next_interrupt(&device.interrupt));
    check!(count > 0, "the future woke without an interrupt");
    device.registers.interrupt_acknowledge().write(2);

    // Records through the device's buffer and back.
    let buffer = |writable| -> Result<DmaBuffer, String> {
        device
            .space
            .allocate(4096, writable)
            .map_err(|e| alloc::format!("a buffer: {e:?}"))
    };
    let outgoing = DmaArray::<_, Record>::new(buffer(false)?).map_err(|_| "4096 bytes")?;
    let incoming = DmaArray::<_, Record>::new(buffer(true)?).map_err(|_| "4096 bytes")?;
    let records: Vec<Record> = (0..outgoing.len() as u64)
        .map(|index| Record {
            key: index * 0x0101_0101_0101,
            length: index as u32 * 7,
            flags: 0x8000 | index as u16,
            tag: !(index as u16),
        })
        .collect();
    for (index, record) in records.iter().enumerate() {
        outgoing.set(index, *record);
    }
    dma::write_barrier();
    let source = outgoing.memory().io_address();
    let destination = incoming.memory().io_address();
    check!(
        device.copy(source, edu::BUFFER, 4096, false)
            && device.copy(edu::BUFFER, destination, 4096, true),
        "the device did not finish copying"
    );
    dma::read_barrier();
    let back: Vec<Record> = (0..incoming.len())
        .map(|index| incoming.get(index))
        .collect();
    check!(
        back == records,
        "the records did not come back through the device"
    );
    addresses_come_back(&device.space)
}

/// A freed buffer's IO addresses go to the next buffer that fits: a space
/// serves any number of buffers over its life, not only as many as its
/// addresses hold at once.
fn addresses_come_back(space: &DmaSpace) -> Result<(), String> {
    let buffer = |len| {
        space
            .allocate(len, true)
            .map_err(|e| alloc::format!("a buffer of {len} bytes: {e:?}"))
    };
    let first = buffer(dma::MAX_BUFFER)?;
    let middle = buffer(dma::MAX_BUFFER)?;
    let last = buffer(dma::MAX_BUFFER)?;
    let hole = middle.io_address();
    check!(
        first.io_address() < hole && hole < last.io_address(),
        "buffers were not placed in order"
    );
    drop(middle);
    let small = buffer(64 * 1024)?;
    check!(
        small.io_address() == hole,
        "a freed buffer's addresses were not used again ({:#x}, not {hole:#x})",
        small.io_address()
    );
    drop((first, small, last));
    // More than the space holds at once (1 GiB, a guard page after each).
    for round in 0..1100 {
        if let Err(error) = buffer(dma::MAX_BUFFER) {
            return Err(alloc::format!("round {round}: {error}"));
        }
    }
    Ok(())
}
