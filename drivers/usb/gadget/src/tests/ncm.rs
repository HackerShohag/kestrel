// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The network function in the CDC composite gadget: its blocks on their
//! own, and the whole of it between a simulated host and the network
//! stack.

use std::sync::OnceLock;
use std::time::Duration;

use kernel::net::ETH_FRAME_LEN;
use kestrel_net::ether::{self, ARP_REPLY, Arp, Frame};
use kestrel_net::{Endpoint, Family, Hooks, IfAddress, Interface, Kind, Socket, Stack, mapped};

use super::*;
use crate::cdc2;
use crate::f_ncm::{self, ntb};

const FORMATS: [ntb::Format; 4] = {
    const fn format(wide: bool, crc: bool) -> ntb::Format {
        ntb::Format { wide, crc }
    }
    [
        format(false, false),
        format(false, true),
        format(true, false),
        format(true, true),
    ]
};

/// Pack all of `frames`, which must fit.
fn pack(format: ntb::Format, frames: &[Vec<u8>]) -> Vec<u8> {
    let mut buf = vec![0xee; 16384];
    let mut pack = ntb::begin(format, &mut buf, 16384);
    for frame in frames {
        assert!(ntb::add(&mut pack, &mut buf, frame));
    }
    let len = ntb::finish(&pack, &mut buf);
    buf.truncate(len);
    buf
}

fn unpack(format: ntb::Format, block: &[u8]) -> Option<Vec<Vec<u8>>> {
    let frames = ntb::parse(format, block, ETH_FRAME_LEN).ok()?;
    Some(
        frames
            .into_iter()
            .map(|range| block[range].to_vec())
            .collect(),
    )
}

#[test]
fn a_block_has_the_layout_of_the_standard() {
    let frame: Vec<u8> = (0..15).collect();
    let block = pack(FORMATS[0], &[frame.clone()]);
    let mut wanted = b"NCMH\x0c\0\0\0\x2c\0\x1c\0".to_vec();
    wanted.extend(&frame);
    // The table begins at a multiple of four: 28.
    wanted.push(0);
    wanted.extend(b"NCM0\x10\0\0\0\x0c\0\x0f\0\0\0\0\0");
    assert_eq!(block, wanted);

    let block = pack(FORMATS[3], &[frame.clone()]);
    let mut wanted = b"ncmh\x10\0\0\0\x44\0\0\0\x24\0\0\0".to_vec();
    wanted.extend(&frame);
    wanted.extend(ntb::crc32(&frame).to_le_bytes());
    wanted.push(0);
    wanted.extend(b"ncm1\x20\0\0\0\0\0\0\0\0\0\0\0\x10\0\0\0\x13\0\0\0\0\0\0\0\0\0\0\0");
    assert_eq!(block, wanted);
    assert_eq!(ntb::crc32(b"123456789"), 0xcbf4_3926);
}

#[test]
fn frames_go_into_a_block_and_come_out() {
    for format in FORMATS {
        for (size, wanted) in [(ETH_FRAME_LEN, 10), (60, 31)] {
            let mut buf = vec![0xee; 16384];
            let mut pack = ntb::begin(format, &mut buf, 16384);
            let mut frames = Vec::new();
            loop {
                // Sizes that are not multiples of four too.
                let len = size - frames.len() % 4;
                let frame = vec![frames.len() as u8 + 1; len];
                assert_eq!(ntb::has_room(&pack, len), frames.len() < wanted);
                if !ntb::add(&mut pack, &mut buf, &frame) {
                    break;
                }
                frames.push(frame);
            }
            assert_eq!(frames.len(), wanted, "{format:?}");
            let len = ntb::finish(&pack, &mut buf);
            assert!(len <= 16384);
            let mut transfer = buf[..len].to_vec();
            assert_eq!(unpack(format, &transfer).as_ref(), Some(&frames));
            // The other formats' blocks are not taken for this one's.
            for other in FORMATS {
                assert_eq!(unpack(other, &transfer).is_some(), other == format);
            }
            // Padding as Windows has, and several blocks in one transfer.
            transfer.push(0);
            assert_eq!(unpack(format, &transfer).as_ref(), Some(&frames));
            transfer.pop();
            transfer.extend(self::pack(format, &frames[..2]));
            let all = unpack(format, &transfer).unwrap();
            assert_eq!(all, [&frames[..], &frames[..2]].concat());
        }
    }
}

