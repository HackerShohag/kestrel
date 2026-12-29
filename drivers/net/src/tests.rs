// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the network drivers: `virtio_net` against a simulated
//! virtio network card (`kernel::virtio::fake`), used through
//! `kestrel-net`'s stack; `e1000e` in a file of its own.

mod e1000e;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use kernel::virtio::{self, fake};
use kestrel_net::ether::{self, ARP_REPLY, ARP_REQUEST, Arp, Frame};
use kestrel_net::{Endpoint, Family, Hooks, IfAddress, Interface, Kind, Socket, Stack, mapped};

/// The simulated devices and the device registry are shared: one test at
/// a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn start() -> std::sync::MutexGuard<'static, ()> {
    static START: Once = Once::new();
    START.call_once(|| {
        crate::virtio_net::THIS_MODULE.init();
        crate::e1000e::THIS_MODULE.init();
    });
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

const F_CTRL_GUEST_OFFLOADS: u64 = 1 << 2;
const F_MAC: u64 = 1 << 5;
const F_MRG_RXBUF: u64 = 1 << 15;
const F_STATUS: u64 = 1 << 16;
const F_CTRL_VQ: u64 = 1 << 17;
const F_CTRL_RX: u64 = 1 << 18;
const F_CTRL_VLAN: u64 = 1 << 19;
const F_GUEST_ANNOUNCE: u64 = 1 << 21;
const F_CTRL_MAC_ADDR: u64 = 1 << 23;
/// What QEMU's card offers that the driver takes.
const F_QEMU: u64 = F_CTRL_GUEST_OFFLOADS
    | F_MAC
    | F_MRG_RXBUF
    | F_STATUS
    | F_CTRL_VQ
    | F_CTRL_RX
    | F_CTRL_VLAN
    | F_GUEST_ANNOUNCE
    | F_CTRL_MAC_ADDR;
const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
const GATEWAY_MAC: [u8; 6] = [0x52, 0x55, 10, 0, 2, 2];
const ADDRESS: [u8; 4] = [10, 0, 2, 15];
const GATEWAY: [u8; 4] = [10, 0, 2, 2];
const HDR_LEN: usize = 12;

/// What the simulated card has to give and what it was given.
#[derive(Default)]
struct Wire {
    /// Frames waiting to arrive, each in the next receive buffer.
    incoming: VecDeque<Vec<u8>>,
    /// What the driver sent, header and frame.
    sent: Vec<Vec<u8>>,
    /// Whether the card takes what is sent (else it leaves it queued).
    taking: bool,
    /// The control queue's commands: class, command and what came with
    /// them.
    commands: Vec<(u8, u8, Vec<u8>)>,
    /// The class and command it refuses.
    refuse: Option<(u8, u8)>,
    /// Frames go in pieces of this many bytes, a buffer each (mergeable
    /// buffers), the header saying how many.
    split: Option<usize>,
    /// The pieces of a frame still to go, and a count to claim instead
    /// of theirs.
    pieces: VecDeque<Vec<u8>>,
    claim: Option<u16>,
    /// The size of each receive buffer the device filled.
    rooms: Vec<usize>,
}

struct Card {
    fake: Arc<fake::Fake>,
    wire: Arc<Mutex<Wire>>,
}

/// A test that fails still takes its card away, so that the next test
/// finds `eth0` free.
impl Drop for Card {
    fn drop(&mut self) {
        self.fake.remove();
    }
}

impl Card {
    /// A frame arrives.
    fn arrive(&self, frame: Vec<u8>) {
        self.wire.lock().unwrap().incoming.push_back(frame);
        self.fake.serve(0);
    }

    /// The frames sent since last asked, without their headers, checking
    /// that each header is zero (no offloads).
    fn sent(&self) -> Vec<Vec<u8>> {
        let sent = core::mem::take(&mut self.wire.lock().unwrap().sent);
        sent.into_iter()
            .map(|bytes| {
                assert_eq!(bytes[..HDR_LEN], [0; HDR_LEN]);
                bytes[HDR_LEN..].to_vec()
            })
            .collect()
    }
}

fn card(features: u64, queue_size: u16) -> Card {
    card_on(features, queue_size, 0)
}

