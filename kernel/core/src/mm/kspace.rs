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

/// Start of the area that domain heaps take their addresses from. An
/// address in it is handed out once and never again, which is what makes
/// a pointer that outlives its heap harmless: it leads nowhere.
pub(crate) const DOMAIN_AREA_BASE: usize = 0xFFFF_D000_0000_0000;
/// Top-level table entries the area spans; each covers 512 GiB.
const DOMAIN_AREA_SLOTS: usize = 8;
pub(crate) const DOMAIN_AREA_END: usize = DOMAIN_AREA_BASE + DOMAIN_AREA_SLOTS * (1 << 39);

/// The area for heap blocks that are mapped page by page (see `large`).
pub(crate) const LARGE_AREA_BASE: usize = 0xFFFF_E000_0000_0000;
const LARGE_AREA_SLOTS: usize = 6;
pub(crate) const LARGE_AREA_END: usize = LARGE_AREA_BASE + LARGE_AREA_SLOTS * (1 << 39);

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

    let slots = (0..DOMAIN_AREA_SLOTS).map(|slot| DOMAIN_AREA_BASE + slot * (1 << 39));
    let large = (0..LARGE_AREA_SLOTS).map(|slot| LARGE_AREA_BASE + slot * (1 << 39));
    for vaddr in core::iter::once(VIRT_AREA_BASE).chain(slots).chain(large) {
        mapper
            .ensure_top_level(vaddr)
            .expect("no memory for the kernel virtual area");
    }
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

impl KStack {
    /// Take the stack out of the address space for good: its memory goes
    /// back to the frame pool and its addresses are never used again. For
    /// a stack whose frames were abandoned, so that whatever still points
    /// into it faults instead of reading what is left there.
    ///
    /// Waits for other CPUs: do not call it with a spin lock held.
    pub(crate) fn retire(self) {
        let base = self.base;
        core::mem::forget(self);
        let first = unmap_page(base);
        for page in 1..1 << STACK_ORDER {
            unmap_page(base + page * PAGE_SIZE);
        }
        super::vm::flush_kernel();
        if let Some(paddr) = first {
            // SAFETY: the stack's frames were allocated as one block of
            // this order starting at the first page's frame. They are no
            // longer mapped and no CPU has a translation for them.
            unsafe { frame::free(paddr, STACK_ORDER) };
        }
    }
}

impl Drop for KStack {
    fn drop(&mut self) {
        STACK_CACHE.lock().push(self.base);
    }
}

/// Map `len` bytes of memory at `paddr` write-combining (normal memory,
/// uncached): for a framebuffer in RAM, and for memory shared with devices
/// that do not snoop the caches. Like [`map_device`] otherwise.
pub(crate) fn map_write_combining(paddr: usize, len: usize) -> Option<usize> {
    let flags = PteFlags::WRITABLE
        .union(PteFlags::GLOBAL)
        .union(PteFlags::NO_EXECUTE)
        .union(PteFlags::WRITE_COMBINE);
    let vaddr = alloc_virt(len / PAGE_SIZE)?;
    KERNEL
        .lock()
        .as_mut()?
        .map_range(vaddr, paddr, len, PageSize::Size4K, flags)
        .ok()?;
    arch::publish_tables();
    Some(vaddr)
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

/// Map the frame at `paddr` at `vaddr` as ordinary kernel data. Returns
/// `false` if there is no memory for page tables or the page is mapped
/// already. The mapping carries protection key `key` (0: none).
pub(crate) fn map_keyed_page(vaddr: usize, paddr: usize, key: u8) -> bool {
    let flags = PteFlags::WRITABLE | PteFlags::GLOBAL | PteFlags::NO_EXECUTE | PteFlags::key(key);
    let mapped = KERNEL
        .lock()
        .as_mut()
        .is_some_and(|mapper| mapper.map(vaddr, paddr, PageSize::Size4K, flags).is_ok());
    if mapped {
        arch::publish_tables();
    }
    mapped
}

/// Map the page of `size` at `paddr` at `vaddr` as ordinary kernel data.
/// Returns `false` if there is no memory for page tables or something is
/// mapped there. Call [`publish`] before the address is used.
pub(crate) fn map_heap_page(vaddr: usize, paddr: usize, size: PageSize) -> bool {
    let flags = PteFlags::WRITABLE | PteFlags::GLOBAL | PteFlags::NO_EXECUTE;
    KERNEL
        .lock()
        .as_mut()
        .is_some_and(|mapper| mapper.map(vaddr, paddr, size, flags).is_ok())
}

/// Have the page-table walkers see the mappings made so far.
pub(crate) fn publish() {
    arch::publish_tables();
}

/// Remove the mapping of `size` at `vaddr`, if there is one of that size,
/// and return the memory it pointed to. As for [`unmap_page`], CPUs may
/// still have it cached.
pub(crate) fn unmap_heap_page(vaddr: usize, size: PageSize) -> Option<usize> {
    KERNEL.lock().as_mut()?.unmap(vaddr, size).ok()
}

/// Remove the 4 KiB mapping at `vaddr` and return the frame it pointed
/// to. CPUs may still have the translation cached: the caller flushes
/// (`vm::flush_kernel`) before the frame is used for anything else.
pub(crate) fn unmap_page(vaddr: usize) -> Option<usize> {
    KERNEL.lock().as_mut()?.unmap(vaddr, PageSize::Size4K).ok()
}

/// If the lowest-level page table that covers `vaddr` maps nothing any
/// more, unlink it and return its frame, to be freed after a flush.
pub(crate) fn detach_empty_table(vaddr: usize) -> Option<usize> {
    KERNEL.lock().as_mut()?.detach_empty_table(vaddr)
}
