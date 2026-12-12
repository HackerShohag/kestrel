// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! SMMUv3, the IOMMU of Arm machines and of QEMU's `virt` with
//! `iommu=smmuv3`.
//!
//! The SMMU finds each stream (a PCI function, by its requester
//! identifier through the host bridge's `iommu-map`) in a linear stream
//! table. A function in a DMA space has a valid entry that translates its
//! requests at stage 1 through the space's context descriptor: its tables
//! (the CPU's own format, 4 KiB pages, 48-bit addresses) and its ASID.
//! Every other stream has an invalid entry, and its requests are aborted
//! and recorded in the event queue. The SMMU goes on at boot with every
//! entry invalid, so no device reaches memory until the core puts it in a
//! space.
//!
//! Configuration and TLB changes go through the command queue, each batch
//! followed by a `CMD_SYNC` that the core waits for. Only an SMMU that is
//! coherent with the CPU's caches is used.

use alloc::vec::Vec;
use core::arch::asm;

use crate::dma::DmaFault;
use crate::mm::{PAGE_SIZE, frame, kspace, phys_to_virt};
use crate::sync::{Once, SpinLock};

const IDR0: usize = 0x00;
const IDR1: usize = 0x04;
const IDR5: usize = 0x14;
const CR0: usize = 0x20;
const CR0ACK: usize = 0x24;
const CR1: usize = 0x28;
const CR2: usize = 0x2C;
const STRTAB_BASE: usize = 0x80;
const STRTAB_BASE_CFG: usize = 0x88;
const CMDQ_BASE: usize = 0x90;
const CMDQ_PROD: usize = 0x98;
const CMDQ_CONS: usize = 0x9C;
const EVENTQ_BASE: usize = 0xA0;
const EVENTQ_PROD: usize = 0x100A8;
const EVENTQ_CONS: usize = 0x100AC;
const REGISTERS: usize = 0x20000;

const SMMU_ENABLE: u32 = 1 << 0;
const EVENTQ_ENABLE: u32 = 1 << 2;
const CMDQ_ENABLE: u32 = 1 << 3;
/// Read-allocate hint in the base registers.
const READ_ALLOCATE: u64 = 1 << 62;

const CMDQ_LOG2: u32 = 8;
const EVENTQ_LOG2: u32 = 7;
/// The stream table covers this many bits of stream identifier: buses 0
/// to 15.
const STREAM_BITS: u32 = 12;

const CFGI_STE: u64 = 0x03;
const CFGI_ALL: u64 = 0x04;
const TLBI_NH_ASID: u64 = 0x11;
const TLBI_NSNH_ALL: u64 = 0x30;
const SYNC: u64 = 0x46;

/// Stage-1 descriptors in the CPU's format: valid and table or page.
pub(crate) const ADDRESS_MASK: u64 = 0x0000_FFFF_FFFF_F000;

pub(crate) fn table_entry(paddr: usize) -> u64 {
    paddr as u64 | 0b11
}

pub(crate) fn leaf_entry(paddr: usize, writable: bool) -> u64 {
    // Access flag, inner shareable, attribute 0 (write-back memory), never
    // executable; read and write at any level, or read only.
    let access = if writable { 0b01 << 6 } else { 0b11 << 6 };
    paddr as u64 | 0b11 | 1 << 10 | 0b11 << 8 | access | 1 << 53 | 1 << 54
}

/// A DMA space as the hardware knows it: its ASID and its context
/// descriptor.
#[derive(Clone, Copy)]
pub(crate) struct Space {
    asid: u16,
    descriptor: usize,
}

struct Smmu {
    registers: usize,
    streams: usize,
    commands: usize,
    events: usize,
    command_index: u32,
    event_index: u32,
    map: StreamMap,
    output_size: u64,
    asids: usize,
    stream_bits: u32,
}

static SMMU: Once<SpinLock<Smmu>> = Once::new();
static ASIDS: Once<usize> = Once::new();

const PATIENCE: usize = 100_000_000;

/// Make memory writes visible to the SMMU before what follows.
fn barrier() {
    // SAFETY: a barrier has no effect besides ordering.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) }
}