/// The transport features the tests run over in turn: the split ring,
/// with indirect descriptors, the packed ring and both.
const RINGS: [u64; 4] = [
    0,
    1 << virtio::feature::RING_F_INDIRECT_DESC,
    1 << virtio::feature::RING_PACKED,
    1 << virtio::feature::RING_PACKED | 1 << virtio::feature::RING_F_INDIRECT_DESC,
];

/// A card offering the transport features `ring` too.
fn card_on(features: u64, queue_size: u16, ring: u64) -> Card {
    let wire = Arc::new(Mutex::new(Wire {
        taking: true,
        ..Wire::default()
    }));
    let mut config = vec![0u8; 16];
    config[0..6].copy_from_slice(&MAC);
    config[6..8].copy_from_slice(&1u16.to_le_bytes());
    let served = wire.clone();
    let fake = fake::add(fake::Description {
        device_type: virtio::id::NET,
        features,
        config,
        queue_size,
        ring_features: ring,
        serve: Box::new(move |queue, read, room| {
            let mut wire = served.lock().unwrap();
            if queue == 0 {
                if let Some(piece) = wire.pieces.pop_front() {
                    wire.rooms.push(room);
                    return Some(piece);
                }
                let frame = wire.incoming.pop_front()?;
                let mut buffer = vec![0u8; HDR_LEN];
                let pieces: Vec<Vec<u8>> = match wire.split {
                    Some(size) => frame.chunks(size).map(<[u8]>::to_vec).collect(),
                    None => vec![frame],
                };
                let count = wire.claim.take().unwrap_or(pieces.len() as u16);
                buffer[10..12].copy_from_slice(&count.to_le_bytes());
                let mut pieces = pieces.into_iter();
                buffer.extend_from_slice(&pieces.next().unwrap_or_default());
                wire.pieces.extend(pieces);
                assert!(buffer.len() <= room, "a frame fits a receive buffer");
                wire.rooms.push(room);
                Some(buffer)
            } else if queue == 2 {
                let (class, cmd) = (read[0], read[1]);
                wire.commands.push((class, cmd, read[2..].to_vec()));
                assert_eq!(room, 1, "the status is one byte");
                Some(vec![u8::from(wire.refuse == Some((class, cmd)))])
            } else if wire.taking {
                wire.sent.push(read.to_vec());
                Some(Vec::new())
            } else {
                None
            }
        }),
    });
    Card { fake, wire }
}

/// The stack devices join, made once (the registry keeps its home).
fn home() -> Arc<Stack> {
    static HOME: Mutex<Option<Arc<Stack>>> = Mutex::new(None);
    fn nothing() {}
    fn now() -> Duration {
        Duration::ZERO
    }
    HOME.lock()
        .unwrap()
        .get_or_insert_with(|| {
            let stack = Stack::new(
                1,
                Hooks {
                    now,
                    changed: |_| {},
                    timer_armed: nothing,
                },
            );
            kestrel_net::device::set_home(stack.clone());
            stack
        })
        .clone()
}

fn configure(stack: &Stack, interface: &Interface) {
    stack.set_address(
        interface,
        Some(IfAddress {
            address: ADDRESS,
            prefix: 24,
        }),
    );
    interface.set_up(true).unwrap();
}

fn arp_of(frame: &[u8]) -> Option<Arp> {
    let frame = Frame::decode(frame)?;
    (frame.ethertype == ether::ETHERTYPE_ARP).then(|| Arp::decode(frame.payload))?
}

fn gateway_reply() -> Vec<u8> {
    let reply = Arp {
        operation: ARP_REPLY,
        sender_mac: GATEWAY_MAC,
        sender_ip: GATEWAY,
        target_mac: MAC,
        target_ip: ADDRESS,
    };
    ether::encode(MAC, GATEWAY_MAC, ether::ETHERTYPE_ARP, &reply.encode())
}

/// A UDP datagram from the gateway's port 53 to ours.
fn datagram_for_us(port: u16, payload: &[u8]) -> Vec<u8> {
    let datagram = kestrel_net::wire::Datagram {
        source_port: 53,
        destination_port: port,
        payload: payload.to_vec(),
    };
    let packet = kestrel_net::wire::Packet {
        source: mapped(GATEWAY),
        destination: mapped(ADDRESS),
        protocol: kestrel_net::wire::PROTOCOL_UDP,
        ecn: kestrel_net::wire::NOT_ECT,
        payload: datagram.encode(mapped(GATEWAY), mapped(ADDRESS)),
    }
    .encode(1);
    ether::encode(MAC, GATEWAY_MAC, ether::ETHERTYPE_IPV4, &packet)
}

