// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of transfers: what is on the ring for one, and what becomes of
//! those on it when the device or the controller does something else.

use std::sync::Arc;

use kernel::error::code::{EILSEQ, EINVAL, ENOENT, EOVERFLOW, EPIPE, EPROTO, ESHUTDOWN, ETIMEDOUT};
use kernel::sync::SpinLock;
use kernel::usb::ch9::CtrlRequest;

use super::fake::{Bound, Quirks, controller};
use crate::context::DeviceContext;
use crate::ctrl::Listener;
use crate::ring::RING_TRBS;
use crate::transfer::{Outcome, Piece, Pipe, REPAIRS, control, normal};
use crate::trb::{Code, Trb, flag, kind};

const DATA: u64 = 0x10_0000;

fn request(kind: u8, length: u16) -> CtrlRequest {
    CtrlRequest {
        bRequestType: kind,
        bRequest: 6,
        wValue: 0x0100,
        wIndex: 0x0203,
        wLength: length,
    }
}

/// Kind, length, what comes after it, and flags of a TRB.
fn parts(trb: &Trb) -> (u8, u32, u32, u32) {
    let flags = trb.control & !(0x3f << 10);
    (trb.kind(), trb.status & 0x1_ffff, trb.status >> 17, flags)
}

#[test]
fn a_control_transfer_has_two_or_three_stages() {
    let read = control(&request(0x80, 18), DATA, 0x100);
    assert_eq!(read[0].parameter, 0x0012_0203_0100_0680);
    assert_eq!(
        parts(&read[0]),
        (kind::SETUP, 8, 0, flag::IMMEDIATE | 3 << 16)
    );
    assert_eq!(read[1].parameter, DATA);
    let to_host = flag::DIRECTION_IN;
    assert_eq!(
        parts(&read[1]),
        (kind::DATA, 18, 0, to_host | flag::SHORT_PACKET)
    );
    // The status goes the other way.
    assert_eq!(parts(&read[2]), (kind::STATUS, 0, 0, flag::COMPLETION));

    let write = control(&request(0x00, 4), DATA, 0x100);
    assert_eq!(parts(&write[0]).3, flag::IMMEDIATE | 2 << 16);
    assert_eq!(parts(&write[1]), (kind::DATA, 4, 0, 0));
    assert_eq!(parts(&write[2]).3, flag::COMPLETION | to_host);

    // Without data, and before version 1.0.
    let none = control(&request(0x80, 0), 0, 0x100);
    assert_eq!(none.len(), 2);
    assert_eq!(parts(&none[0]).3, flag::IMMEDIATE);
    assert_eq!(parts(&none[1]).3, flag::COMPLETION | to_host);
    assert_eq!(
        parts(&control(&request(0x80, 18), DATA, 0x96)[0]).3,
        flag::IMMEDIATE
    );
}

#[test]
fn data_is_cut_at_64_kib() {
    // From 4 KiB before such a boundary.
    let pieces: [Piece; 2] = [(DATA + 0xf000, 0x1_2000), (0x80_0000, 512)];
    let trbs = normal(&pieces, false, 512, 0x100).unwrap();
    let addresses: Vec<u64> = trbs.iter().map(|trb| trb.parameter).collect();
    assert_eq!(
        addresses,
        [DATA + 0xf000, DATA + 0x1_0000, DATA + 0x2_0000, 0x80_0000]
    );
    // Packets that come after each, 31 at most.
    let more = flag::CHAIN;
    assert_eq!(parts(&trbs[0]), (kind::NORMAL, 0x1000, 31, more));
    assert_eq!(parts(&trbs[1]), (kind::NORMAL, 0x1_0000, 9, more));
    assert_eq!(parts(&trbs[2]), (kind::NORMAL, 0x1000, 1, more));
    assert_eq!(parts(&trbs[3]), (kind::NORMAL, 512, 0, flag::COMPLETION));

    // Before version 1.0 it is counted in KiB, with the TRB itself.
    let old = normal(&pieces, false, 512, 0x96).unwrap();
    assert_eq!(parts(&old[2]).2, 4);

    let one = normal(&[(DATA, 13)], true, 512, 0x100).unwrap();
    let last = flag::COMPLETION | flag::SHORT_PACKET;
    assert_eq!(parts(&one[0]), (kind::NORMAL, 13, 0, last));
    let empty = normal(&[], false, 512, 0x100).unwrap();
    assert_eq!(parts(&empty[0]), (kind::NORMAL, 0, 0, flag::COMPLETION));

    // Pieces that end within a packet, and what no endpoint has.
    assert_eq!(
        normal(&[(DATA, 100), (0, 512)], true, 512, 0x100),
        Err(EINVAL)
    );
    assert_eq!(normal(&[(DATA, 100)], true, 0, 0x100), Err(EINVAL));
    assert_eq!(normal(&[(0, !0), (0, 1)], true, 1, 0x100), Err(EINVAL));
}

