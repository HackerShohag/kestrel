// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `e1000e` against a card that is played here: registers, NVM, PHY and
//! rings of an 82574 or one of its relatives.
//!
//! The card never interrupts from within a register access, as the driver
//! may hold a lock then: [`Fake::run`] delivers what is due.

use std::collections::BTreeMap;
use std::sync::Arc;

use kernel::dma::fake::{device_read, device_write};
use kernel::sync::SpinLock;
use kernel::time::Delta;
use kernel::time::delay::fsleep;
use kernel::{irq, pci, workqueue};
use kestrel_net::Interface;

use super::{
    ADDRESS, GATEWAY, GATEWAY_MAC, MAC, arp_of, configure, datagram_for_us, gateway_reply,
};
use super::{Endpoint, Family, Kind, Socket, Stack, home, mapped, start};
use crate::e1000e::regs::{ctrl, ctrl_ext, desc, eecd, icr, mdic, nvm_rw, rctl, reg, status, tctl};

const BAR_LEN: usize = 0x2_0000;
const RING: usize = 256;
/// In `STATUS`; the driver asks the PHY instead.
const LINK_UP: u32 = 1 << 1;

/// The variants, by device ID.
const I82571: u16 = 0x105e;
const I82573: u16 = 0x108c;
const I82574: u16 = 0x10d3;
const I82583: u16 = 0x150c;

/// How a test wants its card.
#[derive(Clone)]
struct Layout {
    device: u16,
    msix: usize,
    msi: bool,
    /// Messages get lost, as with some chipsets.
    lose_messages: bool,
    /// The address in the NVM.
    mac: [u8; 6],
    /// The NVM's checksum is wrong.
    corrupt: bool,
    phy_id: u32,
}

impl Default for Layout {
    fn default() -> Layout {
        Layout::of(I82574)
    }
}

impl Layout {
    fn of(device: u16) -> Layout {
        Layout {
            device,
            msix: if device == I82574 { 5 } else { 0 },
            msi: true,
            lose_messages: false,
            mac: MAC,
            corrupt: false,
            phy_id: match device {
                I82571 => 0x02a8_0380,
                I82573 => 0x0141_0cc2,
                _ => 0x0141_0cb1,
            },
        }
    }
}

struct State {
    regs: BTreeMap<usize, u32>,
    nvm: [u16; 64],
    phy: BTreeMap<u32, u16>,
    /// What is on the wire.
    link: bool,
    speed: u32,
    /// The card sends (else it leaves frames in the ring).
    sending: bool,
    sent: Vec<Vec<u8>>,
    /// The PHY's error counters are stuck.
    phy_hangs: bool,
    /// Pulled out: everything reads as all ones.
    gone: bool,
    resets: usize,
}

impl State {
    fn reg(&self, offset: usize) -> u32 {
        self.regs.get(&offset).copied().unwrap_or(0)
    }

    fn set(&mut self, offset: usize, value: u32) {
        self.regs.insert(offset, value);
    }

