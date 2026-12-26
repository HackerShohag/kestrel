// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Where a transfer in place goes to or comes from: a run of bytes in a
//! program's pages, which the device reads or writes itself.

use alloc::sync::Arc;

use kestrel_core::mm::pinned::PinnedPages;
use kestrel_vfs::{Errno, Result};

/// `len` bytes from byte `offset` of `pages` on. A clone is another name
/// for the same bytes, and holds the pages too.
#[derive(Clone)]
pub struct Span {
    pages: Arc<PinnedPages>,
    offset: usize,
    len: usize,
}

impl core::fmt::Debug for Span {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Span({} bytes at {})", self.len, self.offset)
    }
}

impl Span {
    /// `EINVAL` if the bytes are not all in `pages`.
    pub fn new(pages: Arc<PinnedPages>, offset: usize, len: usize) -> Result<Span> {
        if offset.checked_add(len).is_none_or(|end| end > pages.len()) {
            return Err(Errno::EINVAL);
        }
        Ok(Span { pages, offset, len })
    }

    /// The `len` bytes at `offset` of it. `EINVAL` if they are not all
    /// inside.
    pub fn slice(&self, offset: usize, len: usize) -> Result<Span> {
        if offset.checked_add(len).is_none_or(|end| end > self.len) {
            return Err(Errno::EINVAL);
        }
        Ok(Span {
            pages: self.pages.clone(),
            offset: self.offset + offset,
            len,
        })
    }

    /// The pages it lies in.
    pub fn pages(&self) -> &Arc<PinnedPages> {
        &self.pages
    }

    /// Where in the pages it starts.
    pub fn offset(&self) -> usize {
        self.offset
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether the device may write to it.
    pub fn is_written(&self) -> bool {
        self.pages.is_written()
    }

    /// Copy `bytes.len()` bytes at `offset` out of it. Panics if they are
    /// not all inside.
    pub fn read(&self, offset: usize, bytes: &mut [u8]) {
        assert!(bytes.len() <= self.len && offset <= self.len - bytes.len());
        self.pages.read(self.offset + offset, bytes);
    }

    /// Copy `bytes` into it at `offset`. Panics if they do not all fit.
    pub fn write(&self, offset: usize, bytes: &[u8]) {
        assert!(bytes.len() <= self.len && offset <= self.len - bytes.len());
        self.pages.write(self.offset + offset, bytes);
    }

    /// Copy all of `data`, which is as long, into it.
    pub fn fill(&self, data: &crate::Data) -> Result<()> {
        if data.len() != self.len {
            return Err(Errno::EIO);
        }
        let mut piece = alloc::vec![0; self.len.min(64 << 10)];
        let mut at = 0;
        while at < self.len {
            let len = piece.len().min(self.len - at);
            data.copy_to(at, &mut piece[..len])?;
            self.write(at, &piece[..len]);
            at += len;
        }
        Ok(())
    }
}