const SLOT: u8 = 3;

/// An endpoint in use, and what its transfers ended with.
struct Setup {
    bound: Bound,
    pipe: Arc<Pipe>,
    endpoint: u8,
    ended: Arc<SpinLock<Vec<(u32, Outcome)>>>,
}

struct ToPipe(Arc<Pipe>);

impl Listener for ToPipe {
    fn port(&self, _port: u8) {}
    fn transfer(&self, event: &Trb) {
        self.0.event(event);
    }
}

impl Setup {
    fn new(endpoint: u8) -> Setup {
        Setup::with(endpoint, false)
    }

    fn with(endpoint: u8, translated: bool) -> Setup {
        let bound = controller(Quirks::default());
        let ctrl = bound.ctrl().clone();
        let context = Arc::new(DeviceContext::new(ctrl.dma(), false).unwrap());
        let address = context.dma_address() + u64::from(endpoint) * 32;
        let pipe = Pipe::new(ctrl.clone(), SLOT, endpoint, context, translated).unwrap();
        bound.fake.open(SLOT, endpoint, pipe.position(), address);
        ctrl.set_listener(Some(Arc::new(ToPipe(pipe.clone()))));
        Setup {
            bound,
            pipe,
            endpoint,
            ended: Arc::new(SpinLock::__new(Vec::new())),
        }
    }

    /// Start transfer `name`.
    fn submit(&self, name: u32, trbs: &[Trb]) -> u64 {
        let ended = self.ended.clone();
        let done = Box::new(move |outcome| ended.lock().push((name, outcome)));
        self.pipe.submit(name.into(), trbs, done).unwrap();
        name.into()
    }

    /// Start one that reads `length` bytes to `DATA`.
    fn read(&self, name: u32, length: u32) -> u64 {
        let pieces = [(DATA + u64::from(name) * 0x1_0000, length)];
        self.submit(name, &normal(&pieces, true, 512, 0x100).unwrap())
    }

    /// The controller's next TRB: its address, and which transfer's it is.
    fn next(&self) -> Option<(u64, u32)> {
        let (address, trb) = self.bound.fake.trb(SLOT, self.endpoint)?;
        Some((address, (trb.parameter.wrapping_sub(DATA) >> 16) as u32))
    }

    fn ends(&self, address: u64, code: Code, residue: u32) {
        let fake = &self.bound.fake;
        fake.transferred(SLOT, self.endpoint, address, code, residue);
        REPAIRS.run_held();
    }

    /// What has ended since the last time.
    fn ended(&self) -> Vec<(u32, Outcome)> {
        core::mem::take(&mut *self.ended.lock())
    }

    /// The commands about the endpoint since the last time.
    fn commands(&self) -> Vec<u8> {
        let seen = core::mem::take(&mut self.bound.fake.state.lock().seen);
        assert!(
            seen.iter()
                .all(|trb| (trb.slot(), trb.endpoint()) == (SLOT, self.endpoint))
        );
        seen.iter().map(Trb::kind).collect()
    }

    fn doorbells(&self) -> usize {
        core::mem::take(&mut self.bound.fake.state.lock().rung).len()
    }
}

fn good(actual: u32) -> Outcome {
    Outcome {
        status: Ok(()),
        actual,
    }
}

fn bad(status: kernel::error::Error, actual: u32) -> Outcome {
    Outcome {
        status: Err(status),
        actual,
    }
}

