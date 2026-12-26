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
//! Interrupts are remapped too. Without that, a device write to the
//! interrupt window (`0xFEEx_xxxx`) is not translated but delivered as an
//! interrupt, any vector to any CPU, and a driver chooses where its device
//! writes: it could send vectors 16 to 31 to exception handlers that
//! expect an error code on the stack. With remapping on and the
//! compatibility format off, every interrupt request is looked up in the
//! core's table ([`set_entry`]) and blocked, and recorded, when the entry
//! is missing or names another requester. A unit that cannot remap
//! interrupts, or lacks the queued invalidation that remapping needs, is
//! not used: without it no function may master the bus.
//!
//! Invalidations go through the queued invalidation interface, the only
//! one that reaches the interrupt entry cache.
//!
//! Not used: the memory the firmware reserves for devices (RMRR). On a PC
//! with such regions the devices that use them (USB keyboards in legacy
//! mode, integrated graphics scanning out the firmware's framebuffer) lose
//! that memory.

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
const FSTS: usize = 0x34;
const IQT: usize = 0x88;
const IQA: usize = 0x90;
const IRTA: usize = 0xB8;

const TRANSLATION: u32 = 1 << 31;
const ROOT_POINTER: u32 = 1 << 30;
const WRITE_BUFFER: u32 = 1 << 27;
const QUEUED_INVALIDATION: u32 = 1 << 26;
const INTERRUPT_REMAPPING: u32 = 1 << 25;
const INTERRUPT_TABLE_POINTER: u32 = 1 << 24;
/// Extended capabilities: queued invalidation, interrupt remapping,
/// 32-bit (x2APIC) interrupt destinations.
const ECAP_QI: u64 = 1 << 1;
const ECAP_IR: u64 = 1 << 3;
const ECAP_EIM: u64 = 1 << 4;
/// The fault status bit of a queue error: a descriptor the unit refused.
const QUEUE_ERROR: u32 = 1 << 4;
/// Status bits a command write has to repeat to keep them: translation,
/// queued invalidation, interrupt remapping, compatibility interrupts.
const PERSISTENT: u32 = 1 << 31 | 1 << 26 | 1 << 25 | 1 << 23;
/// Descriptors of the invalidation queue (128 bits each, low word
/// first): context cache, IOTLB, interrupt entry cache, and a wait that
/// writes a status word when everything before it is done.
const INVALIDATE_CONTEXTS: u64 = 1 | 1 << 4;
const INVALIDATE_IOTLB: u64 = 2;
const INVALIDATE_INTERRUPT_ENTRY: u64 = 4 | 1 << 4;
const WAIT_WITH_STATUS: u64 = 5 | 1 << 5 | 1 << 6;
/// A one-page queue: 256 descriptors.
const QUEUE_LEN: usize = PAGE_SIZE / 16;

/// Entries of the interrupt remapping table: one page of 16-byte entries.
pub(crate) const INTERRUPT_ENTRIES: usize = PAGE_SIZE / 16;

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
    /// The invalidation queue (a frame), the next descriptor's index, the
    /// word wait descriptors write (a frame) and the last value written.
    queue: usize,
    tail: usize,
    status: usize,
    sequence: u32,
    /// Interrupt destinations as 32-bit x2APIC identifiers.
    x2apic: bool,
    /// The context table of each bus, or 0.
    contexts: Vec<usize>,
    /// Offset of the first fault record.
    faults: usize,
    fault_count: usize,
    write_buffer: bool,
    /// The drain bits an IOTLB invalidation descriptor may carry.
    drain: u64,
    /// Supported page-table depths: bit 1 three levels, bit 2 four.
    depths: u64,
    domains: usize,
    coherent: bool,
}

/// The interrupt remapping table, which every unit shares, and which of
/// its entries are in use.
struct InterruptTable {
    table: usize,
    used: [bool; INTERRUPT_ENTRIES],
}

struct Iommu {
    /// The scopes of the units, which do not change, outside their locks.
    scopes: Vec<Scope>,
    units: Vec<SpinLock<Unit>>,
    /// Taken before a unit's lock, never after.
    interrupts: SpinLock<InterruptTable>,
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

