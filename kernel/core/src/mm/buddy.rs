// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Buddy allocator for physical frames.
//!
//! All bookkeeping lives in a metadata array indexed by frame number, and the
//! free lists are threaded through that array by index. Nothing is stored in
//! the free frames themselves, so the whole allocator is safe code and can be
//! tested on the host.
//!
//! Invariant: the first frame of every block is its *head* and carries the
//! block's state and order; every other frame of the block is `Tail`. Frames
//! that were never handed to the allocator are `Unmanaged`.

/// Largest block is `2^MAX_ORDER` frames (8 MiB with 4 KiB frames).
pub const MAX_ORDER: usize = 11;

const NIL: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum State {
    Unmanaged,
    Allocated,
    Free,
    Tail,
}

/// Per-frame bookkeeping.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct FrameMeta {
    state: State,
    order: u8,
    prev: u32,
    next: u32,
}

impl FrameMeta {
    /// A frame the allocator does not own.
    pub const UNMANAGED: Self = Self::with(State::Unmanaged, 0);

    const fn with(state: State, order: usize) -> Self {
        Self {
            state,
            order: order as u8,
            prev: NIL,
            next: NIL,
        }
    }
}

/// Why a block could not be freed. Each of these is a caller bug.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FreeError {
    /// The frame number is beyond the managed range.
    OutOfRange,
    /// The frame number is not a multiple of the block size.
    Misaligned,
    /// The frame is not the head of an allocated block (double free, or a
    /// frame that was never allocated).
    NotAllocated,
    /// The block was allocated with a different order.
    OrderMismatch,
}

/// Buddy allocator over frames `0..meta.len()`.
pub struct Buddy<'a> {
    meta: &'a mut [FrameMeta],
    heads: [u32; MAX_ORDER + 1],
    managed: usize,
    free: usize,
}

impl<'a> Buddy<'a> {
    /// Create an allocator that owns no frames yet.
    pub fn new(meta: &'a mut [FrameMeta]) -> Self {
        assert!(meta.len() < NIL as usize, "too many frames for u32 links");
        meta.fill(FrameMeta::UNMANAGED);
        Self {
            meta,
            heads: [NIL; MAX_ORDER + 1],
            managed: 0,
            free: 0,
        }
    }

    /// Hand frames `start..end` to the allocator as free memory. Frames
    /// beyond the metadata array are ignored.
    ///
    /// # Panics
    /// If any of the frames is already managed.
    pub fn add_range(&mut self, start: usize, end: usize) {
        let end = end.min(self.meta.len());
        for frame in start..end {
            assert!(
                self.meta[frame].state == State::Unmanaged,
                "frame {frame:#x} added twice"
            );
            self.meta[frame] = FrameMeta::with(State::Allocated, 0);
            self.managed += 1;
            // Freeing frame by frame lets the normal coalescing build the
            // largest possible blocks.
            self.release(frame, 0);
        }
    }

    /// Allocate a block of `2^order` frames. Returns its first frame number,
    /// which is a multiple of `2^order`.
    pub fn alloc(&mut self, order: usize) -> Option<usize> {
        let mut found = (order..=MAX_ORDER).find(|&o| self.heads[o] != NIL)?;
        let frame = self.heads[found] as usize;
        self.unlink(frame, found);
        // Split, returning the upper halves to the free lists.
        while found > order {
            found -= 1;
            self.push(frame + (1 << found), found);
        }
        self.meta[frame] = FrameMeta::with(State::Allocated, order);
        self.free -= 1 << order;
        Some(frame)
    }

    /// Return a block obtained from [`alloc`](Self::alloc) with the same order.
    pub fn free(&mut self, frame: usize, order: usize) -> Result<(), FreeError> {
        if order > MAX_ORDER {
            return Err(FreeError::OrderMismatch);
        }
        if frame >= self.meta.len() {
            return Err(FreeError::OutOfRange);
        }
        if frame & ((1 << order) - 1) != 0 {
            return Err(FreeError::Misaligned);
        }
        let meta = self.meta[frame];
        if meta.state != State::Allocated {
            return Err(FreeError::NotAllocated);
        }
        if meta.order as usize != order {
            return Err(FreeError::OrderMismatch);
        }
        self.release(frame, order);
        Ok(())
    }

    /// Number of frames the allocator owns, free or not.
    pub fn managed_frames(&self) -> usize {
        self.managed
    }

    /// Number of free frames.
    pub fn free_frames(&self) -> usize {
        self.free
    }