#[test]
fn transfers_end_in_order() {
    let setup = Setup::new(3);
    // Many times around the ring.
    for round in 0..RING_TRBS as u32 {
        setup.read(1, 512);
        setup.read(2, 512);
        for (name, code, residue) in [(1, Code::SUCCESS, 0), (2, Code::SHORT_PACKET, round)] {
            let (address, found) = setup.next().unwrap();
            assert_eq!(found, name);
            setup.ends(address, code, residue);
        }
        assert_eq!(setup.next(), None);
        assert_eq!(setup.ended(), [(1, good(512)), (2, good(512 - round))]);
    }
    assert_eq!(setup.doorbells(), 2 * RING_TRBS);
    assert!(setup.commands().is_empty());
}

#[test]
fn a_short_transfer_counts_what_came_before() {
    let setup = Setup::new(3);
    let pieces = [
        (DATA, 0x1_0000),
        (DATA + 0x1_0000, 0x1_0000),
        (DATA + 0x2_0000, 512),
    ];
    setup.submit(7, &normal(&pieces, true, 512, 0x100).unwrap());
    setup.read(4, 512);
    let addresses: Vec<u64> = (0..3).map(|_| setup.next().unwrap().0).collect();
    setup.ends(addresses[1], Code::SHORT_PACKET, 0x1_0000 - 100);
    assert_eq!(setup.ended(), [(7, good(0x1_0000 + 100))]);
    // Some controllers report the end as well: it is nobody's.
    setup.ends(addresses[2], Code::SUCCESS, 0);
    assert!(setup.ended().is_empty());
    let (address, _) = setup.next().unwrap();
    // More left than there was.
    setup.ends(address, Code::SHORT_PACKET, 5000);
    assert_eq!(setup.ended(), [(4, good(0))]);
}

#[test]
fn a_control_transfer_ends_with_its_status() {
    let setup = Setup::new(1);
    let stages = || -> Vec<u64> {
        let trbs = control(&request(0x80, 64), DATA, 0x100);
        setup.submit(1, &trbs);
        (0..3)
            .map(|_| setup.bound.fake.trb(SLOT, 1).unwrap().0)
            .collect()
    };
    let at = stages();
    setup.ends(at[2], Code::SUCCESS, 0);
    assert_eq!(setup.ended(), [(1, good(64))]);
    // Less data than asked for: two events.
    let at = stages();
    setup.ends(at[1], Code::SHORT_PACKET, 46);
    assert!(setup.ended().is_empty());
    setup.ends(at[2], Code::SUCCESS, 0);
    assert_eq!(setup.ended(), [(1, good(18))]);
    // The device does not know the request.
    let at = stages();
    setup.ends(at[1], Code::STALL, 64);
    assert_eq!(setup.ended(), [(1, bad(EPIPE, 0))]);
    assert_eq!(setup.commands(), [kind::RESET_ENDPOINT, kind::SET_DEQUEUE]);
    // It goes on by itself.
    let at = stages();
    setup.ends(at[1], Code::SHORT_PACKET, 60);
    setup.ends(at[2], Code::STALL, 0);
    assert_eq!(setup.ended(), [(1, bad(EPIPE, 4))]);
}

#[test]
fn an_endpoint_goes_on_after_an_error() {
    for (code, status, commands) in [
        (
            Code::STALL,
            EPIPE,
            vec![kind::RESET_ENDPOINT, kind::SET_DEQUEUE],
        ),
        (
            Code::BABBLE,
            EOVERFLOW,
            vec![kind::RESET_ENDPOINT, kind::SET_DEQUEUE],
        ),
        // It is not halted, but does not go on either.
        (Code::TRB_ERROR, EILSEQ, vec![kind::SET_DEQUEUE]),
    ] {
        let setup = Setup::new(3);
        setup.read(1, 512);
        setup.read(2, 512);
        let (address, _) = setup.next().unwrap();
        setup.doorbells();
        setup.ends(address, code, 500);
        assert_eq!(setup.ended(), [(1, bad(status, 12))]);
        assert_eq!(setup.commands(), commands);
        // At the one behind it, without being asked.
        assert_eq!(setup.doorbells(), 1);
        let (address, name) = setup.next().unwrap();
        assert_eq!(name, 2);
        // With nothing behind it.
        setup.ends(address, code, 512);
        assert_eq!(setup.ended(), [(2, bad(status, 0))]);
        assert_eq!(setup.doorbells(), 0);
        setup.read(3, 512);
        assert_eq!(setup.next().unwrap().1, 3);
    }
}

