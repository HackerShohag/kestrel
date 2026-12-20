// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the network drivers: `virtio_net` against a simulated
//! virtio network card (`kernel::virtio::fake`), used through
//! `kestrel-net`'s stack.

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
    START.call_once(|| crate::virtio_net::THIS_MODULE.init());
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

const F_MAC: u64 = 1 << 5;
const F_STATUS: u64 = 1 << 16;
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
                let frame = wire.incoming.pop_front()?;
                let mut buffer = vec![0u8; HDR_LEN];
                buffer.extend_from_slice(&frame);
                assert!(buffer.len() <= room, "a frame fits a receive buffer");
                Some(buffer)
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
                    changed: nothing,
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
    interface.set_up(true);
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
    assert!(socket.send_to(b"x", Some(gateway), false).is_err());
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
    interface.set_up(true);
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
