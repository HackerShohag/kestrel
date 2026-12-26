// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The host's stand-in for a program's pages held for a device, for the
//! unit tests of the crates that pass them on: plain bytes.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::PAGE_SIZE;
use crate::sync::SpinLock;

/// See the kernel's `mm::pinned::PinnedPages`.
pub struct PinnedPages {
    bytes: SpinLock<Vec<u8>>,
    written: bool,
}

impl PinnedPages {
    /// Pages that hold `bytes`, a whole number of pages.
    pub fn from_bytes(bytes: Vec<u8>, written: bool) -> Arc<PinnedPages> {
        assert!(bytes.len().is_multiple_of(PAGE_SIZE));
        Arc::new(PinnedPages {
            bytes: SpinLock::new(bytes),
            written,
        })
    }

    pub fn len(&self) -> usize {
        self.bytes.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_written(&self) -> bool {
        self.written
    }

    pub fn read(&self, offset: usize, bytes: &mut [u8]) {
        bytes.copy_from_slice(&self.bytes.lock()[offset..offset + bytes.len()]);
    }

    pub fn write(&self, offset: usize, bytes: &[u8]) {
        self.bytes.lock()[offset..offset + bytes.len()].copy_from_slice(bytes);
    }
}
