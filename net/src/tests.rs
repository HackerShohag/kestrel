// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the stack over loopback, on a clock the test moves.

use super::*;
use core::cell::{Cell, RefCell};

std::thread_local! {
    static CLOCK: Cell<Duration> = const { Cell::new(Duration::ZERO) };
    /// The keys announced since the test last looked.
    static TOLD: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    /// How often the timers were asked to run earlier, likewise.
    static ARMED: Cell<usize> = const { Cell::new(0) };
}

fn now() -> Duration {
    CLOCK.with(Cell::get)
}

fn advance(by: Duration) {
    CLOCK.with(|clock| clock.set(clock.get() + by));
}

fn stack() -> Arc<Stack> {
    Stack::new(
        4,
        Hooks {
            now,
            changed: |key| TOLD.with(|told| told.borrow_mut().push(key)),
            timer_armed: || ARMED.with(|armed| armed.set(armed.get() + 1)),
        },
    )
}

fn told() -> Vec<usize> {
    TOLD.with(RefCell::take)
}

fn armed() -> usize {
    ARMED.with(Cell::take)
}

fn at(port: u16) -> Endpoint {
    Endpoint {
        address: LOOPBACK,
        port,
    }
}

fn listening(stack: &Arc<Stack>, port: u16, backlog: usize) -> Socket {
    let server = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    server.bind(at(port)).unwrap();
    server.listen(backlog).unwrap();
    server
}

/// Read until `len` bytes or the end.
fn read_all(socket: &Socket, len: usize) -> Vec<u8> {
    let mut got = Vec::new();
    let mut buffer = alloc::vec![0u8; 10_000];
    while got.len() < len {
        match socket.recv(&mut buffer, false) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buffer[..n]),
            Err(Errno::EAGAIN) => break,
            Err(error) => panic!("{error:?}"),
        }
    }
    got
}

#[test]
fn a_connection_over_loopback() {
    let stack = stack();
    let server = listening(&stack, 8080, 8);
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    // On loopback the handshake is over before connect returns.
    assert_eq!(client.connect(at(8080)), Ok(()));
    assert_eq!(client.connect(at(8080)), Err(Errno::EISCONN));
    let (accepted, from) = server.accept().unwrap();
    assert_eq!(from, client.local());
    assert_eq!(accepted.peer().unwrap(), client.local());
    assert_eq!(server.accept().err(), Some(Errno::EAGAIN));

    // More than both buffers: the sender has to wait for the reader.
    let data: Vec<u8> = (0..300_000).map(|index| (index % 253) as u8).collect();
    let mut sent = 0;
    let mut received = Vec::new();
    while received.len() < data.len() {
        if sent < data.len() {
            match client.send(&data[sent..]) {
                Ok(taken) => sent += taken,
                Err(Errno::EAGAIN) => {}
                Err(error) => panic!("{error:?}"),
            }
        }
        received.extend(read_all(&accepted, data.len()));
    }
    assert!(received == data);
    accepted.send(b"reply").unwrap();
    assert_eq!(read_all(&client, 5), b"reply");

    // Both close; after TIME_WAIT nothing is left.
    client.shutdown(true).unwrap();
    assert!(accepted.readiness().readable);
    assert_eq!(read_all(&accepted, 1), b"");
    drop(accepted);
    drop(client);
    advance(Duration::from_secs(2));
    stack.run_timers();
    assert_eq!(stack.connections().iter().sum::<usize>(), 0);
    // The listener's port is free once it is closed.
    drop(server);
    let again = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(again.bind(at(8080)), Ok(()));
}

#[test]
fn refused_and_taken_ports() {
    let stack = stack();
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(client.connect(at(9)), Err(Errno::ECONNREFUSED));
    let server = listening(&stack, 7000, 8);
    let other = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(other.bind(at(7000)), Err(Errno::EADDRINUSE));
    assert_eq!(
        other.bind(Endpoint {
            address: mapped([10, 0, 0, 1]),
            port: 1
        }),
        Err(Errno::EADDRNOTAVAIL)
    );
    let remote = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(
        remote.connect(Endpoint {
            address: mapped([8, 8, 8, 8]),
            port: 53
        }),
        Err(Errno::ENETUNREACH)
    );
    drop(server);
}

#[test]
fn a_closed_listener_resets_what_it_never_accepted() {
    let stack = stack();
    let server = listening(&stack, 7100, 1);
    let first = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(first.connect(at(7100)), Ok(()));
    // The backlog is full: the second SYN is dropped and retried later.
    let second = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(second.connect(at(7100)), Err(Errno::EINPROGRESS));
    assert_eq!(second.connect(at(7100)), Err(Errno::EALREADY));
    drop(server);
    let mut buffer = [0u8; 4];
    assert_eq!(
        first.recv(&mut buffer, false).err(),
        Some(Errno::ECONNRESET)
    );
    // The retried SYN finds nobody listening.
    advance(Duration::from_secs(2));
    stack.run_timers();
    assert_eq!(second.connect_status(), Some(Err(Errno::ECONNREFUSED)));
}

