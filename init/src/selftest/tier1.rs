// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The Stage 3 exit gate at Tier 1: a supervised driver that owns a device
//! with DMA, failing at random in the ways a driver fails, including the
//! two that only the hardware catches (a pointer into another live
//! domain's heap, a device told to write where it may not). Every fault
//! has to be recovered, with the device working again afterwards.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;

use kestrel_core::dma::{self, DmaBuffer, DmaSpace};
use kestrel_core::io::IoMem;
use kestrel_core::mm::in_kernel_heap;
use kestrel_core::pci::{COMMAND, COMMAND_BUS_MASTER, PciAddress, PciFunction};
use kestrel_core::sync::Once;
use kestrel_domain::inject::{self, Injected, Stale};
use kestrel_domain::{Domain, Policy, Service, Supervisor};

use super::pci::{edu, find_edu};
use super::wait_until;

/// A domain that stays alive, and a block in its heap.
// The `Box` is the point: its memory is in the domain's heap, while the
// `Arc` that holds it is the kernel's.
#[allow(clippy::redundant_allocation)]
type Foreign = (Arc<Domain>, Arc<Box<[u64; 64]>>);

static DEVICE: Once<PciAddress> = Once::new();
static FOREIGN: Once<Foreign> = Once::new();
static STALE: Once<Stale> = Once::new();

/// How the driver fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Panic,
    Hang,
    WildPointer,
    /// A read of another live domain's heap: caught by protection keys.
    ForeignPointer,
    /// The device told to write outside its buffers: blocked by the IOMMU,
    /// reported, and taken by the driver as fatal.
    StrayDma,
}

struct Driver {
    function: PciFunction,
    registers: IoMem,
    _space: DmaSpace,
    buffer: DmaBuffer,
}

impl Driver {
    /// Claim the device, give it a DMA space and check that DMA works.
    fn new() -> Driver {
        let address = *DEVICE.get().expect("set before the service starts");
        let function = PciFunction::claim(address).expect("the device is free");
        let space = DmaSpace::new().expect("an IOMMU");
        let buffer = space.allocate(4096, true).expect("memory for a buffer");
        space
            .attach(&function)
            .expect("the IOMMU covers the device");
        function.set_bus_master(true).expect("in a space");
        let registers = function.bar(0).expect("the registers are free");
        let driver = Driver {
            function,
            registers,
            _space: space,
            buffer,
        };
        driver.buffer.write(0, &[0x5A; 64]);
        assert!(
            driver.copy(driver.buffer.io_address(), edu::BUFFER, 64, false),
            "the device does not do DMA"
        );
        driver
    }

    fn copy(&self, source: u64, destination: u64, count: u64, to_memory: bool) -> bool {
        let registers = &self.registers;
        registers.write64(edu::DMA_SOURCE, source);
        registers.write64(edu::DMA_DESTINATION, destination);
        registers.write64(edu::DMA_COUNT, count);
        let direction = if to_memory { edu::DMA_TO_MEMORY } else { 0 };
        registers.write64(edu::DMA_COMMAND, edu::DMA_START | direction);
        wait_until(Duration::from_secs(2), || {
            registers.read64(edu::DMA_COMMAND) & edu::DMA_START == 0
        })
    }

    /// `n!` from the device, after failing in the way `fault` names (0:
    /// not at all).
    fn factorial(&mut self, n: u64, fault: u64) -> u64 {
        let kind = FAULT_TABLE
            .get()
            .and_then(|table| table.get(fault as usize).copied())
            .flatten();
        let stale = || STALE.get().expect("set before the service starts");
        match kind {
            None => {}
            Some(Fault::Panic) => inject::fire(Injected::Panic, stale()),
            Some(Fault::Hang) => inject::fire(Injected::Hang, stale()),
            Some(Fault::WildPointer) => inject::fire(Injected::WildPointer, stale()),
            Some(Fault::ForeignPointer) => {
                let value = FOREIGN.get().unwrap().1[3];
                panic!("another domain's heap was readable ({value:#x})");
            }
            Some(Fault::StrayDma) => {
                let past = self.buffer.io_address() + 4096;
                let _ = dma::faults();
                self.copy(edu::BUFFER, past, 64, true);
                let requester = self.function.info().address.requester_id();
                let caught = dma::faults()
                    .iter()
                    .any(|fault| fault.requester == requester);
                panic!("the device wrote outside its buffers (reported: {caught})");
            }
        }
        self.registers.write32(edu::FACTORIAL, n as u32);
        while self.registers.read32(edu::STATUS) & edu::STATUS_COMPUTING != 0 {
            kestrel_sched::sleep(Duration::from_millis(1));
        }
        u64::from(self.registers.read32(edu::FACTORIAL))
    }
}