impl Smmu {
    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: the offset is one of the SMMU's registers, inside the
        // range mapped for them as device memory.
        unsafe { ((self.registers + offset) as *const u32).read_volatile() }
    }

    fn write32(&self, offset: usize, value: u32) {
        // SAFETY: as in `read32`. The SMMU only changes how devices reach
        // memory, as this module directs it.
        unsafe { ((self.registers + offset) as *mut u32).write_volatile(value) }
    }

    fn write64(&self, offset: usize, value: u64) {
        // SAFETY: as in `write32`.
        unsafe { ((self.registers + offset) as *mut u64).write_volatile(value) }
    }

    fn wait(&self, done: impl Fn(&Smmu) -> bool) {
        for _ in 0..PATIENCE {
            if done(self) {
                return;
            }
            core::hint::spin_loop();
        }
        panic!("the SMMU does not respond");
    }

    fn control(&self, value: u32) {
        self.write32(CR0, value);
        self.wait(|smmu| smmu.read32(CR0ACK) == value);
    }

    /// Queue `commands` followed by a sync, and wait until the SMMU has
    /// carried them out.
    fn submit(&mut self, commands: &[[u64; 2]]) {
        let mask = (1 << CMDQ_LOG2) - 1;
        for command in commands.iter().chain(&[[SYNC, 0]]) {
            let entry = (phys_to_virt(self.commands) + 16 * (self.command_index & mask) as usize)
                as *mut u64;
            // SAFETY: the entry is inside the command queue's frame, which
            // only this module writes, under the lock; the SMMU reads it
            // once the producer index passes it.
            unsafe {
                entry.write_volatile(command[0]);
                entry.add(1).write_volatile(command[1]);
            }
            // Index and wrap bit.
            self.command_index = (self.command_index + 1) & ((2 << CMDQ_LOG2) - 1);
        }
        barrier();
        self.write32(CMDQ_PROD, self.command_index);
        let index = self.command_index;
        self.wait(|smmu| {
            let consumer = smmu.read32(CMDQ_CONS);
            assert!(consumer >> 24 & 0x7F == 0, "the SMMU refused a command");
            consumer & ((2 << CMDQ_LOG2) - 1) == index
        });
    }

    fn stream(&self, requester: u16) -> Option<u32> {
        let requester = u32::from(requester);
        let stream = if self.map.is_empty() {
            requester
        } else {
            self.map
                .iter()
                .find(|&&(base, _, count)| requester >= base && requester - base < count)
                .map(|&(base, stream, _)| stream + (requester - base))?
        };
        (stream < 1 << self.stream_bits).then_some(stream)
    }

    fn write_entry(&self, stream: u32, entry: [u64; 8]) {
        let at = (phys_to_virt(self.streams) + 64 * stream as usize) as *mut u64;
        // SAFETY: the entry is inside the stream table, which only this
        // module writes, under the lock. The valid bit is in the first
        // word, written last; the SMMU is told with CFGI_STE afterwards.
        unsafe {
            for (index, &word) in entry.iter().enumerate().skip(1) {
                at.add(index).write_volatile(word);
            }
            at.write_volatile(entry[0]);
        }
        barrier();
    }
}

/// A host bridge's `iommu-map`: (requester base, stream base, count).
type StreamMap = Vec<(u32, u32, u32)>;

/// The SMMU's registers and the stream map of the host bridge behind it.
fn find() -> Option<(usize, StreamMap)> {
    let tree = crate::boot::device_tree()?;
    let node = tree
        .compatible("arm,smmu-v3")
        .filter(|node| node.is_enabled())?;
    let (base, _) = node.reg().next()?;
    let phandle = node.u32("phandle");
    let mut map = Vec::new();
    if let Some(bridge) = tree.compatible("pci-host-ecam-generic") {
        let cells: Vec<u32> = bridge.cells("iommu-map").collect();
        for entry in cells.as_chunks::<4>().0 {
            if Some(entry[1]) == phandle {
                map.push((entry[0], entry[2], entry[3]));
            }
        }
    }
    Some((base as usize, map))
}