#[test]
fn datagrams() {
    let stack = stack();
    let a = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    let b = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    a.bind(at(5000)).unwrap();
    b.bind(at(5001)).unwrap();
    assert_eq!(a.send_to(b"ping", Some(at(5001)), false), Ok(4));
    let mut buffer = [0u8; 16];
    assert_eq!(b.recv_from(&mut buffer, false), Ok((4, at(5000))));
    assert_eq!(&buffer[..4], b"ping");
    assert_eq!(b.recv_from(&mut buffer, false).err(), Some(Errno::EAGAIN));
    // Connected, and unbound (an ephemeral port is taken).
    let c = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    c.connect(at(5000)).unwrap();
    assert_eq!(c.send(b"pong"), Ok(4));
    let (len, from) = a.recv_from(&mut buffer, false).unwrap();
    // Sent from loopback, on the port the socket was given.
    assert_eq!(
        (len, from.address, from.port),
        (4, LOOPBACK, c.local().port)
    );
    assert!(EPHEMERAL.contains(&from.port));
    assert_eq!(
        a.send_to(&alloc::vec![0; MAX_DATAGRAM + 1], Some(at(5001)), false),
        Err(Errno::EMSGSIZE)
    );
    let lonely = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    assert_eq!(lonely.send(b"x"), Err(Errno::EDESTADDRREQ));
}

#[test]
fn connections_spread_over_the_shards() {
    let stack = stack();
    let server = listening(&stack, 7200, 64);
    let mut clients = Vec::new();
    for _ in 0..32 {
        let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
        client.connect(at(7200)).unwrap();
        clients.push(client);
    }
    let used = stack
        .connections()
        .iter()
        .filter(|&&count| count > 0)
        .count();
    assert!(used > 1, "every connection in one shard");
    let mut accepted = 0;
    while server.accept().is_ok() {
        accepted += 1;
    }
    assert_eq!(accepted, 32);
}

fn at6(port: u16) -> Endpoint {
    Endpoint {
        address: LOOPBACK6,
        port,
    }
}

#[test]
fn ipv6_and_the_dual_stack() {
    let stack = stack();
    // An IPv6 listener on :: takes an IPv4 client, seen as a mapped
    // address, and an IPv6 one.
    let server = Socket::new(stack.clone(), Family::V6, Kind::Stream);
    server
        .bind(Endpoint {
            address: ANY,
            port: 6000,
        })
        .unwrap();
    server.listen(8).unwrap();
    let old = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(old.connect(at(6000)), Ok(()));
    let (accepted, from) = server.accept().unwrap();
    assert_eq!(from, old.local());
    assert_eq!(from.address, LOOPBACK);
    assert_eq!(accepted.family(), Family::V6);
    assert_eq!(accepted.send(b"hi"), Ok(2));
    assert_eq!(read_all(&old, 2), b"hi");
    // IPV6_ADDRFORM: a peer with an IPv4 address makes it an IPv4 socket.
    assert_eq!(accepted.make_v4(), Ok(()));
    assert_eq!(accepted.family(), Family::V4);
    // Disconnected, it resets the client and can listen afresh.
    assert_eq!(accepted.disconnect(), Ok(()));
    let mut buffer = [0u8; 4];
    assert_eq!(old.recv(&mut buffer, false), Err(Errno::ECONNRESET));
    accepted
        .bind(Endpoint {
            address: ANY4,
            port: 0,
        })
        .unwrap();
    accepted.listen(1).unwrap();
    let port = accepted.local().port;
    let again = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(again.connect(at(port)), Ok(()));
    assert!(accepted.accept().is_ok());

    let new = Socket::new(stack.clone(), Family::V6, Kind::Stream);
    assert_eq!(new.connect(at6(6000)), Ok(()));
    let (accepted, from) = server.accept().unwrap();
    assert_eq!(from.address, LOOPBACK6);
    assert_eq!(accepted.make_v4(), Err(Errno::EADDRNOTAVAIL));
    assert_eq!(new.send(b"six"), Ok(3));
    assert_eq!(read_all(&accepted, 3), b"six");

    // An IPv4 socket cannot name an IPv6 address.
    let other = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(other.connect(at6(6000)), Err(Errno::EAFNOSUPPORT));

    // IPv6-only: IPv4 clients are refused, and it cannot be bound to one.
    let only = Socket::new(stack.clone(), Family::V6, Kind::Stream);
    only.set_v6_only(true).unwrap();
    only.bind(Endpoint {
        address: ANY,
        port: 6001,
    })
    .unwrap();
    assert_eq!(only.set_v6_only(false), Err(Errno::EINVAL));
    only.listen(8).unwrap();
    let refused = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(refused.connect(at(6001)), Err(Errno::ECONNREFUSED));
    let fine = Socket::new(stack.clone(), Family::V6, Kind::Stream);
    assert_eq!(fine.connect(at6(6001)), Ok(()));
    let strict = Socket::new(stack.clone(), Family::V6, Kind::Datagram);
    strict.set_v6_only(true).unwrap();
    assert_eq!(strict.bind(at(6002)), Err(Errno::EINVAL));

    // A listener bound to 127.0.0.1 is not reached through ::1.
    let narrow = Socket::new(stack.clone(), Family::V6, Kind::Stream);
    narrow.bind(at(6003)).unwrap();
    narrow.listen(8).unwrap();
    let wrong = Socket::new(stack.clone(), Family::V6, Kind::Stream);
    assert_eq!(wrong.connect(at6(6003)), Err(Errno::ECONNREFUSED));
}