#[test]
fn frames_go_out_and_come_in_through_a_virtio_card() {
    let _serial = start();
    for ring in RINGS {
        frames_go_out_and_come_in(ring);
    }
}

fn frames_go_out_and_come_in(ring: u64) {
    let stack = home();
    let card = card_on(F_MAC | F_STATUS, 16, ring);
    assert_eq!(card.fake.accepted() & ring, ring);
    let interface = stack.interface("eth0").expect("the card's interface");
    assert_eq!(interface.mac(), MAC);
    // The link is up: the status says so.
    configure(&stack, &interface);
    assert!(interface.is_running());

    let socket = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    socket
        .bind(Endpoint {
            address: mapped([0; 4]),
            port: 4000,
        })
        .unwrap();
    let gateway = Endpoint {
        address: mapped(GATEWAY),
        port: 53,
    };
    socket.send_to(b"query", Some(gateway), false).unwrap();
    let sent = card.sent();
    assert_eq!(sent.len(), 1);
    let request = arp_of(&sent[0]).expect("an ARP request");
    assert_eq!(
        (request.operation, request.target_ip),
        (ARP_REQUEST, GATEWAY)
    );

    // The answer arrives; the datagram that waited for it goes out.
    card.arrive(gateway_reply());
    let sent = card.sent();
    assert_eq!(sent.len(), 1);
    let frame = Frame::decode(&sent[0]).unwrap();
    assert_eq!(
        (frame.destination, frame.ethertype),
        (GATEWAY_MAC, ether::ETHERTYPE_IPV4)
    );

    // Many more frames than the receive queue has buffers: buffers come
    // back and are posted again.
    for n in 0..100u8 {
        card.arrive(datagram_for_us(4000, &[n; 3]));
    }
    let mut buffer = [0u8; 16];
    for n in 0..100u8 {
        let (len, from) = socket.recv_from(&mut buffer, false).unwrap();
        assert_eq!(
            (&buffer[..len], from.address),
            (&[n; 3][..], mapped(GATEWAY))
        );
    }
    assert_eq!(
        socket.recv_from(&mut buffer, false).err(),
        Some(kestrel_vfs::Errno::EAGAIN)
    );
    // Buffers the card is done with are used again, not freed and made
    // anew for every frame (each would cost an IOMMU flush).
    let made = kernel::dma::fake::allocations();
    for n in 0..100u8 {
        socket.send_to(&[n; 40], Some(gateway), false).unwrap();
        card.arrive(datagram_for_us(4000, &[n; 1000]));
        assert_eq!(socket.recv_from(&mut buffer, false).unwrap().0, 16);
    }
    assert_eq!(card.sent().len(), 100);
    let more = kernel::dma::fake::allocations() - made;
    assert!(more <= 16, "{more} buffers made for 200 frames");
    // A frame shorter than an Ethernet header is dropped by the driver.
    let before = interface
        .stats
        .rx_packets
        .load(core::sync::atomic::Ordering::Relaxed);
    card.arrive(vec![0; 8]);
    assert_eq!(
        interface
            .stats
            .rx_packets
            .load(core::sync::atomic::Ordering::Relaxed),
        before
    );

    // Removed, the interface goes.
    card.fake.remove();
    assert!(stack.interface("eth0").is_none());
    assert!(kestrel_net::device::names().is_empty());
}

#[test]
fn the_link_status_follows_the_card() {
    let _serial = start();
    let stack = home();
    let card = card(F_MAC | F_STATUS, 16);
    let interface = stack.interface("eth0").unwrap();
    configure(&stack, &interface);
    assert!(interface.is_running());
    card.fake.write_config(6, &0u16.to_le_bytes());
    assert!(!interface.is_running());
    let socket = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    let gateway = Endpoint {
        address: mapped(GATEWAY),
        port: 53,
    };
    // The route stays, as on Linux, but nothing reaches the card.
    // (To somebody else: the gateway is not asked for its address again
    // within a second.)
    let other = Endpoint {
        address: mapped([10, 0, 2, 9]),
        port: 53,
    };
    socket.send_to(b"x", Some(other), false).unwrap();
    assert!(card.sent().is_empty());
    card.fake.write_config(6, &1u16.to_le_bytes());
    assert!(interface.is_running());
    socket.send_to(b"x", Some(gateway), false).unwrap();
    assert_eq!(card.sent().len(), 1);
    card.fake.remove();

    // Without the status feature, the link is taken to be up; without the
    // MAC feature, the address is made up, locally administered.
    let card = card_without(F_STATUS | F_MAC);
    let interface = stack.interface("eth0").unwrap();
    assert_ne!(interface.mac(), MAC);
    assert_eq!(interface.mac()[0] & 3, 2);
    interface.set_up(true).unwrap();
    assert!(interface.is_running());
    card.fake.remove();
}

