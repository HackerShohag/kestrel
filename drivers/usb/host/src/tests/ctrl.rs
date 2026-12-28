// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of the controller as a whole: taking it over, commands, events.

use std::sync::Arc;

use kernel::dma::fake::device_read;
use kernel::error::code::{EIO, ENOSPC, ESHUTDOWN, ETIMEDOUT};
use kernel::sync::SpinLock;

use super::fake::{PORTS, Quirks, SLOTS, controller};
use crate::ctrl::Listener;
use crate::regs::{command, status};
use crate::ring::RING_TRBS;
use crate::trb::{Code, Trb, kind};

#[test]
fn a_controller_is_reset_and_told_where_everything_is() {
    let bound = controller(Quirks::default());
    let ctrl = bound.ctrl();
    let state = bound.fake.state.lock();
    assert_eq!(state.resets, 1);
    assert_eq!(state.command, command::RUN | command::INTERRUPTS);
    assert_eq!(state.config, SLOTS.into());
    assert_eq!(state.notifications, 2);
    assert_eq!((state.iman, state.imod), (2, 160));
    assert!(state.contexts != 0 && state.contexts.is_multiple_of(64));
    assert_eq!(ctrl.registers.layout.ports, PORTS);
    assert!(!ctrl.has_scratchpads() && !ctrl.is_dead());
    // No scratchpads, and no devices.
    let contexts = device_read(state.contexts, (usize::from(SLOTS) + 1) * 8).unwrap();
    assert!(contexts.iter().all(|byte| *byte == 0));
}

#[test]
fn a_controller_gets_the_pages_it_wants() {
    let bound = controller(Quirks {
        scratchpads: 3,
        ..Quirks::default()
    });
    assert!(bound.ctrl().has_scratchpads());
    let contexts = bound.fake.state.lock().contexts;
    let address = |at: u64| u64::from_le_bytes(device_read(at, 8).unwrap().try_into().unwrap());
    let array = address(contexts);
    let pages: Vec<u64> = (0..3).map(|index| address(array + index * 8)).collect();
    for (index, page) in pages.iter().enumerate() {
        assert!(page.is_multiple_of(4096) && device_read(*page, 4096).is_some());
        assert!(!pages[..index].contains(page));
    }
}

#[test]
fn the_firmware_gives_the_controller_up() {
    let bound = controller(Quirks {
        firmware: true,
        ..Quirks::default()
    });
    assert!(bound.ctrl.is_some());
    let state = bound.fake.state.lock();
    assert_eq!(state.legacy[0], 1 | 1 << 24);
    // Its interrupts are off and their events cleared; the rest stays.
    assert_eq!(state.legacy[1], 0xe000_0000);
}

#[test]
fn a_firmware_that_does_not_answer_is_overruled() {
    let bound = controller(Quirks {
        stubborn: true,
        ..Quirks::default()
    });
    assert!(bound.ctrl.is_some());
    assert_eq!(bound.fake.state.lock().legacy[0] & 1 << 16, 0);
}

#[test]
fn a_controller_that_cannot_be_used_is_left_alone() {
    for quirks in [
        Quirks {
            never_halts: true,
            ..Quirks::default()
        },
        Quirks {
            large_pages: true,
            ..Quirks::default()
        },
    ] {
        let bound = controller(quirks);
        assert!(bound.ctrl.is_none());
        assert_eq!(bound.fake.state.lock().command & command::RUN, 0);
    }
}

#[test]
fn commands_are_answered() {
    for pin in [false, true] {
        let bound = controller(Quirks {
            pin,
            ..Quirks::default()
        });
        let ctrl = bound.ctrl();
        assert_eq!(ctrl.enable_slot().unwrap(), 1);
        assert_eq!(ctrl.enable_slot().unwrap(), 2);
        ctrl.set_context(2, 0x1234_5000).unwrap();
        ctrl.disable_slot(1).unwrap();
        assert_eq!(ctrl.enable_slot().unwrap(), 1);
        // More of them than the rings have places.
        for _ in 0..RING_TRBS * 2 {
            let answer = ctrl.command(Trb::new(kind::NOOP_COMMAND)).unwrap();
            assert_eq!(answer.code(), Code::SUCCESS);
        }
        let state = bound.fake.state.lock();
        assert_eq!(state.seen.len(), 4 + RING_TRBS * 2);
        assert_eq!(state.seen[2].slot(), 1);
        // A message says itself that it was taken; the pin has to be told.
        assert_eq!(state.iman & 1, u32::from(!pin));
        let entry = device_read(state.contexts + 16, 8).unwrap();
        assert_eq!(entry, 0x1234_5000u64.to_le_bytes());
    }
}

#[test]
fn a_command_may_be_refused() {
    let bound = controller(Quirks::default());
    let ctrl = bound.ctrl();
    ctrl.set_context(3, 0x1000).unwrap();
    bound.fake.state.lock().slots = vec![3];
    bound.fake.state.lock().fail = vec![Code(11), Code::NO_SLOTS, Code(5)];
    assert_eq!(ctrl.enable_slot().unwrap_err(), EIO);
    assert_eq!(ctrl.enable_slot().unwrap_err(), ENOSPC);
    assert_eq!(ctrl.disable_slot(3).unwrap_err(), EIO);
    // The controller may still use what it did not give back.
    let contexts = bound.fake.state.lock().contexts;
    assert_eq!(device_read(contexts + 24, 2).unwrap(), [0, 0x10]);
    ctrl.disable_slot(3).unwrap();
    assert_eq!(device_read(contexts + 24, 2).unwrap(), [0, 0]);
    // The array has no other places, and the first is not a slot's.
    assert!(ctrl.set_context(0, 1).is_err() && ctrl.set_context(SLOTS + 1, 1).is_err());
    // A slot that cannot be.
    bound.fake.state.lock().slots = (1..=SLOTS).collect();
    bound.fake.state.lock().fail = vec![Code::SUCCESS];
    assert_eq!(ctrl.enable_slot().unwrap_err(), EIO);
}