#[test]
fn ipv6_datagrams() {
    let stack = stack();
    let a = Socket::new(stack.clone(), Family::V6, Kind::Datagram);
    let b = Socket::new(stack.clone(), Family::V6, Kind::Datagram);
    a.bind(at6(0)).unwrap();
    b.bind(at6(0)).unwrap();
    let to = b.local();
    assert_eq!(to.address, LOOPBACK6);
    assert_eq!(a.send_to(b"over six", Some(to), false), Ok(8));
    let mut buffer = [0u8; 16];
    assert_eq!(b.recv_from(&mut buffer, false), Ok((8, a.local())));
    // Bound to ::1, it cannot send to an IPv4 address.
    assert_eq!(a.send_to(b"x", Some(at(9)), false), Err(Errno::ENETUNREACH));
    // Unbound, an IPv6 socket reaches IPv4 ones, from 127.0.0.1.
    let c = Socket::new(stack.clone(), Family::V6, Kind::Datagram);
    let d = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    d.bind(at(5100)).unwrap();
    assert_eq!(c.send_to(b"down", Some(at(5100)), false), Ok(4));
    let (len, from) = d.recv_from(&mut buffer, false).unwrap();
    assert_eq!((len, from.address), (4, LOOPBACK));
    assert!(MAX_DATAGRAM6 > MAX_DATAGRAM);
    assert_eq!(
        a.send_to(&alloc::vec![0; MAX_DATAGRAM6 + 1], Some(to), false),
        Err(Errno::EMSGSIZE)
    );
    assert_eq!(
        a.send_to(&alloc::vec![0; MAX_DATAGRAM6], Some(to), false),
        Ok(MAX_DATAGRAM6)
    );
}

/// An echo request with identifier `ident` and sequence `sequence`, its
/// checksum left to whoever sends it.
fn echo(request: u8, ident: u16, sequence: u16) -> Vec<u8> {
    let mut message = alloc::vec![request, 0, 0, 0];
    message.extend_from_slice(&ident.to_be_bytes());
    message.extend_from_slice(&sequence.to_be_bytes());
    message.extend_from_slice(b"payload");
    message
}

#[test]
fn ping_sockets_get_their_replies() {
    let stack = stack();
    let ping = Socket::new(stack.clone(), Family::V4, Kind::Ping);
    let other = Socket::new(stack.clone(), Family::V4, Kind::Ping);
    other.bind(at(0)).unwrap();
    assert_eq!(ping.send_to(&echo(8, 0, 1), Some(at(0)), false), Ok(15));
    let ident = ping.local().port;
    assert_ne!(ident, 0);
    let mut buffer = [0u8; 64];
    let (len, from) = ping.recv_from(&mut buffer, false).unwrap();
    // A reply, with the identifier the stack gave, from 127.0.0.1.
    assert_eq!((len, from), (15, at(0)));
    assert_eq!(buffer[0], 0);
    assert_eq!(u16::from_be_bytes([buffer[4], buffer[5]]), ident);
    assert_eq!(&buffer[8..15], b"payload");
    assert_eq!(wire::checksum(&[&buffer[..len]]), 0);
    // Only its own.
    assert_eq!(
        other.recv_from(&mut buffer, false).err(),
        Some(Errno::EAGAIN)
    );
    // Only echo requests go out.
    assert_eq!(
        ping.send_to(&echo(0, 0, 1), Some(at(0)), false),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        ping.send_to(&[8, 0, 0], Some(at(0)), false),
        Err(Errno::EINVAL)
    );

    // The same over IPv6, and an IPv6 ping socket cannot reach IPv4.
    let six = Socket::new(stack.clone(), Family::V6, Kind::Ping);
    assert_eq!(six.send_to(&echo(128, 0, 2), Some(at6(0)), false), Ok(15));
    let (len, from) = six.recv_from(&mut buffer, false).unwrap();
    assert_eq!((len, from.address, buffer[0]), (15, LOOPBACK6, 129));
    assert_eq!(
        six.send_to(&echo(128, 0, 2), Some(at(0)), false),
        Err(Errno::ENETUNREACH)
    );
}