#[test]
fn a_block_as_large_as_the_host_allows() {
    let mut buf = vec![0; 16384];
    let mut pack = ntb::begin(FORMATS[0], &mut buf, 2048);
    assert!(ntb::add(&mut pack, &mut buf, &[1; ETH_FRAME_LEN]));
    assert!(!ntb::add(&mut pack, &mut buf, &[2; ETH_FRAME_LEN]));
    // To the last byte: 12 + 1516 + 496 + 8 + 4 * 3 = 2044.
    assert!(!ntb::has_room(&pack, 501));
    assert!(ntb::add(&mut pack, &mut buf, &[3; 500]));
    assert_eq!(ntb::finish(&pack, &mut buf), 2048);
}

#[test]
fn a_block_with_anything_wrong_is_refused() {
    let format = FORMATS[0];
    let frames = [vec![1; 60], vec![2; 61]];
    let block = pack(format, &frames);
    assert_eq!(unpack(format, &block), Some(frames.to_vec()));
    let table = usize::from(block[10]);
    let entry = table + 8;
    // Byte by byte: the signatures, the header's length, the block's
    // length (short and long), where the table is (in the header, not
    // aligned, behind the end), the table's length (too short, not
    // aligned, behind the end), a table that names itself as the next, and
    // a frame in the header, behind the end, too short and too long.
    let wrong = [
        (0, b'X'),
        (4, 13),
        (8, 19),
        (8, block[8] + 1),
        (10, 8),
        (10, table as u8 + 1),
        (11, 1),
        (table, b'X'),
        (table + 3, b'1'),
        (table + 4, 12),
        (table + 4, 21),
        (table + 5, 1),
        (table + 6, table as u8),
        (entry, 8),
        (entry + 1, 1),
        (entry + 2, 13),
        (entry + 2, 200),
        (entry + 3, 0x40),
    ];
    for (at, value) in wrong {
        let mut bad = block.clone();
        assert_ne!(bad[at], value);
        bad[at] = value;
        assert_eq!(unpack(format, &bad), None, "{value} at {at}");
    }
    assert_eq!(ntb::parse(format, &block, 60).ok(), None);
    // Cut off anywhere, and something behind it.
    for len in 0..block.len() {
        assert_eq!(unpack(format, &block[..len]), None, "{len} bytes");
    }
    assert_eq!(unpack(format, &[&block[..], &[1]].concat()), None);
    assert_eq!(unpack(format, &[&block[..], &[0, 0]].concat()), None);
    // A length of zero stands for all there is.
    let mut open = block.clone();
    open[8..10].fill(0);
    assert_eq!(unpack(format, &open), Some(frames.to_vec()));

    let mut block = pack(FORMATS[1], &frames);
    block[20] ^= 1;
    assert_eq!(unpack(FORMATS[1], &block), None, "a wrong checksum");
}

#[test]
fn nothing_a_host_sends_confuses_the_parser() {
    let mut state = 0x1234_5678_9abc_def1u64;
    let mut random = |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 16) as usize % below
    };
    let mut accepted = 0;
    for round in 0..40_000 {
        let format = FORMATS[round % 4];
        let frames: Vec<_> = (0..=random(4)).map(|n| vec![n as u8; 14 + n]).collect();
        let mut block = pack(format, &frames);
        for _ in 0..random(4) {
            // Mostly small numbers, which make for valid looking offsets.
            let at = random(block.len());
            let below = [80, 256][random(2)];
            block[at] = random(below) as u8;
        }
        if let Ok(found) = ntb::parse(format, &block, ETH_FRAME_LEN) {
            accepted += 1;
            assert!(found.len() <= block.len() / 14);
            assert!(found.iter().all(|range| range.end <= block.len()));
            assert!(found.iter().all(|range| range.len() >= 14));
        }
    }
    assert!((5_000..39_000).contains(&accepted), "{accepted}");
}

const DEV: [u8; 6] = [2, 0, 0, 0, 0, 1];
const HOST: [u8; 6] = [2, 0, 0, 0xab, 0xcd, 2];

/// Endpoints in the order the functions claim them.
const NCM_IN: u8 = 0x81;
const NCM_OUT: u8 = 0x01;
const NCM_NOTIFY: u8 = 0x82;

const OUT: u8 = 0x21;
const IN: u8 = 0xa1;

/// The stack that all devices join.
pub(super) fn home() -> Arc<Stack> {
    fn nothing() {}
    fn now() -> Duration {
        Duration::ZERO
    }
    static HOME: OnceLock<Arc<Stack>> = OnceLock::new();
    HOME.get_or_init(|| {
        let hooks = Hooks {
            now,
            changed: nothing,
            timer_armed: nothing,
        };
        let stack = Stack::new(1, hooks);
        kestrel_net::device::set_home(stack.clone());
        stack
    })
    .clone()
}

