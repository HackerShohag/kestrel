// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! VT-d, the IOMMU of Intel machines and of QEMU's `intel-iommu`.
//!
//! Each remapping unit gets a root table, an entry per bus, pointing at
//! context tables, an entry per device and function. A function in a DMA
//! space has a context entry with the space's domain identifier and page
//! tables; every other function has none, and its requests are blocked and
//! recorded. Translation goes on at boot with empty tables, so no device
//! reaches memory until the core puts it in a space.
//!
//! Not used: queued invalidation (the registers are enough at this rate),
//! interrupt remapping, and the memory the firmware reserves for devices
//! (RMRR). On a PC with such regions the devices that use them (USB
//! keyboards in legacy mode, integrated graphics scanning out the
//! firmware's framebuffer) lose that memory.

use alloc::vec::Vec;
use core::arch::asm;

use crate::dma::DmaFault;
use crate::mm::{PAGE_SIZE, align_up, frame, kspace, phys_to_virt};
use crate::sync::{Once, SpinLock};

const CAP: usize = 0x08;
const ECAP: usize = 0x10;
const GCMD: usize = 0x18;
const GSTS: usize = 0x1C;
const RTADDR: usize = 0x20;
const CCMD: usize = 0x28;
const FSTS: usize = 0x34;

const TRANSLATION: u32 = 1 << 31;
const ROOT_POINTER: u32 = 1 << 30;
const WRITE_BUFFER: u32 = 1 << 27;
/// Status bits a command write has to repeat to keep them: translation,
/// queued invalidation, interrupt remapping, compatibility interrupts.
const PERSISTENT: u32 = 1 << 31 | 1 << 26 | 1 << 25 | 1 << 23;
/// The bit an invalidation register clears when the invalidation is done.
const BUSY: u64 = 1 << 63;

/// Second-level page-table entries: bit 0 allows reads, bit 1 writes.
pub(crate) const ADDRESS_MASK: u64 = 0x000F_FFFF_FFFF_F000;

pub(crate) fn table_entry(paddr: usize) -> u64 {
    paddr as u64 | 3
}

pub(crate) fn leaf_entry(paddr: usize, writable: bool) -> u64 {
    paddr as u64 | 1 | if writable { 2 } else { 0 }
}

/// A DMA space as the hardware knows it.
#[derive(Clone, Copy)]
pub(crate) struct Space {
    id: u16,
    root: usize,
}

/// The functions a unit covers.
#[derive(Clone)]
struct Scope {
    segment: u16,
    /// Every function of the segment that no other unit lists.
    all: bool,
    functions: Vec<(u8, u8, u8)>,
}

/// The unit among `scopes` that covers a function.
fn covering(scopes: &[Scope], segment: u16, address: (u8, u8, u8)) -> Option<usize> {
    let listed = |scope: &Scope| scope.segment == segment && scope.functions.contains(&address);
    scopes.iter().position(listed).or_else(|| {
        scopes
            .iter()
            .position(|scope| scope.segment == segment && scope.all)
    })
}

struct Unit {
    /// Where the registers are mapped.
    registers: usize,
    scope: Scope,
    root: usize,
    /// The context table of each bus, or 0.
    contexts: Vec<usize>,
    /// Offsets of the IOTLB registers and of the first fault record.
    iotlb: usize,
    faults: usize,
    fault_count: usize,
    write_buffer: bool,
    /// The drain bits an IOTLB invalidation may carry.
    drain: u64,
    /// Supported page-table depths: bit 1 three levels, bit 2 four.
    depths: u64,
    domains: usize,
    coherent: bool,
}

struct Iommu {
    /// The scopes of the units, which do not change, outside their locks.
    scopes: Vec<Scope>,
    units: Vec<SpinLock<Unit>>,
    levels: usize,
    max_spaces: usize,
    coherent: bool,
}

static IOMMU: Once<Iommu> = Once::new();

/// How many times to poll a register that should change soon.
const PATIENCE: usize = 100_000_000;