#[test]
fn raw_sockets_see_their_protocol() {
    let stack = stack();
    let icmp = Socket::new(stack.clone(), Family::V4, Kind::Raw(wire::PROTOCOL_ICMP));
    let tcp = Socket::new(stack.clone(), Family::V4, Kind::Raw(wire::PROTOCOL_TCP));
    assert_eq!(icmp.local().port, 1);
    // The raw socket sends the message as it is, so it sums it itself.
    let mut request = echo(8, 77, 1);
    let sum = wire::checksum(&[&request]);
    request[2..4].copy_from_slice(&sum.to_be_bytes());
    assert_eq!(icmp.send_to(&request, Some(at(0)), false), Ok(15));
    // Its own request and the stack's reply, each with its IPv4 header.
    let mut buffer = [0u8; 128];
    for kind in [8, 0] {
        let (len, from) = icmp.recv_from(&mut buffer, false).unwrap();
        assert_eq!((len, from.address), (20 + 15, LOOPBACK));
        assert_eq!((buffer[0], buffer[9], buffer[20]), (0x45, 1, kind));
    }
    assert_eq!(
        icmp.recv_from(&mut buffer, false).err(),
        Some(Errno::EAGAIN)
    );
    assert_eq!(tcp.recv_from(&mut buffer, false).err(), Some(Errno::EAGAIN));
    // Echo requests blocked, only the reply comes.
    assert_eq!(tcp.set_icmp_filter([0; 8]), Err(Errno::EOPNOTSUPP));
    icmp.set_icmp_filter([1 << 8, 0, 0, 0, 0, 0, 0, 0]).unwrap();
    assert_eq!(icmp.send_to(&request, Some(at(0)), false), Ok(15));
    icmp.recv_from(&mut buffer, false).unwrap();
    assert_eq!(buffer[20], 0);
    assert_eq!(
        icmp.recv_from(&mut buffer, false).err(),
        Some(Errno::EAGAIN)
    );
    icmp.set_icmp_filter([0; 8]).unwrap();
    // A TCP connection's segments reach the TCP raw socket only.
    let server = listening(&stack, 7300, 8);
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    client.connect(at(7300)).unwrap();
    let (len, _) = tcp.recv_from(&mut buffer, false).unwrap();
    assert_eq!(buffer[9], wire::PROTOCOL_TCP);
    assert!(len >= 40);
    assert_eq!(
        icmp.recv_from(&mut buffer, false).err(),
        Some(Errno::EAGAIN)
    );
    drop((server, client));

    // IP_HDRINCL: the program writes the header and the stack completes
    // it; the reply comes back.
    assert_eq!(icmp.set_header_included(true), Ok(()));
    let packet = raw::bare_header(wire::PROTOCOL_ICMP, [127, 0, 0, 1], &request);
    assert_eq!(icmp.send_to(&packet, Some(at(0)), false), Ok(35));
    let replies = core::iter::from_fn(|| icmp.recv_from(&mut buffer, false).ok()).count();
    assert_eq!(replies, 2);
    // A packet that is no IPv4 packet goes nowhere, and a short one is
    // refused.
    assert_eq!(icmp.send_to(&[0xcc; 100], Some(at(0)), false), Ok(100));
    assert_eq!(
        icmp.recv_from(&mut buffer, false).err(),
        Some(Errno::EAGAIN)
    );
    assert_eq!(
        icmp.send_to(&[0x45; 10], Some(at(0)), false),
        Err(Errno::EINVAL)
    );
    assert_eq!(tcp.set_header_included(false), Ok(()));
    let udp = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    assert_eq!(udp.set_header_included(true), Err(Errno::ENOPROTOOPT));

    // ICMPv6 on a raw IPv6 socket: summed by the stack, read without the
    // header.
    let six = Socket::new(stack.clone(), Family::V6, Kind::Raw(wire::PROTOCOL_ICMPV6));
    six.connect(at6(0)).unwrap();
    assert_eq!(six.send(&echo(128, 9, 1)), Ok(15));
    for kind in [128, 129] {
        let (len, from) = six.recv_from(&mut buffer, false).unwrap();
        assert_eq!((len, from.address, buffer[0]), (15, LOOPBACK6, kind));
    }
    assert_eq!(
        six.send_to(&[1], Some(at(0)), false),
        Err(Errno::ENETUNREACH)
    );
}

#[test]
fn more_is_coming() {
    let stack = stack();
    // A stream holds back a short segment until the rest comes.
    let server = listening(&stack, 7400, 8);
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    client.connect(at(7400)).unwrap();
    let (accepted, _) = server.accept().unwrap();
    let mut buffer = [0u8; 64];
    assert_eq!(client.send_to(b"0123456789", None, true), Ok(10));
    assert_eq!(accepted.recv(&mut buffer, false), Err(Errno::EAGAIN));
    assert_eq!(client.send(b"!"), Ok(1));
    assert_eq!(accepted.recv(&mut buffer, false), Ok(11));
    // A UDP socket sends the parts as one datagram.
    let a = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    let b = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    b.bind(at(5200)).unwrap();
    assert_eq!(a.send_to(b"part one, ", Some(at(5200)), true), Ok(10));
    assert_eq!(b.recv_from(&mut buffer, false).err(), Some(Errno::EAGAIN));
    assert_eq!(a.send_to(b"two", None, false), Ok(3));
    let (len, _) = b.recv_from(&mut buffer, false).unwrap();
    assert_eq!(&buffer[..len], b"part one, two");
    assert_eq!(b.recv_from(&mut buffer, false).err(), Some(Errno::EAGAIN));
}