    /// As after power-on.
    fn reset(&mut self) {
        // What a reset leaves alone: the firmware's, and the interrupt
        // masks are cleared like the rest.
        self.regs.clear();
        let mac: Vec<u8> = self.nvm[..3].iter().flat_map(|w| w.to_le_bytes()).collect();
        self.set(
            reg::ral(0),
            u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]),
        );
        self.set(
            reg::rah(0),
            u32::from(u16::from_le_bytes([mac[4], mac[5]])) | 1 << 31,
        );
        self.set(reg::EECD, eecd::AUTO_RD);
        // The PHY of port 0 is configured.
        self.set(reg::EEMNGCTL, 1 << 18);
        self.resets += 1;
    }

    fn cause(&mut self, causes: u32) {
        let other = if causes & icr::OTHER_MASK != 0 {
            icr::OTHER
        } else {
            0
        };
        let value = self.reg(reg::ICR) | causes | other;
        self.set(reg::ICR, value);
    }

    fn mdic(&mut self, command: u32) -> u32 {
        let register = (command & mdic::REG_MASK) >> mdic::REG_SHIFT;
        assert_eq!(command >> mdic::PHY_SHIFT & 0x1f, 1, "the PHY's address");
        let data = if command & mdic::OP_READ != 0 {
            match register {
                // BMSR: autonegotiation is done when there is a link.
                1 if self.link => 0x0024,
                1 => 0,
                21 if self.phy_hangs => 0xffff,
                10 if self.phy_hangs => 0x00ff,
                _ => self.phy.get(&register).copied().unwrap_or(0),
            }
        } else {
            assert_ne!(command & mdic::OP_WRITE, 0);
            // The reset bit clears itself.
            let value = command as u16 & if register == 0 { 0x7fff } else { 0xffff };
            self.phy.insert(register, value);
            value
        };
        command & !0xffff | u32::from(data) | mdic::READY
    }

    /// Send what is in the ring, if the transmitter is on.
    fn transmit(&mut self) {
        if !self.sending || self.reg(reg::TCTL) & tctl::EN == 0 || !self.link {
            return;
        }
        let base = u64::from(self.reg(reg::TDBAL)) | u64::from(self.reg(reg::TDBAH)) << 32;
        let mut head = self.reg(reg::TDH) as usize;
        while head != self.reg(reg::TDT) as usize {
            assert_eq!(self.reg(reg::TDLEN) as usize, RING * desc::LEN);
            let at = base + (head * desc::LEN) as u64;
            let bytes = device_read(at, desc::LEN).expect("a descriptor");
            let address = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            let command = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
            for bit in [desc::TXD_CMD_EOP, desc::TXD_CMD_IFCS, desc::TXD_CMD_RS] {
                assert_ne!(command & bit, 0);
            }
            let len = command as usize & 0xffff;
            assert!((17..=1522).contains(&len), "a frame of {len} bytes");
            self.sent.push(device_read(address, len).expect("a frame"));
            assert!(device_write(at + 12, &desc::TXD_STAT_DD.to_le_bytes()));
            head = (head + 1) % RING;
            self.set(reg::TDH, head as u32);
            self.cause(icr::TXDW | icr::TXQ0);
        }
    }

    /// Whether the card takes a frame to `to`.
    fn accepts(&self, to: &[u8]) -> bool {
        let control = self.reg(reg::RCTL);
        if control & rctl::UPE != 0 || to == [0xff; 6] && control & rctl::BAM != 0 {
            return true;
        }
        if to[0] & 1 != 0 {
            let hash = (u32::from(to[4]) >> 4 | u32::from(to[5]) << 4) & 0xfff;
            let table = self.reg(reg::MTA + 4 * (hash >> 5) as usize);
            return control & rctl::MPE != 0 || table & 1 << (hash & 0x1f) != 0;
        }
        (0..15).any(|n| {
            let (low, high) = (self.reg(reg::ral(n)), self.reg(reg::rah(n)));
            high & 1 << 31 != 0
                && to[..4] == low.to_le_bytes()
                && to[4..6] == high.to_le_bytes()[..2]
        })
    }

    /// Put a frame into the receive ring, in as many buffers as it takes,
    /// with the error bits `errors`. False if there is no room or the
    /// receiver is off.
    fn receive(&mut self, frame: &[u8], errors: u32) -> bool {
        const BUFFER: usize = 2048;
        if self.reg(reg::RCTL) & rctl::EN == 0 {
            return false;
        }
        let base = u64::from(self.reg(reg::RDBAL)) | u64::from(self.reg(reg::RDBAH)) << 32;
        assert_eq!(self.reg(reg::RDLEN) as usize, RING * desc::LEN);
        let count = frame.len().div_ceil(BUFFER);
        for (n, piece) in frame.chunks(BUFFER).enumerate() {
            let head = self.reg(reg::RDH) as usize;
            if head == self.reg(reg::RDT) as usize {
                return false;
            }
            let at = base + (head * desc::LEN) as u64;
            let bytes = device_read(at, desc::LEN).expect("a descriptor");
            let address = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            assert!(device_write(address, piece), "a buffer");
            let last = if n + 1 == count {
                desc::RXD_STAT_EOP
            } else {
                0
            };
            let mut back = [0; desc::LEN];
            back[8..12].copy_from_slice(&(desc::RXD_STAT_DD | last | errors).to_le_bytes());
            back[12..14].copy_from_slice(&(piece.len() as u16).to_le_bytes());
            assert!(device_write(at, &back));
            self.set(reg::RDH, ((head + 1) % RING) as u32);
        }
        self.cause(icr::RXT0 | icr::RXQ0);
        true
    }
}

