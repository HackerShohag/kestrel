// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of what the driver believes of a controller's registers.

use kernel::prelude::*;

use crate::regs::{Capability, Layout, Protocol, capability, port};

const LEN: usize = 0x4000;

/// Capability registers as QEMU's `qemu-xhci` has them: 64 slots, 16
/// interrupters, 8 ports.
fn qemu() -> Vec<u32> {
    let mut words = vec![0; LEN / 4];
    words[..7].copy_from_slice(&[
        0x0100_0040,
        0x0800_1040,
        0x0000_000f,
        0,
        0x0008_7001,
        0x2000,
        0x1000,
    ]);
    // USB 2.0 on ports 5 to 8, USB 3.0 on ports 1 to 4.
    words[8..12].copy_from_slice(&[0x0200_0402, 0x2042_5355, 0x0000_0405, 0]);
    words[12..16].copy_from_slice(&[0x0300_0002, 0x2042_5355, 0x0000_0401, 0]);
    words
}

fn layout(words: &[u32]) -> Result<Layout> {
    Layout::read(|offset| Ok(words[offset / 4]), words.len() * 4)
}

fn protocols(words: &[u32]) -> Vec<Protocol> {
    let layout = layout(words).unwrap();
    let read = |offset: usize| Ok(words[offset / 4]);
    let len = words.len() * 4;
    let capabilities = layout.capabilities(read, len).unwrap();
    capabilities
        .iter()
        .filter_map(|at| layout.protocol(*at, read, len).unwrap())
        .collect()
}

#[test]
fn the_controller_says_where_its_registers_are() {
    let layout = layout(&qemu()).unwrap();
    assert_eq!(layout.version, 0x100);
    assert_eq!((layout.slots, layout.ports), (64, 8));
    assert_eq!(layout.interrupters, 16);
    assert!(layout.wide && !layout.large_contexts);
    assert_eq!(layout.scratchpads, 0);
    assert_eq!(layout.port(1).unwrap(), 0x440);
    assert_eq!(layout.port(8).unwrap(), 0x4b0);
    assert_eq!(layout.doorbell(0).unwrap(), 0x2000);
    assert_eq!(layout.doorbell(64).unwrap(), 0x2100);
    assert_eq!(layout.interrupter(), 0x1020);
    // What is not there has no registers.
    assert!(layout.port(0).is_err() && layout.port(9).is_err());
    assert!(layout.doorbell(65).is_err());
}

#[test]
fn scratchpads_are_counted_from_two_fields() {
    let mut words = qemu();
    words[2] = 1 << 21 | 3 << 27;
    assert_eq!(layout(&words).unwrap().scratchpads, 32 + 3);
}

#[test]
fn registers_outside_of_the_window_are_not_believed() {
    // One field after the other says what cannot be.
    for (word, value) in [
        (0, !0),
        // Operational registers over the capability registers.
        (0, 0x0100_0010),
        (0, 0x0100_0041),
        (1, 0x0800_1000),
        (1, 0x0000_1040),
        (1, 0x0800_0040),
        // Doorbells and runtime registers that reach over the end.
        (5, 0x3f00),
        (5, 0xffff_fffc),
        (5, 0),
        (6, 0x3fe0),
        (6, 0xffff_ffe0),
    ] {
        let mut words = qemu();
        words[word] = value;
        assert!(layout(&words).is_err(), "word {word} as {value:#x}");
    }
    assert!(layout(&qemu()[..4]).is_err());
    // The window ends within the ports' registers.
    let mut words = qemu();
    (words[5], words[6]) = (0x100, 0x300);
    words.truncate(0x4c0 / 4);
    assert!(layout(&words).is_ok());
    words.truncate(0x4b0 / 4);
    assert!(layout(&words).is_err());
}

#[test]
fn ports_have_the_protocol_a_capability_gives_them() {
    let two = Protocol {
        major: 2,
        minor: 0,
        first: 5,
        count: 4,
    };
    let three = Protocol {
        major: 3,
        minor: 0,
        first: 1,
        count: 4,
    };
    assert_eq!(protocols(&qemu()), [two, three]);

    // USB 3.1, said the wrong way.
    let mut words = qemu();
    words[12] = 0x0301_0002;
    assert_eq!(protocols(&words)[1].minor, 0x10);

    // Ports that are not there, and a protocol yet to come.
    for (word, value) in [
        (14, 0x0000_0406),
        (14, 0x0000_0400),
        (14, 1),
        (12, 0x0400_0002),
    ] {
        let mut words = qemu();
        words[word] = value;
        assert_eq!(protocols(&words), [two], "word {word} as {value:#x}");
    }
}

#[test]
fn a_list_of_capabilities_ends() {
    let list = |words: &[u32]| {
        let read = |offset: usize| Ok(words[offset / 4]);
        layout(words)
            .unwrap()
            .capabilities(read, words.len() * 4)
            .unwrap()
    };
    let first = Capability {
        id: capability::PROTOCOL,
        offset: 0x20,
    };
    assert_eq!(list(&qemu())[0], first);
    assert_eq!(list(&qemu()).len(), 2);

    let mut words = qemu();
    words[4] &= 0xffff;
    assert!(list(&words).is_empty());

    // Each names the next until the window ends, or without an end.
    words = vec![0x0101; LEN / 4];
    words[..7].copy_from_slice(&qemu()[..7]);
    assert_eq!(list(&words).len(), 50);

    // The last is followed by one behind the window.
    words = qemu();
    words[4] = (LEN as u32 / 4 - 1) << 16 | 1;
    words[LEN / 4 - 1] = 0xff02;
    assert_eq!(list(&words).len(), 1);
}

#[test]
fn a_port_written_back_stays_as_it_is() {
    // A high-speed device, enabled and powered, and all changes set.
    let value = port::CONNECT | port::ENABLED | port::POWER | 3 << 10 | port::CHANGES;
    let neutral = port::neutral(value | port::RESET | port::WARM_RESET | port::LINK_STROBE);
    assert_eq!(neutral, port::CONNECT | port::POWER | 3 << 10);
    assert_eq!(port::speed(value), 3);
    assert_eq!(port::neutral(port::LINK_U3), port::LINK_U3);
}