#[test]
fn a_stack_whose_loopback_is_down_reaches_nothing() {
    let stack = stack();
    stack.set_up(false);
    assert!(!stack.is_up());
    let server = listening(&stack, 7500, 8);
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(client.connect(at(7500)), Err(Errno::ENETUNREACH));
    let udp = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    assert_eq!(
        udp.send_to(b"x", Some(at(7501)), false),
        Err(Errno::ENETUNREACH)
    );
    // Up again, it works.
    stack.set_up(true);
    let again = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(again.connect(at(7500)), Ok(()));
    drop(server);
}

/// A stream socket bound to `port`, with `SO_REUSEADDR` or not.
fn bound(stack: &Arc<Stack>, port: u16, reuse: bool) -> Result<Socket> {
    let socket = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    socket.set_reuse_address(reuse);
    socket.bind(at(port))?;
    Ok(socket)
}

#[test]
fn a_port_is_shared_as_so_reuseaddr_allows() {
    let stack = stack();
    // Two sockets with SO_REUSEADDR may share a port; one without may not
    // join them.
    let first = bound(&stack, 7000, true).unwrap();
    let second = bound(&stack, 7000, true).unwrap();
    assert_eq!(bound(&stack, 7000, false).err(), Some(Errno::EADDRINUSE));
    // Once one listens, nobody else may listen or bind there.
    first.listen(4).unwrap();
    assert_eq!(second.listen(4), Err(Errno::EADDRINUSE));
    assert_eq!(bound(&stack, 7000, true).err(), Some(Errno::EADDRINUSE));
    drop(second);

    // A connection the listener accepted and closed first lingers in
    // TIME_WAIT: a new server may take the port only with SO_REUSEADDR,
    // since the listener had it too.
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(client.connect(at(7000)), Ok(()));
    let (accepted, _) = first.accept().unwrap();
    drop(accepted);
    drop(client);
    drop(first);
    assert_eq!(bound(&stack, 7000, false).err(), Some(Errno::EADDRINUSE));
    let again = bound(&stack, 7000, true).unwrap();
    again.listen(4).unwrap();
    drop(again);
    // Without SO_REUSEADDR on the listener, its connections block the
    // port for everyone until TIME_WAIT is over.
    let plain = listening(&stack, 7001, 4);
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(client.connect(at(7001)), Ok(()));
    drop(plain.accept().unwrap().0);
    drop(client);
    drop(plain);
    assert_eq!(bound(&stack, 7001, true).err(), Some(Errno::EADDRINUSE));
    advance(Duration::from_secs(2));
    stack.run_timers();
    assert!(bound(&stack, 7001, false).is_ok());
}

#[test]
fn options_reach_the_connection_and_accepted_sockets_inherit_them() {
    let stack = stack();
    let server = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    let options = tcp::Options {
        nodelay: true,
        keepalive: true,
        keep_idle: Duration::from_secs(30),
        rcv_buf: tcp::buffer_size(50_000, tcp::MIN_RCVBUF),
        ..server.options()
    };
    assert_eq!(options.rcv_buf, 100_000);
    server.set_options(options);
    server.bind(at(7100)).unwrap();
    server.listen(4).unwrap();
    assert_eq!(server.options(), options);
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    let mut asked = client.options();
    asked.max_seg = Some(1000);
    client.set_options(asked);
    assert_eq!(client.max_segment(), 1000);
    assert_eq!(client.connect(at(7100)), Ok(()));
    let (accepted, _) = server.accept().unwrap();
    assert_eq!(accepted.options(), options);
    // The segment size asked for holds for both ends, less the room for
    // the timestamp every segment carries, as on Linux.
    assert_eq!((client.max_segment(), accepted.max_segment()), (988, 988));
    // Changing an option of a connected socket changes its connection.
    let mut changed = accepted.options();
    changed.nodelay = false;
    accepted.set_options(changed);
    assert!(!accepted.options().nodelay);
}

