// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2011-2014, Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/nvme/host/pci.c
// (GPL-2.0-only), onto kestrel-rfl.

//! A submission queue and the completion queue its commands end in.
//!
//! The driver writes commands at the submission queue's tail and tells the
//! controller the new tail in a doorbell register. The controller writes
//! completions with a phase bit that changes on every round through the
//! queue, which is how the driver tells new ones; it acknowledges them
//! with the completion queue's doorbell.
//!
//! Emulated controllers can read the doorbells from memory instead (the
//! *shadow* doorbells) and say up to where they need no register write,
//! which would be an exit from the virtual machine.

use core::sync::atomic::{Ordering, fence};

use alloc::sync::Arc;

use kernel::dma::{self, Coherent, DmaDevice};
use kernel::error::code::ENODEV;
use kernel::io::Io;
use kernel::pci::DevresBar;
use kernel::prelude::*;
use kernel::sync::SpinLock;

use crate::spec::{CQE_LEN, CTRL_PAGE_SIZE, Command, Completion, SQE_LEN, reg};

/// The controller's registers.
pub struct Registers {
    bar: DevresBar,
}

impl Registers {
    /// The registers in `bar`.
    pub fn new(bar: DevresBar) -> Registers {
        Registers { bar }
    }

    /// Read a register; `ENODEV` if the driver is unbound.
    pub fn read32(&self, offset: usize) -> Result<u32> {
        let bar = self.bar.try_access().ok_or(ENODEV)?;
        (&*bar).try_read32(offset)
    }

    /// Read a long register in two halves (`lo_hi_readq`).
    pub fn read64(&self, offset: usize) -> Result<u64> {
        let low = self.read32(offset)?;
        Ok(u64::from(self.read32(offset + 4)?) << 32 | u64::from(low))
    }

    /// Write a register.
    pub fn write32(&self, offset: usize, value: u32) -> Result {
        let bar = self.bar.try_access().ok_or(ENODEV)?;
        (&*bar).try_write32(value, offset)
    }

    /// Write a long register in two halves (`lo_hi_writeq`).
    pub fn write64(&self, offset: usize, value: u64) -> Result {
        self.write32(offset, value as u32)?;
        self.write32(offset + 4, (value >> 32) as u32)
    }