struct Fake {
    slot: u8,
    layout: Layout,
    state: SpinLock<State>,
}

/// A card that is bound to the driver until the test ends.
struct Bound(Arc<Fake>);

impl core::ops::Deref for Bound {
    type Target = Fake;
    fn deref(&self) -> &Fake {
        &self.0
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        self.unbind();
        // For good: the function stays on the bus.
        pci::BUS.set_driver_override(&self.0.name(), Some("retired"));
    }
}

fn card(layout: Layout) -> Bound {
    static NEXT: SpinLock<u8> = SpinLock::__new(1);
    let slot = {
        let mut next = NEXT.lock();
        *next += 1;
        *next - 1
    };
    let base = 0xe000_0000 + (usize::from(slot) << 20);
    let mut bars = [None; 6];
    bars[0] = Some((base as u64, BAR_LEN as u64));
    let function = pci::fake::add(pci::fake::Description {
        bus: 0,
        device: slot,
        function: 0,
        vendor: 0x8086,
        device_id: layout.device,
        class: 0x02_0000,
        revision: 0,
        bars,
        msix: layout.msix,
        msi: layout.msi,
        intx: true,
    });
    // A PCI Express capability, whose link may sleep in L0s and L1.
    function.set_config(0x06, 2, 0x10);
    function.set_config(0x34, 1, 0xc8);
    function.set_config(0xc8, 2, 0x0010);
    function.set_config(0xc8 + 16, 2, 0x0043);

    let mut nvm = [0u16; 64];
    for (word, bytes) in nvm.iter_mut().zip(layout.mac.chunks(2)) {
        *word = u16::from_le_bytes([bytes[0], bytes[1]]);
    }
    (nvm[8], nvm[9]) = (0x1234, 0x56ab);
    let sum = nvm.iter().fold(0u16, |sum, word| sum.wrapping_add(*word));
    nvm[63] = 0xbabau16
        .wrapping_sub(sum)
        .wrapping_add(layout.corrupt.into());
    let mut state = State {
        regs: BTreeMap::new(),
        nvm,
        phy: BTreeMap::from([
            (2, (layout.phy_id >> 16) as u16),
            (3, layout.phy_id as u16),
            // The other end offers everything, and pause frames both ways.
            (5, 0x0de1),
        ]),
        link: true,
        speed: 1000,
        sending: true,
        sent: Vec::new(),
        phy_hangs: false,
        gone: false,
        resets: 0,
    };
    state.reset();
    state.resets = 0;
    let fake = Arc::new(Fake {
        slot,
        layout,
        state: SpinLock::__new(state),
    });
    let region = kernel::io::fake::add(base, BAR_LEN);
    let model = fake.clone();
    region.set_model(Box::new(move |_, offset, width, write| {
        assert_eq!(width, 4, "registers are read and written in dwords");
        Some(model.access(offset, write.map(|value| value as u32)).into())
    }));
    pci::BUS.populate();
    assert_eq!(
        function.config(0xc8 + 16, 2) & 3,
        if layout_keeps_l0s(fake.layout.device) {
            1
        } else {
            0
        },
        "the link's power saving"
    );
    Bound(fake)
}

