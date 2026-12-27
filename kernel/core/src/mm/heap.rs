// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The kernel heap behind `alloc`.
//!
//! Requests up to 2 KiB are served from slabs (see [`super::slab`]), larger
//! ones straight from the frame pool, or, if it has no block that large, as
//! single pages mapped side by side (see [`super::large`]). In front of the slabs every CPU has a
//! small cache of free objects per size class. Allocating and freeing
//! normally touch only that cache, with interrupts masked and no lock, so
//! CPUs do not contend. A cache that runs empty or full exchanges a batch
//! with the class's depot, which is behind a spin lock.
//!
//! How big the caches are and how many empty slabs a depot keeps are
//! decisions, not mechanism: a [`MemoryPolicy`] registered by a safe crate
//! makes them. The core clamps what it is told.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::slab::{CLASSES, Depot, class_for, object_size};
use super::{PAGE_SIZE, domain_heap, frame, large, phys_to_virt, virt_to_phys};
use crate::cpu::{self, CpuLocal};
use crate::sync::{IrqGuard, Once, SpinLock};

/// Most objects one CPU can cache per size class.
pub const HEAP_CACHE_MAX: usize = 32;

/// Decisions about memory caching, made outside the core.
pub trait MemoryPolicy: Sync {
    /// How many free objects of `object_size` bytes a CPU keeps for itself.
    /// Zero switches the per-CPU cache off for that size.
    fn heap_cache_capacity(&self, object_size: usize) -> usize;
    /// How many completely unused slabs of `object_size`-byte objects stay
    /// with the heap instead of going back to the frame pool.
    fn heap_spare_slabs(&self, object_size: usize) -> usize;
    /// How many free frames a CPU keeps for itself.
    fn frame_cache_capacity(&self) -> usize;
}

static POLICY: Once<&'static dyn MemoryPolicy> = Once::new();

/// What is used until a policy is registered.
const DEFAULT_CACHE: usize = 8;
const DEFAULT_SPARE: usize = 1;

/// The policy's answers, read once so that no path through the allocator
/// calls into policy code.
static CACHE_CAPACITY: [AtomicUsize; CLASSES] =
    [const { AtomicUsize::new(DEFAULT_CACHE) }; CLASSES];
static SPARE_SLABS: [AtomicUsize; CLASSES] = [const { AtomicUsize::new(DEFAULT_SPARE) }; CLASSES];

/// Register the memory policy and apply its settings. Only the first call
/// has an effect; returns whether this call was it.
pub fn set_memory_policy(policy: &'static dyn MemoryPolicy) -> bool {
    let mut first = false;
    POLICY.call_once(|| {
        first = true;
        policy
    });
    if first {
        for class in 0..CLASSES {
            let size = object_size(class);
            let capacity = policy.heap_cache_capacity(size).min(HEAP_CACHE_MAX);
            CACHE_CAPACITY[class].store(capacity, Ordering::Relaxed);
            SPARE_SLABS[class].store(policy.heap_spare_slabs(size), Ordering::Relaxed);
        }
        frame::set_cache_capacity(policy.frame_cache_capacity());
    }
    first
}

/// Counters of the heap.
#[derive(Clone, Copy, Debug)]
pub struct HeapStats {
    /// Frames the heap holds as slabs, whether their objects are in use,
    /// cached by a CPU, or free.
    pub slab_frames: usize,
    /// Frames in blocks that are mapped page by page.
    pub mapped_frames: usize,
}

static SLAB_FRAMES: AtomicUsize = AtomicUsize::new(0);

/// Current heap counters.
pub fn heap_stats() -> HeapStats {
    HeapStats {
        slab_frames: SLAB_FRAMES.load(Ordering::Relaxed),
        mapped_frames: large::pages(),
    }
}

/// One CPU's free objects of one size class.
struct Magazine {
    len: usize,
    objects: [*mut u8; HEAP_CACHE_MAX],
}

/// One CPU's object caches, embedded in its per-CPU area.
pub(crate) struct HeapCache(UnsafeCell<[Magazine; CLASSES]>);

impl HeapCache {
    pub(crate) const fn new() -> Self {
        Self(UnsafeCell::new(
            [const {
                Magazine {
                    len: 0,
                    objects: [ptr::null_mut(); HEAP_CACHE_MAX],
                }
            }; CLASSES],
        ))
    }
}

/// The calling CPU's cache for `class`.
///
/// # Safety
/// The returned reference must be dropped before anything else can reach
/// the cache: no call that might allocate or free while it is alive.
/// Interrupts are masked, as `_irq` proves, so no interrupt handler and no
/// other task can run on this CPU in between.
#[allow(clippy::mut_from_ref)]
unsafe fn magazine<'a>(cpu: &'a CpuLocal, class: usize, _irq: &'a IrqGuard) -> &'a mut Magazine {
    // SAFETY: only the owning CPU reaches its cache, and the caller keeps
    // the borrow exclusive as described above.
    unsafe { &mut (*cpu.heap_cache.0.get())[class] }
}

static DEPOTS: [SpinLock<Depot>; CLASSES] = [
    SpinLock::new(Depot::new(0)),
    SpinLock::new(Depot::new(1)),
    SpinLock::new(Depot::new(2)),
    SpinLock::new(Depot::new(3)),
    SpinLock::new(Depot::new(4)),
    SpinLock::new(Depot::new(5)),
    SpinLock::new(Depot::new(6)),
    SpinLock::new(Depot::new(7)),
];

