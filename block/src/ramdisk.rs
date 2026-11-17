// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A disk in memory: one frame from the frame pool per block, taken when
//! the block is first written. Blocks never written read as zeros.
//!
//! It has one queue per CPU. A request is carried out on the CPU that made
//! it and finishes before `submit` returns. The frames are untyped user
//! frames, so the driver copies in and out through the core and needs no
//! `unsafe` of its own.

use alloc::vec::Vec;

use kestrel_core::cpu;
use kestrel_core::mm::vm::UFrame;
use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

use crate::{BLOCK_SIZE, Completion, Device, Operation, Request};

pub struct RamDisk {
    /// A lock per block: requests on different blocks share nothing.
    blocks: Vec<SpinLock<Option<UFrame>>>,
}

impl RamDisk {
    /// A disk of `blocks` blocks. Memory is taken only as blocks are
    /// written.
    pub fn new(blocks: u64) -> RamDisk {
        RamDisk {
            blocks: (0..blocks).map(|_| SpinLock::new(None)).collect(),
        }
    }

    fn read_block(&self, block: usize, out: &mut [u8]) -> Result<()> {
        match &*self.blocks[block].lock() {
            Some(frame) => frame.read_bytes(0, out).map_err(|_| Errno::EIO),
            None => {
                out.fill(0);
                Ok(())
            }
        }
    }

    fn write_block(&self, block: usize, data: &[u8]) -> Result<()> {
        let mut slot = self.blocks[block].lock();
        if slot.is_none() {
            *slot = Some(UFrame::alloc_zeroed().ok_or(Errno::ENOSPC)?);
        }
        let frame = slot.as_ref().expect("just made sure");
        frame.write_bytes(0, data).map_err(|_| Errno::EIO)
    }
}

impl Device for RamDisk {
    fn blocks(&self) -> u64 {
        self.blocks.len() as u64
    }

    fn queues(&self) -> usize {
        cpu::present_count().max(1)
    }

    fn submit(&self, _queue: usize, mut request: Request, done: Completion) {
        let first = request.block as usize;
        let result = match request.operation {
            Operation::Read => request
                .data
                .chunks_mut(BLOCK_SIZE)
                .enumerate()
                .try_for_each(|(index, out)| self.read_block(first + index, out)),
            Operation::Write => request
                .data
                .chunks(BLOCK_SIZE)
                .enumerate()
                .try_for_each(|(index, data)| self.write_block(first + index, data)),
            // Memory is as durable as it gets.
            Operation::Flush => Ok(()),
        };
        done.complete(result.map(|()| request.data));
    }
}