    /// How many bytes of registers there are.
    pub fn len(&self) -> usize {
        self.bar.try_access().map_or(0, |bar| bar.maxsize())
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The shadow doorbells: a page of doorbells and one in which the
/// controller says when it wants to be told (`dbbuf_dbs`, `dbbuf_eis`).
pub struct Shadow {
    pub doorbells: Coherent<[u8]>,
    pub events: Coherent<[u8]>,
}

impl Shadow {
    /// For queues up to `max_qid` (`nvme_dbbuf_dma_alloc`).
    pub fn new(dma: &DmaDevice, max_qid: u16, stride: usize) -> Result<Shadow> {
        let size = ((usize::from(max_qid) + 1) * 8 * stride).next_multiple_of(CTRL_PAGE_SIZE);
        Ok(Shadow {
            doorbells: dma.zeroed_slice(size)?,
            events: dma.zeroed_slice(size)?,
        })
    }

    /// `nvme_dbbuf_update_and_check_event`: whether the controller has to
    /// be told through the register as well.
    fn update(&self, offset: usize, value: u16) -> Result<bool> {
        let mut old = [0; 4];
        self.doorbells.read_bytes(offset, &mut old)?;
        // The queue is written before the doorbell.
        dma::dma_wmb();
        self.doorbells
            .write_bytes(offset, &u32::from(value).to_le_bytes())?;
        // The doorbell is written before the event index is read; the
        // controller does the opposite, so one of the two sees the other's.
        fence(Ordering::SeqCst);
        let mut event = [0; 4];
        self.events.read_bytes(offset, &mut event)?;
        let (old, event) = (u32::from_le_bytes(old), u32::from_le_bytes(event));
        Ok(need_event(event as u16, value, old as u16))
    }
}

/// `nvme_dbbuf_need_event`: whether `event` is among the indices passed on
/// the way from `old` to `new`.
fn need_event(event: u16, new: u16, old: u16) -> bool {
    new.wrapping_sub(event).wrapping_sub(1) < new.wrapping_sub(old)
}

struct Submission {
    tail: u16,
    shadow: Option<Arc<Shadow>>,
}

struct Consumption {
    head: u16,
    phase: u16,
    shadow: Option<Arc<Shadow>>,
}

/// `struct nvme_queue`, without the requests.
pub struct Queue {
    qid: u16,
    depth: u16,
    registers: Arc<Registers>,
    /// `NVME_CAP_STRIDE`, in units of 4 bytes.
    stride: usize,
    sqes: Coherent<[u8]>,
    cqes: Coherent<[u8]>,
    sq: SpinLock<Submission>,
    cq: SpinLock<Consumption>,
}

impl Queue {
    /// Queue `qid` with `depth` entries (`nvme_alloc_queue`), which the
    /// controller has to be told of.
    pub fn new(
        registers: &Arc<Registers>,
        dma: &DmaDevice,
        qid: u16,
        depth: u16,
        stride: usize,
    ) -> Result<Queue> {
        // Queues are whole pages for the controller.
        let size = |entry: usize| (usize::from(depth) * entry).next_multiple_of(CTRL_PAGE_SIZE);
        Ok(Queue {
            qid,
            depth,
            registers: registers.clone(),
            stride,
            sqes: dma.zeroed_slice(size(SQE_LEN))?,
            cqes: dma.zeroed_slice(size(CQE_LEN))?,
            sq: SpinLock::__new(Submission {
                tail: 0,
                shadow: None,
            }),
            cq: SpinLock::__new(Consumption {
                head: 0,
                phase: 1,
                shadow: None,
            }),
        })
    }

    /// Its number: 0 is the admin queue.
    pub fn qid(&self) -> u16 {
        self.qid
    }

    /// How many entries it has. One stays free, or a full queue would look
    /// empty.
    pub fn depth(&self) -> u16 {
        self.depth
    }

    /// Where the controller finds the commands.
    pub fn sq_address(&self) -> u64 {
        self.sqes.dma_address()
    }

    /// Where it puts the completions.
    pub fn cq_address(&self) -> u64 {
        self.cqes.dma_address()
    }

    /// Where the two doorbells are, from the first one on.
    fn doorbells(&self) -> (usize, usize) {
        let sq = usize::from(self.qid) * 8 * self.stride;
        (sq, sq + 4 * self.stride)
    }

    /// Use the shadow doorbells from now on (`nvme_dbbuf_init`). The
    /// controller has them already, and the queue is not in use yet.
    pub fn set_shadow(&self, shadow: &Arc<Shadow>) {
        self.sq.lock().shadow = Some(shadow.clone());
        self.cq.lock().shadow = Some(shadow.clone());
    }

    /// Give `command` to the controller. The caller has made sure that no
    /// more commands are out than the queue has room for.
    pub fn submit(&self, command: &Command) -> Result {
        let mut sq = self.sq.lock();
        self.sqes
            .write_bytes(usize::from(sq.tail) * SQE_LEN, &command.0)?;
        sq.tail = if sq.tail + 1 == self.depth {
            0
        } else {
            sq.tail + 1
        };
        self.ring(self.doorbells().0, sq.tail, sq.shadow.as_deref())
    }

    /// Write `value` to the doorbell at `offset`.
    fn ring(&self, offset: usize, value: u16, shadow: Option<&Shadow>) -> Result {
        if let Some(shadow) = shadow
            && !shadow.update(offset, value)?
        {
            return Ok(());
        }
        dma::dma_wmb();
        self.registers.write32(reg::DBS + offset, u32::from(value))
    }

    /// Take the completions that have come (`nvme_poll_cq`), and tell the
    /// controller that their places are free. Whether there were any.
    pub fn poll(&self, mut handle: impl FnMut(Completion)) -> Result<bool> {
        let mut cq = self.cq.lock();
        let mut found = false;
        loop {
            let at = usize::from(cq.head) * CQE_LEN;
            // `nvme_cqe_pending`.
            let mut status = [0; 2];
            self.cqes.read_bytes(at + CQE_LEN - 2, &mut status)?;
            if u16::from_le_bytes(status) & 1 != cq.phase {
                break;
            }
            found = true;
            // The rest is read after the phase.
            dma::dma_rmb();
            let mut bytes = [0; CQE_LEN];
            self.cqes.read_bytes(at, &mut bytes)?;
            handle(Completion::parse(&bytes));
            // `nvme_update_cq_head`.
            if cq.head + 1 == self.depth {
                cq.head = 0;
                cq.phase ^= 1;
            } else {
                cq.head += 1;
            }
        }
        if found {
            self.ring(self.doorbells().1, cq.head, cq.shadow.as_deref())?;
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::need_event;

    #[test]
    fn the_register_is_written_when_the_event_index_is_passed() {
        assert!(need_event(4, 5, 4));
        assert!(!need_event(5, 5, 4));
        assert!(!need_event(3, 5, 4));
        // Around the end of the numbers.
        assert!(need_event(0xffff, 0, 0xffff));
        assert!(need_event(0xffff, 2, 0xfffe));
        assert!(!need_event(2, 2, 0xfffe));
    }
}