struct Net {
    gadget: cdc2::Gadget,
    udc: Udc,
    interface: Arc<Interface>,
    subnet: u8,
    _turn: Turn,
}

impl Net {
    /// A gadget whose interface has the address 10.0.`subnet`.1.
    fn new(name: &str, subnet: u8) -> Net {
        let turn = turn();
        let home = home();
        let udc = Udc::new(name);
        let mut options = cdc2::Options {
            udc: Some(name.into()),
            ..cdc2::Options::default()
        };
        options.ncm.ether.dev_addr = Some(DEV);
        options.ncm.ether.host_addr = Some(HOST);
        options.ncm.ether.ifname = format!("net{subnet}");
        let gadget = cdc2::load(options).unwrap();
        let interface = home.interface(gadget.ncm().ether().name()).unwrap();
        let address = IfAddress {
            address: [10, 0, subnet, 1],
            prefix: 24,
        };
        home.set_address(&interface, Some(address));
        Net {
            gadget,
            udc,
            interface,
            subnet,
            _turn: turn,
        }
    }

    /// The host enumerates the device and turns the interface on.
    fn plug_in(&self) {
        self.udc.reset(Speed::High);
        configure(&self.udc, 1);
        self.set_interface(1);
    }

    fn set_interface(&self, alt: u16) {
        let set = request((1, USB_REQ_SET_INTERFACE), alt, 1, 0);
        assert_eq!(self.udc.control(set, &[]), Ok(Vec::new()));
    }

    /// The next block for the host, and its frames.
    fn read(&self, format: ntb::Format) -> Option<Vec<Vec<u8>>> {
        let (block, _) = self.udc.read(NCM_IN)?;
        Some(unpack(format, &block).expect("a valid block"))
    }

    fn write(&self, format: ntb::Format, frames: &[Vec<u8>]) -> bool {
        self.udc.write_transfer(NCM_OUT, &pack(format, frames))
    }

    /// Have the stack know the host's address on the link.
    fn introduce_host(&self, format: ntb::Format) {
        let reply = Arp {
            operation: ARP_REPLY,
            sender_mac: HOST,
            sender_ip: [10, 0, self.subnet, 2],
            target_mac: DEV,
            target_ip: [10, 0, self.subnet, 1],
        };
        let frame = ether::encode(DEV, HOST, ether::ETHERTYPE_ARP, &reply.encode());
        assert!(self.write(format, &[frame]));
    }

    fn send(&self, socket: &Socket, payload: &[u8]) {
        let host = Endpoint {
            address: mapped([10, 0, self.subnet, 2]),
            port: 9,
        };
        socket.send_to(payload, Some(host), false).unwrap();
    }

    /// The next notification.
    fn notified(&self) -> Option<Vec<u8>> {
        self.udc.read(NCM_NOTIFY).map(|(message, _)| message)
    }
}

const SPEED: [u8; 16] = {
    let [a, b, c, d] = (13u32 * 512 * 8 * 1000 * 8).to_le_bytes();
    [IN, 0x2a, 0, 0, 0, 0, 8, 0, a, b, c, d, a, b, c, d]
};

fn connection(up: bool) -> Vec<u8> {
    vec![IN, 0, up as u8, 0, 0, 0, 0, 0]
}

/// The last bytes of a frame: a datagram's payload.
fn payload(frame: &[u8], len: usize) -> &[u8] {
    &frame[frame.len() - len..]
}

