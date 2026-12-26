// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Heaps that can be thrown away whole.
//!
//! An isolation domain allocates from a heap of its own, so that when the
//! domain fails, everything it allocated can be taken back at once, without
//! running a single destructor. The danger in that is a pointer that
//! outlives the heap: one that the domain handed to somebody else, who
//! still uses it. If the heap's memory went back to the allocator, that
//! would be a use-after-free reachable from safe code.
//!
//! So a domain heap owns more than memory: it owns addresses. Its pages
//! are mapped in an area of the kernel address space that is set aside for
//! domain heaps, where an address is handed out once and never again.
//! [`DomainHeap::destroy`] removes the mappings, makes every CPU forget
//! them, and only then returns the frames. A pointer into the heap leads
//! nowhere from then on: using it is a page fault in kernel mode, which is
//! a panic, and inside [`crate::recover::catch`] a fault of that call. It
//! is never an access to memory that now belongs to somebody else.
//!
//! Which heap an allocation comes from is a property of the running task:
//! the heap whose [`DomainHeap::run`] it is inside, or the kernel heap. With
//! interrupts masked it is always the kernel heap. That covers interrupt
//! handlers and every spin-lock critical section, and so most of the
//! places where a structure shared by the whole kernel grows; it is also
//! the line recovery draws, since code with interrupts masked is never
//! abandoned. A free goes by the address, whatever the context.
//!
//! Inside a heap, small objects come from slabs and large ones are runs of
//! whole pages, both behind one spin lock.
//!
//! Where the CPU has protection keys for kernel pages (PKS on x86-64), a
//! heap's pages carry a key of their own, one of fifteen, and a task inside
//! [`DomainHeap::run`] has every other heap's key closed. A pointer from
//! one live domain into another's heap then faults like a pointer into a
//! dead one, instead of reaching memory the domain does not own. Heaps that
//! share a key (every fifteenth) are not kept apart this way, and the
//! direct map, through which the core reaches every frame, carries no
//! key: the keys stop mistakes in domain code, not the core.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::alloc::Layout;
use core::ptr;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::kspace::{self, DOMAIN_AREA_BASE, DOMAIN_AREA_END};
use super::pages::{PageSet, SEGMENT_PAGES};
use super::slab::{CLASSES, Depot, class_for};
use super::{PAGE_SIZE, frame, vm};
use crate::sync::{SpinLock, irq};
use crate::task;

/// Identifier of the next heap.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Rights to protection keys that close keys 1 to 15: access and write
/// disable for each, key 0 (everything that is not a domain heap) open.
const ALL_HEAP_KEYS_CLOSED: u32 = 0xFFFF_FFFC;

/// The rights to protection keys of code inside a heap with key `key`.
fn rights_inside(key: u8) -> u32 {
    if key == 0 {
        0
    } else {
        ALL_HEAP_KEYS_CLOSED & !(3 << (2 * key))
    }
}

/// Run `action` with key `key` open, as the allocator does when it works
/// on a heap's own pages on behalf of whoever frees into it.
fn with_key_open<R>(key: u8, action: impl FnOnce() -> R) -> R {
    let rights = task::key_rights();
    let closed = 3 << (2 * key);
    if key == 0 || rights & closed == 0 {
        return action();
    }
    let previous = task::swap_key_rights(rights & !closed);
    let result = action();
    task::swap_key_rights(previous);
    result
}

/// Next address to hand out. It only grows.
static NEXT_ADDRESS: AtomicUsize = AtomicUsize::new(DOMAIN_AREA_BASE);

/// A range of addresses and the heap it was given to.
struct Owner {
    end: usize,
    heap: Weak<Inner>,
}

/// Every segment of every live heap, by its first address. A free looks
/// its heap up here.
static SEGMENTS: SpinLock<BTreeMap<usize, Owner>> = SpinLock::new(BTreeMap::new());

struct State {
    /// Cleared by [`DomainHeap::destroy`].
    alive: bool,
    pages: PageSet,
    depots: [Depot; CLASSES],
}