fn new_slab_page() -> Option<*mut u8> {
    let page = phys_to_virt(frame::alloc(0)?) as *mut u8;
    SLAB_FRAMES.fetch_add(1, Ordering::Relaxed);
    Some(page)
}

fn release_slab_page(page: *mut u8) {
    SLAB_FRAMES.fetch_sub(1, Ordering::Relaxed);
    // SAFETY: the depot hands a page back only when none of its objects is
    // handed out, so nothing uses it; it came from `new_slab_page`.
    unsafe { frame::free(virt_to_phys(page as usize), 0) };
}

/// Give `object` back to its depot.
///
/// # Safety
/// `object` must be an object of `class` obtained from the heap that is no
/// longer used.
unsafe fn give_to_depot(depot: &mut Depot, class: usize, object: *mut u8) {
    let spare = SPARE_SLABS[class].load(Ordering::Relaxed);
    // SAFETY: forwarded from the caller; every heap object of a class lies
    // in a slab page of that class's depot.
    let result = unsafe { depot.give(object, spare, &mut release_slab_page) };
    if let Err(error) = result {
        panic!("bad heap free of {object:p} (class {class}): {error:?}");
    }
}

fn frame_order(layout: Layout) -> usize {
    let size = layout.size().max(layout.align());
    size.div_ceil(PAGE_SIZE)
        .next_power_of_two()
        .trailing_zeros() as usize
}

struct KernelHeap;

#[global_allocator]
static HEAP: KernelHeap = KernelHeap;

// SAFETY: `alloc` returns either null or a block of at least `layout.size()`
// bytes aligned to `layout.align()` that nobody else has: slab objects are
// handed out by exactly one of a depot (which marks them) or a CPU cache
// (which holds only objects taken from a depot or freed by their owner),
// and frame blocks come from the pool, which never hands out a frame twice.
// `dealloc` puts a block back where the same layout came from.
unsafe impl GlobalAlloc for KernelHeap {
    // SAFETY: the contract is `GlobalAlloc::alloc`'s: `layout` has non-zero
    // size.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // A task inside an isolation domain allocates from the domain's
        // heap.
        if let Some(heap) = domain_heap::current() {
            return heap.alloc(layout);
        }
        let Some(class) = class_for(layout) else {
            return match frame::alloc(frame_order(layout)) {
                Some(paddr) => phys_to_virt(paddr) as *mut u8,
                None => large::alloc(layout),
            };
        };
        let irq = IrqGuard::new();
        let cpu = cpu::local(&irq);
        {
            // SAFETY: the borrow ends with this block; nothing in it
            // allocates.
            let cache = unsafe { magazine(cpu, class, &irq) };
            if cache.len > 0 {
                cache.len -= 1;
                return cache.objects[cache.len];
            }
        }
        // Empty: take one object for the caller and refill the cache to
        // half its capacity, so that a run of frees fits afterwards.
        let refill = CACHE_CAPACITY[class].load(Ordering::Relaxed) / 2;
        let mut depot = DEPOTS[class].lock();
        // SAFETY: `new_slab_page` returns whole frames from the pool
        // through the direct map: page-aligned, writable, exclusively ours.
        let Some(object) = (unsafe { depot.take(&mut new_slab_page) }) else {
            return ptr::null_mut();
        };
        // SAFETY: the borrow lives to the end of the function, and nothing
        // below allocates from the heap: the depot only takes frames.
        let cache = unsafe { magazine(cpu, class, &irq) };
        while cache.len < refill {
            // SAFETY: as for the first `take`.
            let Some(extra) = (unsafe { depot.take(&mut new_slab_page) }) else {
                break;
            };
            cache.objects[cache.len] = extra;
            cache.len += 1;
        }
        object
    }

    // SAFETY: the contract is `GlobalAlloc::dealloc`'s: `pointer` came from
    // `alloc` with this same `layout` and is not used afterwards.
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // Where a block goes back to is decided by where it is, not by
        // who frees it.
        if domain_heap::contains(pointer) {
            // SAFETY: the caller guarantees the block came from `alloc`
            // with this layout; its address says from which domain heap.
            unsafe { domain_heap::free(pointer, layout) };
            return;
        }
        let Some(class) = class_for(layout) else {
            if large::contains(pointer) {
                // SAFETY: the caller guarantees the block came from `alloc`
                // with this layout; its address says from `large`.
                unsafe { large::free(pointer, layout) };
                return;
            }
            // SAFETY: the caller guarantees the block came from `alloc`
            // with this layout, hence from the frame pool with this order,
            // and is no longer used.
            unsafe { frame::free(virt_to_phys(pointer as usize), frame_order(layout)) };
            return;
        };
        let irq = IrqGuard::new();
        let cpu = cpu::local(&irq);
        let capacity = CACHE_CAPACITY[class].load(Ordering::Relaxed);
        // SAFETY: the borrow lives to the end of the function, and nothing
        // below allocates from the heap: the depot only returns frames.
        let cache = unsafe { magazine(cpu, class, &irq) };
        if cache.len < capacity {
            cache.objects[cache.len] = pointer;
            cache.len += 1;
            return;
        }
        // Full: give this object and half the cache back, so that a run of
        // allocations is served from the cache afterwards.
        let mut depot = DEPOTS[class].lock();
        // SAFETY: the caller guarantees `pointer` is an unused heap object
        // of this layout's class; the cached objects were freed the same
        // way and are owned by the cache.
        unsafe {
            give_to_depot(&mut depot, class, pointer);
            while cache.len > capacity / 2 {
                cache.len -= 1;
                give_to_depot(&mut depot, class, cache.objects[cache.len]);
            }
        }
    }
}