#[test]
fn a_host_finds_a_network_interface_and_a_serial_port() {
    let net = Net::new("udc.cdc", 1);
    let udc = &net.udc;
    udc.reset(Speed::High);
    let device = udc.descriptor(USB_DT_DEVICE, 0, 0, 64).unwrap();
    assert_eq!(device[4..7], [0xef, 2, 1]);
    assert_eq!(device[8..12], [0x6b, 0x1d, 0x04, 0x01]);
    let config = udc.descriptor(USB_DT_CONFIG, 0, 0, 1024).unwrap();
    // Four interfaces, value 1.
    assert_eq!((config[4], config[5]), (4, 1));
    assert_eq!(
        endpoints(&config),
        [
            (0, NCM_NOTIFY, 3, 16, 9),
            (1, NCM_IN, 2, 512, 0),
            (1, NCM_OUT, 2, 512, 0),
            (2, 0x84, 3, 10, 9),
            (3, 0x83, 2, 512, 0),
            (3, 0x02, 2, 512, 0),
        ]
    );
    // The association and the class descriptors, with the strings' numbers
    // where they are.
    let start = [8, 0x0b, 0, 2, 2, 0x0d, 0];
    assert_eq!(config[9..16], start);
    let class = &config[9 + 8 + 9..];
    assert_eq!(class[..10], [5, 0x24, 0, 0x10, 1, 5, 0x24, 6, 0, 1]);
    assert_eq!(class[10..13], [13, 0x24, 0x0f]);
    assert_eq!(class[14..23], [0, 0, 0, 0, 0xea, 5, 0, 0, 0]);
    assert_eq!(class[23..29], [6, 0x24, 0x1a, 0, 1, 0x11]);
    assert_eq!(string(udc, class[13]), "020000ABCD02");
    assert_eq!(string(udc, config[16]), "CDC NCM");
    // The data interface's first setting has no endpoints.
    let data = [9, 4, 1, 0, 0, 0x0a, 0, 1];
    let at = config.windows(8).position(|bytes| bytes == data).unwrap();
    assert_eq!(config[at + 9..at + 9 + 8], [9, 4, 1, 1, 2, 0x0a, 0, 1]);
    assert_eq!(string(udc, config[at + 8]), "CDC Network Data");
    assert_eq!(net.gadget.acm().line().uart().name(), {
        let number = net.gadget.acm().line().number();
        format!("ttyGS{number}")
    });
}

#[test]
fn the_host_chooses_the_format() {
    let net = Net::new("udc.format", 2);
    let udc = &net.udc;
    udc.reset(Speed::High);
    configure(udc, 1);
    let get = |code: u8, length: u16| udc.control(request((IN, code), 0, 0, length), &[]);
    let set = |code: u8, value: u16| udc.control(request((OUT, code), value, 0, 0), &[]);
    let parameters = [
        28, 0, 3, 0, 0, 0x40, 0, 0, 4, 0, 0, 0, 4, 0, 0, 0, 0, 0x40, 0, 0, 4, 0, 0, 0, 4, 0, 0, 0,
    ];
    assert_eq!(get(0x80, 28).unwrap(), parameters);
    assert_eq!(get(0x80, 8).unwrap(), parameters[..8]);
    for (get_code, set_code) in [(0x83, 0x84), (0x89, 0x8a)] {
        assert_eq!(get(get_code, 2).unwrap(), [0, 0]);
        assert_eq!(set(set_code, 1), Ok(Vec::new()));
        assert_eq!(get(get_code, 2).unwrap(), [1, 0]);
        assert_eq!(set(set_code, 2), Err(EPIPE));
        assert_eq!(get(get_code, 1), Err(EPIPE));
    }
    let set_size = |size: u32| {
        let set = request((OUT, 0x86), 0, 0, 4);
        udc.control(set, &size.to_le_bytes())
    };
    assert_eq!(get(0x85, 4).unwrap(), 16384u32.to_le_bytes());
    assert_eq!(set_size(2047), Err(EPIPE));
    assert_eq!(set_size(16385), Err(EPIPE));
    assert_eq!(set_size(2048), Ok(Vec::new()));
    assert_eq!(get(0x85, 4).unwrap(), 2048u32.to_le_bytes());
    // To the data interface it is wrong.
    let odd = request((IN, 0x80), 0, 1, 28);
    assert_eq!(udc.control(odd, &[]), Err(EPIPE));

    // The settings hold when the interface is turned on then, and are
    // gone when it was on.
    net.interface.set_up(true).unwrap();
    net.set_interface(1);
    let format = FORMATS[3];
    net.introduce_host(format);
    let socket = Socket::new(home(), Family::V4, Kind::Datagram);
    net.send(&socket, &[5; 1000]);
    let mut frames = Vec::new();
    while let Some(more) = net.read(format) {
        frames.extend(more);
    }
    assert_eq!(payload(frames.last().unwrap(), 1000), [5; 1000]);
    net.set_interface(0);
    assert_eq!(get(0x83, 2).unwrap(), [0, 0]);
    assert_eq!(get(0x85, 4).unwrap(), 16384u32.to_le_bytes());
}

