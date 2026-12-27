// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Memory policy for Kestrel.
//!
//! The trusted core cuts frames into objects and keeps per-CPU caches of
//! free objects and free frames. How large those caches are, and how much
//! unused memory the heap holds on to, are trade-offs between speed and
//! memory. They are decided here, in safe Rust, through the core's
//! [`MemoryPolicy`] trait. The core clamps every answer, so nothing this
//! crate returns can break the allocator.

#![no_std]
#![forbid(unsafe_code)]

use kestrel_core::mm::{self, MemoryPolicy, frame};

/// The policy in use: sizes chosen for a general-purpose kernel.
struct Balanced;

impl MemoryPolicy for Balanced {
    fn heap_cache_capacity(&self, object_size: usize) -> usize {
        // Small objects come and go constantly, so a deep cache pays off.
        // Large ones are rarer and each cached one ties up more memory.
        match object_size {
            0..=128 => 32,
            129..=512 => 16,
            _ => 4,
        }
    }

    fn heap_spare_slabs(&self, object_size: usize) -> usize {
        // An empty slab is one frame. Keeping a couple avoids handing a
        // frame back only to ask for it again a moment later.
        if object_size <= 256 { 2 } else { 1 }
    }

    fn frame_cache_capacity(&self) -> usize {
        32
    }
}

static POLICY: Balanced = Balanced;

/// Register this policy with the core. Call once, early in kernel main.
/// Returns `false` if another policy was registered first.
pub fn init() -> bool {
    mm::set_memory_policy(&POLICY)
}

/// Where the machine's frames are.
#[derive(Clone, Copy, Debug)]
pub struct MemoryReport {
    /// Frames the kernel manages.
    pub total_frames: usize,
    /// Frames nobody uses: in the pool or in a CPU's cache.
    pub free_frames: usize,
    /// Frames the heap holds as slabs.
    pub heap_frames: usize,
    /// Frames in heap blocks that had to be put together from pages.
    pub mapped_frames: usize,
}

impl MemoryReport {
    /// Frames that are free or belong to the heap. Unlike `free_frames`
    /// this does not move when the heap merely grows or shrinks a slab, so
    /// it is the figure to compare when looking for leaked frames.
    pub fn uncommitted_frames(&self) -> usize {
        self.free_frames + self.heap_frames
    }
}

/// A snapshot of the memory counters.
pub fn report() -> MemoryReport {
    let frames = frame::stats();
    MemoryReport {
        total_frames: frames.total,
        free_frames: frames.free,
        heap_frames: mm::heap_stats().slab_frames,
        mapped_frames: mm::heap_stats().mapped_frames,
    }
}