/// A heap as the allocator and the tasks inside it see it.
pub(crate) struct Inner {
    /// Names the heap as the owner of exchange values. Never 0, which is
    /// the kernel, and never reused.
    id: u64,
    /// The protection key of the heap's pages; 0 without protection keys.
    key: u8,
    state: SpinLock<State>,
    /// Most pages the heap may have mapped at once.
    limit: usize,
    /// For giving the segment table a reference.
    this: Weak<Inner>,
}

/// Memory use of a domain heap.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DomainHeapStats {
    /// Memory the heap holds, in bytes: its high-water mark, since pages
    /// are kept until the heap is destroyed.
    pub mapped_bytes: usize,
    /// The part of it that is handed out, counted in whole pages.
    pub used_bytes: usize,
    /// The most the heap may hold.
    pub limit_bytes: usize,
    /// Whether the heap still exists.
    pub alive: bool,
}

/// A heap with addresses of its own, for one incarnation of an isolation
/// domain. Dropping it destroys it.
pub struct DomainHeap {
    inner: Arc<Inner>,
}

/// Take addresses for a new segment of `pages` pages and record `heap` as
/// their owner.
fn new_segment(heap: &Inner, pages: usize) -> Option<usize> {
    let len = pages * PAGE_SIZE;
    // Every length is a multiple of the smallest segment's, so every
    // segment starts at a multiple of it: any alignment up to that can be
    // had inside one.
    let base = NEXT_ADDRESS.fetch_add(len, Ordering::Relaxed);
    if base >= DOMAIN_AREA_END || len > DOMAIN_AREA_END - base {
        return None;
    }
    let owner = Owner {
        end: base + len,
        heap: heap.this.clone(),
    };
    SEGMENTS.lock().insert(base, owner);
    Some(base)
}

/// Put memory behind the page at `address`, with protection key `key`.
fn map_page(address: usize, key: u8) -> bool {
    let Some(paddr) = frame::alloc(0) else {
        return false;
    };
    if kspace::map_keyed_page(address, paddr, key) {
        return true;
    }
    // SAFETY: the frame was just allocated and is mapped nowhere.
    unsafe { frame::free(paddr, 0) };
    false
}

impl Inner {
    /// Allocate for `layout`, or return null: when the heap is destroyed,
    /// at its limit, or the system is out of memory.
    pub(crate) fn alloc(&self, layout: Layout) -> *mut u8 {
        with_key_open(self.key, || self.alloc_open(layout))
    }

    fn alloc_open(&self, layout: Layout) -> *mut u8 {
        let mut state = self.state.lock();
        if !state.alive {
            return ptr::null_mut();
        }
        let State { pages, depots, .. } = &mut *state;
        let mut take_pages = |count: usize, align: usize| {
            pages
                .take(
                    count,
                    align,
                    self.limit,
                    &mut |segment| new_segment(self, segment),
                    &mut |address| map_page(address, self.key),
                )
                .map(|address| address as *mut u8)
        };
        let block = match class_for(layout) {
            // SAFETY: `take_pages` returns pages of this heap's own
            // segments that are mapped, writable and handed to nobody
            // else.
            Some(class) => unsafe { depots[class].take(&mut || take_pages(1, 1)) },
            None => take_pages(
                layout.size().div_ceil(PAGE_SIZE),
                (layout.align() / PAGE_SIZE).max(1),
            ),
        };
        block.unwrap_or(ptr::null_mut())
    }

    /// Take back a block that [`alloc`](Inner::alloc) returned for
    /// `layout`.
    ///
    /// # Safety
    /// `pointer` must be such a block of this heap, no longer used.
    unsafe fn free(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: forwarded from the caller.
        with_key_open(self.key, || unsafe { self.free_open(pointer, layout) })
    }