impl Unit {
    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: the offset is one of the unit's registers, inside the
        // range mapped for them as device memory.
        unsafe { ((self.registers + offset) as *const u32).read_volatile() }
    }

    fn read64(&self, offset: usize) -> u64 {
        // SAFETY: as in `read32`.
        unsafe { ((self.registers + offset) as *const u64).read_volatile() }
    }

    fn write32(&self, offset: usize, value: u32) {
        // SAFETY: as in `read32`. The unit only changes how devices reach
        // memory, as this module directs it.
        unsafe { ((self.registers + offset) as *mut u32).write_volatile(value) }
    }

    fn write64(&self, offset: usize, value: u64) {
        // SAFETY: as in `write32`.
        unsafe { ((self.registers + offset) as *mut u64).write_volatile(value) }
    }

    fn wait(&self, done: impl Fn(&Unit) -> bool) {
        for _ in 0..PATIENCE {
            if done(self) {
                return;
            }
            core::hint::spin_loop();
        }
        panic!("the VT-d unit does not respond");
    }

    fn command(&self, bit: u32) {
        let status = self.read32(GSTS) & PERSISTENT;
        self.write32(GCMD, status | bit);
    }

    fn flush_write_buffer(&self) {
        if self.write_buffer {
            self.command(WRITE_BUFFER);
            self.wait(|unit| unit.read32(GSTS) & WRITE_BUFFER == 0);
        }
    }

    fn invalidate_contexts(&self) {
        // Global invalidation.
        self.write64(CCMD, BUSY | 1 << 61);
        self.wait(|unit| unit.read64(CCMD) & BUSY == 0);
    }

    /// Invalidate the IOTLB, for one domain or all, after pending requests
    /// that used it have drained.
    fn invalidate_iotlb(&self, domain: Option<u16>) {
        let granularity = match domain {
            None => 1 << 60,
            Some(id) => 2 << 60 | u64::from(id) << 32,
        };
        self.write64(self.iotlb + 8, BUSY | granularity | self.drain);
        self.wait(|unit| unit.read64(unit.iotlb + 8) & BUSY == 0);
    }

    fn sync(&self, vaddr: usize, len: usize) {
        if !self.coherent {
            flush_lines(vaddr, len);
        }
    }

    fn write_entry(&self, table: usize, index: usize, low: u64, high: u64) {
        let entry = (phys_to_virt(table) + index * 16) as *mut u64;
        // SAFETY: `table` is a root or context table of this unit, a frame
        // it allocated, in the direct map; `index` is below 256. The present
        // bit is in `low`, written last.
        unsafe {
            entry.add(1).write_volatile(high);
            entry.write_volatile(low);
        }
        self.sync(entry as usize, 16);
    }
}

/// Write cache lines back to memory, for a unit that does not snoop the
/// CPU's caches.
fn flush_lines(vaddr: usize, len: usize) {
    let mut line = vaddr & !63;
    while line < vaddr + len {
        // SAFETY: writes back a cache line of mapped memory; no effect on
        // its contents.
        unsafe { asm!("clflush [{}]", in(reg) line, options(nostack, preserves_flags)) };
        line += 64;
    }
    // SAFETY: orders the flushes before what follows; no other effect.
    unsafe { asm!("mfence", options(nostack, preserves_flags)) };
}

fn bring_up(found: &crate::acpi::DmarUnit) -> Option<Unit> {
    let paddr = found.registers as usize;
    let first = kspace::map_device(paddr, PAGE_SIZE)?;
    // SAFETY: the first page of the unit's registers was just mapped as
    // device memory; the capability registers are read-only.
    let (cap, ecap) = unsafe {
        (
            ((first + CAP) as *const u64).read_volatile(),
            ((first + ECAP) as *const u64).read_volatile(),
        )
    };
    let iotlb = (ecap >> 8 & 0x3FF) as usize * 16;
    let faults = (cap >> 24 & 0x3FF) as usize * 16;
    let fault_count = (cap >> 40 & 0xFF) as usize + 1;
    let len = align_up((iotlb + 16).max(faults + 16 * fault_count), PAGE_SIZE);
    crate::io::reserve(paddr, paddr + len, false);
    let registers = if len > PAGE_SIZE {
        kspace::map_device(paddr, len)?
    } else {
        first
    };
    Some(Unit {
        registers,
        scope: Scope {
            segment: found.segment,
            all: found.all,
            functions: found.functions.clone(),
        },
        root: frame::alloc_zeroed(0)?,
        contexts: alloc::vec![0; 256],
        iotlb,
        faults,
        fault_count,
        write_buffer: cap & 1 << 4 != 0,
        drain: (cap >> 55 & 1) << 49 | (cap >> 54 & 1) << 48,
        depths: cap >> 8 & 0x1F,
        domains: 1 << (4 + 2 * (cap & 7)),
        coherent: ecap & 1 != 0,
    })
}

/// Find the remapping units in the DMAR and switch translation on in each
/// with nothing mapped.
pub(crate) fn init() {
    let Some(dmar) = crate::acpi::table(b"DMAR").and_then(crate::acpi::parse_dmar) else {
        return;
    };
    let units: Vec<Unit> = dmar.units.iter().filter_map(bring_up).collect();
    let levels = if units.iter().all(|unit| unit.depths & 4 != 0) {
        4
    } else if units.iter().all(|unit| unit.depths & 2 != 0) {
        3
    } else {
        crate::warn!("VT-d: the units share no page-table depth; not used");
        return;
    };
    if units.is_empty() {
        return;
    }
    for unit in &units {
        unit.sync(phys_to_virt(unit.root), PAGE_SIZE);
        unit.write64(RTADDR, unit.root as u64);
        unit.command(ROOT_POINTER);
        unit.wait(|unit| unit.read32(GSTS) & ROOT_POINTER != 0);
        unit.flush_write_buffer();
        unit.invalidate_contexts();
        unit.invalidate_iotlb(None);
        unit.command(TRANSLATION);
        unit.wait(|unit| unit.read32(GSTS) & TRANSLATION != 0);
    }
    if !dmar.reserved.is_empty() {
        crate::warn!(
            "VT-d: {} memory regions reserved for devices are not mapped",
            dmar.reserved.len()
        );
    }
    crate::info!(
        "VT-d: {} remapping units, {}-level tables, translation on",
        units.len(),
        levels
    );
    let max_spaces = units
        .iter()
        .map(|unit| unit.domains - 1)
        .min()
        .unwrap_or(0)
        .min(4096);
    let coherent = units.iter().all(|unit| unit.coherent);
    IOMMU.call_once(|| Iommu {
        scopes: units.iter().map(|unit| unit.scope.clone()).collect(),
        units: units.into_iter().map(SpinLock::new).collect(),
        levels,
        max_spaces,
        coherent,
    });
}

