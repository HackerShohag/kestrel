// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 Intel Corp.

// Translated in part from Linux 7.3.5's drivers/usb/host (GPL-2.0-only), onto
// kestrel-rfl.

//! The rings the driver and the controller pass TRBs through.
//!
//! A TRB belongs to whoever its cycle bit says, and what the bit means
//! changes with each round, so neither side has to tell the other how far
//! it is. In a [`Ring`] the driver writes and the controller reads: the
//! command ring and one for each endpoint. In the [`EventRing`] it is the
//! other way round.
//!
//! Unlike Linux's, a ring is one segment, a page, and does not grow: a
//! transfer that does not fit waits for its turn.

use kernel::dma::{self, Coherent, DmaDevice};
use kernel::prelude::*;

use crate::trb::{TRB_LEN, Trb, flag, kind};

/// TRBs in a ring (`TRBS_PER_SEGMENT`).
pub const RING_TRBS: usize = 256;
/// The place of the link back to the start.
const LINK: usize = RING_TRBS - 1;

/// Where a group of TRBs is in its ring.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Span {
    first: usize,
    last: usize,
}

impl Span {
    /// Which TRB of the group is the one at `position`; `None` if it is
    /// another's (`trb_in_td`).
    pub fn index_of(&self, position: usize) -> Option<usize> {
        let from_first = |position: usize| (position + LINK - self.first) % LINK;
        let index = from_first(position);
        (position < LINK && index <= from_first(self.last)).then_some(index)
    }
}

/// A ring the controller reads (`struct xhci_ring`).
pub struct Ring {
    trbs: Coherent<[u8]>,
    /// The next place to write to. It may be the link's, which is then
    /// passed with the next group.
    enqueue: usize,
    /// The first place that is still in use.
    dequeue: usize,
    /// The cycle bit that makes a TRB the controller's now.
    cycle: bool,
}

impl Ring {
    pub fn new(dma: &DmaDevice) -> Result<Ring> {
        let ring = Ring {
            trbs: dma.zeroed_slice(RING_TRBS * TRB_LEN)?,
            enqueue: 0,
            dequeue: 0,
            cycle: true,
        };
        ring.write(LINK, &ring.link(false), false)?;
        Ok(ring)
    }

    /// Where the controller starts, with the cycle bit it is to expect in
    /// bit 0.
    pub fn start(&self) -> u64 {
        self.trbs.dma_address() | 1
    }

    /// Where the driver writes next, with the cycle bit in bit 0: for
    /// `Set TR Dequeue Pointer`, after a transfer that was given up.
    pub fn resume(&self) -> u64 {
        // At the link the round after it begins.
        let (at, cycle) = match self.enqueue {
            LINK => (0, !self.cycle),
            at => (at, self.cycle),
        };
        self.address(at) | u64::from(cycle)
    }

    /// How many more TRBs fit (`xhci_num_trbs_free`). One place stays
    /// empty, or a full ring would look like an empty one.
    pub fn free(&self) -> usize {
        (self.dequeue + LINK - 1 - self.enqueue % LINK) % LINK
    }

    /// Give `trbs` to the controller, all at once: it sees none of them
    /// before the last is written (`giveback_first_trb`). `EBUSY` if they do
    /// not fit now.
    pub fn enqueue(&mut self, trbs: &[Trb]) -> Result<Span> {
        if trbs.is_empty() || trbs.len() >= LINK {
            return Err(EINVAL);
        }
        if trbs.len() > self.free() {
            return Err(EBUSY);
        }
        // A link before the first TRB is no part of the group.
        let mut chained = false;
        let mut first = None;
        let mut last = 0;
        for trb in trbs {
            if self.enqueue == LINK {
                self.pass_link(chained)?;
            }
            last = self.enqueue;
            // The first one stays the driver's for now.
            let cycle = self.cycle != first.is_none();
            self.write(last, trb, cycle)?;
            first.get_or_insert((last, *trb, self.cycle));
            chained = trb.has(flag::CHAIN);
            self.enqueue += 1;
        }
        let (at, trb, cycle) = first.ok_or(EINVAL)?;
        dma::dma_wmb();
        self.write_control(at, &trb, cycle)?;
        Ok(Span { first: at, last })
    }

    /// The controller is done with the group at `span` and all before it.
    pub fn retire(&mut self, span: Span) {
        self.dequeue = (span.last + 1) % LINK;
    }

