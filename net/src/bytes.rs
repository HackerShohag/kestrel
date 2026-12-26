// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A queue of bytes that never needs much memory in one piece.
//!
//! What a peer sends or a program leaves unread decides how long a
//! connection's queues get, up to some megabytes. In one buffer that
//! doubles when it is full, that would ask the page allocator for more
//! than its largest block, and there is nobody to tell that it failed.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// The size of each piece but the last.
pub(crate) const PIECE: usize = 64 * 1024;

/// The queue. Bytes come in at the end and leave at the front.
#[derive(Default)]
pub(crate) struct Bytes {
    /// All but the last are full, so that a position tells the piece.
    pieces: VecDeque<Vec<u8>>,
    /// Where in the first piece the queue begins; less than [`PIECE`].
    start: usize,
    len: usize,
    /// An empty piece for the next time one is needed.
    spare: Vec<u8>,
}

impl Bytes {
    pub(crate) const fn new() -> Bytes {
        Bytes {
            pieces: VecDeque::new(),
            start: 0,
            len: 0,
            spare: Vec::new(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Add `data` at the end.
    pub(crate) fn extend(&mut self, mut data: &[u8]) {
        self.len += data.len();
        while !data.is_empty() {
            let last = match self.pieces.back_mut() {
                Some(last) if last.len() < PIECE => last,
                _ => {
                    self.pieces.push_back(core::mem::take(&mut self.spare));
                    continue;
                }
            };
            let (now, rest) = data.split_at(data.len().min(PIECE - last.len()));
            let wanted = last.len() + now.len();
            if wanted > last.capacity() {
                // Twice as much as before, as a `Vec` grows, but no more
                // than a piece.
                let capacity = wanted.max(2 * last.capacity()).min(PIECE);
                last.reserve_exact(capacity - last.len());
            }
            last.extend_from_slice(now);
            data = rest;
        }
    }

    /// Remove the first `count` bytes, or all.
    pub(crate) fn consume(&mut self, count: usize) {
        let count = count.min(self.len);
        self.len -= count;
        self.start += count;
        while self.start >= PIECE || self.len == 0 {
            let Some(mut gone) = self.pieces.pop_front() else {
                self.start = 0;
                return;
            };
            self.start = self.start.saturating_sub(PIECE);
            gone.clear();
            self.spare = gone;
        }
    }

    /// The bytes from `offset` on, piece by piece.
    pub(crate) fn from(&self, offset: usize) -> impl Iterator<Item = &[u8]> {
        let at = self.start + offset.min(self.len);
        let mut skip = at % PIECE;
        self.pieces
            .iter()
            .skip(at / PIECE)
            .map(move |piece| &piece[core::mem::take(&mut skip).min(piece.len())..])
    }

    /// Copy the first bytes to `buffer`; how many.
    pub(crate) fn peek(&self, buffer: &mut [u8]) -> usize {
        let mut copied = 0;
        for piece in self.from(0) {
            let len = piece.len().min(buffer.len() - copied);
            buffer[copied..copied + len].copy_from_slice(&piece[..len]);
            copied += len;
            if copied == buffer.len() {
                break;
            }
        }
        copied
    }

    /// A copy of at most `len` bytes from `offset` on.
    pub(crate) fn copy(&self, offset: usize, len: usize) -> Vec<u8> {
        let len = len.min(self.len.saturating_sub(offset));
        let mut copy = Vec::with_capacity(len);
        for piece in self.from(offset) {
            let more = piece.len().min(len - copy.len());
            copy.extend_from_slice(&piece[..more]);
            if copy.len() == len {
                break;
            }
        }
        copy
    }

    /// Give back the memory kept for later.
    pub(crate) fn trim(&mut self) {
        self.spare = Vec::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the queue should hold, beside the queue.
    fn check(queue: &Bytes, model: &VecDeque<u8>) {
        assert_eq!(queue.len(), model.len());
        assert_eq!(queue.is_empty(), model.is_empty());
        let all: Vec<u8> = queue.from(0).flatten().copied().collect();
        assert!(all.iter().eq(model), "other bytes");
        let pieces = queue.pieces.iter().chain([&queue.spare]);
        assert!(pieces.into_iter().all(|piece| piece.capacity() <= PIECE));
    }

    #[test]
    fn it_does_what_one_buffer_does() {
        let (mut queue, mut model) = (Bytes::new(), VecDeque::new());
        let mut random = 1u32;
        let mut next = 0u8;
        for round in 0..400 {
            random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let count = (random >> 8) as usize % (3 * PIECE);
            // Longer and longer first, then until it is empty.
            if random >> 30 != 0 && round < 200 {
                let data: Vec<u8> = (0..count)
                    .map(|_| {
                        next = next.wrapping_mul(5).wrapping_add(1);
                        next
                    })
                    .collect();
                queue.extend(&data);
                model.extend(&data);
            } else {
                queue.consume(count);
                model.drain(..count.min(model.len()));
            }
            if round % 20 == 0 {
                check(&queue, &model);
            }
            let offset = count.min(model.len());
            let part: Vec<u8> = model.range(offset..).take(1448).copied().collect();
            assert_eq!(queue.copy(offset, 1448), part);
            let mut buffer = [0; 5000];
            let peeked = queue.peek(&mut buffer);
            assert_eq!(peeked, model.len().min(5000));
            assert!(buffer[..peeked].iter().eq(model.range(..peeked)));
        }
        check(&queue, &model);
        assert!(queue.is_empty() && queue.pieces.is_empty());
    }

    #[test]
    fn whole_pieces_come_and_go() {
        let mut queue = Bytes::new();
        queue.extend(&[1; PIECE]);
        queue.extend(&[]);
        assert_eq!(queue.from(PIECE).count(), 0);
        queue.extend(&[2; PIECE]);
        queue.consume(PIECE);
        assert_eq!((queue.start, queue.pieces.len()), (0, 1));
        assert_eq!(queue.copy(PIECE - 1, 9), [2]);
        assert_eq!(queue.copy(PIECE, 9), []);
        queue.consume(usize::MAX);
        assert_eq!(queue.spare.capacity(), PIECE);
        queue.trim();
        assert_eq!(queue.spare.capacity(), 0);
        assert_eq!(queue.peek(&mut [0; 4]), 0);
    }
}