/// Find the SMMU in the device tree and switch it on with every stream
/// blocked.
pub(crate) fn init() {
    let Some((base, map)) = find() else {
        super::smmuv2::report();
        return;
    };
    crate::io::reserve(base, base + REGISTERS, false);
    let Some(registers) = kspace::map_device(base, REGISTERS) else {
        return;
    };
    let order = (64usize << STREAM_BITS).div_ceil(PAGE_SIZE).ilog2() as usize;
    let (Some(streams), Some(commands), Some(events)) = (
        frame::alloc_zeroed(order),
        frame::alloc_zeroed(0),
        frame::alloc_zeroed(0),
    ) else {
        crate::warn!("SMMU: no memory for its tables");
        return;
    };
    let mut smmu = Smmu {
        registers,
        streams,
        commands,
        events,
        command_index: 0,
        event_index: 0,
        map,
        output_size: 0,
        asids: 0,
        stream_bits: 0,
    };
    let (idr0, idr1, idr5) = (smmu.read32(IDR0), smmu.read32(IDR1), smmu.read32(IDR5));
    let stage1 = idr0 & 1 << 1 != 0;
    let aarch64 = idr0 >> 2 & 3 >= 2;
    let coherent = idr0 & 1 << 4 != 0;
    let granule = idr5 & 1 << 4 != 0;
    if !(stage1 && aarch64 && coherent && granule)
        || idr1 >> 21 & 0x1F < CMDQ_LOG2
        || idr1 >> 16 & 0x1F < EVENTQ_LOG2
    {
        crate::warn!(
            "SMMU: lacks stage 1, AArch64 tables, 4 KiB pages, queues or coherency; not used"
        );
        return;
    }
    let stream_bits = (idr1 & 0x3F).min(STREAM_BITS);
    smmu.stream_bits = stream_bits;
    smmu.output_size = u64::from(idr5 & 7).min(5);
    smmu.asids = if idr0 & 1 << 12 != 0 { 1 << 16 } else { 1 << 8 };

    smmu.control(0);
    // Queues and tables are write-back cacheable and inner shareable.
    smmu.write32(CR1, 1 | 1 << 2 | 3 << 4 | 1 << 6 | 1 << 8 | 3 << 10);
    // Report invalid stream identifiers; ignore broadcast TLB maintenance.
    smmu.write32(CR2, 1 << 1 | 1 << 2);
    smmu.write64(STRTAB_BASE, streams as u64 | READ_ALLOCATE);
    smmu.write32(STRTAB_BASE_CFG, stream_bits);
    smmu.write64(
        CMDQ_BASE,
        commands as u64 | READ_ALLOCATE | u64::from(CMDQ_LOG2),
    );
    smmu.write32(CMDQ_PROD, 0);
    smmu.write32(CMDQ_CONS, 0);
    smmu.write64(
        EVENTQ_BASE,
        events as u64 | READ_ALLOCATE | u64::from(EVENTQ_LOG2),
    );
    smmu.write32(EVENTQ_PROD, 0);
    smmu.write32(EVENTQ_CONS, 0);
    barrier();
    smmu.control(CMDQ_ENABLE | EVENTQ_ENABLE);
    smmu.submit(&[[CFGI_ALL, 31], [TLBI_NSNH_ALL, 0]]);
    smmu.control(CMDQ_ENABLE | EVENTQ_ENABLE | SMMU_ENABLE);
    crate::info!(
        "SMMU: {} stream identifier bits, translation on",
        stream_bits
    );
    ASIDS.call_once(|| smmu.asids - 1);
    SMMU.call_once(|| SpinLock::new(smmu));
}

/// The depth of the IO page tables, or 0 without an IOMMU.
pub(crate) fn levels() -> usize {
    if SMMU.get().is_some() { 4 } else { 0 }
}

/// How many DMA spaces there can be at once.
pub(crate) fn max_spaces() -> usize {
    ASIDS.get().map_or(0, |&asids| asids.min(4096))
}

/// Make page-table writes visible to the SMMU. It is coherent, so the
/// barrier before each command is enough.
pub(crate) fn sync(_vaddr: usize, _len: usize) {}

/// The context descriptor of a space with ASID `id` and tables at `root`.
pub(crate) fn create(id: u16, root: usize) -> Option<Space> {
    let smmu = SMMU.get()?.lock();
    let descriptor = frame::alloc_zeroed(0)?;
    // 48-bit input addresses (T0SZ 16) with 4 KiB pages, tables walked
    // write-back and inner shareable; no second table; valid; output size;
    // AArch64; record faults and abort the request; the ASID.
    let word0 = 16
        | 1 << 8
        | 1 << 10
        | 3 << 12
        | 1 << 30
        | 1 << 31
        | smmu.output_size << 32
        | 1 << 41
        | 1 << 45
        | 1 << 46
        | u64::from(id) << 48;
    let at = phys_to_virt(descriptor) as *mut u64;
    // SAFETY: the frame was just allocated for the descriptor; only this
    // module writes it. Attribute 0 of the memory attribute word is
    // write-back memory.
    unsafe {
        at.add(1).write_volatile(root as u64);
        at.add(3).write_volatile(0xFF);
        at.write_volatile(word0);
    }
    barrier();
    Some(Space {
        asid: id,
        descriptor,
    })
}