/// The 82571's erratum is about L1 only.
fn layout_keeps_l0s(device: u16) -> bool {
    device == I82571
}

impl Fake {
    fn name(&self) -> kernel::str::CString {
        kernel::str::CString::try_from_str(&format!("0000:00:{:02x}.0", self.slot)).unwrap()
    }

    fn unbind(&self) -> bool {
        pci::BUS.unbind(&self.name())
    }

    fn reg(&self, offset: usize) -> u32 {
        self.state.lock().reg(offset)
    }

    fn access(&self, offset: usize, write: Option<u32>) -> u32 {
        let mut state = self.state.lock();
        if state.gone {
            return !0;
        }
        let Some(value) = write else {
            return match offset {
                reg::STATUS if state.link => {
                    let speed = match state.speed {
                        1000 => status::SPEED_1000,
                        100 => status::SPEED_100,
                        _ => 0,
                    };
                    status::FD | LINK_UP | speed
                }
                reg::STATUS => 0,
                reg::ICR => {
                    let mut causes = state.reg(reg::ICR);
                    if causes & state.reg(reg::IMS) != 0 {
                        causes |= icr::INT_ASSERTED;
                        if state.reg(reg::CTRL_EXT) & ctrl_ext::IAME != 0 {
                            let mask = state.reg(reg::IMS) & !state.reg(reg::IAM);
                            state.set(reg::IMS, mask);
                        }
                    }
                    state.set(reg::ICR, 0);
                    causes
                }
                _ => state.reg(offset),
            };
        };
        match offset {
            reg::CTRL if value & ctrl::RST != 0 => state.reset(),
            reg::EERD => {
                let word = state.nvm[(value >> nvm_rw::ADDR_SHIFT) as usize & 0x3f];
                let done = u32::from(word) << nvm_rw::DATA_SHIFT | nvm_rw::DONE;
                state.set(reg::EERD, done);
            }
            reg::MDIC => {
                if self.layout.device != I82571 && self.layout.device != I82573 {
                    assert_ne!(state.reg(reg::EXTCNF_CTRL) & 1 << 5, 0, "the PHY is ours");
                }
                let answer = state.mdic(value);
                state.set(reg::MDIC, answer);
            }
            reg::IMS => {
                let mask = state.reg(reg::IMS) | value;
                state.set(reg::IMS, mask);
            }
            reg::IMC => {
                let mask = state.reg(reg::IMS) & !value;
                state.set(reg::IMS, mask);
            }
            reg::ICS => {
                state.cause(value);
                // The driver's test of a message: it holds no lock, and
                // waits for this.
                if value == icr::RXSEQ && !self.layout.lose_messages {
                    drop(state);
                    self.run();
                }
            }
            reg::TDT => {
                state.set(offset, value);
                assert!((value as usize) < RING);
                state.transmit();
            }
            reg::RDT => {
                assert!((value as usize) < RING);
                state.set(offset, value);
            }
            reg::TCTL => {
                state.set(offset, value);
                state.transmit();
            }
            _ => state.set(offset, value),
        }
        0
    }

    /// Deliver the interrupts that are due, until there are none.
    fn run(&self) {
        for _ in 0..1000 {
            let mut state = self.state.lock();
            let due = state.reg(reg::ICR) & state.reg(reg::IMS);
            if due == 0 {
                return;
            }
            let vector = if state.reg(reg::CTRL_EXT) & ctrl_ext::EIAME == 0 {
                0
            } else {
                // The vectors as IVAR has them, valid each.
                assert_eq!(state.reg(reg::IVAR), 0x800a_0908);
                let (vector, queue) = if due & icr::RXQ0 != 0 {
                    (0, icr::RXQ0)
                } else if due & icr::TXQ0 != 0 {
                    (1, icr::TXQ0)
                } else {
                    (2, 0)
                };
                // The queues' causes go by themselves, and are masked.
                assert_eq!(state.reg(reg::EIAC_82574), icr::RXQ0 | icr::TXQ0);
                let causes = state.reg(reg::ICR) & !queue;
                state.set(reg::ICR, causes);
                let mask = state.reg(reg::IMS) & !queue;
                state.set(reg::IMS, mask);
                vector
            };
            drop(state);
            let irq = 0x1_0000 + (u32::from(self.slot) << 3) * 0x800 + vector;
            assert!(irq::fake::raise(irq), "nobody handles vector {vector}");
        }
        panic!("interrupts without end");
    }