    /// Make the group at `span` one that does nothing (`td_to_noop`), while
    /// the controller does not read the ring.
    pub fn blank(&self, span: Span) -> Result {
        let mut at = span.first;
        loop {
            let mut control = [0; 4];
            let place = (at + 1) * TRB_LEN - 4;
            self.trbs.read_bytes(place, &mut control)?;
            let cycle = u32::from_le_bytes(control) & flag::CYCLE != 0;
            let nothing = match at {
                LINK => self.link(false),
                _ => Trb::new(kind::NOOP),
            };
            self.write(at, &nothing, cycle)?;
            if at == span.last {
                return Ok(());
            }
            at = (at + 1) % RING_TRBS;
        }
    }

    /// The place of the TRB at `address`, which an event names; `None` if
    /// there is none.
    pub fn position(&self, address: u64) -> Option<usize> {
        let offset = usize::try_from(address.checked_sub(self.trbs.dma_address())?).ok()?;
        (offset.is_multiple_of(TRB_LEN) && offset / TRB_LEN < LINK).then_some(offset / TRB_LEN)
    }

    fn address(&self, at: usize) -> u64 {
        self.trbs.dma_address() + (at * TRB_LEN) as u64
    }

    fn link(&self, chained: bool) -> Trb {
        let mut link = Trb::new(kind::LINK);
        link.parameter = self.trbs.dma_address();
        link.control |= flag::TOGGLE;
        if chained {
            link.control |= flag::CHAIN;
        }
        link
    }

    /// Give the link to the controller and go on at the start
    /// (`inc_enq_past_link`).
    fn pass_link(&mut self, chained: bool) -> Result {
        self.write(LINK, &self.link(chained), self.cycle)?;
        self.cycle = !self.cycle;
        self.enqueue = 0;
        Ok(())
    }

    fn write(&self, at: usize, trb: &Trb, cycle: bool) -> Result {
        self.trbs
            .write_bytes(at * TRB_LEN, &trb.to_bytes()[..TRB_LEN - 4])?;
        // The cycle bit, which gives the rest away, comes last.
        dma::dma_wmb();
        self.write_control(at, trb, cycle)
    }

    fn write_control(&self, at: usize, trb: &Trb, cycle: bool) -> Result {
        let control = trb.control & !flag::CYCLE | u32::from(cycle);
        self.trbs
            .write_bytes((at + 1) * TRB_LEN - 4, &control.to_le_bytes())
    }
}

/// The ring the controller writes events to, with its segment table.
pub struct EventRing {
    trbs: Coherent<[u8]>,
    /// `struct xhci_erst_entry`: the one segment's address and length.
    table: Coherent<[u8]>,
    dequeue: usize,
    cycle: bool,
}

impl EventRing {
    pub fn new(dma: &DmaDevice) -> Result<EventRing> {
        let ring = EventRing {
            trbs: dma.zeroed_slice(RING_TRBS * TRB_LEN)?,
            table: dma.zeroed_slice(TRB_LEN)?,
            dequeue: 0,
            cycle: true,
        };
        ring.table
            .write_bytes(0, &ring.trbs.dma_address().to_le_bytes())?;
        ring.table
            .write_bytes(8, &(RING_TRBS as u32).to_le_bytes())?;
        Ok(ring)
    }

    /// Where the segment table is, which has one entry.
    pub fn table(&self) -> u64 {
        self.table.dma_address()
    }

    /// How far the driver has read (`ERDP`).
    pub fn dequeue(&self) -> u64 {
        self.trbs.dma_address() + (self.dequeue * TRB_LEN) as u64
    }

    /// The next event, if there is one. The controller has to be told how
    /// far the driver is ([`dequeue`](EventRing::dequeue)) before the ring
    /// is full.
    pub fn take(&mut self) -> Result<Option<Trb>> {
        let at = self.dequeue * TRB_LEN;
        let mut control = [0; 4];
        self.trbs.read_bytes(at + TRB_LEN - 4, &mut control)?;
        if u32::from_le_bytes(control) & flag::CYCLE != u32::from(self.cycle) {
            return Ok(None);
        }
        // The rest is there only once the cycle bit is.
        dma::dma_rmb();
        let mut bytes = [0; TRB_LEN];
        self.trbs.read_bytes(at, &mut bytes)?;
        self.dequeue += 1;
        if self.dequeue == RING_TRBS {
            self.dequeue = 0;
            self.cycle = !self.cycle;
        }
        Ok(Some(Trb::from_bytes(&bytes)))
    }
}
