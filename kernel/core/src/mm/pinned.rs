// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! User pages held for a device's DMA, as Linux's `pin_user_pages` holds
//! them.
//!
//! A program that reads a disk past any cache wants the device to write
//! straight into its pages. [`PinnedPages`] keeps those frames, whatever
//! the program does with its address space meanwhile, and
//! [`DmaSpace::map`](crate::dma::DmaSpace::map) lets a device at them. The
//! memory is as untyped as all user memory: a device that writes it does no
//! more than another thread of the program could.
//!
//! Copy-on-write must leave pages alone that a device writes: were the
//! program to get a copy, it would miss what the device writes after. So a
//! pin for writing is counted on the frame, does not make the page look
//! shared ([`VmSpace::protect`](super::vm::VmSpace::protect)), and tells
//! `fork` to copy the page for the child at once
//! ([`UFrame::is_pinned`]). Whoever pins a page for writing makes it the
//! program's own first, and both happen under the program's memory lock.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::vm::UFrame;
use super::{PAGE_SIZE, in_kernel_heap, phys_to_virt};

/// See the module's documentation. Dropping it lets go of the pages.
pub struct PinnedPages {
    frames: Vec<UFrame>,
    written: bool,
}

impl PinnedPages {
    /// Hold `frames`, for a device to write to if `written`, else only to
    /// read from.
    pub fn new(frames: Vec<UFrame>, written: bool) -> Arc<PinnedPages> {
        if written {
            frames.iter().for_each(UFrame::pin);
        }
        in_kernel_heap(|| Arc::new(PinnedPages { frames, written }))
    }

    /// The size of all the pages, in bytes.
    pub fn len(&self) -> usize {
        self.frames.len() * PAGE_SIZE
    }

    /// Whether it holds no page.
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Whether a device may write to them.
    pub fn is_written(&self) -> bool {
        self.written
    }

    pub(crate) fn paddr(&self, page: usize) -> usize {
        self.frames[page].paddr()
    }

    pub(crate) fn vaddr(&self, page: usize) -> usize {
        phys_to_virt(self.paddr(page))
    }

    /// Call `each` with the frame, the offset in it, the position in the
    /// whole and the length of each piece of the `len` bytes at `offset`.
    /// Panics if they are not all inside.
    fn pieces(
        &self,
        offset: usize,
        len: usize,
        mut each: impl FnMut(&UFrame, usize, usize, usize),
    ) {
        let mut done = 0;
        while done < len {
            let at = offset + done;
            let within = at % PAGE_SIZE;
            let chunk = (PAGE_SIZE - within).min(len - done);
            each(&self.frames[at / PAGE_SIZE], within, done, chunk);
            done += chunk;
        }
    }

    /// Copy `bytes.len()` bytes at `offset` out of the pages. Panics if
    /// they are not all inside.
    pub fn read(&self, offset: usize, bytes: &mut [u8]) {
        self.pieces(offset, bytes.len(), |frame, within, done, len| {
            frame
                .read_bytes(within, &mut bytes[done..done + len])
                .expect("a piece is inside its page");
        });
    }

    /// Copy `bytes` into the pages at `offset`. Panics if they do not all
    /// fit.
    pub fn write(&self, offset: usize, bytes: &[u8]) {
        self.pieces(offset, bytes.len(), |frame, within, done, len| {
            frame
                .write_bytes(within, &bytes[done..done + len])
                .expect("a piece is inside its page");
        });
    }
}

impl Drop for PinnedPages {
    fn drop(&mut self) {
        // The count of pins before the references, which go with the
        // vector: see `UFrame::is_alone`.
        if self.written {
            self.frames.iter().for_each(UFrame::unpin);
        }
    }
}
