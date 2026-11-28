// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the stack over loopback, on a clock the test moves.

use super::*;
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
        4,
        Hooks {
            now,
            changed: nothing,
            timer_armed: nothing,
        },
    )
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
        match socket.recv(&mut buffer) {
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
    assert_eq!(first.recv(&mut buffer).err(), Some(Errno::ECONNRESET));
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
    assert_eq!(a.send_to(b"ping", Some(at(5001))), Ok(4));
    let mut buffer = [0u8; 16];
    assert_eq!(b.recv_from(&mut buffer), Ok((4, at(5000))));
    assert_eq!(&buffer[..4], b"ping");
    assert_eq!(b.recv_from(&mut buffer).err(), Some(Errno::EAGAIN));
    // Connected, and unbound (an ephemeral port is taken).
    let c = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    c.connect(at(5000)).unwrap();
    assert_eq!(c.send(b"pong"), Ok(4));
    let (len, from) = a.recv_from(&mut buffer).unwrap();
    // Sent from loopback, on the port the socket was given.
    assert_eq!(
        (len, from.address, from.port),
        (4, LOOPBACK, c.local().port)
    );
    assert!(EPHEMERAL.contains(&from.port));
    assert_eq!(
        a.send_to(&alloc::vec![0; MAX_DATAGRAM + 1], Some(at(5001))),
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
    assert_eq!(old.recv(&mut buffer), Err(Errno::ECONNRESET));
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
    assert_eq!(a.send_to(b"over six", Some(to)), Ok(8));
    let mut buffer = [0u8; 16];
    assert_eq!(b.recv_from(&mut buffer), Ok((8, a.local())));
    // Bound to ::1, it cannot send to an IPv4 address.
    assert_eq!(a.send_to(b"x", Some(at(9))), Err(Errno::ENETUNREACH));
    // Unbound, an IPv6 socket reaches IPv4 ones, from 127.0.0.1.
    let c = Socket::new(stack.clone(), Family::V6, Kind::Datagram);
    let d = Socket::new(stack.clone(), Family::V4, Kind::Datagram);
    d.bind(at(5100)).unwrap();
    assert_eq!(c.send_to(b"down", Some(at(5100))), Ok(4));
    let (len, from) = d.recv_from(&mut buffer).unwrap();
    assert_eq!((len, from.address), (4, LOOPBACK));
    assert!(MAX_DATAGRAM6 > MAX_DATAGRAM);
    assert_eq!(
        a.send_to(&alloc::vec![0; MAX_DATAGRAM6 + 1], Some(to)),
        Err(Errno::EMSGSIZE)
    );
    assert_eq!(
        a.send_to(&alloc::vec![0; MAX_DATAGRAM6], Some(to)),
        Ok(MAX_DATAGRAM6)
    );
}