/// The faults, by number; 0 is none. Filled in once: the pointer into a
/// live domain is only a fault where the CPU has protection keys.
static FAULT_TABLE: Once<Vec<Option<Fault>>> = Once::new();

pub fn every_injected_fault_is_recovered() -> Result<(), String> {
    let Some(info) = find_edu() else {
        return Ok(());
    };
    if !dma::available() {
        kestrel_core::kprintln!("        (no IOMMU on this machine; not exercised)");
        return Ok(());
    }
    DEVICE.call_once(|| info.address);
    STALE.call_once(Stale::new);
    let keys = FOREIGN
        .call_once(|| {
            let owner = Domain::new("foreign heap");
            let block = owner
                .call(|| Box::new([0xF0E1_u64; 64]))
                .expect("a domain that only allocates does not fault");
            (owner, in_kernel_heap(|| Arc::new(block)))
        })
        .0
        .protection_key()
        != 0;
    let kinds: Vec<Fault> = [
        Fault::Panic,
        Fault::Hang,
        Fault::WildPointer,
        Fault::ForeignPointer,
        Fault::StrayDma,
    ]
    .into_iter()
    .filter(|&kind| kind != Fault::ForeignPointer || keys)
    .collect();
    FAULT_TABLE.call_once(|| {
        core::iter::once(None)
            .chain(kinds.iter().copied().map(Some))
            .collect()
    });

    let driver = Service::start("edu driver", 1 << 20, Driver::new)
        .map_err(|error| alloc::format!("the driver did not start: {error:?}"))?;
    let supervisor = Supervisor::start(Duration::from_millis(5)).ok_or("no supervisor")?;
    supervisor.watch(
        &driver,
        Policy {
            deadline: Some(Duration::from_millis(500)),
            max_restarts: 1000,
            window: Duration::from_secs(60),
        },
    );
    let mut random = super::supervision::XorShift(0x9E37_79B9_7F4A_7C15);
    let mut injected = alloc::vec![0usize; kinds.len()];
    for round in 0..60u64 {
        let n = 1 + round % 10;
        let expected: u64 = (1..=n).product();
        let fault = if random.next().is_multiple_of(2) {
            1 + random.next() % kinds.len() as u64
        } else {
            0
        };
        let outcome = driver.call((n, fault), |driver, (n, fault)| driver.factorial(n, fault));
        match (fault, outcome) {
            (0, Ok(value)) if value == expected => {}
            (0, other) => {
                return Err(alloc::format!(
                    "round {round}: a call without a fault gave {other:?}"
                ));
            }
            (_, Ok(_)) => {
                return Err(alloc::format!(
                    "round {round}: the {:?} fault did not happen",
                    kinds[fault as usize - 1]
                ));
            }
            (_, Err(_)) => {
                injected[fault as usize - 1] += 1;
                let replay = driver.call_replaying(
                    || (n, 0),
                    |driver, (n, fault)| driver.factorial(n, fault),
                    40,
                );
                check!(
                    matches!(replay, Ok(value) if value == expected),
                    "round {}: the {:?} fault was not recovered from: {:?}",
                    round,
                    kinds[fault as usize - 1],
                    replay.err()
                );
            }
        }
    }
    check!(
        injected.iter().all(|&count| count > 0),
        "not every kind of fault was injected: {:?} {:?}",
        kinds,
        injected
    );
    // Once the driver is gone, so is the device's DMA.
    drop(supervisor);
    drop(driver);
    let function = PciFunction::claim(info.address);
    check!(
        function
            .as_ref()
            .is_ok_and(|function| function.read16(COMMAND) & COMMAND_BUS_MASTER == 0),
        "the device is still claimed or mastering the bus after its driver went"
    );
    kestrel_core::kprintln!(
        "        {} faults of {} kinds recovered",
        injected.iter().sum::<usize>(),
        kinds.len()
    );
    Ok(())
}
