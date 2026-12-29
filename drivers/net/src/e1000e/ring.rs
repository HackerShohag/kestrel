// SPDX-License-Identifier: GPL-2.0-only

// Copyright(c) 1999 - 2018 Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/net/ethernet/intel/e1000e/netdev.c
// (GPL-2.0-only), onto kestrel-rfl.

//! The descriptor rings.
//!
//! Every descriptor has a buffer of its own for as long as the ring exists,
//! and frames are copied in and out: Kestrel lends the card no memory of
//! anybody else's. So a frame is always one descriptor, and a ring needs no
//! bookkeeping besides its two ends.

use alloc::vec;
use alloc::vec::Vec;

use kernel::dma::{Coherent, DmaDevice, dma_rmb, dma_wmb};
use kernel::prelude::*;

use super::hw::Regs;
use super::regs::desc;

/// Descriptors of a ring (`E1000_DEFAULT_TXD`, `E1000_DEFAULT_RXD`).
pub const COUNT: usize = 256;
/// A buffer's size, what `RCTL` says (`adapter->rx_buffer_len`): room for
/// the longest frame.
pub const BUFFER: usize = 2048;
/// How many buffers the card gets at a time (`E1000_RX_BUFFER_WRITE`).
const RX_BUFFER_WRITE: usize = 16;

const PAGE: usize = 4096;
const PER_PAGE: usize = PAGE / BUFFER;

/// The descriptors and their buffers.
struct Memory {
    desc: Coherent<[u8]>,
    pages: Vec<Coherent<[u8]>>,
}

impl Memory {
    fn new(dma: &DmaDevice) -> Result<Memory> {
        let desc = dma.zeroed_slice(COUNT * desc::LEN)?;
        let mut pages = Vec::new();
        for _ in 0..COUNT / PER_PAGE {
            pages.push(dma.zeroed_slice(PAGE)?);
        }
        Ok(Memory { desc, pages })
    }

    /// Descriptor `index`'s buffer: its page and where in it.
    fn buffer(&self, index: usize) -> (&Coherent<[u8]>, usize) {
        (&self.pages[index / PER_PAGE], index % PER_PAGE * BUFFER)
    }

    fn buffer_address(&self, index: usize) -> u64 {
        let (page, offset) = self.buffer(index);
        page.dma_address() + offset as u64
    }

    fn read<const N: usize>(&self, index: usize, offset: usize) -> [u8; N] {
        let mut bytes = [0; N];
        // Inside the ring by construction.
        let _ = self.desc.read_bytes(index * desc::LEN + offset, &mut bytes);
        bytes
    }

    fn write(&self, index: usize, offset: usize, bytes: &[u8]) {
        let _ = self.desc.write_bytes(index * desc::LEN + offset, bytes);
    }

    fn clear(&self) {
        for index in 0..COUNT {
            self.write(index, 0, &[0; desc::LEN]);
        }
    }
}

/// `e1000_desc_unused`: one always stays free, or a full ring would look
/// like an empty one.
fn unused(next_to_use: usize, next_to_clean: usize) -> usize {
    if next_to_clean > next_to_use {
        next_to_clean - next_to_use - 1
    } else {
        COUNT + next_to_clean - next_to_use - 1
    }
}

/// Where a legacy transmit descriptor has its fields.
mod tx {
    pub const ADDRESS: usize = 0;
    pub const LOWER: usize = 8;
    pub const UPPER: usize = 12;
}

/// Where an extended receive descriptor has its fields, once written back.
mod rx {
    pub const ADDRESS: usize = 0;
    pub const STATUS_ERROR: usize = 8;
    pub const LENGTH: usize = 12;
}

/// What a cleaning freed.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Cleaned {
    pub packets: usize,
    pub bytes: usize,
}

/// The transmit ring.
pub struct TxRing {
    memory: Memory,
    /// The ring's tail register.
    tail: usize,
    /// The card has the ring. Not while it is reset: a path that was late
    /// must not move the tail then.
    running: bool,
    next_to_use: usize,
    next_to_clean: usize,
    /// Of each queued frame, its length and when it was queued.
    queued: [(u16, u64); COUNT],
}

impl TxRing {
    pub fn new(dma: &DmaDevice, tail: usize) -> Result<TxRing> {
        Ok(TxRing {
            memory: Memory::new(dma)?,
            tail,
            running: false,
            next_to_use: 0,
            next_to_clean: 0,
            queued: [(0, 0); COUNT],
        })
    }

    pub fn dma_address(&self) -> u64 {
        self.memory.desc.dma_address()
    }

    /// Forget every frame (`e1000_clean_tx_ring`); the card is stopped.
    pub fn reset(&mut self) {
        self.running = false;
        self.memory.clear();
        (self.next_to_use, self.next_to_clean) = (0, 0);
    }

    /// The card knows where the ring is.
    pub fn start(&mut self) {
        self.running = true;
    }

    pub fn unused(&self) -> usize {
        unused(self.next_to_use, self.next_to_clean)
    }