    /// `millis` pass.
    fn pass(&self, millis: i64) {
        fsleep(Delta::from_millis(millis));
        workqueue::run_due_work();
        self.run();
        workqueue::run_due_work();
        self.run();
    }

    fn arrive(&self, frame: &[u8]) {
        let taken = self.state.lock().accepts(&frame[..6]);
        if taken {
            assert!(self.state.lock().receive(frame, 0), "no room for a frame");
        }
        self.run();
    }

    fn sent(&self) -> Vec<Vec<u8>> {
        self.run();
        core::mem::take(&mut self.state.lock().sent)
    }

    /// The cable is plugged in or pulled out.
    fn set_link(&self, link: bool) {
        let mut state = self.state.lock();
        state.link = link;
        state.cause(icr::LSC);
        drop(state);
        self.pass(1);
    }
}

fn gateway() -> Endpoint {
    Endpoint {
        address: mapped(GATEWAY),
        port: 53,
    }
}

/// The interface of `fake`, up and with its link.
fn up(stack: &Stack, fake: &Fake) -> Arc<Interface> {
    let interface = stack.interface("eth0").expect("the card's interface");
    configure(stack, &interface);
    assert!(!interface.is_running(), "the link is found out later");
    fake.pass(1);
    assert!(interface.is_running());
    interface
}

/// A socket at port 4000 that has learnt the gateway's address.
fn socket(stack: &Arc<Stack>, fake: &Fake) -> Socket {
    let socket = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    let own = Endpoint {
        address: mapped([0; 4]),
        port: 4000,
    };
    socket.bind(own).unwrap();
    // The stack is shared: it may know the gateway from another test, or
    // have asked for it a moment ago.
    socket.send_to(b"first", Some(gateway()), false).unwrap();
    fake.arrive(&gateway_reply());
    fake.sent();
    socket
}

fn moves_frames(layout: Layout) {
    let stack = home();
    let fake = card(layout);
    let interface = up(&stack, &fake);
    assert_eq!(interface.mac(), MAC);
    let socket = socket(&stack, &fake);

    // Several times around both rings.
    let mut buffer = [0; 1500];
    for n in 0..1000u32 {
        let payload = vec![n as u8; 1 + n as usize % 1400];
        socket.send_to(&payload, Some(gateway()), false).unwrap();
        let sent = fake.sent();
        assert_eq!(sent.len(), 1, "frame {n}");
        assert_eq!(sent[0][..6], GATEWAY_MAC);
        assert!(sent[0].windows(payload.len()).any(|part| part == payload));
        fake.arrive(&datagram_for_us(4000, &payload));
        let (len, from) = socket.recv_from(&mut buffer, false).unwrap();
        assert_eq!((&buffer[..len], from.port), (&payload[..], 53));
    }
    fake.pass(2000);
    assert!(interface.is_running());
    assert_eq!(fake.state.lock().resets, resets_until_up(&fake.layout));
}

/// Resets a card goes through until its interface is up: two in probe, and
/// one when it opens if the firmware (AMT) had it.
fn resets_until_up(layout: &Layout) -> usize {
    if layout.device == I82571 { 2 } else { 3 }
}

#[test]
fn frames_go_out_and_come_in_with_every_kind_of_interrupt() {
    let _serial = start();
    for (msix, msi) in [(5, true), (0, true), (0, false)] {
        moves_frames(Layout {
            msix,
            msi,
            ..Layout::default()
        });
    }
}

