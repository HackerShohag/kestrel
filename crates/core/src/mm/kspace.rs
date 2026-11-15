// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The kernel address space.
//!
//! Built once on the boot CPU to replace the loader's tables:
//! - the direct map of physical memory at `PHYS_MAP_BASE` (2 MiB pages,
//!   writable, never executable),
//! - the kernel image at its link address with text read-execute, read-only
//!   data read-only and data read-write.
//!
//! - a virtual area for kernel stacks (and later device memory), filled in
//!   on demand.
//!
//! The loader's identity mapping of low memory is not carried over.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use kestrel_bootinfo::{BootInfo, MemoryKind};

use super::page_table::{ENTRIES, Mapper, PageSize, PteFlags, TableAccess, Translation};
use super::{PAGE_SIZE, align_down, align_up, frame, phys_to_virt};
use crate::arch;
use crate::sync::SpinLock;

unsafe extern "C" {
    static __text_start: u8;
    static __text_end: u8;
    static __rodata_start: u8;
    static __rodata_end: u8;
    static __data_start: u8;
    static __data_end: u8;
}

/// Page-table frames come from the frame pool and are reached through the
/// direct map.
pub(crate) struct DirectMap;

// SAFETY: `alloc_table` returns a zeroed frame that the pool has handed to
// nobody else, and every such frame, like every table of the kernel address
// space and of user address spaces, lies inside the direct map. Every
// mapper is kept behind a lock, so each has a single writer.
unsafe impl TableAccess for DirectMap {
    fn alloc_table(&mut self) -> Option<usize> {
        frame::alloc_zeroed(0)
    }

    fn table(&self, paddr: usize) -> *mut [u64; ENTRIES] {
        phys_to_virt(paddr) as *mut [u64; ENTRIES]
    }
}

static KERNEL: SpinLock<Option<Mapper<DirectMap>>> = SpinLock::new(None);

const GIB: usize = 1 << 30;

/// Start of the virtual area for kernel stacks and device memory. It has a
/// top-level table entry of its own.
const VIRT_AREA_BASE: usize = 0xFFFF_C000_0000_0000;
const VIRT_AREA_END: usize = VIRT_AREA_BASE + (1 << 39);

/// How device registers are mapped: uncached, never executable.
const DEVICE_FLAGS: PteFlags = PteFlags::WRITABLE
    .union(PteFlags::GLOBAL)
    .union(PteFlags::NO_EXECUTE)
    .union(PteFlags::NO_CACHE);

/// Next unused address in the virtual area. Addresses are never reused.
static VIRT_NEXT: AtomicUsize = AtomicUsize::new(VIRT_AREA_BASE);
/// Physical address of the kernel's top-level table.
static ROOT: AtomicUsize = AtomicUsize::new(0);

fn map_image(
    mapper: &mut Mapper<DirectMap>,
    info: &BootInfo,
    start: usize,
    end: usize,
    flags: PteFlags,
) {
    let paddr = info.kernel_phys_base as usize + (start - info.kernel_virt_base as usize);
    mapper
        .map_range(
            start,
            paddr,
            end - start,
            PageSize::Size4K,
            flags | PteFlags::GLOBAL,
        )
        .expect("mapping the kernel image");
}

/// Map physical range `start..end` into the direct map, with 2 MiB pages
/// where the range allows and 4 KiB pages at its ragged ends.
fn map_direct(mapper: &mut Mapper<DirectMap>, start: usize, end: usize) {
    const LARGE: usize = 2 << 20;
    let flags = PteFlags::WRITABLE | PteFlags::GLOBAL | PteFlags::NO_EXECUTE;
    let large_start = align_up(start, LARGE).min(end);
    let large_end = align_down(end, LARGE).max(large_start);
    let pieces = [
        (start, large_start, PageSize::Size4K),
        (large_start, large_end, PageSize::Size2M),
        (large_end, end, PageSize::Size4K),
    ];
    for (from, to, size) in pieces {
        if from < to {
            mapper
                .map_range(phys_to_virt(from), from, to - from, size, flags)
                .expect("mapping physical memory");
        }
    }
}