    /// Queue `frame` (`e1000_xmit_frame`) at the time `now`; `cmd` is
    /// `adapter->txd_cmd`. False if there is no room, or the frame is too
    /// long for a buffer.
    pub fn queue(&mut self, regs: &Regs, frame: &[u8], cmd: u32, now: u64) -> bool {
        /// The card pads frames, but cannot take ones shorter than this.
        const SHORTEST: usize = 17;
        if !self.running || self.unused() == 0 || frame.len() > BUFFER {
            return false;
        }
        let index = self.next_to_use;
        let (page, offset) = self.memory.buffer(index);
        let len = frame.len().max(SHORTEST);
        if page.write_bytes(offset, frame).is_err()
            || page
                .write_bytes(offset + frame.len(), &[0; SHORTEST][..len - frame.len()])
                .is_err()
        {
            return false;
        }
        let address = self.memory.buffer_address(index);
        self.memory
            .write(index, tx::ADDRESS, &address.to_le_bytes());
        self.memory.write(index, tx::UPPER, &[0; 4]);
        self.memory.write(
            index,
            tx::LOWER,
            &(desc::TXD_CMD_IFCS | cmd | len as u32).to_le_bytes(),
        );
        self.queued[index] = (len as u16, now);
        self.next_to_use = (index + 1) % COUNT;
        // The card may fetch the descriptor as soon as the tail moves.
        dma_wmb();
        regs.write(self.tail, self.next_to_use as u32);
        true
    }

    /// Take back what the card has sent (`e1000_clean_tx_irq`).
    pub fn clean(&mut self) -> Cleaned {
        let mut cleaned = Cleaned::default();
        while self.next_to_clean != self.next_to_use {
            let index = self.next_to_clean;
            let status = u32::from_le_bytes(self.memory.read(index, tx::UPPER));
            if status & desc::TXD_STAT_DD == 0 {
                break;
            }
            self.memory.write(index, tx::UPPER, &[0; 4]);
            cleaned.packets += 1;
            cleaned.bytes += usize::from(self.queued[index].0);
            self.next_to_clean = (index + 1) % COUNT;
        }
        cleaned
    }

    /// When the oldest frame the card still has was queued.
    pub fn oldest(&self) -> Option<u64> {
        (self.next_to_clean != self.next_to_use).then(|| self.queued[self.next_to_clean].1)
    }
}

/// The receive ring.
pub struct RxRing {
    memory: Memory,
    tail: usize,
    /// As for [`TxRing`].
    running: bool,
    next_to_use: usize,
    next_to_clean: usize,
    /// In the middle of a frame that is longer than a buffer
    /// (`FLAG2_IS_DISCARDING`).
    discarding: bool,
}

impl RxRing {
    pub fn new(dma: &DmaDevice, tail: usize) -> Result<RxRing> {
        Ok(RxRing {
            memory: Memory::new(dma)?,
            tail,
            running: false,
            next_to_use: 0,
            next_to_clean: 0,
            discarding: false,
        })
    }

    pub fn dma_address(&self) -> u64 {
        self.memory.desc.dma_address()
    }

    /// `e1000_clean_rx_ring`; the card is stopped.
    pub fn reset(&mut self) {
        self.running = false;
        self.memory.clear();
        (self.next_to_use, self.next_to_clean) = (0, 0);
        self.discarding = false;
    }

    /// The card knows where the ring is and receives: give it every buffer.
    pub fn start(&mut self, regs: &Regs) {
        self.running = true;
        self.fill(regs);
    }

    /// Give the card every free buffer (`e1000_alloc_rx_buffers`).
    fn fill(&mut self, regs: &Regs) {
        for _ in 0..unused(self.next_to_use, self.next_to_clean) {
            let index = self.next_to_use;
            // The card wrote its results over the address.
            let mut descriptor = [0; desc::LEN];
            descriptor[rx::ADDRESS..rx::ADDRESS + 8]
                .copy_from_slice(&self.memory.buffer_address(index).to_le_bytes());
            self.memory.write(index, 0, &descriptor);
            if index.is_multiple_of(RX_BUFFER_WRITE) {
                dma_wmb();
                regs.write(self.tail, index as u32);
            }
            self.next_to_use = (index + 1) % COUNT;
        }
    }

    /// Take up to `budget` descriptors the card has filled
    /// (`e1000_clean_rx_irq`): the good frames go to `frames`. How many
    /// descriptors there were.
    pub fn clean(&mut self, regs: &Regs, budget: usize, frames: &mut Vec<Vec<u8>>) -> usize {
        let mut done = 0;
        let mut since_fill = 0;
        while self.running && done < budget {
            let index = self.next_to_clean;
            let status = u32::from_le_bytes(self.memory.read(index, rx::STATUS_ERROR));
            if status & desc::RXD_STAT_DD == 0 {
                break;
            }
            // The rest of the descriptor and the frame after the bit that
            // says they are there.
            dma_rmb();
            done += 1;
            since_fill += 1;
            let len = usize::from(u16::from_le_bytes(self.memory.read(index, rx::LENGTH)));
            let last = status & desc::RXD_STAT_EOP != 0;
            let bad = self.discarding || !last || status & desc::RXDEXT_ERR_FRAME_ERR_MASK != 0;
            // A frame in several buffers is too long; so is its last part.
            self.discarding = !last;
            if !bad && let Some(frame) = self.frame(index, len) {
                frames.push(frame);
            }
            self.memory.write(index, rx::STATUS_ERROR, &[0]);
            self.next_to_clean = (index + 1) % COUNT;
            // One at a time would be slow, and all at the end too late.
            if since_fill >= RX_BUFFER_WRITE {
                self.fill(regs);
                since_fill = 0;
            }
        }
        if since_fill > 0 {
            self.fill(regs);
        }
        done
    }

    /// A copy of the `len` bytes in descriptor `index`'s buffer. The length
    /// is the card's word, so it is checked.
    fn frame(&self, index: usize, len: usize) -> Option<Vec<u8>> {
        if len == 0 || len > BUFFER {
            return None;
        }
        let mut frame = vec![0; len];
        let (page, offset) = self.memory.buffer(index);
        page.read_bytes(offset, &mut frame).ok()?;
        Some(frame)
    }
}