#[test]
fn an_error_on_the_bus_is_tried_again() {
    let setup = Setup::new(3);
    setup.read(1, 512);
    let (address, _) = setup.next().unwrap();
    for _ in 0..3 {
        setup.ends(address, Code::TRANSACTION_ERROR, 512);
        assert!(setup.ended().is_empty());
        let seen = setup.bound.fake.state.lock().seen.clone();
        assert!(seen[0].has(flag::KEEP_STATE));
        assert_eq!(setup.commands(), [kind::RESET_ENDPOINT]);
    }
    setup.ends(address, Code::TRANSACTION_ERROR, 512);
    assert_eq!(setup.ended(), [(1, bad(EPROTO, 0))]);
    assert_eq!(setup.commands(), [kind::RESET_ENDPOINT, kind::SET_DEQUEUE]);
    // A success starts the count again.
    setup.read(2, 512);
    setup.ends(setup.next().unwrap().0, Code::SUCCESS, 0);
    setup.read(3, 512);
    setup.ends(setup.next().unwrap().0, Code::TRANSACTION_ERROR, 512);
    assert_eq!(setup.ended(), [(2, good(512))]);

    // Not behind a translator, and not for control transfers.
    drop(setup);
    for (endpoint, translated) in [(3, true), (1, false)] {
        let setup = Setup::with(endpoint, translated);
        setup.read(1, 512);
        setup.ends(setup.next().unwrap().0, Code::TRANSACTION_ERROR, 512);
        assert_eq!(setup.ended().len(), 1);
    }
}

#[test]
fn a_transfer_can_be_given_up() {
    let setup = Setup::new(3);
    let ids: Vec<u64> = (1..=4).map(|name| setup.read(name, 512)).collect();
    let (address, _) = setup.next().unwrap();
    setup.doorbells();
    // One the controller has not come to: it passes over it.
    setup.pipe.cancel(ids[1], ETIMEDOUT).unwrap();
    assert_eq!(setup.ended(), [(2, bad(ETIMEDOUT, 0))]);
    assert_eq!(setup.commands(), [kind::STOP_ENDPOINT]);
    assert_eq!(setup.doorbells(), 1);
    setup.ends(address, Code::SUCCESS, 0);
    assert_eq!(setup.next().unwrap().1, 3);
    // The one it is at.
    setup.pipe.cancel(ids[2], ETIMEDOUT).unwrap();
    assert_eq!(setup.commands(), [kind::STOP_ENDPOINT, kind::SET_DEQUEUE]);
    assert_eq!(setup.ended(), [(1, good(512)), (3, bad(ETIMEDOUT, 0))]);
    let (address, name) = setup.next().unwrap();
    assert_eq!(name, 4);
    setup.ends(address, Code::SUCCESS, 0);
    // One that is over, and the last one there is.
    assert_eq!(setup.pipe.cancel(ids[3], ETIMEDOUT), Err(ENOENT));
    let last = setup.read(5, 512);
    setup.next().unwrap();
    setup.pipe.cancel(last, ETIMEDOUT).unwrap();
    setup.read(6, 512);
    assert_eq!(setup.next().unwrap().1, 6);
    assert_eq!(setup.ended().len(), 2);
}

#[test]
fn transfers_given_up_leave_their_places() {
    let setup = Setup::new(3);
    for _ in 0..RING_TRBS {
        let first = setup.read(1, 512);
        let second = setup.read(2, 512);
        setup.pipe.cancel(second, ETIMEDOUT).unwrap();
        setup.pipe.cancel(first, ETIMEDOUT).unwrap();
    }
    assert_eq!(setup.ended().len(), 2 * RING_TRBS);
}

#[test]
fn memory_is_given_back_only_when_the_controller_is_done() {
    // It refuses to move on, so it is stopped.
    let setup = Setup::new(3);
    setup.read(1, 512);
    let (address, _) = setup.next().unwrap();
    setup.bound.fake.state.lock().fail = vec![Code(5), Code::SUCCESS];
    setup.ends(address, Code::STALL, 0);
    assert_eq!(setup.ended(), [(1, bad(EPIPE, 512))]);
    let ctrl = setup.bound.ctrl();
    assert!(ctrl.is_dead());
    assert_eq!(setup.bound.fake.state.lock().command & 1, 0);
    let refused = setup
        .pipe
        .submit(9, &[Trb::new(kind::NORMAL)], Box::new(|_| panic!()));
    assert_eq!(refused, Err(ESHUTDOWN));
}