/// The depth of the IO page tables, or 0 without an IOMMU.
pub(crate) fn levels() -> usize {
    IOMMU.get().map_or(0, |iommu| iommu.levels)
}

/// How many DMA spaces there can be at once.
pub(crate) fn max_spaces() -> usize {
    IOMMU.get().map_or(0, |iommu| iommu.max_spaces)
}

/// Make page-table writes to `len` bytes at `vaddr` visible to the units.
pub(crate) fn sync(vaddr: usize, len: usize) {
    if IOMMU.get().is_some_and(|iommu| !iommu.coherent) {
        flush_lines(vaddr, len);
    }
}

pub(crate) fn create(id: u16, root: usize) -> Option<Space> {
    Some(Space { id, root })
}

pub(crate) fn destroy(_space: Space) {}

fn with_unit<R>(
    segment: u16,
    requester: u16,
    act: impl FnOnce(&mut Unit, u8, u8) -> R,
) -> Option<R> {
    let iommu = IOMMU.get()?;
    let (bus, devfn) = ((requester >> 8) as u8, requester as u8);
    let index = covering(&iommu.scopes, segment, (bus, devfn >> 3, devfn & 7))?;
    let mut unit = iommu.units[index].lock();
    Some(act(&mut unit, bus, devfn))
}

/// Translate the requests of function `requester` of `segment` through
/// `space`. False if no unit covers it.
pub(crate) fn attach(space: Space, segment: u16, requester: u16) -> bool {
    let levels = levels();
    with_unit(segment, requester, |unit, bus, devfn| {
        let bus = usize::from(bus);
        if unit.contexts[bus] == 0 {
            let Some(table) = frame::alloc_zeroed(0) else {
                return false;
            };
            unit.sync(phys_to_virt(table), PAGE_SIZE);
            unit.contexts[bus] = table;
            unit.write_entry(unit.root, bus, table as u64 | 1, 0);
        }
        // Address width: 2 for four levels, 1 for three.
        let width = if levels == 4 { 2 } else { 1 };
        unit.write_entry(
            unit.contexts[bus],
            usize::from(devfn),
            space.root as u64 | 1,
            width | u64::from(space.id) << 8,
        );
        unit.flush_write_buffer();
        unit.invalidate_contexts();
        unit.invalidate_iotlb(None);
        true
    })
    .unwrap_or(false)
}

/// Stop translating function `requester`'s requests: they are blocked.
pub(crate) fn detach(segment: u16, requester: u16) {
    with_unit(segment, requester, |unit, bus, devfn| {
        let table = unit.contexts[usize::from(bus)];
        if table != 0 {
            unit.write_entry(table, usize::from(devfn), 0, 0);
            unit.flush_write_buffer();
            unit.invalidate_contexts();
            unit.invalidate_iotlb(None);
        }
    });
}

/// Drop what the units cache of `space`'s tables, after pending requests
/// drained.
pub(crate) fn flush(space: Space) {
    if let Some(iommu) = IOMMU.get() {
        for unit in &iommu.units {
            let unit = unit.lock();
            unit.flush_write_buffer();
            unit.invalidate_iotlb(Some(space.id));
        }
    }
}

/// Move the units' fault records to `out`.
pub(crate) fn take_faults(out: &mut Vec<DmaFault>) {
    let Some(iommu) = IOMMU.get() else {
        return;
    };
    for unit in &iommu.units {
        let unit = unit.lock();
        for record in 0..unit.fault_count {
            let offset = unit.faults + 16 * record;
            let high = unit.read64(offset + 8);
            if high & 1 << 63 == 0 {
                continue;
            }
            out.push(DmaFault {
                requester: high as u16,
                address: unit.read64(offset) & !0xFFF,
                write: high & 1 << 62 == 0,
            });
            // The fault bit is cleared by writing it.
            unit.write32(offset + 12, 1 << 31);
        }
        let status = unit.read32(FSTS);
        unit.write32(FSTS, status & 0x7D);
    }
}
