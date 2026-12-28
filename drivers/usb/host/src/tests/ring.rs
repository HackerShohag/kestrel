// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of the rings, with the controller's side as the xHCI
//! specification has it (section 4.9).

use kernel::dma::fake::{device, device_read, device_write};
use kernel::prelude::*;

use crate::ring::{EventRing, RING_TRBS, Ring};
use crate::trb::{Code, TRB_LEN, Trb, flag, kind};

/// The controller reading a ring.
pub struct Reader {
    pub at: u64,
    cycle: bool,
}

impl Reader {
    pub fn new(start: u64) -> Reader {
        Reader {
            at: start & !0xf,
            cycle: start & 1 != 0,
        }
    }

    /// The next TRB that is the controller's, with its address, and whether
    /// it came to it over a link that says the transfer goes on.
    pub fn next(&mut self) -> Option<(u64, Trb, bool)> {
        let mut over_chain = false;
        loop {
            let bytes = device_read(self.at, TRB_LEN).expect("the ring's memory");
            let trb = Trb::from_bytes(&bytes.try_into().unwrap());
            if trb.has(flag::CYCLE) != self.cycle {
                return None;
            }
            if trb.kind() != kind::LINK {
                let at = self.at;
                self.at += TRB_LEN as u64;
                return Some((at, trb, over_chain));
            }
            assert!(trb.has(flag::TOGGLE), "one segment: each link is the last");
            over_chain = trb.has(flag::CHAIN);
            self.cycle = !self.cycle;
            self.at = trb.parameter;
        }
    }
}

/// A transfer of `len` TRBs, numbered from `number` on.
fn transfer(number: u64, len: usize) -> Vec<Trb> {
    (0..len)
        .map(|index| Trb {
            parameter: number + index as u64,
            status: 7,
            control: Trb::new(kind::NORMAL).control
                | if index + 1 < len {
                    flag::CHAIN
                } else {
                    flag::COMPLETION
                },
        })
        .collect()
}

#[test]
fn a_trb_is_read_as_it_was_written() {
    let event = Trb {
        parameter: 0x1122_3344_5566_7788,
        status: 13 << 24 | 0x1234,
        control: 5 << 24 | 3 << 16 | u32::from(kind::TRANSFER_EVENT) << 10 | flag::CYCLE,
    };
    assert_eq!(Trb::from_bytes(&event.to_bytes()), event);
    assert_eq!(event.to_bytes()[0], 0x88, "little endian");
    assert_eq!(event.kind(), kind::TRANSFER_EVENT);
    assert_eq!(
        (event.code(), event.residue()),
        (Code::SHORT_PACKET, 0x1234)
    );
    assert_eq!((event.slot(), event.endpoint()), (5, 3));
}

#[test]
fn the_controller_reads_what_was_written_round_after_round() {
    let mut ring = Ring::new(&device()).unwrap();
    let mut reader = Reader::new(ring.start());
    assert!(reader.next().is_none(), "nothing in a new ring");
    let (mut number, mut crossed) = (0, [0; 2]);
    // Lengths that meet the link at every place of a transfer.
    for round in 0..2000 {
        let trbs = transfer(number, 1 + round % 7);
        let span = ring.enqueue(&trbs).unwrap();
        for (index, trb) in trbs.iter().enumerate() {
            let (at, seen, over_chain) = reader.next().expect("a TRB");
            assert_eq!(seen.parameter, trb.parameter);
            assert_eq!(seen.control & !flag::CYCLE, trb.control);
            assert!(!over_chain || index > 0, "a transfer begins after a link");
            crossed[usize::from(over_chain)] += 1;
            let position = ring.position(at).expect("the ring's own address");
            assert_eq!(span.index_of(position), Some(index));
        }
        assert!(reader.next().is_none(), "no more than was written");
        ring.retire(span);
        assert_eq!(ring.free(), RING_TRBS - 2, "empty again");
        number += trbs.len() as u64;
    }
    assert!(crossed[1] > 5, "links in the middle of transfers");
}

#[test]
fn a_full_ring_takes_no_more_until_something_is_done() {
    let mut ring = Ring::new(&device()).unwrap();
    let mut reader = Reader::new(ring.start());
    let mut spans = Vec::new();
    while let Ok(span) = ring.enqueue(&transfer(spans.len() as u64 * 10, 10)) {
        spans.push(span);
    }
    assert_eq!((spans.len(), ring.free()), (25, 4));
    assert_eq!(ring.enqueue(&transfer(0, 5)).err(), Some(EBUSY));
    let mut seen = 0;
    while reader.next().is_some() {
        seen += 1;
    }
    assert_eq!(seen, 250, "the refused transfer left nothing behind");
    ring.retire(spans[0]);
    assert_eq!(ring.free(), 14);
    assert!(ring.enqueue(&transfer(500, 14)).is_ok());
    assert_eq!(ring.free(), 0);
    assert_eq!(reader.next().unwrap().1.parameter, 500);
    assert_eq!(ring.enqueue(&[]).err(), Some(EINVAL));
    assert_eq!(ring.enqueue(&transfer(0, 255)).err(), Some(EINVAL));
}