    /// Queue `descriptor` and a wait behind it, and return when the unit
    /// has carried both out.
    fn invalidate(&mut self, descriptor: [u64; 2]) {
        self.sequence = self.sequence.wrapping_add(1);
        let wait = [
            WAIT_WITH_STATUS | u64::from(self.sequence) << 32,
            self.status as u64,
        ];
        for words in [descriptor, wait] {
            let slot = (phys_to_virt(self.queue) + self.tail * 16) as *mut u64;
            // SAFETY: the queue is a frame this unit allocated, in the
            // direct map, and `tail` is below `QUEUE_LEN`. The unit reads
            // only the slots between its head and the tail written below,
            // and every earlier submission has completed, so it reads none
            // of these now.
            unsafe {
                slot.write_volatile(words[0]);
                slot.add(1).write_volatile(words[1]);
            }
            self.sync(slot as usize, 16);
            self.tail = (self.tail + 1) % QUEUE_LEN;
        }
        self.write64(IQT, (self.tail * 16) as u64);
        let status = phys_to_virt(self.status) as *const u32;
        let sequence = self.sequence;
        self.wait(|unit| {
            if !unit.coherent {
                flush_lines(status as usize, 4);
            }
            // SAFETY: the status word is in a frame this unit allocated,
            // in the direct map; the unit writes it with the wait
            // descriptor.
            if unsafe { status.read_volatile() } == sequence {
                return true;
            }
            // Only then: reading a register is slow, very much so in a
            // virtual machine, and a unit that found an error does not get
            // to the wait descriptor.
            if unit.read32(FSTS) & QUEUE_ERROR != 0 {
                panic!("VT-d refused an invalidation descriptor");
            }
            false
        });
    }

    fn invalidate_contexts(&mut self) {
        // Global invalidation.
        self.invalidate([INVALIDATE_CONTEXTS, 0]);
    }

    /// Invalidate the IOTLB, for one domain or all, after pending requests
    /// that used it have drained.
    fn invalidate_iotlb(&mut self, domain: Option<u16>) {
        let granularity = match domain {
            None => 1 << 4,
            Some(id) => 2 << 4 | u64::from(id) << 16,
        };
        self.invalidate([INVALIDATE_IOTLB | granularity | self.drain, 0]);
    }