#[test]
fn peeking_and_a_datagram_buffer() {
    let stack = stack();
    let receiver = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    assert_eq!(receiver.options().rcv_buf, DATAGRAM_BUFFER);
    receiver.bind(at(7200)).unwrap();
    let sender = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    sender.send_to(b"first", Some(at(7200)), false).unwrap();
    sender.send_to(b"second", Some(at(7200)), false).unwrap();
    let mut buffer = [0u8; 16];
    assert_eq!(receiver.recv_from(&mut buffer, true).unwrap().0, 5);
    assert_eq!(receiver.recv_from(&mut buffer, true).unwrap().0, 5);
    assert_eq!(receiver.recv(&mut buffer, false), Ok(5));
    assert_eq!(receiver.recv(&mut buffer, false), Ok(6));
    // A small buffer takes few datagrams; an empty one always takes one.
    let mut options = receiver.options();
    options.rcv_buf = tcp::buffer_size(1000, tcp::MIN_RCVBUF);
    receiver.set_options(options);
    for _ in 0..10 {
        sender.send_to(&[1; 500], Some(at(7200)), false).unwrap();
    }
    let mut taken = 0;
    while receiver.recv(&mut buffer, false).is_ok() {
        taken += 1;
    }
    assert_eq!(taken, 2304 / (500 + DATAGRAM_OVERHEAD));
    options.rcv_buf = tcp::MIN_RCVBUF;
    receiver.set_options(options);
    sender.send_to(&[1; 4000], Some(at(7200)), false).unwrap();
    sender.send_to(&[1; 10], Some(at(7200)), false).unwrap();
    let mut big = [0u8; 8192];
    assert_eq!(receiver.recv(&mut big, false), Ok(4000));
    assert_eq!(receiver.recv(&mut big, false), Err(Errno::EAGAIN));

    // A stream peeks too.
    let server = listening(&stack, 7201, 4);
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(client.connect(at(7201)), Ok(()));
    let (accepted, _) = server.accept().unwrap();
    client.send(b"peek").unwrap();
    assert_eq!(accepted.recv(&mut buffer, true), Ok(4));
    assert_eq!(read_all(&accepted, 4), b"peek");
}

#[test]
fn a_close_lingering_for_no_time_resets() {
    let stack = stack();
    let server = listening(&stack, 7200, 4);
    // Without SO_LINGER, the side that closes first waits in TIME_WAIT.
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    client.connect(at(7200)).unwrap();
    let (accepted, _) = server.accept().unwrap();
    drop(client);
    drop(accepted);
    assert_eq!(stack.connections().iter().sum::<usize>(), 1);
    advance(Duration::from_secs(2));
    stack.run_timers();
    assert_eq!(stack.connections().iter().sum::<usize>(), 0);
    // With it on for no time, a reset: the peer hears ECONNRESET and
    // nothing waits. An accepted socket inherits it from the listener.
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    client.connect(at(7200)).unwrap();
    let (accepted, _) = server.accept().unwrap();
    let mut options = client.options();
    options.linger = Some(Duration::ZERO);
    client.set_options(options);
    assert_eq!(client.send(b"lost"), Ok(4));
    drop(client);
    // What came before the reset is still read, as on Linux.
    let mut buffer = [0u8; 8];
    assert_eq!(accepted.recv(&mut buffer, false), Ok(4));
    assert_eq!(accepted.recv(&mut buffer, false), Err(Errno::ECONNRESET));
    drop(accepted);
    assert_eq!(stack.connections().iter().sum::<usize>(), 0);
    let mut options = server.options();
    options.linger = Some(Duration::ZERO);
    server.set_options(options);
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    client.connect(at(7200)).unwrap();
    let (accepted, _) = server.accept().unwrap();
    assert_eq!(accepted.options().linger, Some(Duration::ZERO));
    drop(accepted);
    assert_eq!(client.recv(&mut buffer, false), Err(Errno::ECONNRESET));
    // On for a while, `close` has something to wait for until the FIN is
    // acknowledged, which on loopback it is at once.
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    client.connect(at(7200)).unwrap();
    let (accepted, _) = server.accept().unwrap();
    assert!(!client.closing());
    client.shutdown(true).unwrap();
    assert!(!client.closing());
    drop(accepted);
}

/// A connected client to `port`, and its accepted end.
fn connection_to(stack: &Arc<Stack>, server: &Socket, port: u16) -> (Socket, Socket) {
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    client.connect(at(port)).unwrap();
    let (accepted, _) = server.accept().unwrap();
    (client, accepted)
}

/// Close both ends, the client first: the client waits in `TIME_WAIT`.
fn close_client_first(client: Socket, accepted: Socket) {
    drop(client);
    drop(accepted);
}