#[test]
fn positions_are_checked() {
    let mut ring = Ring::new(&device()).unwrap();
    let start = ring.start() & !0xf;
    assert_eq!(ring.position(start + 32), Some(2));
    assert_eq!(ring.position(start + 8), None, "inside a TRB");
    assert_eq!(ring.position(start.wrapping_sub(16)), None);
    let link = start + ((RING_TRBS - 1) * TRB_LEN) as u64;
    assert_eq!(ring.position(link), None, "the link");
    assert_eq!(ring.position(link + 16), None, "past the end");
    let first = ring.enqueue(&transfer(0, 3)).unwrap();
    let second = ring.enqueue(&transfer(3, 2)).unwrap();
    let whose = |position| (first.index_of(position), second.index_of(position));
    assert_eq!(whose(2), (Some(2), None));
    assert_eq!(whose(3), (None, Some(0)));
    assert_eq!(whose(5), (None, None));
}

#[test]
fn the_controller_can_go_on_after_transfers_that_were_given_up() {
    // At every place, the link's too.
    for before in 1..=RING_TRBS + 3 {
        let mut ring = Ring::new(&device()).unwrap();
        let mut last = None;
        for number in 0..before {
            let span = ring.enqueue(&transfer(number as u64, 1)).unwrap();
            ring.retire(span);
            last = Some(span);
        }
        let mut reader = Reader::new(ring.resume());
        assert!(reader.next().is_none(), "nothing old after {before}");
        let span = ring.enqueue(&transfer(777, 2)).unwrap();
        assert_ne!(Some(span), last);
        assert_eq!(reader.next().unwrap().1.parameter, 777);
        assert_eq!(reader.next().unwrap().1.parameter, 778);
        assert!(reader.next().is_none());
    }
}

#[test]
fn events_are_seen_once_each_and_in_order() {
    let mut ring = EventRing::new(&device()).unwrap();
    let table = device_read(ring.table(), TRB_LEN).unwrap();
    let base = u64::from_le_bytes(table[..8].try_into().unwrap());
    assert_eq!(table[8..12], (RING_TRBS as u32).to_le_bytes());
    assert_eq!(ring.dequeue(), base);
    assert_eq!(ring.take(), Ok(None));
    let (mut at, mut cycle, mut written) = (0, 1, 0);
    for burst in 0..600 {
        let count = burst % 5;
        for _ in 0..count {
            let mut event = Trb::new(kind::PORT_STATUS);
            event.parameter = written;
            event.control |= cycle;
            assert!(device_write(base + at * 16, &event.to_bytes()));
            written += 1;
            at += 1;
            if at == RING_TRBS as u64 {
                (at, cycle) = (0, cycle ^ 1);
            }
        }
        for number in written - count..written {
            assert_eq!(ring.take().unwrap().unwrap().parameter, number);
        }
        assert_eq!(ring.take(), Ok(None));
        assert_eq!(ring.dequeue(), base + at * 16);
    }
    assert!(written > 4 * RING_TRBS as u64, "several rounds");
}

#[test]
fn a_transfer_is_there_as_a_whole_or_not_at_all() {
    const LEN: usize = 7;
    const TRANSFERS: usize = 5000;
    let mut ring = Ring::new(&device()).unwrap();
    let mut reader = Reader::new(ring.start());
    let (done, finished) = std::sync::mpsc::channel();
    // A controller that looks all the time.
    let controller = std::thread::spawn(move || {
        for _ in 0..TRANSFERS {
            while reader.next().is_none() {
                std::hint::spin_loop();
            }
            for index in 1..LEN {
                assert!(reader.next().is_some(), "TRB {index} was not there yet");
            }
            done.send(()).unwrap();
        }
    });
    for number in 0..TRANSFERS {
        let span = ring.enqueue(&transfer(number as u64, LEN)).unwrap();
        // An error is the other thread's, which says more.
        if finished.recv().is_err() {
            break;
        }
        ring.retire(span);
    }
    controller
        .join()
        .expect("the controller saw half a transfer");
}
