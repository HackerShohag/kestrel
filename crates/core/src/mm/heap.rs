// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The boot heap behind `alloc`.
//!
//! Small requests are served from power-of-two size classes carved out of
//! single frames; larger ones go straight to the frame pool. Memory is
//! reached through the direct map.
//!
//! This is deliberately simple. The per-core slab allocator is policy and
//! will replace it from outside the core.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr;

use super::{PAGE_SIZE, frame, phys_to_virt, virt_to_phys};
use crate::sync::SpinLock;

const MIN_SHIFT: u32 = 4; // 16 bytes
const MAX_SHIFT: u32 = 11; // 2048 bytes
const CLASSES: usize = (MAX_SHIFT - MIN_SHIFT + 1) as usize;

struct FreeObject {
    next: *mut FreeObject,
}

struct Classes {
    free: [*mut FreeObject; CLASSES],
}

// SAFETY: the raw pointers are list links owned by the heap; they are only
// followed while the lock around `Classes` is held.
unsafe impl Send for Classes {}

/// Where a request is served from.
enum Route {
    /// Size class index.
    Class(usize),
    /// Frame pool order.
    Frames(usize),
}

fn route(layout: Layout) -> Route {
    // A power-of-two block at least as large as the alignment is aligned
    // well enough, in both the size classes and the frame pool.
    let size = layout.size().max(layout.align()).max(1 << MIN_SHIFT);
    if size <= 1 << MAX_SHIFT {
        Route::Class((size.next_power_of_two().trailing_zeros() - MIN_SHIFT) as usize)
    } else {
        let frames = size.div_ceil(PAGE_SIZE);
        Route::Frames(frames.next_power_of_two().trailing_zeros() as usize)
    }
}

struct KernelHeap {
    classes: SpinLock<Classes>,
}

#[global_allocator]
static HEAP: KernelHeap = KernelHeap {
    classes: SpinLock::new(Classes {
        free: [ptr::null_mut(); CLASSES],
    }),
};

// SAFETY: `alloc` returns either null or a block of at least `layout.size()`
// bytes aligned to `layout.align()` that is not in use by anyone else:
// class objects are popped from a free list under the lock, and frame blocks
// come from the pool, which never hands out a frame twice. `dealloc` puts a
// block back where `route` says the same layout came from.
unsafe impl GlobalAlloc for KernelHeap {
    // SAFETY: the contract is `GlobalAlloc::alloc`'s: `layout` has non-zero size.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match route(layout) {
            Route::Frames(order) => match frame::alloc(order) {
                Some(paddr) => phys_to_virt(paddr) as *mut u8,
                None => ptr::null_mut(),
            },
            Route::Class(class) => {
                let mut classes = self.classes.lock();
                if classes.free[class].is_null() {
                    let Some(paddr) = frame::alloc(0) else {
                        return ptr::null_mut();
                    };
                    let size = 1usize << (class as u32 + MIN_SHIFT);
                    let base = phys_to_virt(paddr);
                    for offset in (0..PAGE_SIZE).step_by(size) {
                        let object = (base + offset) as *mut FreeObject;
                        // SAFETY: `object` lies in the frame just allocated,
                        // is aligned to `size` (at least 16) and is unused.
                        unsafe {
                            object.write(FreeObject {
                                next: classes.free[class],
                            });
                        }
                        classes.free[class] = object;
                    }
                }
                let object = classes.free[class];
                // SAFETY: the list is non-empty here and its nodes are valid
                // `FreeObject`s written by the refill above or by `dealloc`.
                classes.free[class] = unsafe { (*object).next };
                object.cast()
            }
        }
    }

    // SAFETY: the contract is `GlobalAlloc::dealloc`'s: `pointer` came from
    // `alloc` with this same `layout` and is not used afterwards.
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        match route(layout) {
            // SAFETY: the caller guarantees the block came from `alloc` with
            // this layout and is no longer used.
            Route::Frames(order) => unsafe { frame::free(virt_to_phys(pointer as usize), order) },
            Route::Class(class) => {
                let mut classes = self.classes.lock();
                let object = pointer.cast::<FreeObject>();
                // SAFETY: the block is unused, at least 16 bytes and aligned
                // to its class size, so it can hold a list node.
                unsafe {
                    object.write(FreeObject {
                        next: classes.free[class],
                    });
                }
                classes.free[class] = object;
            }
        }
    }
}
