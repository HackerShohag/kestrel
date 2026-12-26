// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What a request hands back: its data in pieces, each in the heap or in
//! memory a driver lent ([`Memory`]), so that a read's data can stay in
//! the DMA buffer the device filled until its reader copies it to where
//! it goes. A device never reaches a Rust object, so a read into the
//! kernel's own memory gets no closer to Linux's DMA than this: one copy,
//! by the CPU, at the end. A program's pages it does reach
//! ([`Disk::transfer`](crate::Disk::transfer)).

use alloc::sync::Arc;
use alloc::vec::Vec;

use kestrel_vfs::{Errno, Result};

/// Memory a driver lends a read's data in, for as long as the reader
/// holds it: a DMA buffer the device filled. It is the driver's to give
/// back when the last holder lets go (on drop).
pub trait Memory: Send + Sync {
    /// Its size in bytes.
    fn len(&self) -> usize;

    /// Copy `bytes.len()` bytes at `offset` out, which [`Data`] keeps
    /// inside [`len`](Memory::len).
    fn read(&self, offset: usize, bytes: &mut [u8]);

    /// Whether it holds nothing.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The same memory in a form that does not depend on the driver, for a
    /// driver that may fail while the reader has it. `None` if there is no
    /// such form, and the data has to be copied.
    fn lease(&self) -> Option<Arc<dyn Memory>> {
        None
    }
}

enum Piece {
    Heap(Vec<u8>),
    Lent {
        memory: Arc<dyn Memory>,
        offset: usize,
        len: usize,
    },
}

impl Piece {
    fn len(&self) -> usize {
        match self {
            Piece::Heap(bytes) => bytes.len(),
            Piece::Lent { len, .. } => *len,
        }
    }

    /// Copy `out.len()` bytes from `offset` within the piece.
    fn copy(&self, offset: usize, out: &mut [u8]) {
        match self {
            Piece::Heap(bytes) => out.copy_from_slice(&bytes[offset..offset + out.len()]),
            Piece::Lent {
                memory, offset: at, ..
            } => memory.read(at + offset, out),
        }
    }
}

/// A request's data: pieces, in order.
#[derive(Default)]
pub struct Data {
    pieces: Vec<Piece>,
    len: usize,
}

impl core::fmt::Debug for Data {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "Data({} bytes in {} pieces)",
            self.len,
            self.pieces.len()
        )
    }
}

impl From<Vec<u8>> for Data {
    fn from(bytes: Vec<u8>) -> Data {
        let len = bytes.len();
        Data {
            pieces: if len == 0 {
                Vec::new()
            } else {
                alloc::vec![Piece::Heap(bytes)]
            },
            len,
        }
    }
}

impl Data {
    /// `len` bytes of `memory` from `offset` on; `EINVAL` if they are not
    /// all inside it.
    pub fn lent(memory: Arc<dyn Memory>, offset: usize, len: usize) -> Result<Data> {
        if offset.checked_add(len).is_none_or(|end| end > memory.len()) {
            return Err(Errno::EINVAL);
        }
        Ok(Data {
            pieces: if len == 0 {
                Vec::new()
            } else {
                alloc::vec![Piece::Lent {
                    memory,
                    offset,
                    len
                }]
            },
            len,
        })
    }

    /// How many bytes it holds.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether it holds nothing.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Put `other` after it, without copying either.
    pub fn append(&mut self, other: Data) {
        self.len += other.len;
        self.pieces.extend(other.pieces);
    }

    /// Copy `out.len()` bytes from `offset` on into `out`; `EINVAL` if
    /// they are not all there.
    pub fn copy_to(&self, offset: usize, out: &mut [u8]) -> Result<()> {
        if offset
            .checked_add(out.len())
            .is_none_or(|end| end > self.len)
        {
            return Err(Errno::EINVAL);
        }
        let (mut skip, mut done) = (offset, 0);
        for piece in &self.pieces {
            if done == out.len() {
                break;
            }
            let len = piece.len();
            if skip >= len {
                skip -= len;
                continue;
            }
            let take = (len - skip).min(out.len() - done);
            piece.copy(skip, &mut out[done..done + take]);
            done += take;
            skip = 0;
        }
        Ok(())
    }

    /// All of it in one heap buffer: moved if it is one already, copied
    /// otherwise.
    pub fn into_vec(mut self) -> Vec<u8> {
        if self.pieces.len() == 1 && matches!(self.pieces[0], Piece::Heap(_)) {
            let Some(Piece::Heap(bytes)) = self.pieces.pop() else {
                unreachable!("checked above");
            };
            return bytes;
        }
        let mut bytes = alloc::vec![0; self.len];
        self.copy_to(0, &mut bytes)
            .expect("the whole is inside itself");
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicBool, Ordering};

    struct Lent {
        bytes: Vec<u8>,
        dropped: Arc<AtomicBool>,
    }

    impl Memory for Lent {
        fn len(&self) -> usize {
            self.bytes.len()
        }

        fn read(&self, offset: usize, bytes: &mut [u8]) {
            bytes.copy_from_slice(&self.bytes[offset..offset + bytes.len()]);
        }
    }

    impl Drop for Lent {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn pieces_read_as_one_and_lent_memory_goes_back_with_the_last_holder() {
        let dropped = Arc::new(AtomicBool::new(false));
        let memory = Arc::new(Lent {
            bytes: (0..=255).collect(),
            dropped: dropped.clone(),
        });
        // Header and status around the data, as a driver's buffer has.
        let mut data = Data::from(alloc::vec![1, 2, 3]);
        data.append(Data::lent(memory.clone(), 16, 100).unwrap());
        data.append(Data::from(alloc::vec![9; 5]));
        assert_eq!(data.len(), 108);
        let mut out = [0; 6];
        data.copy_to(1, &mut out).unwrap();
        assert_eq!(out, [2, 3, 16, 17, 18, 19]);
        data.copy_to(100, &mut out).unwrap();
        assert_eq!(out, [113, 114, 115, 9, 9, 9]);
        assert_eq!(data.copy_to(103, &mut out), Err(Errno::EINVAL));
        assert_eq!(data.copy_to(usize::MAX, &mut out), Err(Errno::EINVAL));
        assert!(Data::lent(memory.clone(), 200, 57).is_err());
        let bytes = data.into_vec();
        assert_eq!(bytes.len(), 108);
        assert_eq!(&bytes[..4], &[1, 2, 3, 16]);
        assert_eq!(bytes[102], 115);
        drop(memory);
        assert!(dropped.load(Ordering::Relaxed));
    }

    #[test]
    fn one_heap_piece_moves_without_a_copy() {
        let bytes = alloc::vec![7; 4096];
        let at = bytes.as_ptr();
        let back = Data::from(bytes).into_vec();
        assert_eq!(back.as_ptr(), at);
        assert!(Data::from(Vec::new()).is_empty());
        assert!(Data::default().into_vec().is_empty());
    }
}