fn card_without(features: u64) -> Card {
    card((F_MAC | F_STATUS) & !features, 16)
}

#[test]
fn a_full_send_queue_stops_until_the_card_catches_up() {
    let _serial = start();
    for ring in RINGS {
        a_full_send_queue_stops(ring);
    }
}

fn a_full_send_queue_stops(ring: u64) {
    let stack = home();
    let card = card_on(F_MAC | F_STATUS, 4, ring);
    let interface = stack.interface("eth0").unwrap();
    configure(&stack, &interface);
    // Learn the gateway first.
    let socket = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    let gateway = Endpoint {
        address: mapped(GATEWAY),
        port: 53,
    };
    socket.send_to(b"x", Some(gateway), false).unwrap();
    card.arrive(gateway_reply());
    card.sent();

    // The card stops taking frames: three fit, the queue stops, and the
    // rest are dropped.
    card.wire.lock().unwrap().taking = false;
    for _ in 0..6 {
        socket.send_to(b"y", Some(gateway), false).unwrap();
    }
    assert!(card.sent().is_empty());
    let dropped = interface
        .stats
        .tx_packets
        .load(core::sync::atomic::Ordering::Relaxed);
    // It catches up: its interrupt wakes the queue, and sending works.
    card.wire.lock().unwrap().taking = true;
    card.fake.serve(1);
    assert_eq!(card.sent().len(), 3);
    socket.send_to(b"z", Some(gateway), false).unwrap();
    assert_eq!(card.sent().len(), 1);
    assert!(dropped >= 6);
    card.fake.remove();
}

/// The commands the card was given since last asked.
fn commands(card: &Card) -> Vec<(u8, u8, Vec<u8>)> {
    core::mem::take(&mut card.wire.lock().unwrap().commands)
}

/// The receive mode commands: promiscuous, all-multicast, and the MAC
/// table (no unicast addresses, then the multicast ones).
fn rx_mode(promisc: u8, allmulti: u8, multicast: &[[u8; 6]]) -> Vec<(u8, u8, Vec<u8>)> {
    let mut table = 0u32.to_le_bytes().to_vec();
    table.extend((multicast.len() as u32).to_le_bytes());
    for mac in multicast {
        table.extend(mac);
    }
    vec![(0, 0, vec![promisc]), (0, 1, vec![allmulti]), (1, 0, table)]
}

const ALL_HOSTS: [u8; 6] = [0x01, 0x00, 0x5e, 0x00, 0x00, 0x01];

#[test]
fn the_control_queue_carries_the_receive_mode_the_address_and_announcements() {
    let _serial = start();
    for ring in RINGS {
        the_control_queue_works(ring);
    }
}

