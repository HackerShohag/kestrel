// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Buffers a disk's driver uses again and again. Not in Linux, whose
//! drivers map a request's own pages; Kestrel's devices reach those only if
//! they are a program's
//! ([`Request::map_data`](crate::block::mq::Request::map_data)).

use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec::Vec;

use super::{Coherent, DmaDevice};
use crate::error::{ENOMEM, Result};
use crate::sync::SpinLock;

/// How many bytes of finished requests' buffers a pool keeps for the next
/// ones.
const POOL_BYTES: usize = 8 << 20;

/// DMA buffers of finished requests, still mapped for the device, kept for
/// the next requests of the same size: allocating, zeroing, mapping and,
/// after the request, unmapping and flushing the IOMMU for each one costs
/// more than the transfer of a small one.
///
/// A buffer holds what its last user left in it. A pool therefore serves
/// one device.
pub struct BufferPool {
    kept: Arc<Kept>,
}

struct Kept {
    /// The buffers, and how many bytes they are.
    free: SpinLock<(Vec<Coherent<[u8]>>, usize)>,
}

impl BufferPool {
    /// An empty pool.
    #[allow(clippy::new_without_default)]
    pub fn new() -> BufferPool {
        BufferPool {
            kept: Arc::new(Kept {
                free: SpinLock::__new((Vec::new(), 0)),
            }),
        }
    }

    /// A buffer of `size` bytes, best a whole number of pages: one that was
    /// kept, or a new one of `dma`'s device; `ENOMEM` if there is none.
    pub fn get(&self, dma: &DmaDevice, size: usize) -> Result<PoolBuffer> {
        let kept = {
            let mut free = self.kept.free.lock();
            let (buffers, bytes) = &mut *free;
            // One that a reader still has a lease of is not free yet.
            let found = buffers
                .iter()
                .position(|buffer| buffer.size() == size && !buffer.is_leased());
            found.map(|at| {
                *bytes -= size;
                buffers.swap_remove(at)
            })
        };
        let buffer = match kept {
            Some(buffer) => buffer,
            None => dma.zeroed_slice::<u8>(size).map_err(|_| ENOMEM)?,
        };
        Ok(PoolBuffer {
            buffer: Some(buffer),
            pool: Arc::downgrade(&self.kept),
        })
    }
}

impl Kept {
    fn put(&self, buffer: Coherent<[u8]>) {
        let mut free = self.free.lock();
        let (buffers, bytes) = &mut *free;
        if *bytes + buffer.size() <= POOL_BYTES {
            *bytes += buffer.size();
            buffers.push(buffer);
        }
    }
}

/// A buffer of a [`BufferPool`], which goes back there when its last holder
/// (the driver, or for a read the reader it was lent to) lets go.
pub struct PoolBuffer {
    buffer: Option<Coherent<[u8]>>,
    pool: Weak<Kept>,
}

impl core::ops::Deref for PoolBuffer {
    type Target = Coherent<[u8]>;

    fn deref(&self) -> &Coherent<[u8]> {
        self.buffer.as_ref().expect("held until dropped")
    }
}

impl Drop for PoolBuffer {
    fn drop(&mut self) {
        if let (Some(buffer), Some(pool)) = (self.buffer.take(), self.pool.upgrade()) {
            pool.put(buffer);
        }
    }
}

impl kestrel_blk::Memory for PoolBuffer {
    fn len(&self) -> usize {
        self.size()
    }

    fn read(&self, offset: usize, bytes: &mut [u8]) {
        kestrel_blk::Memory::read(&**self, offset, bytes);
    }

    fn lease(&self) -> Option<Arc<dyn kestrel_blk::Memory>> {
        kestrel_blk::Memory::lease(&**self)
    }
}