#[test]
fn a_command_without_an_answer_is_aborted() {
    for (silent, slow) in [(false, false), (true, false), (false, true)] {
        let bound = controller(Quirks::default());
        let ctrl = bound.ctrl();
        {
            let mut state = bound.fake.state.lock();
            (state.mute, state.silent_stop, state.slow_stop) = (true, silent, slow);
        }
        let noop = Trb::new(kind::NOOP_COMMAND);
        assert_eq!(ctrl.command(noop).unwrap_err(), ETIMEDOUT);
        assert!(!ctrl.is_dead());
        // It goes on after that one.
        assert_eq!(ctrl.enable_slot().unwrap(), 1);
        assert_eq!(bound.fake.state.lock().seen.len(), 2);
    }
}

#[test]
fn an_answer_that_comes_with_the_abort_counts() {
    let bound = controller(Quirks::default());
    {
        let mut state = bound.fake.state.lock();
        (state.mute, state.late) = (true, true);
    }
    let answer = bound.ctrl().command(Trb::new(kind::NOOP_COMMAND)).unwrap();
    assert_eq!(answer.code(), Code::SUCCESS);
}

#[test]
fn a_controller_that_does_not_even_abort_is_dead() {
    let bound = controller(Quirks::default());
    let ctrl = bound.ctrl();
    {
        let mut state = bound.fake.state.lock();
        (state.mute, state.unstoppable) = (true, true);
    }
    let noop = Trb::new(kind::NOOP_COMMAND);
    assert_eq!(ctrl.command(noop).unwrap_err(), ESHUTDOWN);
    assert!(ctrl.is_dead());
    assert_eq!(bound.fake.state.lock().command & command::RUN, 0);
    // It is not asked again.
    assert_eq!(ctrl.command(noop).unwrap_err(), ESHUTDOWN);
    assert_eq!(bound.fake.state.lock().seen.len(), 1);
}

#[test]
fn a_controller_that_fails_ends_what_waits() {
    for error in [status::ERROR, status::FATAL] {
        let bound = controller(Quirks::default());
        let ctrl = bound.ctrl().clone();
        bound.fake.state.lock().mute = true;
        let waiter = std::thread::spawn({
            let ctrl = ctrl.clone();
            move || ctrl.command(Trb::new(kind::NOOP_COMMAND))
        });
        while bound.fake.state.lock().seen.is_empty() {
            std::thread::yield_now();
        }
        bound.fake.state.lock().status |= error | status::INTERRUPT;
        bound.fake.interrupt();
        assert_eq!(waiter.join().unwrap().unwrap_err(), ESHUTDOWN);
        assert!(ctrl.is_dead());
    }
}

/// Writes down what it hears.
struct Heard {
    ports: SpinLock<Vec<u8>>,
    transfers: SpinLock<Vec<Trb>>,
}

impl Heard {
    fn new() -> Arc<Heard> {
        Arc::new(Heard {
            ports: SpinLock::__new(Vec::new()),
            transfers: SpinLock::__new(Vec::new()),
        })
    }
}

impl Listener for Heard {
    fn port(&self, port: u8) {
        self.ports.lock().push(port);
    }
    fn transfer(&self, event: &Trb) {
        self.transfers.lock().push(*event);
    }
}

fn port_event(port: u8) -> Trb {
    let mut event = Trb::new(kind::PORT_STATUS);
    event.parameter = u64::from(port) << 24;
    event
}

#[test]
fn events_go_to_the_listener() {
    let bound = controller(Quirks::default());
    let heard = Heard::new();
    // Before anyone listens.
    bound.fake.event(port_event(1));
    bound.ctrl().set_listener(Some(heard.clone()));
    // Many for one interrupt, over the end of the ring.
    let count = RING_TRBS - 2;
    for index in 0..count {
        bound.fake.post(port_event(index as u8));
    }
    bound.fake.interrupt();
    let expected: Vec<u8> = (0..count).map(|index| index as u8).collect();
    assert_eq!(*heard.ports.lock(), expected);

    let mut transfer = Trb::command(kind::TRANSFER_EVENT, 3, 5);
    transfer.status = 13 << 24 | 7;
    bound.fake.event(transfer);
    let heard_one = heard.transfers.lock()[0];
    assert_eq!((heard_one.slot(), heard_one.endpoint()), (3, 5));
    assert_eq!(
        (heard_one.code(), heard_one.residue()),
        (Code::SHORT_PACKET, 7)
    );

    // An answer to no command, and events nobody knows, change nothing.
    let mut stray = Trb::new(kind::COMMAND_COMPLETION);
    stray.parameter = 0x10;
    bound.fake.event(stray);
    bound.fake.event(Trb::new(63));
    assert_eq!(bound.ctrl().enable_slot().unwrap(), 1);

    // An interrupt of another device on the line.
    assert!(!bound.ctrl().interrupt());
}

#[test]
fn a_controller_is_stopped_when_the_driver_goes() {
    let bound = controller(Quirks::default());
    let ctrl = bound.ctrl().clone();
    let heard = Heard::new();
    ctrl.set_listener(Some(heard.clone()));
    assert!(bound.unbind());
    assert_eq!(Arc::strong_count(&heard), 1);
    let state = bound.fake.state.lock();
    assert_eq!(state.command & (command::RUN | command::INTERRUPTS), 0);
    assert_eq!(state.resets, 1 + 1);
    drop(state);
    assert!(ctrl.command(Trb::new(kind::NOOP_COMMAND)).is_err());
}