fn the_control_queue_works(ring: u64) {
    let stack = home();
    let card = card_on(F_QEMU, 16, ring);
    assert_eq!(card.fake.accepted() & F_QEMU, F_QEMU);
    assert_eq!(card.fake.queues(), 3);
    // Nothing goes before the interface is up.
    assert!(commands(&card).is_empty());
    let interface = stack.interface("eth0").unwrap();
    configure(&stack, &interface);
    assert!(interface.is_running());
    // Up: the mode, then again with all hosts' group.
    let mut expected = rx_mode(0, 0, &[]);
    expected.extend(rx_mode(0, 0, &[ALL_HOSTS]));
    assert_eq!(commands(&card), expected);
    interface.set_receive_flags(true, true);
    assert_eq!(commands(&card), rx_mode(1, 1, &[ALL_HOSTS]));

    // A new address goes to the card while the interface is up.
    const NEW: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x57];
    assert_eq!(interface.set_mac(NEW), Ok(()));
    assert_eq!(commands(&card), [(1, 1, NEW.to_vec())]);
    assert_eq!(interface.mac(), NEW);
    // One the card refuses is not taken.
    card.wire.lock().unwrap().refuse = Some((1, 1));
    assert_eq!(interface.set_mac(MAC), Err(kestrel_vfs::Errno::EINVAL));
    assert_eq!(interface.mac(), NEW);
    commands(&card);

    // The card asks for an announcement: a gratuitous ARP request goes
    // out, then the acknowledgement; the link stays up.
    card.sent();
    card.fake.write_config(6, &3u16.to_le_bytes());
    let sent = card.sent();
    assert_eq!(sent.len(), 1);
    let announce = arp_of(&sent[0]).expect("an ARP request");
    assert_eq!(
        (announce.operation, announce.sender_ip, announce.target_ip),
        (ARP_REQUEST, ADDRESS, ADDRESS)
    );
    assert_eq!(announce.sender_mac, NEW);
    assert_eq!(commands(&card), [(3, 0, Vec::new())]);
    assert!(interface.is_running());
    card.fake.remove();
}

#[test]
fn features_that_need_the_control_queue_fail_without_it() {
    let _serial = start();
    let stack = home();
    for feature in [F_CTRL_RX, F_CTRL_VLAN, F_GUEST_ANNOUNCE, F_CTRL_MAC_ADDR] {
        let card = card(F_MAC | F_STATUS | feature, 16);
        assert!(stack.interface("eth0").is_none());
        card.fake.remove();
    }
    // Without the MAC feature, the made-up address is given to the card.
    let card = card(F_QEMU & !F_MAC, 16);
    let interface = stack.interface("eth0").unwrap();
    let made_up = interface.mac();
    assert_eq!(made_up[0] & 3, 2);
    assert_eq!(commands(&card), [(1, 1, made_up.to_vec())]);
    card.fake.remove();
}

#[test]
fn frames_come_in_mergeable_buffers() {
    let _serial = start();
    for ring in RINGS {
        frames_come_in_mergeable(ring);
    }
}

fn frames_come_in_mergeable(ring: u64) {
    let stack = home();
    // QEMU's queue size: a queue of 16 would need a page per buffer to
    // hold the largest frame.
    let card = card_on(F_QEMU, 256, ring);
    let interface = stack.interface("eth0").unwrap();
    configure(&stack, &interface);
    let socket = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    socket
        .bind(Endpoint {
            address: mapped([0; 4]),
            port: 4001,
        })
        .unwrap();
    // A buffer is a header and a full frame, in whole cache lines.
    card.arrive(datagram_for_us(4001, &[1; 10]));
    let mut buffer = [0u8; 2000];
    let (len, _) = socket.recv_from(&mut buffer, false).unwrap();
    assert_eq!(&buffer[..len], &[1; 10]);
    assert_eq!(card.wire.lock().unwrap().rooms, [1536]);
    // A frame in four buffers comes whole.
    card.wire.lock().unwrap().split = Some(300);
    let payload: Vec<u8> = (0..1000u32).map(|n| n as u8).collect();
    card.arrive(datagram_for_us(4001, &payload));
    let (len, _) = socket.recv_from(&mut buffer, false).unwrap();
    assert_eq!(&buffer[..len], &payload[..]);
    // One that claims more buffers than came is dropped, and the next
    // frame comes as it should.
    {
        let mut wire = card.wire.lock().unwrap();
        wire.split = None;
        wire.claim = Some(3);
    }
    card.arrive(datagram_for_us(4001, &[2; 10]));
    assert_eq!(
        socket.recv_from(&mut buffer, false).err(),
        Some(kestrel_vfs::Errno::EAGAIN)
    );
    card.arrive(datagram_for_us(4001, &[3; 10]));
    let (len, _) = socket.recv_from(&mut buffer, false).unwrap();
    assert_eq!(&buffer[..len], &[3; 10]);
    // Many more frames than buffers: they are posted again.
    for n in 0..50u8 {
        card.arrive(datagram_for_us(4001, &[n; 5]));
    }
    for n in 0..50u8 {
        let (len, _) = socket.recv_from(&mut buffer, false).unwrap();
        assert_eq!(&buffer[..len], &[n; 5]);
    }
    card.fake.remove();
}