#[test]
fn frames_go_out_and_come_in_through_the_other_cards() {
    let _serial = start();
    for device in [I82571, I82573, I82583] {
        moves_frames(Layout::of(device));
    }
}

#[test]
fn messages_that_get_lost_are_noticed() {
    let _serial = start();
    moves_frames(Layout {
        msix: 0,
        lose_messages: true,
        ..Layout::default()
    });
}

#[test]
fn the_link_goes_and_comes_back() {
    let _serial = start();
    let stack = home();
    let fake = card(Layout::default());
    let interface = up(&stack, &fake);
    let socket = socket(&stack, &fake);

    fake.set_link(false);
    assert!(!interface.is_running());
    socket.send_to(b"lost", Some(gateway()), false).unwrap();
    assert!(fake.sent().is_empty());
    // Whatever the speed: the transmitter waits longer on a slow link.
    fake.state.lock().speed = 100;
    fake.set_link(true);
    assert!(interface.is_running());
    socket.send_to(b"sent", Some(gateway()), false).unwrap();
    assert_eq!(fake.sent().len(), 1);

    // Without the interrupt, the watchdog finds out while the link is
    // looked for.
    fake.set_link(false);
    fake.state.lock().link = true;
    fake.pass(2000);
    assert!(interface.is_running());

    // Frames the card did not send before the link went are dropped, by a
    // reset.
    fake.state.lock().sending = false;
    socket.send_to(b"stuck", Some(gateway()), false).unwrap();
    let resets = fake.state.lock().resets;
    fake.set_link(false);
    assert_eq!(fake.state.lock().resets, resets + 1);
    fake.state.lock().sending = true;
    fake.set_link(true);
    assert!(interface.is_running());
    assert!(fake.sent().is_empty());
    socket.send_to(b"sent", Some(gateway()), false).unwrap();
    assert_eq!(fake.sent().len(), 1);
}

#[test]
fn a_full_ring_stops_the_queue_until_there_is_room() {
    let _serial = start();
    let stack = home();
    let fake = card(Layout::default());
    let _interface = up(&stack, &fake);
    let socket = socket(&stack, &fake);
    fake.state.lock().sending = false;
    for _ in 0..RING + 50 {
        socket.send_to(b"waits", Some(gateway()), false).unwrap();
    }
    {
        let mut state = fake.state.lock();
        state.sending = true;
        state.transmit();
    }
    // The queue stopped with two descriptors free, and one is never used.
    assert_eq!(fake.sent().len(), RING - 3);
    socket.send_to(b"goes", Some(gateway()), false).unwrap();
    assert_eq!(fake.sent().len(), 1);
}

#[test]
fn a_card_that_stops_sending_is_reset() {
    let _serial = start();
    let stack = home();
    let fake = card(Layout::default());
    let interface = up(&stack, &fake);
    let socket = socket(&stack, &fake);
    fake.pass(2000);
    let resets = fake.state.lock().resets;
    fake.state.lock().sending = false;
    socket.send_to(b"stuck", Some(gateway()), false).unwrap();
    // Late the first time, hung the second.
    fake.pass(2000);
    assert_eq!(fake.state.lock().resets, resets);
    fake.pass(2000);
    assert_eq!(fake.state.lock().resets, resets + 1);
    fake.state.lock().sending = true;
    fake.pass(1);
    assert!(interface.is_running());
    socket.send_to(b"goes", Some(gateway()), false).unwrap();
    assert_eq!(fake.sent().len(), 1);

    // So is one whose PHY hangs.
    fake.state.lock().phy_hangs = true;
    fake.pass(2000);
    assert_eq!(fake.state.lock().resets, resets + 1);
    fake.pass(2000);
    assert_eq!(fake.state.lock().resets, resets + 2);
    fake.state.lock().phy_hangs = false;
    fake.pass(1);
    assert!(interface.is_running());
}

