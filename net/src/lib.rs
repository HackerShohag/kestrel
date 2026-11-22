// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `kestrel-net`: the network stack. IPv4, TCP and UDP, in safe Rust.
//!
//! - [`wire`]: packet formats and checksums.
//! - [`tcp`]: a TCP connection as a state machine.
//! - [`Stack`]: interfaces (loopback, for now), the connection tables and
//!   ports; [`Socket`]: what a program holds.
//!
//! Built per core, as the spec asks: connections live in shards chosen by
//! their addresses and ports, each shard with its own lock, so CPUs
//! working on different connections share no table. A packet is carried
//! to completion on the CPU that sends it: loopback hands it straight to
//! the receiving side, whose answers go out the same way, in a loop rather
//! than by recursion. Each connection has its own lock and no two are ever
//! held at once.
//!
//! Every [`Socket`] operation returns at once (`EAGAIN` and
//! `EINPROGRESS` where it would wait); the caller waits, told by
//! [`Hooks::changed`] when to look again.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod tcp;
pub mod wire;

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

use tcp::{State, Tcb};
use wire::{Address, Datagram, Ipv4, PROTOCOL_TCP, PROTOCOL_UDP, Segment};

pub const ANY: Address = [0, 0, 0, 0];
pub const LOOPBACK: Address = [127, 0, 0, 1];
/// The largest IPv4 packet, which loopback carries whole.
pub const MTU: usize = 65535;
/// TCP segment size on loopback.
pub const MSS: usize = 16384;
/// The largest UDP payload.
pub const MAX_DATAGRAM: usize = MTU - 28;
/// Datagrams a UDP socket holds before it drops new ones.
const UDP_QUEUE: usize = 256;
const EPHEMERAL: core::ops::RangeInclusive<u16> = 49152..=65535;

/// An address and a port.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Endpoint {
    pub address: Address,
    pub port: u16,
}

/// Whether `address` is on the loopback network, 127.0.0.0/8: the only
/// interface so far.
pub fn is_local(address: Address) -> bool {
    address[0] == 127
}

/// A destination of 0.0.0.0 is this host, as Linux has it.
fn to_this_host(peer: Endpoint) -> Endpoint {
    if peer.address == ANY {
        Endpoint {
            address: LOOPBACK,
            ..peer
        }
    } else {
        peer
    }
}

/// What the stack needs from the kernel.
#[derive(Clone, Copy)]
pub struct Hooks {
    /// The time, for timers.
    pub now: fn() -> Duration,
    /// Some socket's readiness may have changed: waiters look again.
    pub changed: fn(),
    /// A timer may have been armed: whoever runs
    /// [`Stack::run_timers`] looks again.
    pub timer_armed: fn(),
}

/// Local address and port, remote address and port.
type Quad = (Address, u16, Address, u16);

struct Connection {
    quad: Quad,
    tcb: SpinLock<Tcb>,
    /// The listener whose accept queue it joins once established.
    listener: SpinLock<Option<Weak<Listener>>>,
    /// Whether it owns its local port (it connected from an ephemeral or
    /// bound port; accepted ones share the listener's).
    owns_port: bool,
}

struct Listener {
    port: u16,
    backlog: usize,
    queue: SpinLock<VecDeque<Arc<Connection>>>,
    /// Connections in the handshake that will join the queue.
    embryonic: AtomicU32,
}

struct Udp {
    local: Endpoint,
    queue: SpinLock<VecDeque<(Endpoint, Vec<u8>)>>,
}

/// The stack: tables of connections, listeners and UDP ports.
pub struct Stack {
    shards: Vec<SpinLock<BTreeMap<Quad, Arc<Connection>>>>,
    listeners: SpinLock<BTreeMap<u16, Arc<Listener>>>,
    udp: SpinLock<BTreeMap<u16, Arc<Udp>>>,
    /// TCP ports in use: bound, listening, or the local port of an outgoing
    /// connection.
    tcp_ports: SpinLock<BTreeSet<u16>>,
    next_port: AtomicU32,
    next_id: AtomicU32,
    hooks: Hooks,
}

