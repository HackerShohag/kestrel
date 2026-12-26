// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of two stacks on one simulated Ethernet segment: ARP,
//! routes, TCP, UDP and ping between them.

use super::*;
use crate::ether::{
    ARP_REPLY, ARP_REQUEST, Arp, BROADCAST, ETHERTYPE_ARP, ETHERTYPE_IPV4, Frame, Mac,
};
use crate::iface::{ALL_HOSTS, LOOPBACK_INDEX};
use core::cell::Cell;

std::thread_local! {
    static CLOCK: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

fn now() -> Duration {
    CLOCK.with(Cell::get)
}

fn advance(by: Duration) {
    CLOCK.with(|clock| clock.set(clock.get() + by));
}

fn stack() -> Arc<Stack> {
    fn nothing() {}
    Stack::new(
        2,
        Hooks {
            now,
            changed: nothing,
            timer_armed: nothing,
        },
    )
}

const MAC_A: Mac = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
const MAC_B: Mac = [0x52, 0x55, 10, 0, 2, 2];
const A: [u8; 4] = [10, 0, 2, 15];
const B: [u8; 4] = [10, 0, 2, 2];

/// One end of the segment: what it sends is kept for the test to deliver.
struct Port {
    mac: SpinLock<Mac>,
    sent: SpinLock<Vec<Vec<u8>>>,
    carrier: AtomicBool,
    /// The receive modes it was given, in order.
    modes: SpinLock<Vec<RxMode>>,
    /// Whether it was started, how often that changed, and whether it
    /// refuses to.
    started: AtomicBool,
    changes: AtomicUsize,
    broken: AtomicBool,
}

impl Link for Port {
    fn transmit(&self, frame: Vec<u8>) {
        self.sent.lock().push(frame);
    }
    fn mac(&self) -> Mac {
        *self.mac.lock()
    }
    fn carrier(&self) -> bool {
        self.carrier.load(Ordering::Relaxed)
    }
    fn up_changed(&self, up: &dyn Fn() -> bool) -> Result<()> {
        if up() && self.broken.load(Ordering::Relaxed) {
            return Err(Errno::EIO);
        }
        self.started.store(up(), Ordering::Relaxed);
        self.changes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn set_rx_mode(&self, mode: &RxMode) {
        self.modes.lock().push(mode.clone());
    }
    fn set_mac(&self, mac: Mac, _up: bool) -> Result<()> {
        *self.mac.lock() = mac;
        Ok(())
    }
}

struct Host {
    stack: Arc<Stack>,
    port: Arc<Port>,
    interface: Arc<Interface>,
}

fn host(mac: Mac, address: [u8; 4]) -> Host {
    let stack = stack();
    let port = Arc::new(Port {
        mac: SpinLock::new(mac),
        sent: SpinLock::new(Vec::new()),
        carrier: AtomicBool::new(true),
        modes: SpinLock::new(Vec::new()),
        started: AtomicBool::new(false),
        changes: AtomicUsize::new(0),
        broken: AtomicBool::new(false),
    });
    let interface = stack.attach("eth0", port.clone());
    assert!(!interface.is_up());
    interface.set_up(true).unwrap();
    stack.set_address(
        &interface,
        Some(IfAddress {
            address,
            prefix: 24,
        }),
    );
    Host {
        stack,
        port,
        interface,
    }
}

fn pair() -> (Host, Host) {
    (host(MAC_A, A), host(MAC_B, B))
}

/// Deliver frames both ways until the segment is quiet; returns them all,
/// in the order they went.
fn pump(a: &Host, b: &Host) -> Vec<Vec<u8>> {
    let mut all = Vec::new();
    for _ in 0..10_000 {
        let from_a = core::mem::take(&mut *a.port.sent.lock());
        let from_b = core::mem::take(&mut *b.port.sent.lock());
        if from_a.is_empty() && from_b.is_empty() {
            return all;
        }
        for frame in from_a {
            b.stack.receive_frame(&b.interface, &frame);
            all.push(frame);
        }
        for frame in from_b {
            a.stack.receive_frame(&a.interface, &frame);
            all.push(frame);
        }
    }
    panic!("the segment never went quiet");
}

fn at(address: [u8; 4], port: u16) -> Endpoint {
    Endpoint {
        address: mapped(address),
        port,
    }
}

fn arp_of(frame: &[u8]) -> Option<Arp> {
    let frame = Frame::decode(frame)?;
    (frame.ethertype == ETHERTYPE_ARP).then(|| Arp::decode(frame.payload))?
}

#[test]
fn tcp_between_two_hosts_after_arp() {
    let (a, b) = pair();
    let server = Socket::new(b.stack.clone(), Family::V4, Kind::Stream);
    server.bind(at([0; 4], 80)).unwrap();
    server.listen(4).unwrap();
    let client = Socket::new(a.stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(client.connect(at(B, 80)), Err(Errno::EINPROGRESS));
    // The SYN waits for B's address: the only frame is the request.
    let sent = a.port.sent.lock().clone();
    assert_eq!(sent.len(), 1);
    let request = arp_of(&sent[0]).unwrap();
    assert_eq!(request.operation, ARP_REQUEST);
    assert_eq!((request.sender_ip, request.target_ip), (A, B));
    assert_eq!(
        Frame::decode(&sent[0]).unwrap().destination,
        ether::BROADCAST
    );

    let frames = pump(&a, &b);
    let reply = arp_of(&frames[1]).unwrap();
    assert_eq!(reply.operation, ARP_REPLY);
    assert_eq!((reply.sender_mac, reply.sender_ip), (MAC_B, B));
    assert_eq!(client.connect_status(), Some(Ok(())));
    assert_eq!(client.local().address, mapped(A));
    let (accepted, from) = server.accept().unwrap();
    assert_eq!(from, client.local());
    assert_eq!(a.interface.neighbours(), alloc::vec![(B, MAC_B)]);
    // B learnt A from the request, and asked nothing.
    assert_eq!(b.interface.neighbours(), alloc::vec![(A, MAC_A)]);
    assert_eq!(
        frames
            .iter()
            .filter(|frame| arp_of(frame).is_some())
            .count(),
        2
    );

    // Data both ways, in segments that fit the link.
    let data: Vec<u8> = (0..100_000).map(|index| (index % 251) as u8).collect();
    let mut sent = 0;
    let mut received = Vec::new();
    let mut buffer = alloc::vec![0u8; 8192];
    for round in 0.. {
        if received.len() == data.len() {
            break;
        }
        assert!(
            round < 1000,
            "the transfer stalled at {} bytes",
            received.len()
        );
        if sent < data.len() {
            sent += client.send(&data[sent..]).unwrap_or(0);
        }
        for frame in pump(&a, &b) {
            assert!(frame.len() <= ether::HEADER + ether::MTU);
        }
        while let Ok(n) = accepted.recv(&mut buffer, false) {
            received.extend_from_slice(&buffer[..n]);
        }
    }
    assert_eq!(received, data);
    accepted.send(b"done").unwrap();
    pump(&a, &b);
    assert_eq!(client.recv(&mut buffer, false), Ok(4));
    assert!(a.interface.stats.tx_packets.load(Ordering::Relaxed) > 60);
}

#[test]
fn udp_and_ping_between_two_hosts() {
    let (a, b) = pair();
    let receiver = Socket::new(b.stack.clone(), Family::V4, Kind::Datagram);
    receiver.bind(at(B, 5000)).unwrap();
    let sender = Socket::new(a.stack.clone(), Family::V4, Kind::Datagram);
    sender.send_to(b"hello", Some(at(B, 5000)), false).unwrap();
    pump(&a, &b);
    let mut buffer = [0u8; 64];
    let (n, from) = receiver.recv_from(&mut buffer, false).unwrap();
    assert_eq!((&buffer[..n], from.address), (&b"hello"[..], mapped(A)));
    // The answer needs no ARP: B learnt A from its request.
    receiver.send_to(b"back", Some(from), false).unwrap();
    assert_eq!(arp_of(&b.port.sent.lock()[0]), None);
    pump(&a, &b);
    assert_eq!(sender.recv_from(&mut buffer, false).unwrap().0, 4);

    // The other host answers an echo request itself.
    let ping = Socket::new(a.stack.clone(), Family::V4, Kind::Ping);
    let request = [8, 0, 0, 0, 0, 0, 0, 1, b'p', b'i', b'n', b'g'];
    ping.send_to(&request, Some(at(B, 0)), false).unwrap();
    pump(&a, &b);
    let (n, from) = ping.recv_from(&mut buffer, false).unwrap();
    assert_eq!(
        (buffer[0], &buffer[8..n], from.address),
        (0, &b"ping"[..], mapped(B))
    );
}

#[test]
fn a_large_datagram_goes_in_fragments() {
    let (a, b) = pair();
    let sender = Socket::new(a.stack.clone(), Family::V4, Kind::Datagram);
    sender.send_to(&[1], Some(at(B, 9)), false).unwrap();
    pump(&a, &b);
    sender.send_to(&[7; 4000], Some(at(B, 9)), false).unwrap();
    let frames = core::mem::take(&mut *a.port.sent.lock());
    assert_eq!(frames.len(), 3);
    for frame in &frames {
        assert!(frame.len() <= ether::HEADER + ether::MTU);
        assert_eq!(Frame::decode(frame).unwrap().ethertype, ETHERTYPE_IPV4);
    }
    // The other host puts it together, whatever order the pieces take.
    let receiver = Socket::new(b.stack.clone(), Family::V4, Kind::Datagram);
    receiver.bind(at(B, 9)).unwrap();
    let data: Vec<u8> = (0..4000u32).map(|i| (i % 251) as u8).collect();
    sender.send_to(&data, Some(at(B, 9)), false).unwrap();
    let mut frames = core::mem::take(&mut *a.port.sent.lock());
    frames.reverse();
    for frame in &frames {
        b.stack.receive_frame(&b.interface, frame);
    }
    let mut buffer = [0u8; 8192];
    let (n, from) = receiver.recv_from(&mut buffer, false).unwrap();
    assert_eq!((&buffer[..n], from.address), (&data[..], mapped(A)));
    assert_eq!(receiver.recv_from(&mut buffer, false), Err(Errno::EAGAIN));
}

#[test]
fn pieces_that_never_complete_time_out_with_an_icmp_error() {
    let (a, b) = pair();
    let sender = Socket::new(a.stack.clone(), Family::V4, Kind::Datagram);
    sender.send_to(&[1], Some(at(B, 9)), false).unwrap();
    pump(&a, &b);
    let receiver = Socket::new(b.stack.clone(), Family::V4, Kind::Datagram);
    receiver.bind(at(B, 9)).unwrap();
    sender.send_to(&[7; 4000], Some(at(B, 9)), false).unwrap();
    let frames = core::mem::take(&mut *a.port.sent.lock());
    // The middle piece is lost.
    b.stack.receive_frame(&b.interface, &frames[0]);
    b.stack.receive_frame(&b.interface, &frames[2]);
    let mut buffer = [0u8; 8192];
    assert_eq!(receiver.recv_from(&mut buffer, false), Err(Errno::EAGAIN));
    let due = b.stack.run_timers().unwrap();
    assert_eq!(due, now() + reassembly::TIMEOUT);
    advance(reassembly::TIMEOUT);
    b.stack.run_timers();
    let sent = core::mem::take(&mut *b.port.sent.lock());
    assert_eq!(sent.len(), 1);
    let ip = Packet::decode(Frame::decode(&sent[0]).unwrap().payload).unwrap();
    assert_eq!((ip.protocol, ip.destination), (PROTOCOL_ICMP, mapped(A)));
    // Time exceeded, in reassembly; the first piece's header and the UDP
    // header after it.
    assert_eq!(&ip.payload[..2], &[11, 1]);
    assert_eq!(wire::checksum(&[&ip.payload]), 0);
    assert_eq!(ip.payload.len(), 8 + 20 + 8);
    assert_eq!(&ip.payload[8 + 12..8 + 16], &A);
    assert_eq!(&ip.payload[8 + 20 + 2..8 + 20 + 4], &9u16.to_be_bytes());
    // The lost piece coming late makes nothing.
    b.stack.receive_frame(&b.interface, &frames[1]);
    assert_eq!(receiver.recv_from(&mut buffer, false), Err(Errno::EAGAIN));
}

#[test]
fn the_default_route_goes_through_the_gateway() {
    let (a, b) = pair();
    let far = [93, 184, 216, 34];
    let client = Socket::new(a.stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(client.connect(at(far, 80)), Err(Errno::ENETUNREACH));
    let default = Route {
        destination: [0; 4],
        prefix: 0,
        gateway: Some(B),
        interface: a.interface.index(),
        metric: 0,
    };
    a.stack.add_route(default).unwrap();
    assert_eq!(a.stack.add_route(default), Err(Errno::EEXIST));
    assert_eq!(client.connect(at(far, 80)), Err(Errno::EINPROGRESS));
    // ARP asks for the gateway, not the far host.
    assert_eq!(arp_of(&a.port.sent.lock()[0]).unwrap().target_ip, B);
    let frames = pump(&a, &b);
    let syn = frames
        .iter()
        .filter_map(|frame| Frame::decode(frame))
        .find(|frame| frame.ethertype == ETHERTYPE_IPV4)
        .unwrap();
    assert_eq!(syn.destination, MAC_B);
    assert_eq!(&syn.payload[16..20], &far);
    // B is no router: the segment is dropped there.
    assert_eq!(client.connect_status(), None);

    // The longest prefix wins: a /25 through the gateway beats the
    // subnet's /24 that came first.
    a.stack
        .add_route(Route {
            destination: [10, 0, 2, 128],
            prefix: 25,
            ..default
        })
        .unwrap();
    let probe = Socket::new(a.stack.clone(), Family::V4, Kind::Datagram);
    probe
        .send_to(b"x", Some(at([10, 0, 2, 200], 9)), false)
        .unwrap();
    let sent = core::mem::take(&mut *a.port.sent.lock());
    let frame = Frame::decode(&sent[0]).unwrap();
    assert_eq!(
        (frame.ethertype, frame.destination),
        (ETHERTYPE_IPV4, MAC_B)
    );
    a.stack.delete_route([10, 0, 2, 128], 25, None).unwrap();

    assert_eq!(
        a.stack.delete_route([0; 4], 0, Some([10, 0, 2, 3])),
        Err(Errno::ESRCH)
    );
    a.stack.delete_route([0; 4], 0, None).unwrap();
    let udp = Socket::new(a.stack.clone(), Family::V4, Kind::Datagram);
    assert_eq!(
        udp.send_to(b"x", Some(at(far, 53)), false),
        Err(Errno::ENETUNREACH)
    );
}

#[test]
fn routes_follow_the_addresses() {
    let (a, _b) = pair();
    let index = a.interface.index();
    assert_eq!(index, 2);
    let gateway_route = |gateway| Route {
        destination: [0; 4],
        prefix: 0,
        gateway: Some(gateway),
        interface: index,
        metric: 0,
    };
    // A gateway must be on the interface's subnet.
    assert_eq!(
        a.stack.add_route(gateway_route([10, 0, 3, 1])),
        Err(Errno::ENETUNREACH)
    );
    a.stack.add_route(gateway_route(B)).unwrap();
    assert_eq!(a.stack.routes().len(), 2);
    // A new address on another subnet takes its route, and the old
    // gateway's route goes with the old subnet.
    a.stack.set_address(
        &a.interface,
        Some(IfAddress {
            address: [192, 168, 1, 5],
            prefix: 24,
        }),
    );
    let routes = a.stack.routes();
    assert_eq!(routes.len(), 1);
    assert_eq!(
        (routes[0].destination, routes[0].prefix),
        ([192, 168, 1, 0], 24)
    );
    assert!(a.stack.is_own(mapped([192, 168, 1, 5])));
    assert!(!a.stack.is_own(mapped(A)));
    // A socket binds only to an own address.
    let socket = Socket::new(a.stack.clone(), Family::V4, Kind::Datagram);
    assert_eq!(socket.bind(at(A, 1)), Err(Errno::EADDRNOTAVAIL));
    socket.bind(at([192, 168, 1, 5], 1)).unwrap();
    a.stack.detach(index);
    assert!(a.stack.routes().is_empty());
    assert!(a.stack.interfaces().is_empty());
}

#[test]
fn an_unanswered_neighbour_is_given_up() {
    let (a, _b) = pair();
    let sender = Socket::new(a.stack.clone(), Family::V4, Kind::Datagram);
    let silent = [10, 0, 2, 99];
    for _ in 0..5 {
        sender.send_to(b"lost", Some(at(silent, 9)), false).unwrap();
    }
    // One request; the queue keeps the newest three packets.
    let sent = core::mem::take(&mut *a.port.sent.lock());
    assert_eq!(sent.len(), 1);
    assert_eq!(a.interface.stats.tx_dropped.load(Ordering::Relaxed), 2);
    let mut requests = 1;
    for _ in 0..5 {
        advance(Duration::from_secs(1));
        a.stack.run_timers();
        requests += core::mem::take(&mut *a.port.sent.lock())
            .iter()
            .filter(|frame| arp_of(frame).is_some())
            .count();
    }
    assert_eq!(requests, iface::ARP_TRIES as usize);
    assert_eq!(a.interface.stats.tx_dropped.load(Ordering::Relaxed), 5);
    assert!(a.interface.neighbours().is_empty());
}

#[test]
fn a_host_takes_only_frames_and_requests_for_itself() {
    let (_a, b) = pair();
    // A request for another address gets no answer, and teaches B nothing.
    let other = Arp {
        operation: ARP_REQUEST,
        sender_mac: MAC_A,
        sender_ip: A,
        target_mac: [0; 6],
        target_ip: [10, 0, 2, 77],
    };
    let frame = ether::encode(ether::BROADCAST, MAC_A, ETHERTYPE_ARP, &other.encode());
    b.stack.receive_frame(&b.interface, &frame);
    assert!(b.port.sent.lock().is_empty());
    assert!(b.interface.neighbours().is_empty());
    // A frame for another station is dropped.
    let receiver = Socket::new(b.stack.clone(), Family::V4, Kind::Datagram);
    receiver.bind(at([0; 4], 7)).unwrap();
    let datagram = wire::Datagram {
        source_port: 1,
        destination_port: 7,
        payload: b"x".to_vec(),
    };
    let packet = Packet {
        source: mapped(A),
        destination: mapped(B),
        protocol: PROTOCOL_UDP,
        ecn: crate::wire::NOT_ECT,
        payload: datagram.encode(mapped(A), mapped(B)),
    }
    .encode(1);
    let elsewhere = ether::encode([2, 0, 0, 0, 0, 1], MAC_A, ETHERTYPE_IPV4, &packet);
    b.stack.receive_frame(&b.interface, &elsewhere);
    assert_eq!(
        receiver.recv_from(&mut [0; 8], false).err(),
        Some(Errno::EAGAIN)
    );
    let ours = ether::encode(MAC_B, MAC_A, ETHERTYPE_IPV4, &packet);
    b.stack.receive_frame(&b.interface, &ours);
    assert_eq!(receiver.recv_from(&mut [0; 8], false).unwrap().0, 1);
}

#[test]
fn a_down_interface_or_a_lost_carrier_carries_nothing() {
    let (a, b) = pair();
    let sender = Socket::new(a.stack.clone(), Family::V4, Kind::Datagram);
    sender.send_to(b"x", Some(at(B, 9)), false).unwrap();
    pump(&a, &b);
    b.interface.set_up(false).unwrap();
    assert!(b.interface.neighbours().is_empty());
    sender.send_to(b"y", Some(at(B, 9)), false).unwrap();
    // B is down: it drops what comes and answers nothing.
    let before = b.interface.stats.rx_dropped.load(Ordering::Relaxed);
    pump(&a, &b);
    assert_eq!(
        b.interface.stats.rx_dropped.load(Ordering::Relaxed),
        before + 1
    );
    assert!(b.port.sent.lock().is_empty());
    // A request that is due when the carrier is gone is not sent.
    sender
        .send_to(b"z", Some(at([10, 0, 2, 50], 9)), false)
        .unwrap();
    a.port.sent.lock().clear();
    a.port.carrier.store(false, Ordering::Relaxed);
    assert!(!a.interface.is_running());
    advance(Duration::from_secs(1));
    a.stack.run_timers();
    assert!(a.port.sent.lock().is_empty());
    // As on Linux the route stays, and what goes there is lost.
    let dropped = || a.interface.stats.tx_dropped.load(Ordering::Relaxed);
    let before = dropped();
    assert_eq!(sender.send_to(b"x", Some(at(B, 9)), false), Ok(1));
    assert_eq!(dropped(), before + 1);
    assert!(a.port.sent.lock().is_empty());
}

#[test]
fn ipv6_off_the_host_has_no_route_and_loopback_still_works() {
    let (a, _b) = pair();
    let socket = Socket::new(a.stack.clone(), Family::V6, Kind::Datagram);
    let far = Endpoint {
        address: [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
        port: 9,
    };
    assert_eq!(
        socket.send_to(b"x", Some(far), false),
        Err(Errno::ENETUNREACH)
    );
    // A connection to the host's own address stays on the host.
    let server = Socket::new(a.stack.clone(), Family::V4, Kind::Stream);
    server.bind(at(A, 22)).unwrap();
    server.listen(1).unwrap();
    let client = Socket::new(a.stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(client.connect(at(A, 22)), Ok(()));
    assert_eq!(client.local().address, mapped(A));
    assert!(a.port.sent.lock().is_empty());
    // Not while the interface is down: its address goes with it.
    a.interface.set_up(false).unwrap();
    let late = Socket::new(a.stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(late.connect(at(A, 22)), Err(Errno::ENETUNREACH));
}

#[test]
fn the_link_hears_what_to_receive_while_up() {
    let (a, b) = pair();
    let mode = |promisc, allmulti, multicast: &[Mac]| RxMode {
        promisc,
        allmulti,
        unicast: Vec::new(),
        multicast: multicast.to_vec(),
    };
    // Up: the mode as it was, then with all hosts' group (dev_open, then
    // ip_mc_up).
    assert_eq!(
        *a.port.modes.lock(),
        [mode(false, false, &[]), mode(false, false, &[ALL_HOSTS])]
    );
    a.port.modes.lock().clear();
    a.interface.set_receive_flags(true, false);
    a.interface.set_receive_flags(true, false);
    a.interface.set_receive_flags(false, true);
    const GROUP: Mac = [0x01, 0x00, 0x5e, 0x01, 0x02, 0x03];
    // A program's address counts once, however often it is added.
    a.interface.add_multicast(GROUP, true);
    a.interface.add_multicast(GROUP, true);
    assert_eq!(
        *a.port.modes.lock(),
        [
            mode(true, false, &[ALL_HOSTS]),
            mode(false, true, &[ALL_HOSTS]),
            mode(false, true, &[ALL_HOSTS, GROUP]),
            mode(false, true, &[ALL_HOSTS, GROUP]),
        ]
    );
    assert_eq!(a.interface.delete_multicast(GROUP, true), Ok(()));
    assert_eq!(
        a.interface.delete_multicast(GROUP, true),
        Err(Errno::ENOENT)
    );
    // The stack's own group is not a program's to leave.
    assert_eq!(
        a.interface.delete_multicast(ALL_HOSTS, true),
        Err(Errno::ENOENT)
    );
    assert_eq!(a.interface.rx_mode(), mode(false, true, &[ALL_HOSTS]));
    // Down, the group goes and the link hears nothing; up again, it
    // comes back.
    a.port.modes.lock().clear();
    a.interface.set_up(false).unwrap();
    a.interface.set_up(false).unwrap();
    a.interface.set_receive_flags(false, false);
    assert!(a.port.modes.lock().is_empty());
    assert_eq!(a.interface.rx_mode(), mode(false, false, &[]));
    a.interface.set_up(true).unwrap();
    a.interface.set_up(true).unwrap();
    assert_eq!(
        *a.port.modes.lock(),
        [mode(false, false, &[]), mode(false, false, &[ALL_HOSTS])]
    );
    drop(b);
}

#[test]
fn a_new_address_is_told_to_the_neighbours() {
    let (a, b) = pair();
    // B knows A once they have talked.
    let socket = Socket::new(b.stack.clone(), Family::V4, Kind::Datagram);
    socket.send_to(b"x", Some(at(A, 9)), false).unwrap();
    pump(&a, &b);
    assert_eq!(b.interface.neighbours(), [(A, MAC_A)]);
    assert_eq!(a.interface.neighbours(), [(B, MAC_B)]);
    // A takes a new hardware address: it forgets its neighbours, and
    // tells them where it is with a gratuitous ARP request.
    const MAC_C: Mac = [0x02, 0, 0, 0, 0, 0x0c];
    assert_eq!(a.interface.set_mac(MAC_C), Ok(()));
    assert_eq!(a.interface.mac(), MAC_C);
    assert!(a.interface.neighbours().is_empty());
    a.interface.notify_peers();
    let sent = core::mem::take(&mut *a.port.sent.lock());
    assert_eq!(sent.len(), 1);
    let frame = Frame::decode(&sent[0]).unwrap();
    assert_eq!((frame.destination, frame.source), (BROADCAST, MAC_C));
    assert_eq!(
        arp_of(&sent[0]),
        Some(Arp {
            operation: ARP_REQUEST,
            sender_mac: MAC_C,
            sender_ip: A,
            target_mac: [0; 6],
            target_ip: A,
        })
    );
    // B, which knew A, takes the new address; it does not answer.
    b.stack.receive_frame(&b.interface, &sent[0]);
    assert_eq!(b.interface.neighbours(), [(A, MAC_C)]);
    assert!(b.port.sent.lock().is_empty());
    // Without an address, there is nothing to tell.
    a.stack.set_address(&a.interface, None);
    a.interface.notify_peers();
    assert!(a.port.sent.lock().is_empty());
}

/// A link starts and stops with its interface, once each time, and an
/// interface whose link does not start stays down.
#[test]
fn a_link_starts_and_stops_with_its_interface() {
    let a = host(MAC_A, A);
    let (port, interface) = (&a.port, &a.interface);
    let state = || {
        (
            interface.is_up(),
            port.started.load(Ordering::Relaxed),
            port.changes.load(Ordering::Relaxed),
        )
    };
    assert_eq!(state(), (true, true, 1));
    interface.set_up(true).unwrap();
    assert_eq!(state(), (true, true, 1));
    interface.set_up(false).unwrap();
    assert_eq!(state(), (false, false, 2));
    port.broken.store(true, Ordering::Relaxed);
    let modes = port.modes.lock().len();
    assert_eq!(interface.set_up(true), Err(Errno::EIO));
    assert_eq!(interface.change_flags(true, false, false), Err(Errno::EIO));
    assert_eq!(state(), (false, false, 2));
    assert_eq!(port.modes.lock().len(), modes);
    port.broken.store(false, Ordering::Relaxed);
    interface.change_flags(true, false, false).unwrap();
    assert_eq!(state(), (true, true, 3));
}

/// A host with a second interface, `eth1`, that has no address.
fn two_interfaces() -> (Host, Arc<Port>, Arc<Interface>) {
    let a = host(MAC_A, A);
    let other = host(MAC_B, B);
    let second = a.stack.attach("eth1", other.port.clone());
    second.set_up(true).unwrap();
    (a, other.port, second)
}

fn udp(stack: &Arc<Stack>, device: u32, address: [u8; 4], port: u16) -> Result<Socket> {
    let socket = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    socket.set_reuse_address(true);
    socket.set_broadcast(true);
    socket.set_device(device)?;
    socket.bind(at(address, port))?;
    Ok(socket)
}

/// A datagram as a host without an address sends it to everyone.
fn broadcast(source: [u8; 4], ports: (u16, u16), payload: &[u8]) -> Vec<u8> {
    let (source, destination) = (mapped(source), mapped([255; 4]));
    let datagram = Datagram {
        source_port: ports.0,
        destination_port: ports.1,
        payload: payload.to_vec(),
    };
    let packet = Packet {
        source,
        destination,
        protocol: PROTOCOL_UDP,
        ecn: wire::NOT_ECT,
        payload: datagram.encode(source, destination),
    };
    ether::encode(BROADCAST, MAC_B, ETHERTYPE_IPV4, &packet.encode(1))
}

fn got(socket: &Socket) -> Option<Vec<u8>> {
    let mut buffer = [0; 100];
    let len = socket.recv(&mut buffer, false).ok()?;
    Some(buffer[..len].to_vec())
}

/// A DHCP server on each interface, as BusyBox's udhcpd makes them.
#[test]
fn sockets_bound_to_interfaces_share_a_port() {
    let (a, second_port, second) = two_interfaces();
    let (one, two) = (a.interface.index(), second.index());
    assert_eq!(udp(&a.stack, 9, [0; 4], 67).err(), Some(Errno::ENODEV));
    let first = udp(&a.stack, one, [0; 4], 67).unwrap();
    let other = udp(&a.stack, two, [0; 4], 67).unwrap();
    assert_eq!((first.device(), other.device()), (one, two));
    let request = broadcast([0; 4], (68, 67), b"discover");
    a.stack.receive_frame(&second, &request);
    assert_eq!((got(&first), got(&other)), (None, Some(b"discover".into())));
    a.stack.receive_frame(&a.interface, &request);
    assert_eq!((got(&first), got(&other)), (Some(b"discover".into()), None));

    // The answers go by their interfaces, from no address if it has none,
    // and to other subnets too.
    a.port.sent.lock().clear();
    second_port.sent.lock().clear();
    let sent = |port: &Port| {
        let frames = core::mem::take(&mut *port.sent.lock());
        frames
            .iter()
            .map(|frame| (frame[..6].try_into().unwrap(), frame[26..30].to_vec()))
            .collect::<Vec<(Mac, Vec<u8>)>>()
    };
    let everyone = Some(at([255; 4], 68));
    first.send_to(b"offer", everyone, false).unwrap();
    assert_eq!(sent(&a.port), [(BROADCAST, A.to_vec())]);
    other.send_to(b"offer", everyone, false).unwrap();
    assert_eq!(sent(&second_port), [(BROADCAST, vec![0; 4])]);
    assert_eq!(sent(&a.port), []);
    first
        .send_to(b"offer", Some(at([192, 168, 7, 7], 68)), false)
        .unwrap();
    // An ARP request, on the link.
    assert_eq!(a.port.sent.lock().len(), 1);
    assert_eq!(
        arp_of(&a.port.sent.lock()[0]).unwrap().target_ip,
        [192, 168, 7, 7]
    );

    // Bound to none it has no way there.
    first.set_device(0).unwrap();
    assert_eq!(first.send_to(b"", everyone, false), Err(Errno::ENETUNREACH));
    assert_eq!(first.set_device(9), Err(Errno::ENODEV));
    // An interface that is down is no way either.
    second.set_up(false).unwrap();
    assert_eq!(other.send_to(b"", everyone, false), Err(Errno::ENETUNREACH));
}

#[test]
fn broadcasts_need_permission_and_reach_all() {
    let (a, b) = pair();
    let sender = Socket::new(a.stack.clone(), Family::V4, Kind::Datagram);
    let subnet = at([10, 0, 2, 255], 99);
    assert_eq!(
        sender.send_to(b"x", Some(subnet), false),
        Err(Errno::EACCES)
    );
    assert_eq!(sender.connect(subnet), Err(Errno::EACCES));
    assert!(!sender.broadcast());
    sender.set_broadcast(true);
    sender.connect(subnet).unwrap();
    let any = udp(&b.stack, 0, [0; 4], 99).unwrap();
    let again = udp(&b.stack, 0, [0; 4], 99).unwrap();
    let bound = udp(&b.stack, 0, B, 99).unwrap();
    let only = udp(&b.stack, 0, [10, 0, 2, 255], 99).unwrap();
    sender.send(b"all").unwrap();
    pump(&a, &b);
    let all = Some(b"all".to_vec());
    assert_eq!((got(&any), got(&again)), (all.clone(), all.clone()));
    assert_eq!((got(&bound), got(&only)), (None, all));

    // One datagram for one host goes to one socket: that with the
    // address, or the latest.
    let one = Socket::new(a.stack.clone(), Family::V4, Kind::Datagram);
    one.send_to(b"one", Some(at(B, 99)), false).unwrap();
    pump(&a, &b);
    assert_eq!(got(&bound), Some(b"one".to_vec()));
    drop((bound, only));
    one.send_to(b"two", Some(at(B, 99)), false).unwrap();
    pump(&a, &b);
    assert_eq!((got(&any), got(&again)), (None, Some(b"two".to_vec())));
    // A connected socket has its peer's, and only those.
    any.connect(at(A, one.local().port)).unwrap();
    again.connect(at(A, 1)).unwrap();
    one.send_to(b"three", Some(at(B, 99)), false).unwrap();
    pump(&a, &b);
    assert_eq!((got(&any), got(&again)), (Some(b"three".to_vec()), None));
}

#[test]
fn tcp_keeps_to_the_interface_it_is_bound_to() {
    let (a, b) = pair();
    let second = b.stack.attach("eth1", b.port.clone());
    second.set_up(true).unwrap();
    let listener = Socket::new(b.stack.clone(), Family::V4, Kind::Stream);
    listener.bind(at([0; 4], 80)).unwrap();
    listener.set_device(second.index()).unwrap();
    listener.listen(5).unwrap();
    let connect = |socket: &Socket| {
        let _ = socket.connect(at(B, 80));
        pump(&a, &b);
        socket.connect_status()
    };
    let client = Socket::new(a.stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(connect(&client), Some(Err(Errno::ECONNREFUSED)));
    listener.set_device(b.interface.index()).unwrap();
    let client = Socket::new(a.stack.clone(), Family::V4, Kind::Stream);
    client.set_device(a.interface.index()).unwrap();
    assert_eq!(connect(&client), Some(Ok(())));
    let (accepted, _) = listener.accept().unwrap();
    assert_eq!(accepted.device(), b.interface.index());
    accepted.send(b"hello").unwrap();
    pump(&a, &b);
    assert_eq!(got(&client), Some(b"hello".to_vec()));
    // Bound elsewhere, the connection hears no more.
    client.set_device(LOOPBACK_INDEX).unwrap();
    accepted.send(b"more").unwrap();
    pump(&a, &b);
    assert_eq!(got(&client), None);
}

#[test]
fn a_raw_socket_bound_to_an_interface_hears_only_that() {
    let (a, _, second) = two_interfaces();
    let raw = Socket::new(a.stack.clone(), Family::V4, Kind::Raw(PROTOCOL_UDP));
    raw.set_device(second.index()).unwrap();
    let datagram = broadcast(B, (1, 2), b"x");
    a.stack.receive_frame(&a.interface, &datagram);
    assert_eq!(got(&raw), None);
    a.stack.receive_frame(&second, &datagram);
    assert_eq!(got(&raw).unwrap(), datagram[14..]);
    // To this host itself it counts as come from the interface.
    raw.send_to(b"y", Some(at(A, 0)), false).unwrap();
    assert!(got(&raw).unwrap().ends_with(b"y"));
}