#[test]
fn connections_share_ports_and_take_over_time_wait_as_linux_allows() {
    let stack = stack();
    assert_eq!(stack.set_local_port_range(5, 4), Err(Errno::EINVAL));
    stack.set_local_port_range(50000, 50001).unwrap();
    let one = listening(&stack, 8080, 8);
    let other = listening(&stack, 8081, 8);
    // Two ports for two connections to one server, and the same two again
    // for another server: each quad is still unique.
    let (a, a_end) = connection_to(&stack, &one, 8080);
    let (b, b_end) = connection_to(&stack, &one, 8080);
    let (c, c_end) = connection_to(&stack, &other, 8081);
    let (d, _d_end) = connection_to(&stack, &other, 8081);
    let ports = |sockets: &[&Socket]| {
        let mut ports: Vec<u16> = sockets.iter().map(|socket| socket.local().port).collect();
        ports.sort();
        ports
    };
    assert_eq!(ports(&[&a, &b]), [50000, 50001]);
    assert_eq!(ports(&[&c, &d]), [50000, 50001]);
    let full = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(full.connect(at(8081)), Err(Errno::EADDRNOTAVAIL));
    // A port `connect` picked cannot be bound, and one bound by hand is
    // not shared.
    assert_eq!(bound(&stack, 50000, false).err(), Some(Errno::EADDRINUSE));
    let held = bound(&stack, 50002, false).unwrap();
    stack.set_local_port_range(50002, 50002).unwrap();
    let third = listening(&stack, 8082, 8);
    let past = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(past.connect(at(8082)), Err(Errno::EADDRNOTAVAIL));
    drop((held, third, past));
    stack.set_local_port_range(50000, 50001).unwrap();

    // `a` waits in TIME_WAIT: its quad is the only one left to 8080, and
    // loopback lets a new connection take it after a second.
    let port = a.local().port;
    close_client_first(a, a_end);
    let early = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    assert_eq!(early.connect(at(8080)), Err(Errno::EADDRNOTAVAIL));
    advance(Duration::from_millis(1500));
    let never = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    let mut options = never.options();
    options.tw_reuse = 0;
    never.set_options(options);
    assert_eq!(never.connect(at(8080)), Err(Errno::EADDRNOTAVAIL));
    let connections = stack.connections().iter().sum::<usize>();
    let (e, e_end) = connection_to(&stack, &one, 8080);
    assert_eq!(e.local().port, port);
    // The connection in TIME_WAIT gave way to the new one and its peer.
    assert_eq!(stack.connections().iter().sum::<usize>(), connections + 1);
    assert_eq!(e.send(b"new"), Ok(3));
    assert_eq!(read_all(&e_end, 3), b"new");
    drop((b, b_end, c, c_end, d, e, e_end));
}

#[test]
fn a_bound_port_takes_over_its_quad_in_time_wait_with_timestamps() {
    let stack = stack();
    let server = listening(&stack, 8090, 8);
    let first = bound(&stack, 41000, true).unwrap();
    first.connect(at(8090)).unwrap();
    let (first_end, _) = server.accept().unwrap();
    close_client_first(first, first_end);
    // At once, and whatever tw_reuse says: binding the port by hand asks
    // for that quad.
    let second = bound(&stack, 41000, true).unwrap();
    let mut options = second.options();
    options.tw_reuse = 0;
    second.set_options(options);
    assert_eq!(second.connect(at(8090)), Ok(()));
    let (second_end, _) = server.accept().unwrap();
    close_client_first(second, second_end);
    // Without timestamps, nothing tells an old segment from a new one.
    let third = bound(&stack, 41000, true).unwrap();
    let mut options = third.options();
    options.timestamps = false;
    third.set_options(options);
    assert_eq!(third.connect(at(8090)), Ok(()));
    let (third_end, _) = server.accept().unwrap();
    close_client_first(third, third_end);
    let fourth = bound(&stack, 41000, true).unwrap();
    assert_eq!(fourth.connect(at(8090)), Err(Errno::EADDRINUSE));
}

/// Linux's `udp_lib_lport_inuse`.
#[test]
fn udp_sockets_share_a_port_when_no_packet_is_for_both() {
    let stack = stack();
    let bind = |address: Address, family, only: bool, reuse: bool| {
        let socket = Socket::new(stack.clone(), family, Kind::Datagram);
        socket.set_reuse_address(reuse);
        if only {
            socket.set_v6_only(true).unwrap();
        }
        socket.bind(Endpoint { address, port: 53 }).map(|()| socket)
    };
    let taken = Some(Errno::EADDRINUSE);
    let one = bind(LOOPBACK, Family::V4, false, false).unwrap();
    let other = mapped([127, 0, 0, 2]);
    let two = bind(other, Family::V4, false, false).unwrap();
    assert_eq!(bind(other, Family::V4, false, false).err(), taken);
    assert_eq!(bind(ANY4, Family::V4, false, true).err(), taken);
    assert_eq!(bind(ANY, Family::V6, false, false).err(), taken);
    let six = bind(ANY, Family::V6, true, false).unwrap();
    assert_eq!(bind(LOOPBACK6, Family::V6, false, false).err(), taken);
    // Both have to agree to share, at any time.
    two.set_reuse_address(true);
    assert_eq!(bind(other, Family::V4, false, false).err(), taken);
    bind(other, Family::V4, false, true).unwrap();
    drop((one, two, six));
    bind(ANY, Family::V6, false, false).unwrap();
}

