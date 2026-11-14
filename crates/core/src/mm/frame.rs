// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The global pool of physical frames.
//!
//! This is the mechanism half of frame allocation: it owns the metadata
//! array and guarantees that a frame is never handed out twice. Per-core
//! caches and other policy sit on top of it, outside the core.

use core::slice;

use kestrel_bootinfo::{MemoryKind, MemoryRegion};

use super::buddy::{Buddy, FrameMeta};
use super::{PAGE_SIZE, align_down, align_up, phys_to_virt};
use crate::sync::SpinLock;

pub use super::buddy::MAX_ORDER;

/// Memory below 1 MiB is left alone: firmware data lives there and the
/// application-processor trampoline will need a page of it.
const LOW_RESERVED: usize = 0x10_0000;

static POOL: SpinLock<Option<Buddy<'static>>> = SpinLock::new(None);

/// Frame counts of the global pool.
#[derive(Clone, Copy, Debug)]
pub struct FrameStats {
    /// Frames owned by the pool.
    pub total: usize,
    /// Frames currently free.
    pub free: usize,
}

/// The part of a usable region the pool may take, as frame-aligned bytes.
fn usable_span(region: &MemoryRegion, limit: usize) -> Option<(usize, usize)> {
    if region.kind != MemoryKind::USABLE {
        return None;
    }
    let start = align_up((region.start as usize).max(LOW_RESERVED), PAGE_SIZE);
    let end = align_down((region.end() as usize).min(limit), PAGE_SIZE);
    (start < end).then_some((start, end))
}

/// Build the pool from the boot memory map. `limit` is the end of the
/// physical address range covered by the direct map.
pub(crate) fn init(regions: &[MemoryRegion], limit: usize) {
    let spans = || regions.iter().filter_map(|r| usable_span(r, limit));

    let top = spans().map(|(_, end)| end).max().expect("no usable memory");
    let frames = top / PAGE_SIZE;
    let meta_len = align_up(frames * size_of::<FrameMeta>(), PAGE_SIZE);

    // The metadata array is carved out of the first usable span that fits it.
    let meta_start = spans()
        .find(|&(start, end)| end - start >= meta_len)
        .map(|(start, _)| start)
        .expect("no room for frame metadata");
    let meta_end = meta_start + meta_len;

    let meta_ptr = phys_to_virt(meta_start) as *mut FrameMeta;
    // SAFETY: `meta_start..meta_end` is usable RAM inside the direct map, is
    // page aligned (so aligned for `FrameMeta`), and is excluded from the
    // pool below, so nothing else will ever use it. Every element is written
    // before the slice is formed.
    let meta = unsafe {
        for i in 0..frames {
            meta_ptr.add(i).write(FrameMeta::UNMANAGED);
        }
        slice::from_raw_parts_mut(meta_ptr, frames)
    };

    let mut buddy = Buddy::new(meta);
    for (start, end) in spans() {
        // Add the span, minus the metadata array if it lies inside.
        let below = (start, end.min(meta_start));
        let above = (start.max(meta_end), end);
        for (s, e) in [below, above] {
            if s < e {
                buddy.add_range(s / PAGE_SIZE, e / PAGE_SIZE);
            }
        }
    }
    *POOL.lock() = Some(buddy);
}

/// Allocate `2^order` contiguous frames and return the physical address of
/// the first. The block is aligned to its own size. The memory is not zeroed.
pub(crate) fn alloc(order: usize) -> Option<usize> {
    let mut pool = POOL.lock();
    let frame = pool.as_mut()?.alloc(order)?;
    Some(frame * PAGE_SIZE)
}

/// Like [`alloc`], with the memory zero-filled.
pub(crate) fn alloc_zeroed(order: usize) -> Option<usize> {
    let paddr = alloc(order)?;
    // SAFETY: the block was just allocated, so this is the only reference to
    // it, and it lies inside the direct map.
    unsafe { (phys_to_virt(paddr) as *mut u8).write_bytes(0, PAGE_SIZE << order) };
    Some(paddr)
}

/// Return a block to the pool.
///
/// The pool checks that `paddr` is the start of a block that is currently
/// allocated with this `order` and panics otherwise, so a wrong call cannot
/// corrupt the pool.
///
/// # Safety
/// Nothing may use the block's memory after this call.
pub(crate) unsafe fn free(paddr: usize, order: usize) {
    let mut pool = POOL.lock();
    let pool = pool.as_mut().expect("frame pool is not initialised");
    if let Err(error) = pool.free(paddr / PAGE_SIZE, order) {
        panic!("bad frame free of {paddr:#x} (order {order}): {error:?}");
    }
}

/// Current frame counts.
pub fn stats() -> FrameStats {
    let pool = POOL.lock();
    match pool.as_ref() {
        Some(pool) => FrameStats {
            total: pool.managed_frames(),
            free: pool.free_frames(),
        },
        None => FrameStats { total: 0, free: 0 },
    }
}