    /// [`free`](Inner::free) with the heap's key open.
    ///
    /// # Safety
    /// As for `free`.
    unsafe fn free_open(&self, pointer: *mut u8, layout: Layout) {
        let mut state = self.state.lock();
        if !state.alive {
            // The whole heap is gone, this block with it.
            return;
        }
        let State { pages, depots, .. } = &mut *state;
        let known = match class_for(layout) {
            // SAFETY: the caller guarantees the block is an object of this
            // layout's class from this heap, hence inside a slab page of
            // that depot. An empty slab's page goes back to the page set.
            Some(class) => unsafe {
                depots[class]
                    .give(pointer, 0, &mut |page| {
                        pages.give(page as usize, 1);
                    })
                    .is_ok()
            },
            None => pages.give(pointer as usize, layout.size().div_ceil(PAGE_SIZE)),
        };
        assert!(known, "bad free of {pointer:p} into a domain heap");
    }
}

/// The heap the calling task allocates from, if it is not the kernel's.
pub(crate) fn current<'a>() -> Option<&'a Inner> {
    // With interrupts masked the caller is an interrupt handler or inside
    // a critical section of the kernel's: never domain code.
    if !irq::enabled() {
        return None;
    }
    // SAFETY: the task's heap pointer is set by `DomainHeap::run`, whose
    // frame holds a reference to the heap for as long as the pointer is
    // in place, and is put back by that frame or by the recovery gate
    // that abandons it, in which case the reference is never released.
    // Only the task itself changes the pointer, and the caller is that
    // task, in the middle of an allocation.
    unsafe { task::current_heap().as_ref() }
}

/// Who owns an exchange value created by the calling task right now: the
/// identifier of the domain heap it is inside, or 0 for the kernel. Unlike
/// [`current`] this does not depend on whether interrupts are masked: a
/// domain that makes a value while holding a spin lock still owns it.
pub(crate) fn current_owner() -> u64 {
    // SAFETY: as in `current`.
    unsafe { task::current_heap().as_ref() }.map_or(0, |heap| heap.id)
}

/// The identifier ([`DomainHeap::id`]) of the domain heap the calling task
/// allocates from; `None` for the kernel's. No two heaps have the same,
/// also over time.
pub fn current_heap_id() -> Option<u64> {
    match current_owner() {
        0 => None,
        id => Some(id),
    }
}

/// Whether `pointer` lies in the area domain heaps take addresses from.
pub(crate) fn contains(pointer: *mut u8) -> bool {
    (DOMAIN_AREA_BASE..DOMAIN_AREA_END).contains(&(pointer as usize))
}

/// Free a block that lies in the domain heap area.
///
/// # Safety
/// `pointer` must have been allocated for `layout` by the heap that owns
/// its address, and must not be used afterwards.
pub(crate) unsafe fn free(pointer: *mut u8, layout: Layout) {
    let owner = {
        let segments = SEGMENTS.lock();
        segments
            .range(..=pointer as usize)
            .next_back()
            .filter(|(_, owner)| (pointer as usize) < owner.end)
            .and_then(|(_, owner)| owner.heap.upgrade())
    };
    // No owner: the heap was destroyed, and the block with it.
    if let Some(heap) = owner {
        // SAFETY: forwarded from the caller; the address belongs to
        // `heap`.
        unsafe { heap.free(pointer, layout) };
    }
}

/// Run `action` with allocations coming from the kernel heap, whatever
/// heap the calling task is otherwise in.
///
/// For objects that must outlive the domain that asks for them: anything
/// the rest of the kernel keeps a reference to.
pub fn in_kernel_heap<R>(action: impl FnOnce() -> R) -> R {
    let previous = task::swap_heap(ptr::null());
    let result = action();
    task::swap_heap(previous);
    result
}

impl DomainHeap {
    /// Create a heap that may hold up to `limit_bytes` of memory. It
    /// takes none until something is allocated from it.
    pub fn new(limit_bytes: usize) -> DomainHeap {
        let inner = in_kernel_heap(|| {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let key = if crate::arch::protection_keys() {
                1 + ((id - 1) % 15) as u8
            } else {
                0
            };
            Arc::new_cyclic(|this| Inner {
                id,
                key,
                state: SpinLock::new(State {
                    alive: true,
                    pages: PageSet::new(),
                    depots: core::array::from_fn(Depot::new),
                }),
                limit: limit_bytes.div_ceil(PAGE_SIZE).max(1),
                this: this.clone(),
            })
        });
        DomainHeap { inner }
    }