#[test]
fn damaged_and_overlong_frames_are_dropped() {
    let _serial = start();
    let stack = home();
    let fake = card(Layout::default());
    let _interface = up(&stack, &fake);
    let socket = socket(&stack, &fake);
    let good = datagram_for_us(4000, b"good");
    {
        let mut state = fake.state.lock();
        // A check sequence that is wrong.
        assert!(state.receive(&datagram_for_us(4000, b"bad"), 1 << 24));
        // Three buffers long, starting like a good one.
        let mut long = datagram_for_us(4000, b"long");
        long.resize(5000, 0);
        assert!(state.receive(&long, 0));
        assert!(state.receive(&good, 0));
    }
    fake.run();
    let mut buffer = [0; 16];
    let (len, _) = socket.recv_from(&mut buffer, false).unwrap();
    assert_eq!(&buffer[..len], b"good");
    assert!(socket.recv_from(&mut buffer, false).is_err());

    // As many frames as the card has buffers for, taken in one go. It gets
    // them 16 at a time, so a few may wait to be given.
    for _ in 0..3 {
        let full = (0..).take_while(|_| fake.state.lock().receive(&good, 0));
        let full = full.count();
        assert!((RING - 1 - 16..RING).contains(&full), "{full} buffers");
        fake.run();
        let taken = (0..).take_while(|_| socket.recv_from(&mut buffer, false).is_ok());
        assert_eq!(taken.count(), full);
    }
    fake.arrive(&good);
    assert!(socket.recv_from(&mut buffer, false).is_ok());
}

#[test]
fn the_card_filters_what_the_stack_wants() {
    let _serial = start();
    let stack = home();
    let fake = card(Layout::default());
    let interface = up(&stack, &fake);
    let takes = |to: [u8; 6]| fake.state.lock().accepts(&to);
    const OTHER: [u8; 6] = [0x52, 0x54, 0, 1, 2, 3];
    const GROUP: [u8; 6] = [0x01, 0x00, 0x5e, 1, 2, 3];
    assert!(takes(MAC) && takes([0xff; 6]));
    // All hosts' group, which every interface is in.
    assert!(takes([0x01, 0x00, 0x5e, 0, 0, 1]));
    assert!(!takes(OTHER) && !takes(GROUP));
    // Frames with a priority but no VLAN, and no other tagged ones.
    assert_ne!(fake.reg(reg::RCTL) & rctl::VFE, 0);
    assert_eq!(fake.reg(reg::VFTA), 1);
    assert_eq!(fake.reg(reg::VFTA + 4), 0);

    interface.set_receive_flags(false, true);
    assert!(takes(GROUP) && !takes(OTHER));
    interface.set_receive_flags(true, false);
    assert!(takes(GROUP) && takes(OTHER));
    assert_eq!(fake.reg(reg::RCTL) & rctl::VFE, 0);
    interface.set_receive_flags(false, false);
    assert!(!takes(GROUP) && !takes(OTHER));

    interface.set_mac(OTHER).unwrap();
    assert!(takes(OTHER) && !takes(MAC));
    // It outlives a reset, which brings the NVM's address back.
    interface.set_up(false).unwrap();
    interface.set_up(true).unwrap();
    fake.pass(1);
    assert!(takes(OTHER) && !takes(MAC));
}

#[test]
fn an_82571_keeps_a_new_address_in_a_second_place() {
    let _serial = start();
    let stack = home();
    let fake = card(Layout::of(I82571));
    let interface = up(&stack, &fake);
    const NEW: [u8; 6] = [0x52, 0x54, 0, 1, 2, 3];
    interface.set_mac(NEW).unwrap();
    // The other port's reset puts the old one back into the first entry.
    let (low, high) = (fake.reg(reg::ral(0)), fake.reg(reg::rah(0)));
    {
        let mut state = fake.state.lock();
        state.set(reg::ral(0), 0);
        state.set(reg::rah(0), 0);
        assert!(state.accepts(&NEW));
    }
    // The watchdog notices.
    fake.pass(2000);
    assert_eq!((fake.reg(reg::ral(0)), fake.reg(reg::rah(0))), (low, high));
}