#[test]
fn an_endpoint_that_is_closed_ends_everything() {
    let setup = Setup::new(3);
    setup.read(1, 512);
    setup.read(2, 512);
    setup.pipe.close();
    let gone = bad(ESHUTDOWN, 0);
    assert_eq!(setup.ended(), [(1, gone), (2, gone)]);
    let refused = setup
        .pipe
        .submit(9, &[Trb::new(kind::NORMAL)], Box::new(|_| panic!()));
    assert_eq!(refused, Err(ESHUTDOWN));
}

#[test]
fn a_halted_endpoint_is_left_alone_until_it_is_repaired() {
    let setup = Setup::new(3);
    setup.read(1, 512);
    let (address, _) = setup.next().unwrap();
    setup.doorbells();
    let fake = &setup.bound.fake;
    fake.transferred(SLOT, 3, address, Code::STALL, 512);
    // Before the repair: a new one waits, and more about the old one is
    // too late.
    setup.read(2, 512);
    assert_eq!(setup.doorbells(), 0);
    let mut late = Trb::command(kind::TRANSFER_EVENT, SLOT, 3);
    (late.parameter, late.status) = (address, 1 << 24);
    fake.event(late);
    assert!(setup.ended().is_empty());
    REPAIRS.run_held();
    assert_eq!(setup.ended(), [(1, bad(EPIPE, 0))]);
    assert_eq!(setup.doorbells(), 1);
    assert_eq!(setup.next().unwrap().1, 2);
}

#[test]
fn a_stopped_transfer_is_not_over() {
    let setup = Setup::new(3);
    let id = setup.read(1, 512);
    let (address, _) = setup.next().unwrap();
    for code in [26, 27, 28] {
        setup.ends(address, Code(code), 100);
    }
    assert!(setup.ended().is_empty() && setup.commands().is_empty());
    setup.pipe.cancel(id, ETIMEDOUT).unwrap();
    assert_eq!(setup.ended(), [(1, bad(ETIMEDOUT, 0))]);
}

#[test]
fn a_transfer_may_be_started_when_another_ends() {
    for give_up in [false, true] {
        let setup = Setup::new(3);
        let (pipe, ended) = (setup.pipe.clone(), setup.ended.clone());
        let again = normal(&[(DATA + 0x2_0000, 512)], true, 512, 0x100).unwrap();
        let done = Box::new(move |_| {
            let done = Box::new(move |outcome| ended.lock().push((2, outcome)));
            pipe.submit(2, &again, done).unwrap();
        });
        let first = normal(&[(DATA + 0x1_0000, 512)], true, 512, 0x100).unwrap();
        setup.pipe.submit(1, &first, done).unwrap();
        let (address, _) = setup.next().unwrap();
        setup.doorbells();
        if give_up {
            setup.pipe.cancel(1, ETIMEDOUT).unwrap();
        } else {
            setup.ends(address, Code::STALL, 0);
        }
        // Once, when the endpoint may run again.
        assert_eq!(setup.doorbells(), 1);
        let (address, name) = setup.next().unwrap();
        assert_eq!(name, 2);
        setup.ends(address, Code::SUCCESS, 0);
        assert_eq!(setup.ended(), [(2, good(512))]);
    }
}

#[test]
fn a_transfer_given_up_may_go_over_the_end_of_the_ring() {
    let setup = Setup::new(3);
    // Up to two places before the link, which is the last one.
    for _ in 0..RING_TRBS - 3 {
        setup.read(1, 512);
        setup.ends(setup.next().unwrap().0, Code::SUCCESS, 0);
    }
    setup.ended();
    setup.read(1, 512);
    let pieces = [(DATA + 0x2_0000, 512); 3];
    let id = setup.submit(2, &normal(&pieces, true, 512, 0x100).unwrap());
    setup.read(3, 512);
    let (address, _) = setup.next().unwrap();
    setup.pipe.cancel(id, ETIMEDOUT).unwrap();
    setup.ends(address, Code::SUCCESS, 0);
    let (address, name) = setup.next().unwrap();
    assert_eq!(name, 3);
    setup.ends(address, Code::SUCCESS, 0);
    assert_eq!(setup.ended().len(), 3);
}