    /// Make the unit forget what it cached of interrupt table entry
    /// `index`.
    fn invalidate_interrupt_entry(&mut self, index: usize) {
        self.invalidate([INVALIDATE_INTERRUPT_ENTRY | (index as u64) << 32, 0]);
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

fn bring_up(found: &crate::acpi::DmarUnit, x2apic: bool) -> Option<Unit> {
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
    if ecap & ECAP_QI == 0 || ecap & ECAP_IR == 0 {
        crate::warn!(
            "VT-d: the unit at {:#x} cannot remap interrupts; not used",
            paddr
        );
        return None;
    }
    if x2apic && ecap & ECAP_EIM == 0 {
        crate::warn!(
            "VT-d: the unit at {:#x} cannot reach x2APIC identifiers; not used",
            paddr
        );
        return None;
    }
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
        queue: frame::alloc_zeroed(0)?,
        tail: 0,
        status: frame::alloc_zeroed(0)?,
        sequence: 0,
        x2apic,
        contexts: alloc::vec![0; 256],
        faults,
        fault_count,
        write_buffer: cap & 1 << 4 != 0,
        // Drain reads (bit 7) and writes (bit 6) where the unit can.
        drain: (cap >> 55 & 1) << 7 | (cap >> 54 & 1) << 6,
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
    let x2apic = super::apic::x2apic();
    if dmar.units.is_empty() {
        return;
    }
    let units: Vec<Unit> = dmar
        .units
        .iter()
        .filter_map(|found| bring_up(found, x2apic))
        .collect();
    // Remapping is all or nothing: a unit left out would let its devices
    // send compatibility-format interrupts.
    if units.len() != dmar.units.len() {
        crate::warn!("VT-d: not every unit can be used; DMA stays off");
        return;
    }
    let levels = if units.iter().all(|unit| unit.depths & 4 != 0) {
        4
    } else if units.iter().all(|unit| unit.depths & 2 != 0) {
        3
    } else {
        crate::warn!("VT-d: the units share no page-table depth; not used");
        return;
    };
    let Some(table) = frame::alloc_zeroed(0) else {
        return;
    };
    let mut units = units;
    for unit in &mut units {
        unit.sync(phys_to_virt(unit.root), PAGE_SIZE);
        unit.sync(phys_to_virt(table), PAGE_SIZE);
        unit.write64(RTADDR, unit.root as u64);
        unit.command(ROOT_POINTER);
        unit.wait(|unit| unit.read32(GSTS) & ROOT_POINTER != 0);
        unit.flush_write_buffer();
        // A one-page queue of 128-bit descriptors.
        unit.write64(IQT, 0);
        unit.write64(IQA, unit.queue as u64);
        unit.command(QUEUED_INVALIDATION);
        unit.wait(|unit| unit.read32(GSTS) & QUEUED_INVALIDATION != 0);
        unit.invalidate_contexts();
        unit.invalidate_iotlb(None);
        // The interrupt table, 2^(7 + 1) entries, x2APIC destinations if
        // the CPUs use them. Compatibility-format interrupts stay off.
        let extended = if unit.x2apic { 1 << 11 } else { 0 };
        unit.write64(IRTA, table as u64 | extended | 7);
        unit.command(INTERRUPT_TABLE_POINTER);
        unit.wait(|unit| unit.read32(GSTS) & INTERRUPT_TABLE_POINTER != 0);
        // Global invalidation of the interrupt entry cache.
        unit.invalidate([4, 0]);
        unit.command(INTERRUPT_REMAPPING);
        unit.wait(|unit| unit.read32(GSTS) & INTERRUPT_REMAPPING != 0);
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
        "VT-d: {} remapping units, {}-level tables, translation and interrupt remapping on",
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
        interrupts: SpinLock::new(InterruptTable {
            table,
            used: [false; INTERRUPT_ENTRIES],
        }),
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

/// Whether devices snoop the CPU caches: on x86 they always do.
pub(crate) fn coherent() -> bool {
    true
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
            let mut unit = unit.lock();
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

/// Whether interrupts are remapped: then every interrupt a device or an
/// I/O APIC sends needs an entry made with [`set_entry`].
pub(crate) fn remapping() -> bool {
    IOMMU.get().is_some()
}

/// Reserve an entry of the interrupt remapping table. `None` when all are
/// taken or nothing is remapped.
pub(crate) fn allocate_entry() -> Option<usize> {
    let iommu = IOMMU.get()?;
    let mut interrupts = iommu.interrupts.lock();
    let index = interrupts.used.iter().position(|used| !used)?;
    interrupts.used[index] = true;
    Some(index)
}

/// What a remapped interrupt becomes.
pub(crate) struct Remap {
    pub(crate) vector: u8,
    pub(crate) apic_id: u32,
    pub(crate) level_triggered: bool,
    /// The requester the entry accepts (bus, device and function), or
    /// `None` for any.
    pub(crate) source: Option<u16>,
}

/// Fill entry `index` (from [`allocate_entry`]) with `remap`, or empty it
/// with `None`, so that requests naming it are blocked.
pub(crate) fn set_entry(index: usize, remap: Option<Remap>) {
    let Some(iommu) = IOMMU.get() else {
        return;
    };
    let interrupts = iommu.interrupts.lock();
    assert!(
        interrupts.used[index],
        "interrupt entry {index} is not allocated"
    );
    let x2apic = super::apic::x2apic();
    let (low, high) = match remap {
        None => (0, 0),
        Some(remap) => {
            let destination = if x2apic {
                u64::from(remap.apic_id)
            } else {
                u64::from(remap.apic_id & 0xFF) << 8
            };
            // Present, physical destination, fixed delivery, remapped
            // format.
            let low = 1
                | u64::from(remap.level_triggered) << 4
                | u64::from(remap.vector) << 16
                | destination << 32;
            // Requester checked in full (all 16 bits), or not at all.
            let high = remap.source.map_or(0, |source| u64::from(source) | 1 << 18);
            (low, high)
        }
    };
    let entry = (phys_to_virt(interrupts.table) + index * 16) as *mut u64;
    // SAFETY: the table is a frame allocated for it, in the direct map, and
    // `index` is below `INTERRUPT_ENTRIES` (it indexed `used`). The present
    // bit is in `low`: an entry being filled is written high word first, an
    // entry being emptied low word first, so the unit never sees a present
    // entry with half of it written.
    unsafe {
        if low & 1 != 0 {
            entry.add(1).write_volatile(high);
            entry.write_volatile(low);
        } else {
            entry.write_volatile(low);
            entry.add(1).write_volatile(high);
        }
    }
    sync(entry as usize, 16);
    for unit in &iommu.units {
        unit.lock().invalidate_interrupt_entry(index);
    }
}

/// Give back entry `index`, emptying it first.
pub(crate) fn free_entry(index: usize) {
    set_entry(index, None);
    if let Some(iommu) = IOMMU.get() {
        iommu.interrupts.lock().used[index] = false;
    }
}

/// The device tree phandle of the IOMMU whose streams the core drives, if
/// it drives one that devices name in `iommus`.
pub(crate) fn phandle() -> Option<u32> {
    None
}

/// Translate `streams` through `space`. False if this IOMMU has no
/// streams.
pub(crate) fn attach_streams(_space: Space, _streams: &[crate::dma::Stream]) -> bool {
    false
}

/// Block `streams` again.
pub(crate) fn detach_streams(_streams: &[crate::dma::Stream]) {}

/// Devices the boot loader left reaching memory that must keep doing so:
/// none that the IOMMU sees by streams.
pub(crate) fn boot_masters() -> alloc::vec::Vec<crate::dma::BootMaster> {
    alloc::vec::Vec::new()
}

/// Nothing the boot loader left needs blocking: PCI enumeration stopped
/// every function from mastering the bus.
pub(crate) fn seal() {}