#[test]
fn the_link_follows_both_ends() {
    let net = Net::new("udc.link", 3);
    let udc = &net.udc;
    let get = request((0x81, USB_REQ_GET_INTERFACE), 0, 1, 1);
    udc.reset(Speed::High);
    configure(udc, 1);
    assert!(!udc.is_enabled(NCM_IN) && udc.is_enabled(NCM_NOTIFY));
    assert_eq!(udc.control(get, &[]).unwrap(), [0]);
    assert!(!net.interface.is_running());
    let odd = request((1, USB_REQ_SET_INTERFACE), 2, 1, 0);
    assert_eq!(udc.control(odd, &[]), Err(EPIPE));

    // On at the host, down here: it is told so.
    net.set_interface(1);
    assert_eq!(udc.control(get, &[]).unwrap(), [1]);
    assert!(udc.is_enabled(NCM_IN) && udc.is_enabled(NCM_OUT));
    assert_eq!(udc.queued(NCM_OUT), 0);
    let mut last = None;
    while let Some(message) = net.notified() {
        last = Some(message);
    }
    assert_eq!(last, Some(connection(false)));
    // Up: the speed, then the connection.
    net.interface.set_up(true).unwrap();
    assert!(net.interface.is_running());
    assert_eq!(net.notified().unwrap(), SPEED);
    assert_eq!(net.notified().unwrap(), connection(true));
    assert_eq!(net.notified(), None);
    assert_eq!(udc.queued(NCM_OUT), 10);
    // Down: what is queued stays, but no more is.
    net.interface.set_up(false).unwrap();
    assert_eq!(net.notified().unwrap(), SPEED);
    assert_eq!(net.notified().unwrap(), connection(false));
    net.introduce_host(FORMATS[0]);
    assert_eq!(udc.queued(NCM_OUT), 9);
    net.interface.set_up(true).unwrap();
    assert_eq!(udc.queued(NCM_OUT), 10);

    // The cable is pulled, and comes back at another speed.
    udc.unplug();
    assert!(!net.interface.is_running() && net.interface.is_up());
    assert!(!udc.is_enabled(NCM_IN) && !udc.is_enabled(NCM_NOTIFY));
    udc.reset(Speed::Full);
    configure(udc, 1);
    net.set_interface(1);
    assert!(net.interface.is_running());
    assert_eq!(udc.queued(NCM_OUT), 2);
    let speed = net.notified().unwrap();
    assert_eq!(speed[8..12], 9_728_000u32.to_le_bytes());
    // Everything goes with the gadget.
    let name = net.gadget.ncm().ether().name().to_string();
    drop(net.gadget);
    assert!(home().interface(&name).is_none());
}

#[test]
fn frames_gather_while_the_host_is_busy() {
    let net = Net::new("udc.gather", 4);
    let udc = &net.udc;
    let format = FORMATS[0];
    net.interface.set_up(true).unwrap();
    net.plug_in();
    net.introduce_host(format);
    while net.read(format).is_some() {}
    let socket = Socket::new(home(), Family::V4, Kind::Datagram);
    // The first two go at once, the rest waits for the first to be done.
    for n in 0..6 {
        net.send(&socket, &[n; 100]);
    }
    assert_eq!(udc.queued(NCM_IN), 2);
    let mut frames = net.read(format).unwrap();
    assert_eq!((frames.len(), udc.queued(NCM_IN)), (1, 2));
    frames.extend(net.read(format).unwrap());
    let rest = net.read(format).unwrap();
    assert_eq!(rest.len(), 4);
    frames.extend(rest);
    assert_eq!(udc.queued(NCM_IN), 0);
    for (n, frame) in frames.iter().enumerate() {
        let parsed = Frame::decode(frame).unwrap();
        assert_eq!((parsed.destination, parsed.source), (HOST, DEV));
        assert_eq!(payload(frame, 100), [n as u8; 100]);
    }
    // Full size ones: two alone, then ten to a block, and when all ten
    // requests are taken the queue stops.
    let mut sent = 0u16;
    for _ in 0..200 {
        let mut data = [0; 1472];
        data[..2].copy_from_slice(&sent.to_le_bytes());
        net.send(&socket, &data);
        sent += 1;
    }
    assert_eq!(udc.queued(NCM_IN), 10);
    let mut numbers = Vec::new();
    while let Some(frames) = net.read(format) {
        for frame in frames {
            let data = payload(&frame, 1472);
            numbers.push(u16::from_le_bytes([data[0], data[1]]));
        }
    }
    assert_eq!(numbers, (0..2 + 8 * 10).collect::<Vec<u16>>());
    // It goes on after that.
    net.send(&socket, b"more");
    assert_eq!(payload(&net.read(format).unwrap()[0], 4), b"more");
}