    /// Run `action` with the calling task's allocations coming from this
    /// heap, except while interrupts are masked and inside
    /// [`in_kernel_heap`].
    ///
    /// What `action` allocates and leaves behind stays valid until the
    /// heap is destroyed, and not a moment longer.
    pub fn run<R>(&self, action: impl FnOnce() -> R) -> R {
        // The borrow keeps the heap alive while the task points at it. A
        // reference of this frame's own would be lost if `action` faults.
        let previous = task::swap_heap(Arc::as_ptr(&self.inner));
        let rights = task::swap_key_rights(rights_inside(self.inner.key));
        let result = action();
        task::swap_key_rights(rights);
        task::swap_heap(previous);
        result
    }

    /// The heap's identifier, see [`current_heap_id`].
    pub fn id(&self) -> u64 {
        self.inner.id
    }

    /// The protection key of the heap's pages; 0 where the CPU has none.
    pub fn protection_key(&self) -> u8 {
        self.inner.key
    }

    /// How much memory the heap uses.
    pub fn stats(&self) -> DomainHeapStats {
        let state = self.inner.state.lock();
        DomainHeapStats {
            mapped_bytes: state.pages.mapped_pages() * PAGE_SIZE,
            used_bytes: state.pages.used_pages() * PAGE_SIZE,
            limit_bytes: self.inner.limit * PAGE_SIZE,
            alive: state.alive,
        }
    }

    /// Take the heap out of existence: every page it holds goes back to
    /// the system and every address in it stops meaning anything, and the
    /// exchange values it owns are freed. No destructor of anything in
    /// the heap runs.
    ///
    /// Using a pointer into the heap afterwards is a page fault. A task
    /// that is still inside [`run`](DomainHeap::run) finds that it cannot
    /// allocate.
    ///
    /// This waits for other CPUs: do not call it with a spin lock held or
    /// with interrupts masked.
    pub fn destroy(&self) {
        let pages = {
            let mut state = self.inner.state.lock();
            if !state.alive {
                return;
            }
            state.alive = false;
            state.depots = core::array::from_fn(Depot::new);
            core::mem::replace(&mut state.pages, PageSet::new())
        };
        // What the domain owned on the exchange heap goes with it, and so
        // do the devices and interrupt lines it claimed.
        in_kernel_heap(|| {
            crate::exchange::reclaim(self.inner.id);
            crate::io::revoke(self.inner.id);
            crate::irq::revoke(self.inner.id);
        });
        in_kernel_heap(|| {
            // The frames can only be freed after every CPU has forgotten
            // the mappings, so they have to be remembered until then. If
            // there is no memory even for that, they are leaked: the
            // addresses die all the same.
            let tables = pages
                .segments()
                .map(|(_, len)| len / (SEGMENT_PAGES * PAGE_SIZE))
                .sum::<usize>();
            let mut frames = Vec::new();
            let remembered = frames
                .try_reserve_exact(pages.mapped_pages() + tables)
                .is_ok();
            for address in pages.mapped() {
                if let Some(paddr) = kspace::unmap_page(address)
                    && remembered
                {
                    frames.push(paddr);
                }
            }
            let mut segments = SEGMENTS.lock();
            for (base, len) in pages.segments() {
                segments.remove(&base);
                // The page tables that served the segment are empty now.
                for start in (base..base + len).step_by(SEGMENT_PAGES * PAGE_SIZE) {
                    if remembered && let Some(table) = kspace::detach_empty_table(start) {
                        frames.push(table);
                    }
                }
            }
            drop(segments);
            vm::flush_kernel();
            for paddr in frames {
                // SAFETY: each is a frame this heap allocated for a page
                // or a page table that only its pages used. Nothing maps
                // them any more and no CPU has a translation left.
                unsafe { frame::free(paddr, 0) };
            }
        });
    }
}

impl Drop for DomainHeap {
    fn drop(&mut self) {
        self.destroy();
    }
}