/// Build the kernel address space and switch to it.
pub(crate) fn init(info: &BootInfo) {
    let mut mapper = Mapper::new(DirectMap).expect("no memory for the kernel page table");

    assert!((info.phys_map_len as usize).is_multiple_of(GIB));
    if arch::DIRECT_MAP_RAM_ONLY {
        let ram = crate::boot::memory_regions().iter().filter(|region| {
            region.kind == MemoryKind::USABLE || region.kind == MemoryKind::LOADER
        });
        for region in ram {
            let end = (region.end() as usize).min(info.phys_map_len as usize);
            map_direct(&mut mapper, region.start as usize, end);
        }
    } else {
        map_direct(&mut mapper, 0, info.phys_map_len as usize);
    }

    // SAFETY: the linker script defines these symbols; only their addresses
    // are taken, the bytes behind them are never read through these names.
    #[allow(unused_unsafe)]
    let (text, rodata, data) = unsafe {
        (
            (
                &raw const __text_start as usize,
                &raw const __text_end as usize,
            ),
            (
                &raw const __rodata_start as usize,
                &raw const __rodata_end as usize,
            ),
            (
                &raw const __data_start as usize,
                &raw const __data_end as usize,
            ),
        )
    };
    assert!(text.0 % PAGE_SIZE == 0 && rodata.0 % PAGE_SIZE == 0 && data.0 % PAGE_SIZE == 0);
    map_image(&mut mapper, info, text.0, text.1, PteFlags::NONE);
    map_image(&mut mapper, info, rodata.0, rodata.1, PteFlags::NO_EXECUTE);
    map_image(
        &mut mapper,
        info,
        data.0,
        data.1,
        PteFlags::WRITABLE | PteFlags::NO_EXECUTE,
    );

    mapper
        .ensure_top_level(VIRT_AREA_BASE)
        .expect("no memory for the kernel virtual area");
    ROOT.store(mapper.root(), Ordering::Release);

    // A console with memory-mapped registers has been reached through the
    // loader's tables so far; give it a place in these.
    let console = arch::serial::device().map(|paddr| {
        let vaddr = alloc_virt(1).expect("the kernel virtual area is empty");
        mapper
            .map_range(vaddr, paddr, PAGE_SIZE, PageSize::Size4K, DEVICE_FLAGS)
            .expect("mapping the console");
        vaddr
    });

    // SAFETY: the new tables map the kernel image at the addresses it is
    // running from and the whole direct map, which holds the current stack,
    // the boot info and the frame metadata, all at unchanged addresses.
    unsafe { arch::set_kernel_root(mapper.root()) };
    // Nothing may be printed between the switch and this.
    if let Some(vaddr) = console {
        arch::serial::relocate(vaddr);
    }
    *KERNEL.lock() = Some(mapper);
}

/// Look up `vaddr` in the kernel address space.
pub fn translate(vaddr: usize) -> Option<Translation> {
    KERNEL.lock().as_ref()?.translate(vaddr)
}

/// Physical address of the kernel's top-level page table.
pub(crate) fn root() -> usize {
    ROOT.load(Ordering::Acquire)
}

/// Reserve `pages` pages of the kernel virtual area.
fn alloc_virt(pages: usize) -> Option<usize> {
    let len = pages * PAGE_SIZE;
    let start = VIRT_NEXT.fetch_add(len, Ordering::Relaxed);
    (start < VIRT_AREA_END && len <= VIRT_AREA_END - start).then_some(start)
}

/// Frame-pool order of a kernel stack: 64 KiB.
const STACK_ORDER: usize = 4;
/// Size of a kernel stack in bytes.
pub(crate) const STACK_SIZE: usize = PAGE_SIZE << STACK_ORDER;

/// Stacks whose owner is gone, ready for reuse. They stay mapped, so no
/// other CPU can hold a stale translation for a reused address.
static STACK_CACHE: SpinLock<Vec<usize>> = SpinLock::new(Vec::new());

/// A kernel stack with an unmapped guard page below it.
///
/// The guard page is what keeps unbounded recursion in safe code from
/// overwriting other memory: running off the stack faults instead.
pub(crate) struct KStack {
    /// Lowest mapped address.
    base: usize,
}

impl KStack {
    /// Take a stack from the cache or map a new one.
    pub(crate) fn new() -> Option<Self> {
        if let Some(base) = STACK_CACHE.lock().pop() {
            return Some(Self { base });
        }
        // One page of address space is left unmapped below the stack.
        let base = alloc_virt(1 + (1 << STACK_ORDER))? + PAGE_SIZE;
        let paddr = frame::alloc(STACK_ORDER)?;
        let mapped = KERNEL.lock().as_mut()?.map_range(
            base,
            paddr,
            STACK_SIZE,
            PageSize::Size4K,
            PteFlags::WRITABLE | PteFlags::GLOBAL | PteFlags::NO_EXECUTE,
        );
        if mapped.is_err() {
            // The address range is abandoned; a partial mapping in it is
            // never used. The frames stay allocated because some of them may
            // be mapped there.
            return None;
        }
        arch::publish_tables();
        Some(Self { base })
    }

    /// Address just past the highest byte of the stack.
    pub(crate) fn top(&self) -> usize {
        self.base + STACK_SIZE
    }
}

impl Drop for KStack {
    fn drop(&mut self) {
        STACK_CACHE.lock().push(self.base);
    }
}

/// Map `len` bytes of device memory at physical address `paddr` into the
/// kernel virtual area, uncached, and return the virtual address. Both
/// values must be page aligned. The mapping is never removed.
pub(crate) fn map_device(paddr: usize, len: usize) -> Option<usize> {
    let vaddr = alloc_virt(len / PAGE_SIZE)?;
    KERNEL
        .lock()
        .as_mut()?
        .map_range(vaddr, paddr, len, PageSize::Size4K, DEVICE_FLAGS)
        .ok()?;
    arch::publish_tables();
    Some(vaddr)
}