    /// Free a block whose head is `Allocated` with `order`, merging it with
    /// its buddy for as long as the buddy is a free block of the same order.
    fn release(&mut self, frame: usize, order: usize) {
        let freed = 1usize << order;
        let mut frame = frame;
        let mut order = order;
        while order < MAX_ORDER {
            let buddy = frame ^ (1 << order);
            if buddy + (1 << order) > self.meta.len() {
                break;
            }
            let other = self.meta[buddy];
            if other.state != State::Free || other.order as usize != order {
                break;
            }
            self.unlink(buddy, order);
            let (low, high) = (frame.min(buddy), frame.max(buddy));
            self.meta[high] = FrameMeta::with(State::Tail, 0);
            frame = low;
            order += 1;
        }
        self.push(frame, order);
        self.free += freed;
    }

    fn push(&mut self, frame: usize, order: usize) {
        let head = self.heads[order];
        self.meta[frame] = FrameMeta {
            state: State::Free,
            order: order as u8,
            prev: NIL,
            next: head,
        };
        if head != NIL {
            self.meta[head as usize].prev = frame as u32;
        }
        self.heads[order] = frame as u32;
    }

    fn unlink(&mut self, frame: usize, order: usize) {
        let FrameMeta { prev, next, .. } = self.meta[frame];
        if prev == NIL {
            self.heads[order] = next;
        } else {
            self.meta[prev as usize].next = next;
        }
        if next != NIL {
            self.meta[next as usize].prev = prev;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metas(n: usize) -> Vec<FrameMeta> {
        vec![FrameMeta::UNMANAGED; n]
    }

    #[test]
    fn coalesces_added_range_into_large_blocks() {
        let mut meta = metas(4096);
        let mut buddy = Buddy::new(&mut meta);
        buddy.add_range(0, 4096);
        assert_eq!(buddy.managed_frames(), 4096);
        assert_eq!(buddy.free_frames(), 4096);
        // 4096 frames are exactly two maximal blocks.
        let mut blocks = [
            buddy.alloc(MAX_ORDER).unwrap(),
            buddy.alloc(MAX_ORDER).unwrap(),
        ];
        blocks.sort();
        assert_eq!(blocks, [0, 2048]);
        assert!(buddy.alloc(0).is_none());
        assert_eq!(buddy.free_frames(), 0);
    }

    #[test]
    fn alloc_is_aligned_and_distinct() {
        let mut meta = metas(1024);
        let mut buddy = Buddy::new(&mut meta);
        buddy.add_range(0, 1024);
        let mut seen = std::collections::BTreeSet::new();
        for order in [0, 3, 1, 5, 0, 2] {
            let frame = buddy.alloc(order).unwrap();
            assert_eq!(frame % (1 << order), 0);
            for f in frame..frame + (1 << order) {
                assert!(seen.insert(f), "frame {f} handed out twice");
            }
        }
        assert_eq!(buddy.free_frames(), 1024 - seen.len());
    }

    #[test]
    fn free_restores_everything() {
        let mut meta = metas(2048);
        let mut buddy = Buddy::new(&mut meta);
        buddy.add_range(0, 2048);
        let mut blocks = Vec::new();
        for i in 0..200 {
            let order = i % 4;
            blocks.push((buddy.alloc(order).unwrap(), order));
        }
        // Free in a scrambled order.
        blocks.sort_by_key(|&(frame, _)| frame.wrapping_mul(2_654_435_761) % 2048);
        for (frame, order) in blocks {
            buddy.free(frame, order).unwrap();
        }
        assert_eq!(buddy.free_frames(), 2048);
        // Fully merged again: one maximal block is available.
        assert_eq!(buddy.alloc(MAX_ORDER), Some(0));
    }

    #[test]
    fn rejects_bad_frees() {
        let mut meta = metas(64);
        let mut buddy = Buddy::new(&mut meta);
        buddy.add_range(0, 64);
        let frame = buddy.alloc(2).unwrap();
        assert_eq!(buddy.free(frame, 1), Err(FreeError::OrderMismatch));
        assert_eq!(buddy.free(frame + 1, 0), Err(FreeError::NotAllocated));
        assert_eq!(buddy.free(frame + 2, 2), Err(FreeError::Misaligned));
        assert_eq!(buddy.free(1000, 0), Err(FreeError::OutOfRange));
        assert_eq!(buddy.free(frame, 2), Ok(()));
        assert_eq!(buddy.free(frame, 2), Err(FreeError::NotAllocated));
    }

    #[test]
    fn holes_are_never_allocated() {
        let mut meta = metas(256);
        let mut buddy = Buddy::new(&mut meta);
        buddy.add_range(3, 100);
        buddy.add_range(130, 256);
        let mut total = 0;
        while let Some(frame) = buddy.alloc(0) {
            assert!((3..100).contains(&frame) || (130..256).contains(&frame));
            total += 1;
        }
        assert_eq!(total, 97 + 126);
    }
}
