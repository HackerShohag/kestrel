// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Heap blocks that the frame pool has no piece for, as Linux's `kvmalloc`
//! falls back to `vmalloc`: larger than the pool's largest block, or of
//! several pages when memory is in small pieces. They are made of whatever
//! frames there are, mapped side by side at addresses of their own.
//!
//! The heap is used with spin locks held, where a CPU must not wait for
//! others. So a block that is freed gives its frames back at once, and only
//! its addresses wait for a flush of every CPU, until somebody comes along
//! who may wait. That is sound because nothing uses the old addresses in
//! between: whoever freed the block promised not to, and nobody else gets
//! them before the flush.

use core::alloc::Layout;
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::kspace::{LARGE_AREA_BASE, LARGE_AREA_END};
use super::page_table::PageSize;
use super::slots::{self, Slots};
use super::{PAGE_SIZE, frame, kspace, vm};
use crate::sync::{IrqGuard, SpinLock, irq};

const _: () = assert!(slots::CLASSES * slots::SPAN * PAGE_SIZE <= LARGE_AREA_END - LARGE_AREA_BASE);

/// Frame-pool order of a 2 MiB page.
const HUGE_ORDER: usize = 9;
const HUGE: usize = PAGE_SIZE << HUGE_ORDER;

/// Frames left alone when a block is made of single pages, for everybody
/// who cannot do with less than a frame: a sixty-fourth of memory.
const RESERVE_SHIFT: usize = 6;

static SLOTS: SpinLock<Slots> = SpinLock::new(Slots::new());

/// Pages in blocks of this kind.
static PAGES: AtomicUsize = AtomicUsize::new(0);

/// How much of the heap is in blocks mapped page by page, in frames.
pub(super) fn pages() -> usize {
    PAGES.load(Ordering::Relaxed)
}

pub(super) fn contains(pointer: *mut u8) -> bool {
    (LARGE_AREA_BASE..LARGE_AREA_END).contains(&(pointer as usize))
}

/// Have every CPU forget the blocks that are gone, so that their addresses
/// can be used again. False if the caller must not wait for other CPUs:
/// with interrupts masked it may hold a lock that one of them is after.
fn flush() -> bool {
    while irq::enabled() {
        // From the start to the end of a flush the CPU does nothing else,
        // so whoever waits for it does not wait long.
        let _irq = IrqGuard::new();
        if SLOTS.lock().begin_flush() {
            vm::flush_kernel();
            SLOTS.lock().end_flush();
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

/// Put frames behind `len` bytes at `start`, in 2 MiB pages where that
/// works. False if memory ran out in the middle.
fn fill(start: usize, len: usize) -> bool {
    let mut at = start;
    while at < start + len {
        if at.is_multiple_of(HUGE)
            && start + len - at >= HUGE
            && let Some(paddr) = frame::alloc(HUGE_ORDER)
        {
            if kspace::map_heap_page(at, paddr, PageSize::Size2M) {
                at += HUGE;
                continue;
            }
            // There were small pages here once, and their table still is.
            // SAFETY: the block was allocated above with this order and is
            // mapped nowhere.
            unsafe { frame::free(paddr, HUGE_ORDER) };
        }
        let Some(paddr) = frame::alloc(0) else {
            return false;
        };
        if !kspace::map_heap_page(at, paddr, PageSize::Size4K) {
            // SAFETY: as above.
            unsafe { frame::free(paddr, 0) };
            return false;
        }
        at += PAGE_SIZE;
    }
    kspace::publish();
    true
}

/// Take away what [`fill`] put behind `len` bytes at `start`, as far as it
/// came.
///
/// # Safety
/// Nothing may use the memory after this call, nor the addresses before
/// they were given out again.
unsafe fn empty(start: usize, len: usize) {
    let mut at = start;
    while at < start + len {
        let huge = at.is_multiple_of(HUGE) && start + len - at >= HUGE;
        let (paddr, order) = match huge {
            true => match kspace::unmap_heap_page(at, PageSize::Size2M) {
                Some(paddr) => (Some(paddr), HUGE_ORDER),
                None => (kspace::unmap_page(at), 0),
            },
            false => (kspace::unmap_page(at), 0),
        };
        let Some(paddr) = paddr else {
            return;
        };
        // SAFETY: `fill` allocated the frames with this order for this
        // page alone, and the caller promises that nobody uses them.
        unsafe { frame::free(paddr, order) };
        at += PAGE_SIZE << order;
    }
}

/// A block for `layout`, or null.
pub(super) fn alloc(layout: Layout) -> *mut u8 {
    let pages = layout.size().div_ceil(PAGE_SIZE);
    // A slot is aligned to its size, so one of the alignment's size is
    // aligned enough.
    let Some(class) = slots::class_of(pages.max(layout.align() / PAGE_SIZE)) else {
        return ptr::null_mut();
    };
    let memory = frame::stats();
    if memory.free < pages.saturating_add(memory.total >> RESERVE_SHIFT) {
        return ptr::null_mut();
    }
    let slot = SLOTS.lock().take(class);
    let slot = match slot {
        None if flush() => SLOTS.lock().take(class),
        slot => slot,
    };
    let Some(slot) = slot else {
        return ptr::null_mut();
    };
    let start = LARGE_AREA_BASE + slots::first_page(class, slot) * PAGE_SIZE;
    if !fill(start, pages * PAGE_SIZE) {
        // SAFETY: nobody has seen the block; the slot is stale from here
        // until the next flush.
        unsafe { empty(start, pages * PAGE_SIZE) };
        SLOTS.lock().give(class, slot);
        return ptr::null_mut();
    }
    PAGES.fetch_add(pages, Ordering::Relaxed);
    start as *mut u8
}

/// Take back a block.
///
/// # Safety
/// `pointer` must come from [`alloc`] with the same `layout`, and nothing
/// may use the block after this call.
pub(super) unsafe fn free(pointer: *mut u8, layout: Layout) {
    let pages = layout.size().div_ceil(PAGE_SIZE);
    let first = (pointer as usize - LARGE_AREA_BASE) / PAGE_SIZE;
    let Some((class, slot)) = slots::slot_at(first) else {
        panic!("bad heap free of {pointer:p}: no block begins there");
    };
    // SAFETY: forwarded from the caller. The slot is still taken, so the
    // addresses are nobody else's.
    unsafe { empty(pointer as usize, pages * PAGE_SIZE) };
    PAGES.fetch_sub(pages, Ordering::Relaxed);
    let (given, many) = {
        let mut slots = SLOTS.lock();
        (slots.give(class, slot), slots.wants_flush(class))
    };
    assert!(given, "bad heap free of {pointer:p}: the block is free");
    if many {
        flush();
    }
}