/// Free a space's descriptor. No stream may use it any more.
pub(crate) fn destroy(space: Space) {
    // SAFETY: the descriptor belongs to the space, which no stream table
    // entry names any more and whose TLB entries are gone (`flush`).
    unsafe { frame::free(space.descriptor, 0) };
}

/// Translate the requests of function `requester` through `space`. False
/// if the SMMU does not reach it.
pub(crate) fn attach(space: Space, _segment: u16, requester: u16) -> bool {
    let Some(smmu) = SMMU.get() else {
        return false;
    };
    let mut smmu = smmu.lock();
    let Some(stream) = smmu.stream(requester) else {
        return false;
    };
    // Valid, stage 1 translates and stage 2 bypasses, one descriptor;
    // descriptors fetched write-back and inner shareable.
    let entry = [
        1 | 0b101 << 1 | space.descriptor as u64,
        1 << 2 | 1 << 4 | 3 << 6,
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    smmu.write_entry(stream, entry);
    smmu.submit(&[
        configure(stream),
        [TLBI_NH_ASID | u64::from(space.asid) << 48, 0],
    ]);
    true
}

/// The command that makes the SMMU read stream `stream`'s entry again
/// (the entry alone: leaf).
fn configure(stream: u32) -> [u64; 2] {
    [CFGI_STE | u64::from(stream) << 32, 1]
}

/// Block function `requester`'s requests again.
pub(crate) fn detach(_segment: u16, requester: u16) {
    let Some(smmu) = SMMU.get() else {
        return;
    };
    let mut smmu = smmu.lock();
    if let Some(stream) = smmu.stream(requester) {
        smmu.write_entry(stream, [0; 8]);
        smmu.submit(&[configure(stream)]);
    }
}

/// Drop what the SMMU caches of `space`'s tables.
pub(crate) fn flush(space: Space) {
    if let Some(smmu) = SMMU.get() {
        smmu.lock()
            .submit(&[[TLBI_NH_ASID | u64::from(space.asid) << 48, 0]]);
    }
}

/// Move the event queue's fault records to `out`.
pub(crate) fn take_faults(out: &mut Vec<DmaFault>) {
    let Some(smmu) = SMMU.get() else {
        return;
    };
    let mut smmu = smmu.lock();
    let wrap = (2u32 << EVENTQ_LOG2) - 1;
    let mask = (1u32 << EVENTQ_LOG2) - 1;
    let producer = smmu.read32(EVENTQ_PROD);
    while smmu.event_index != producer & wrap {
        let at =
            (phys_to_virt(smmu.events) + 32 * (smmu.event_index & mask) as usize) as *const u64;
        // SAFETY: the record is inside the event queue's frame, written by
        // the SMMU before it moved the producer index past it.
        let (word0, word1, address) = unsafe {
            (
                at.read_volatile(),
                at.add(1).read_volatile(),
                at.add(2).read_volatile(),
            )
        };
        let stream = (word0 >> 32) as u32;
        let requester = smmu
            .map
            .iter()
            .find(|&&(_, base, count)| stream >= base && stream - base < count)
            .map_or(stream, |&(requester, base, _)| requester + (stream - base));
        let translation = (0x10..=0x13).contains(&(word0 & 0xFF));
        out.push(DmaFault {
            requester: requester as u16,
            address: if translation { address & !0xFFF } else { 0 },
            write: translation && word1 >> 35 & 1 == 0,
        });
        smmu.event_index = (smmu.event_index + 1) & wrap;
    }
    // Acknowledge an overflow along with the records read.
    let index = smmu.event_index | (producer & 1 << 31);
    smmu.write32(EVENTQ_CONS, index);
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

/// Whether the core keeps `stream` for a device of its own.
pub(crate) fn reserved(_stream: crate::dma::Stream) -> bool {
    false
}