/// The host knows the end of a block by a short packet, an empty one if
/// need be, or by the size it set.
#[test]
fn an_empty_packet_ends_a_block_of_whole_packets() {
    let net = Net::new("udc.empty", 8);
    let format = FORMATS[0];
    net.interface.set_up(true).unwrap();
    net.udc.reset(Speed::High);
    configure(&net.udc, 1);
    let set_size = request((OUT, 0x86), 0, 0, 4);
    let size = 2048u32.to_le_bytes();
    assert_eq!(net.udc.control(set_size, &size), Ok(Vec::new()));
    net.set_interface(1);
    net.introduce_host(format);
    while net.read(format).is_some() {}
    let socket = Socket::new(home(), Family::V4, Kind::Datagram);
    // Frames have 42 bytes of headers, blocks of one frame 28. These
    // blocks are on their way while the next two frames gather, to 2048.
    for payload in [442, 443, 500 - 42, 1514 - 42] {
        net.send(&socket, &vec![0; payload]);
    }
    let mut blocks = Vec::new();
    while let Some((block, empty_packet)) = net.udc.read(NCM_IN) {
        blocks.push((block.len(), empty_packet));
    }
    assert_eq!(blocks, [(512, true), (516, false), (2048, false)]);
}

#[test]
fn frames_of_the_host_reach_the_stack() {
    let net = Net::new("udc.receive", 5);
    let format = FORMATS[0];
    net.interface.set_up(true).unwrap();
    net.plug_in();
    net.introduce_host(format);
    while net.read(format).is_some() {}
    // Three pings in one block, each answered.
    let ask = Arp {
        operation: 1,
        sender_mac: HOST,
        sender_ip: [10, 0, 5, 2],
        target_mac: [0; 6],
        target_ip: [10, 0, 5, 1],
    };
    let frame = ether::encode(DEV, HOST, ether::ETHERTYPE_ARP, &ask.encode());
    assert!(net.write(format, &vec![frame.clone(); 3]));
    let mut answers = Vec::new();
    while let Some(frames) = net.read(format) {
        answers.extend(frames);
    }
    assert_eq!(answers.len(), 3);
    let answer = Frame::decode(&answers[0]).unwrap();
    assert_eq!((answer.destination, answer.source), (HOST, DEV));
    // A block with something wrong is dropped whole, and the next is fine.
    let mut bad = pack(format, &vec![frame.clone(); 2]);
    bad[0] = 0;
    assert!(net.udc.write_transfer(NCM_OUT, &bad));
    assert!(net.read(format).is_none());
    assert!(net.write(format, &[frame]));
    assert_eq!(net.read(format).unwrap().len(), 1);
    assert_eq!(net.udc.queued(NCM_OUT), 10);
}

#[test]
fn the_host_sets_a_filter_and_sleeps() {
    let net = Net::new("udc.filter", 6);
    let udc = &net.udc;
    let format = FORMATS[0];
    net.interface.set_up(true).unwrap();
    net.plug_in();
    while net.read(format).is_some() {}
    let filter = |value: u16| {
        udc.control(request((OUT, 0x43), value, 0, 0), &[]).unwrap();
    };
    let socket = Socket::new(home(), Family::V4, Kind::Datagram);
    // Directed only: the question for the host's address, a broadcast,
    // stays here.
    filter(4);
    net.send(&socket, b"?");
    assert!(net.read(format).is_none());
    filter(4 | 8);
    net.introduce_host(format);
    while net.read(format).is_some() {}

    udc.suspend();
    for n in 0..3 {
        net.send(&socket, &[n; 50]);
    }
    assert_eq!(udc.queued(NCM_IN), 0);
    assert_eq!(udc.wakeups(), 1);
    udc.resume();
    let frames = net.read(format).unwrap();
    assert_eq!(frames.len(), 3);
    assert_eq!(payload(&frames[2], 50), [2; 50]);
    // It does not sleep with frames on their way.
    net.send(&socket, b"x");
    udc.suspend();
    assert_eq!(udc.wakeups(), 2);
    net.send(&socket, b"y");
    assert_eq!(udc.queued(NCM_IN), 2);
}

#[test]
fn nonsense_network_options_are_refused() {
    for max_segment_size in [0, 14, 8001] {
        let options = f_ncm::Options {
            max_segment_size,
            ..f_ncm::Options::default()
        };
        assert!(f_ncm::Ncm::new(&options).err() == Some(EINVAL));
    }
}