impl Stack {
    /// A stack with `shards` connection shards (one per CPU).
    pub fn new(shards: usize, hooks: Hooks) -> Arc<Stack> {
        Arc::new(Stack {
            shards: (0..shards.max(1))
                .map(|_| SpinLock::new(BTreeMap::new()))
                .collect(),
            listeners: SpinLock::new(BTreeMap::new()),
            udp: SpinLock::new(BTreeMap::new()),
            tcp_ports: SpinLock::new(BTreeSet::new()),
            next_port: AtomicU32::new(u32::from(*EPHEMERAL.start())),
            next_id: AtomicU32::new(0x1234_5678),
            hooks,
        })
    }

    fn now(&self) -> Duration {
        (self.hooks.now)()
    }

    fn shard(&self, quad: &Quad) -> &SpinLock<BTreeMap<Quad, Arc<Connection>>> {
        // The ports spread connections; addresses on loopback differ little.
        let hash = (u32::from(quad.1) * 31 + u32::from(quad.3)) ^ u32::from_be_bytes(quad.2);
        &self.shards[hash as usize % self.shards.len()]
    }

    /// Connections in each shard, for tests and statistics.
    pub fn connections(&self) -> Vec<usize> {
        self.shards.iter().map(|shard| shard.lock().len()).collect()
    }

    /// An initial sequence number, and the identification of packets.
    fn id(&self) -> u32 {
        let now = self.now().as_micros() as u32;
        self.next_id
            .fetch_add(0x0001_0001, Ordering::Relaxed)
            .wrapping_add(now.wrapping_mul(4))
    }

    /// Take `port` for TCP, or a free ephemeral port when 0.
    fn take_tcp_port(&self, port: u16) -> Result<u16> {
        let mut ports = self.tcp_ports.lock();
        if port != 0 {
            return if ports.insert(port) {
                Ok(port)
            } else {
                Err(Errno::EADDRINUSE)
            };
        }
        let count = u32::from(*EPHEMERAL.end() - *EPHEMERAL.start()) + 1;
        for _ in 0..count {
            let offset = self.next_port.fetch_add(1, Ordering::Relaxed) % count;
            let port = *EPHEMERAL.start() + offset as u16;
            if ports.insert(port) {
                return Ok(port);
            }
        }
        Err(Errno::EADDRNOTAVAIL)
    }

    fn release_tcp_port(&self, port: u16) {
        self.tcp_ports.lock().remove(&port);
    }

    fn encode_tcp(&self, quad: &Quad, segments: Vec<Segment>) -> Vec<Vec<u8>> {
        segments
            .into_iter()
            .map(|segment| {
                Ipv4 {
                    source: quad.0,
                    destination: quad.2,
                    protocol: PROTOCOL_TCP,
                    payload: segment.encode(quad.0, quad.2),
                }
                .encode(self.id() as u16)
            })
            .collect()
    }

    /// Send packets, and whatever they cause in turn, to completion.
    fn transmit(&self, packets: Vec<Vec<u8>>) {
        if packets.is_empty() {
            return;
        }
        let mut queue: VecDeque<Vec<u8>> = packets.into();
        while let Some(packet) = queue.pop_front() {
            queue.extend(self.receive(&packet));
        }
        (self.hooks.changed)();
        (self.hooks.timer_armed)();
    }