#[test]
fn an_interface_that_goes_down_leaves_the_card_quiet() {
    let _serial = start();
    let stack = home();
    let fake = card(Layout::default());
    let loaded = || fake.reg(reg::CTRL_EXT) & ctrl_ext::DRV_LOAD != 0;
    let quiet = || {
        fake.reg(reg::RCTL) & rctl::EN == 0
            && fake.reg(reg::TCTL) & tctl::EN == 0
            && fake.reg(reg::IMS) == 0
    };
    assert!(quiet());
    let interface = up(&stack, &fake);
    assert!(loaded() && !quiet());
    let socket = socket(&stack, &fake);
    for _ in 0..3 {
        interface.set_up(false).unwrap();
        assert!(quiet() && !loaded());
        // Late interrupts and the watchdog change nothing.
        fake.state.lock().cause(icr::LSC | icr::RXQ0 | icr::TXQ0);
        fake.pass(5000);
        assert!(quiet() && !interface.is_running());
        // The PHY rests as well.
        assert_ne!(fake.state.lock().phy[&0] & 0x0800, 0);
        interface.set_up(true).unwrap();
        fake.pass(1);
        assert!(interface.is_running());
        assert_eq!(fake.state.lock().phy[&0] & 0x0800, 0);
        fake.sent();
        socket.send_to(b"again", Some(gateway()), false).unwrap();
        assert_eq!(fake.sent().len(), 1);
    }
    // The driver goes while the interface is up.
    assert!(fake.unbind());
    assert!(quiet() && !loaded());
    assert!(stack.interface("eth0").is_none());
    assert!(kestrel_net::device::names().is_empty());
}

#[test]
fn a_card_that_is_pulled_out_ends_nothing_else() {
    let _serial = start();
    let stack = home();
    let fake = card(Layout::default());
    let interface = up(&stack, &fake);
    let socket = socket(&stack, &fake);
    fake.state.lock().gone = true;
    socket.send_to(b"nowhere", Some(gateway()), false).unwrap();
    for _ in 0..5 {
        fake.pass(2000);
    }
    interface.set_up(false).unwrap();
    assert!(fake.unbind());
}

#[test]
fn cards_that_cannot_work_are_refused() {
    let _serial = start();
    let stack = home();
    let broken = [
        Layout {
            corrupt: true,
            ..Layout::default()
        },
        // A group's address.
        Layout {
            mac: [0x01, 0x54, 0, 0x12, 0x34, 0x56],
            ..Layout::default()
        },
        Layout {
            phy_id: 0x1234_5678,
            ..Layout::default()
        },
    ];
    for layout in broken {
        let fake = card(layout);
        assert!(stack.interface("eth0").is_none());
        assert!(!fake.unbind(), "no driver has it");
    }
}

#[test]
fn an_arp_request_for_us_is_answered() {
    let _serial = start();
    let stack = home();
    let fake = card(Layout::default());
    let _interface = up(&stack, &fake);
    fake.sent();
    let request = super::Arp {
        operation: super::ARP_REQUEST,
        sender_mac: GATEWAY_MAC,
        sender_ip: GATEWAY,
        target_mac: [0; 6],
        target_ip: ADDRESS,
    };
    let frame = super::ether::encode(
        [0xff; 6],
        GATEWAY_MAC,
        super::ether::ETHERTYPE_ARP,
        &request.encode(),
    );
    // From within the poll function: the stack answers before it returns.
    fake.arrive(&frame);
    let sent = fake.sent();
    assert_eq!(sent.len(), 1);
    let answer = arp_of(&sent[0]).expect("an ARP reply");
    assert_eq!((answer.sender_mac, answer.sender_ip), (MAC, ADDRESS));
}