#[test]
fn a_change_is_announced_to_those_it_concerns() {
    let stack = stack();
    let server = listening(&stack, 9000, 8);
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    let (a, b) = (
        Socket::new(stack.clone(), Family::V4, Kind::Datagram),
        Socket::new(stack.clone(), Family::V4, Kind::Datagram),
    );
    a.bind(at(9001)).unwrap();
    b.bind(at(9002)).unwrap();
    told();
    client.connect(at(9000)).unwrap();
    let keys = told();
    assert!(keys.contains(&server.key()) && keys.contains(&client.key()));
    let (accepted, _) = server.accept().unwrap();
    told();

    client.send(b"hello").unwrap();
    let keys = told();
    assert!(keys.contains(&accepted.key()));
    let concerned = [client.key(), accepted.key()];
    assert!(keys.iter().all(|key| concerned.contains(key)), "{keys:?}");

    a.send_to(b"hello", Some(at(9002)), false).unwrap();
    assert_eq!(told(), [b.key()]);

    // The other end closes.
    drop(accepted);
    assert!(told().contains(&client.key()));
    assert!(client.readiness().readable);
}

/// Sockets doing one thing after another, in no particular order. Whatever
/// becomes ready has to be announced under its socket's key, or whoever
/// waits for it waits for ever; and whatever is due before the timers run
/// next has to be said.
#[test]
fn nothing_becomes_ready_or_due_unannounced() {
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut random = move |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % below as u64) as usize
    };
    for _ in 0..20 {
        let stack = stack();
        let server = listening(&stack, 9100, 4);
        let mut sockets = alloc::vec![server];
        for index in 0..2 {
            let socket = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
            socket.bind(at(9200 + index)).unwrap();
            sockets.push(socket);
        }
        stack.run_timers();
        let data = alloc::vec![7u8; 40_000];
        let mut buffer = alloc::vec![0u8; 50_000];
        for _ in 0..500 {
            let ready = |socket: &Socket| {
                let ready = socket.readiness();
                [ready.readable, ready.writable, ready.hangup]
            };
            let before: Vec<_> = sockets.iter().map(|s| (s.key(), ready(s))).collect();
            told();
            armed();
            let ran = stack.timers_due();
            let mut timers = false;
            let which = random(sockets.len());
            let len = 1 + random(data.len());
            match random(8) {
                0 if sockets.len() < 12 => {
                    let socket = Socket::new(stack.clone(), Family::V4, Kind::Stream);
                    let _ = socket.connect(at(9100));
                    sockets.push(socket);
                }
                1 => {
                    if let Ok((socket, _)) = sockets[0].accept() {
                        sockets.push(socket);
                    }
                }
                2 if which > 2 => drop(sockets.swap_remove(which)),
                3 if which > 2 => drop(sockets[which].shutdown(true)),
                4 => {
                    let _ = sockets[1].send_to(&data[..len.min(9000)], Some(at(9201)), false);
                }
                5 => {
                    let _ = sockets[which].recv(&mut buffer[..len], false);
                }
                6 => {
                    advance(Duration::from_millis(random(300) as u64));
                    stack.run_timers();
                    timers = true;
                }
                _ if which > 2 => drop(sockets[which].send(&data[..len])),
                _ => {}
            }
            let keys = told();
            for socket in &sockets {
                let Some((key, before)) = before.iter().find(|(key, _)| *key == socket.key())
                else {
                    continue;
                };
                let rose = ready(socket)
                    .iter()
                    .zip(before)
                    .any(|(now, before)| *now && !before);
                assert!(!rose || keys.contains(key), "{key}: {keys:?}");
            }
            let due = stack
                .shards
                .iter()
                .flat_map(|shard| shard.lock().values().cloned().collect::<Vec<_>>())
                .filter_map(|connection| connection.tcb.lock().deadline())
                .min();
            let runs = stack.timers_due();
            if let Some(due) = due {
                assert!(runs.is_some_and(|runs| runs <= due), "{due:?}, {runs:?}");
            }
            if runs.unwrap_or(Duration::MAX) < ran.unwrap_or(Duration::MAX) && !timers {
                assert!(armed() > 0, "due at {due:?}, nobody was told");
            }
        }
    }
}

#[test]
fn packets_do_not_wake_the_timers() {
    let stack = stack();
    let server = listening(&stack, 9300, 1);
    let client = Socket::new(stack.clone(), Family::V4, Kind::Stream);
    client.connect(at(9300)).unwrap();
    let (accepted, _) = server.accept().unwrap();
    stack.run_timers();
    armed();
    let (mut wakes, mut runs) = (0, 0);
    for _ in 0..1000 {
        client.send(&[1; 1000]).unwrap();
        read_all(&accepted, 1000);
        advance(Duration::from_micros(10));
        wakes += armed();
        if stack.timers_due().is_some_and(|due| due <= now()) {
            stack.run_timers();
            runs += 1;
        }
    }
    assert!(wakes + runs < 20, "{wakes} wakes, {runs} runs in 10 ms");
}
