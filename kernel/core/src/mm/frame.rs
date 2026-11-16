// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The global pool of physical frames.
//!
//! This is the mechanism half of frame allocation: it owns the metadata
//! array and guarantees that a frame is never handed out twice. Per-core
//! caches and other policy sit on top of it, outside the core.

use core::cell::UnsafeCell;
use core::slice;
use core::sync::atomic::{AtomicUsize, Ordering};

use kestrel_bootinfo::{MemoryKind, MemoryRegion};

use super::buddy::{Buddy, FrameMeta};
use super::{PAGE_SIZE, align_down, align_up, phys_to_virt};
use crate::cpu::{self, CpuLocal};
use crate::sync::{IrqGuard, SpinLock};

pub use super::buddy::MAX_ORDER;

/// Memory below 1 MiB is left alone: firmware data lives there and the
/// application-processor trampoline will need a page of it.
const LOW_RESERVED: usize = crate::arch::LOW_MEMORY_RESERVED;

static POOL: SpinLock<Option<Buddy<'static>>> = SpinLock::new(None);

/// Frame counts of the global pool.
#[derive(Clone, Copy, Debug)]
pub struct FrameStats {
    /// Frames owned by the pool.
    pub total: usize,
    /// Frames currently free: in the pool or in a CPU's cache.
    pub free: usize,
}

/// The part of a usable region the pool may take, as frame-aligned bytes.
fn usable_span(region: &MemoryRegion, limit: usize) -> Option<(usize, usize)> {
    if region.kind != MemoryKind::USABLE {
        return None;
    }
    // The reserved amount is zero on some architectures.
    #[allow(clippy::unnecessary_min_or_max)]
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

/// Most frames one CPU can cache.
pub const FRAME_CACHE_MAX: usize = 64;

/// One CPU's stack of free single frames, embedded in its per-CPU area.
/// Single frames are by far the most common request (page tables, user
/// pages, slabs); serving them here keeps CPUs off the pool's lock.
pub(crate) struct FrameCache(UnsafeCell<FrameStack>);

struct FrameStack {
    len: usize,
    frames: [usize; FRAME_CACHE_MAX],
}

impl FrameCache {
    pub(crate) const fn new() -> Self {
        Self(UnsafeCell::new(FrameStack {
            len: 0,
            frames: [0; FRAME_CACHE_MAX],
        }))
    }
}

/// How many frames a CPU keeps; set by the memory policy.
static CACHE_CAPACITY: AtomicUsize = AtomicUsize::new(16);
/// Frames sitting in CPU caches, for the statistics.
static CACHED: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn set_cache_capacity(capacity: usize) {
    CACHE_CAPACITY.store(capacity.min(FRAME_CACHE_MAX), Ordering::Relaxed);
}

/// The calling CPU's frame stack.
///
/// # Safety
/// The returned reference must be dropped before anything else can reach
/// the cache: no call to [`alloc`] or [`free`] while it is alive.
/// Interrupts are masked, as `_irq` proves, so nothing else runs on this
/// CPU in between.
#[allow(clippy::mut_from_ref)]
unsafe fn stack<'a>(cpu: &'a CpuLocal, _irq: &'a IrqGuard) -> &'a mut FrameStack {
    // SAFETY: only the owning CPU reaches its cache, and the caller keeps
    // the borrow exclusive as described above.
    unsafe { &mut *cpu.frame_cache.0.get() }
}

/// Allocate `2^order` contiguous frames and return the physical address of
/// the first. The block is aligned to its own size. The memory is not zeroed.
pub(crate) fn alloc(order: usize) -> Option<usize> {
    if order != 0 {
        let mut pool = POOL.lock();
        return Some(pool.as_mut()?.alloc(order)? * PAGE_SIZE);
    }
    let irq = IrqGuard::new();
    // SAFETY: the borrow lives to the end of the function; the pool below
    // is the buddy allocator itself, not this function.
    let cache = unsafe { stack(cpu::local(&irq), &irq) };
    if cache.len > 0 {
        cache.len -= 1;
        CACHED.fetch_sub(1, Ordering::Relaxed);
        return Some(cache.frames[cache.len]);
    }
    // Empty: one frame for the caller, and half a cache more for later.
    let refill = CACHE_CAPACITY.load(Ordering::Relaxed) / 2;
    let mut pool = POOL.lock();
    let pool = pool.as_mut()?;
    let frame = pool.alloc(0)? * PAGE_SIZE;
    while cache.len < refill {
        let Some(extra) = pool.alloc(0) else {
            break;
        };
        cache.frames[cache.len] = extra * PAGE_SIZE;
        cache.len += 1;
        CACHED.fetch_add(1, Ordering::Relaxed);
    }
    Some(frame)
}

/// Like [`alloc`], with the memory zero-filled.
pub(crate) fn alloc_zeroed(order: usize) -> Option<usize> {
    let paddr = alloc(order)?;
    // SAFETY: the block was just allocated, so this is the only reference to
    // it, and it lies inside the direct map.
    unsafe { (phys_to_virt(paddr) as *mut u8).write_bytes(0, PAGE_SIZE << order) };
    Some(paddr)
}

fn free_to_pool(pool: &mut Buddy<'static>, paddr: usize, order: usize) {
    if let Err(error) = pool.free(paddr / PAGE_SIZE, order) {
        panic!("bad frame free of {paddr:#x} (order {order}): {error:?}");
    }
}

/// Return a block to the pool.
///
/// The pool checks that `paddr` is the start of a block that is currently
/// allocated with this `order` and panics otherwise, so a wrong call cannot
/// corrupt the pool. For single frames the check happens when the frame
/// leaves the CPU's cache, which can be later.
///
/// # Safety
/// Nothing may use the block's memory after this call.
pub(crate) unsafe fn free(paddr: usize, order: usize) {
    if order != 0 {
        let mut pool = POOL.lock();
        let pool = pool.as_mut().expect("frame pool is not initialised");
        free_to_pool(pool, paddr, order);
        return;
    }
    let irq = IrqGuard::new();
    let capacity = CACHE_CAPACITY.load(Ordering::Relaxed);
    // SAFETY: the borrow lives to the end of the function; the pool below
    // is the buddy allocator itself, not this function.
    let cache = unsafe { stack(cpu::local(&irq), &irq) };
    if cache.len < capacity {
        cache.frames[cache.len] = paddr;
        cache.len += 1;
        CACHED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // Full: this frame and half the cache go back to the pool.
    let mut pool = POOL.lock();
    let pool = pool.as_mut().expect("frame pool is not initialised");
    free_to_pool(pool, paddr, 0);
    while cache.len > capacity / 2 {
        cache.len -= 1;
        CACHED.fetch_sub(1, Ordering::Relaxed);
        free_to_pool(pool, cache.frames[cache.len], 0);
    }
}

/// Current frame counts.
pub fn stats() -> FrameStats {
    let pool = POOL.lock();
    match pool.as_ref() {
        Some(pool) => FrameStats {
            total: pool.managed_frames(),
            free: pool.free_frames() + CACHED.load(Ordering::Relaxed),
        },
        None => FrameStats { total: 0, free: 0 },
    }
}