    /// A packet arrived on loopback: what it sends back.
    fn receive(&self, packet: &[u8]) -> Vec<Vec<u8>> {
        let Some(ip) = Ipv4::decode(packet) else {
            return Vec::new();
        };
        if !is_local(ip.destination) {
            return Vec::new();
        }
        match ip.protocol {
            PROTOCOL_TCP => self.tcp_input(&ip),
            PROTOCOL_UDP => {
                self.udp_input(&ip);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn tcp_input(&self, ip: &Ipv4) -> Vec<Vec<u8>> {
        let Some(segment) = Segment::decode(&ip.payload, ip.source, ip.destination) else {
            return Vec::new();
        };
        let now = self.now();
        let quad = (
            ip.destination,
            segment.destination_port,
            ip.source,
            segment.source_port,
        );
        let found = self.shard(&quad).lock().get(&quad).cloned();
        if let Some(connection) = found {
            let (out, established, finished) = {
                let mut tcb = connection.tcb.lock();
                let out = tcb.input(&segment, now);
                (out, tcb.state != State::SynReceived, tcb.finished())
            };
            if established {
                self.join_queue(&connection);
            }
            if finished {
                self.forget(&connection);
            }
            return self.encode_tcp(&quad, out);
        }
        let opening = segment.has(wire::SYN) && !segment.has(wire::ACK);
        let listener = self
            .listeners
            .lock()
            .get(&segment.destination_port)
            .cloned();
        if let (true, Some(listener)) = (opening, listener) {
            let waiting =
                listener.queue.lock().len() + listener.embryonic.load(Ordering::Relaxed) as usize;
            if waiting >= listener.backlog {
                // A full backlog drops the SYN; the peer tries again.
                return Vec::new();
            }
            let (tcb, syn_ack) =
                Tcb::accept(segment.destination_port, &segment, self.id(), MSS, now);
            let connection = Arc::new(Connection {
                quad,
                tcb: SpinLock::new(tcb),
                listener: SpinLock::new(Some(Arc::downgrade(&listener))),
                owns_port: false,
            });
            listener.embryonic.fetch_add(1, Ordering::Relaxed);
            self.shard(&quad).lock().insert(quad, connection);
            return self.encode_tcp(&quad, alloc::vec![syn_ack]);
        }
        let reply = (
            ip.destination,
            segment.destination_port,
            ip.source,
            segment.source_port,
        );
        self.encode_tcp(&reply, Tcb::reset_for(&segment).into_iter().collect())
    }

    /// A connection finished its handshake: into its listener's queue.
    fn join_queue(&self, connection: &Arc<Connection>) {
        let Some(listener) = connection.listener.lock().take() else {
            return;
        };
        if let Some(listener) = listener.upgrade() {
            listener.embryonic.fetch_sub(1, Ordering::Relaxed);
            listener.queue.lock().push_back(connection.clone());
        }
    }

    /// A connection is over: out of its table, and its port is free.
    fn forget(&self, connection: &Arc<Connection>) {
        let removed = {
            let mut shard = self.shard(&connection.quad).lock();
            shard
                .get(&connection.quad)
                .is_some_and(|there| Arc::ptr_eq(there, connection))
                .then(|| shard.remove(&connection.quad))
                .is_some()
        };
        if let Some(listener) = connection
            .listener
            .lock()
            .take()
            .and_then(|weak| weak.upgrade())
        {
            listener.embryonic.fetch_sub(1, Ordering::Relaxed);
        }
        if removed && connection.owns_port {
            self.release_tcp_port(connection.quad.1);
        }
    }

    fn udp_input(&self, ip: &Ipv4) {
        let Some(datagram) = Datagram::decode(&ip.payload, ip.source, ip.destination) else {
            return;
        };
        let Some(socket) = self.udp.lock().get(&datagram.destination_port).cloned() else {
            return;
        };
        let mut queue = socket.queue.lock();
        if queue.len() < UDP_QUEUE {
            let from = Endpoint {
                address: ip.source,
                port: datagram.source_port,
            };
            queue.push_back((from, datagram.payload));
        }
    }

    /// Run every connection's timers. Returns when to run them next.
    pub fn run_timers(&self) -> Option<Duration> {
        let now = self.now();
        let mut next: Option<Duration> = None;
        let mut packets = Vec::new();
        for shard in &self.shards {
            let connections: Vec<Arc<Connection>> = shard.lock().values().cloned().collect();
            for connection in connections {
                let (out, finished, deadline) = {
                    let mut tcb = connection.tcb.lock();
                    let out = tcb.timer(now);
                    (out, tcb.finished(), tcb.deadline())
                };
                packets.extend(self.encode_tcp(&connection.quad, out));
                if finished {
                    self.forget(&connection);
                }
                if let Some(deadline) = deadline {
                    next = Some(next.map_or(deadline, |next| next.min(deadline)));
                }
            }
        }
        self.transmit(packets);
        next
    }
}

/// Stream (TCP) or datagram (UDP).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Stream,
    Datagram,
}

enum SocketState {
    Fresh {
        bound: Option<Endpoint>,
    },
    Listening(Arc<Listener>),
    Connected(Arc<Connection>),
    Udp {
        socket: Arc<Udp>,
        peer: Option<Endpoint>,
    },
    Closed,
}

/// What `poll` sees of a socket.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Readiness {
    pub readable: bool,
    pub writable: bool,
    pub hangup: bool,
}

/// A socket.
pub struct Socket {
    stack: Arc<Stack>,
    kind: Kind,
    state: SpinLock<SocketState>,
}

impl Socket {
    pub fn new(stack: Arc<Stack>, kind: Kind) -> Socket {
        Socket {
            stack,
            kind,
            state: SpinLock::new(SocketState::Fresh { bound: None }),
        }
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    fn accepted(stack: Arc<Stack>, connection: Arc<Connection>) -> Socket {
        Socket {
            stack,
            kind: Kind::Stream,
            state: SpinLock::new(SocketState::Connected(connection)),
        }
    }

    /// Give the socket a local address: `bind`. Port 0 picks one.
    pub fn bind(&self, endpoint: Endpoint) -> Result<()> {
        if endpoint.address != ANY && !is_local(endpoint.address) {
            return Err(Errno::EADDRNOTAVAIL);
        }
        let mut state = self.state.lock();
        let SocketState::Fresh { bound: None } = *state else {
            return Err(Errno::EINVAL);
        };
        match self.kind {
            Kind::Stream => {
                let port = self.stack.take_tcp_port(endpoint.port)?;
                *state = SocketState::Fresh {
                    bound: Some(Endpoint { port, ..endpoint }),
                };
            }
            Kind::Datagram => {
                let socket = self.bind_udp(endpoint)?;
                *state = SocketState::Udp { socket, peer: None };
            }
        }
        Ok(())
    }

    fn bind_udp(&self, endpoint: Endpoint) -> Result<Arc<Udp>> {
        let mut table = self.stack.udp.lock();
        let port = if endpoint.port != 0 {
            if table.contains_key(&endpoint.port) {
                return Err(Errno::EADDRINUSE);
            }
            endpoint.port
        } else {
            let count = u32::from(*EPHEMERAL.end() - *EPHEMERAL.start()) + 1;
            (0..count)
                .map(|_| {
                    *EPHEMERAL.start()
                        + (self.stack.next_port.fetch_add(1, Ordering::Relaxed) % count) as u16
                })
                .find(|port| !table.contains_key(port))
                .ok_or(Errno::EADDRNOTAVAIL)?
        };
        let socket = Arc::new(Udp {
            local: Endpoint { port, ..endpoint },
            queue: SpinLock::new(VecDeque::new()),
        });
        table.insert(port, socket.clone());
        Ok(socket)
    }

    /// Accept connections: `listen`. An unbound socket gets a port.
    pub fn listen(&self, backlog: usize) -> Result<()> {
        if self.kind != Kind::Stream {
            return Err(Errno::EOPNOTSUPP);
        }
        let mut state = self.state.lock();
        let port = match *state {
            SocketState::Fresh {
                bound: Some(endpoint),
            } => endpoint.port,
            SocketState::Fresh { bound: None } => self.stack.take_tcp_port(0)?,
            SocketState::Listening(_) => return Ok(()),
            _ => return Err(Errno::EINVAL),
        };
        let listener = Arc::new(Listener {
            port,
            backlog: backlog.clamp(1, 4096),
            queue: SpinLock::new(VecDeque::new()),
            embryonic: AtomicU32::new(0),
        });
        self.stack.listeners.lock().insert(port, listener.clone());
        *state = SocketState::Listening(listener);
        Ok(())
    }

    /// A connection that has arrived, and where from: `accept`.
    pub fn accept(&self) -> Result<(Socket, Endpoint)> {
        if self.kind == Kind::Datagram {
            return Err(Errno::EOPNOTSUPP);
        }
        let state = self.state.lock();
        let SocketState::Listening(listener) = &*state else {
            return Err(Errno::EINVAL);
        };
        let connection = listener.queue.lock().pop_front().ok_or(Errno::EAGAIN)?;
        let peer = Endpoint {
            address: connection.quad.2,
            port: connection.quad.3,
        };
        Ok((Socket::accepted(self.stack.clone(), connection), peer))
    }

    /// Connect to `peer`. A stream returns `EINPROGRESS` at first and,
    /// called again, `EALREADY` until the handshake ends, then `Ok` (or
    /// how it failed). A datagram socket only remembers the peer.
    pub fn connect(&self, peer: Endpoint) -> Result<()> {
        let peer = to_this_host(peer);
        if !is_local(peer.address) {
            return Err(Errno::ENETUNREACH);
        }
        let mut state = self.state.lock();
        if self.kind == Kind::Datagram {
            let socket = match &*state {
                SocketState::Udp { socket, .. } => socket.clone(),
                SocketState::Fresh { bound: None } => self.bind_udp(Endpoint {
                    address: ANY,
                    port: 0,
                })?,
                _ => return Err(Errno::EINVAL),
            };
            *state = SocketState::Udp {
                socket,
                peer: Some(peer),
            };
            return Ok(());
        }
        match &*state {
            SocketState::Connected(connection) => {
                let tcb = connection.tcb.lock();
                return match (tcb.state, tcb.error) {
                    (_, Some(error)) => Err(error),
                    (State::SynSent, None) => Err(Errno::EALREADY),
                    _ => Err(Errno::EISCONN),
                };
            }
            SocketState::Fresh { .. } => {}
            _ => return Err(Errno::EINVAL),
        }
        let bound = match *state {
            SocketState::Fresh { bound } => bound,
            _ => None,
        };
        let local_port = match bound {
            Some(endpoint) => endpoint.port,
            None => self.stack.take_tcp_port(0)?,
        };
        let local_address = match bound {
            Some(endpoint) if endpoint.address != ANY => endpoint.address,
            _ => LOOPBACK,
        };
        let quad = (local_address, local_port, peer.address, peer.port);
        let now = self.stack.now();
        let (tcb, syn) = Tcb::connect(local_port, peer.port, self.stack.id(), MSS, now);
        let connection = Arc::new(Connection {
            quad,
            tcb: SpinLock::new(tcb),
            listener: SpinLock::new(None),
            owns_port: true,
        });
        let duplicate = self
            .stack
            .shard(&quad)
            .lock()
            .insert(quad, connection.clone())
            .is_some();
        if duplicate {
            return Err(Errno::EADDRINUSE);
        }
        *state = SocketState::Connected(connection);
        drop(state);
        self.stack
            .transmit(self.stack.encode_tcp(&quad, alloc::vec![syn]));
        // On loopback the handshake is over by now.
        self.connect_status().unwrap_or(Err(Errno::EINPROGRESS))
    }

    /// How a connection attempt went: `None` while it goes on.
    pub fn connect_status(&self) -> Option<Result<()>> {
        let state = self.state.lock();
        let SocketState::Connected(connection) = &*state else {
            return Some(Err(Errno::ENOTCONN));
        };
        let tcb = connection.tcb.lock();
        match (tcb.state, tcb.error) {
            (_, Some(error)) => Some(Err(error)),
            (State::SynSent, None) => None,
            _ => Some(Ok(())),
        }
    }

    fn connection(&self) -> Result<Arc<Connection>> {
        match &*self.state.lock() {
            SocketState::Connected(connection) => Ok(connection.clone()),
            _ => Err(Errno::ENOTCONN),
        }
    }

    /// Send on a connection, or to the connected peer of a datagram socket.
    pub fn send(&self, data: &[u8]) -> Result<usize> {
        if self.kind == Kind::Datagram {
            return self.send_to(data, None);
        }
        // Sending on a stream that is not connected is EPIPE, as on Linux.
        let connection = self.connection().map_err(|_| Errno::EPIPE)?;
        let now = self.stack.now();
        let (taken, out) = connection.tcb.lock().send(data, now)?;
        self.stack
            .transmit(self.stack.encode_tcp(&connection.quad, out));
        Ok(taken)
    }

    /// Receive from a connection: `EAGAIN` while more may come, 0 at the
    /// end. For a datagram socket, one datagram.
    pub fn recv(&self, buffer: &mut [u8]) -> Result<usize> {
        if self.kind == Kind::Datagram {
            return self.recv_from(buffer).map(|(len, _)| len);
        }
        let connection = self.connection()?;
        let (len, out) = connection.tcb.lock().recv(buffer)?;
        self.stack
            .transmit(self.stack.encode_tcp(&connection.quad, out));
        Ok(len)
    }

    /// Send one datagram to `peer`, or the connected peer.
    pub fn send_to(&self, data: &[u8], peer: Option<Endpoint>) -> Result<usize> {
        if self.kind == Kind::Stream {
            return if peer.is_some() {
                Err(Errno::EISCONN)
            } else {
                self.send(data)
            };
        }
        if data.len() > MAX_DATAGRAM {
            return Err(Errno::EMSGSIZE);
        }
        let mut state = self.state.lock();
        if let SocketState::Fresh { bound: None } = *state {
            let socket = self.bind_udp(Endpoint {
                address: ANY,
                port: 0,
            })?;
            *state = SocketState::Udp { socket, peer: None };
        }
        let SocketState::Udp {
            socket,
            peer: connected,
        } = &*state
        else {
            return Err(Errno::EINVAL);
        };
        let peer = to_this_host(peer.or(*connected).ok_or(Errno::EDESTADDRREQ)?);
        if !is_local(peer.address) {
            return Err(Errno::ENETUNREACH);
        }
        let source = if socket.local.address == ANY {
            LOOPBACK
        } else {
            socket.local.address
        };
        let datagram = Datagram {
            source_port: socket.local.port,
            destination_port: peer.port,
            payload: data.to_vec(),
        };
        let packet = Ipv4 {
            source,
            destination: peer.address,
            protocol: PROTOCOL_UDP,
            payload: datagram.encode(source, peer.address),
        }
        .encode(self.stack.id() as u16);
        drop(state);
        self.stack.transmit(alloc::vec![packet]);
        Ok(data.len())
    }

    /// One datagram and where it came from; a longer one is cut to fit.
    pub fn recv_from(&self, buffer: &mut [u8]) -> Result<(usize, Endpoint)> {
        let state = self.state.lock();
        let SocketState::Udp { socket, .. } = &*state else {
            return match self.kind {
                Kind::Stream => Err(Errno::EOPNOTSUPP),
                Kind::Datagram => Err(Errno::EAGAIN),
            };
        };
        let (from, payload) = socket.queue.lock().pop_front().ok_or(Errno::EAGAIN)?;
        let len = payload.len().min(buffer.len());
        buffer[..len].copy_from_slice(&payload[..len]);
        Ok((len, from))
    }

    /// Shut down sending (and receiving, which needs nothing here).
    pub fn shutdown(&self, write: bool) -> Result<()> {
        if self.kind == Kind::Datagram {
            return Ok(());
        }
        let connection = self.connection()?;
        if write {
            let now = self.stack.now();
            let out = connection.tcb.lock().shutdown(now);
            self.stack
                .transmit(self.stack.encode_tcp(&connection.quad, out));
        }
        Ok(())
    }

    /// The local address.
    pub fn local(&self) -> Endpoint {
        match &*self.state.lock() {
            SocketState::Fresh { bound } => bound.unwrap_or(Endpoint {
                address: ANY,
                port: 0,
            }),
            SocketState::Listening(listener) => Endpoint {
                address: ANY,
                port: listener.port,
            },
            SocketState::Connected(connection) => Endpoint {
                address: connection.quad.0,
                port: connection.quad.1,
            },
            SocketState::Udp { socket, .. } => socket.local,
            SocketState::Closed => Endpoint {
                address: ANY,
                port: 0,
            },
        }
    }

    /// The peer's address.
    pub fn peer(&self) -> Result<Endpoint> {
        match &*self.state.lock() {
            SocketState::Connected(connection) => Ok(Endpoint {
                address: connection.quad.2,
                port: connection.quad.3,
            }),
            SocketState::Udp {
                peer: Some(peer), ..
            } => Ok(*peer),
            _ => Err(Errno::ENOTCONN),
        }
    }

    pub fn readiness(&self) -> Readiness {
        match &*self.state.lock() {
            SocketState::Listening(listener) => Readiness {
                readable: !listener.queue.lock().is_empty(),
                ..Readiness::default()
            },
            SocketState::Connected(connection) => {
                let tcb = connection.tcb.lock();
                Readiness {
                    readable: tcb.readable(),
                    writable: tcb.writable() && tcb.state != State::SynSent,
                    hangup: tcb.finished(),
                }
            }
            SocketState::Udp { socket, .. } => Readiness {
                readable: !socket.queue.lock().is_empty(),
                writable: true,
                hangup: false,
            },
            SocketState::Fresh { .. } => Readiness {
                writable: self.kind == Kind::Datagram,
                ..Readiness::default()
            },
            SocketState::Closed => Readiness {
                hangup: true,
                ..Readiness::default()
            },
        }
    }
}

impl Drop for Socket {
    /// Closing: a connection says goodbye (and lives on in its table until
    /// it is over), a listener resets what it never accepted, ports go.
    fn drop(&mut self) {
        let state = core::mem::replace(&mut *self.state.lock(), SocketState::Closed);
        match state {
            SocketState::Fresh {
                bound: Some(endpoint),
            } if self.kind == Kind::Stream => {
                self.stack.release_tcp_port(endpoint.port);
            }
            SocketState::Listening(listener) => {
                self.stack.listeners.lock().remove(&listener.port);
                self.stack.release_tcp_port(listener.port);
                let waiting: Vec<Arc<Connection>> = listener.queue.lock().drain(..).collect();
                for connection in waiting {
                    let out = connection.tcb.lock().abort();
                    self.stack.forget(&connection);
                    self.stack
                        .transmit(self.stack.encode_tcp(&connection.quad, out));
                }
            }
            SocketState::Connected(connection) => {
                let now = self.stack.now();
                let (out, finished) = {
                    let mut tcb = connection.tcb.lock();
                    let out = tcb.shutdown(now);
                    tcb.release();
                    (out, tcb.finished())
                };
                self.stack
                    .transmit(self.stack.encode_tcp(&connection.quad, out));
                if finished || connection.tcb.lock().finished() {
                    self.stack.forget(&connection);
                }
            }
            SocketState::Udp { socket, .. } => {
                self.stack.udp.lock().remove(&socket.local.port);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
