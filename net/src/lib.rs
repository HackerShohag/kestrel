// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `kestrel-net`: the network stack. IPv4, IPv6, TCP, UDP and ICMP, in safe
//! Rust.
//!
//! - [`wire`]: packet formats and checksums; [`ether`]: Ethernet frames
//!   and ARP.
//! - [`tcp`]: a TCP connection as a state machine.
//! - [`raw`]: ICMP echo, raw sockets and ping sockets; [`packet`]:
//!   sockets that see whole frames.
//! - [`iface`]: interfaces on drivers' links, routes and ARP;
//!   [`device`]: the devices drivers register.
//! - [`ipconfig`]: the `ip=` boot option, and [`dhcp`] for it.
//! - [`Stack`]: loopback, the interfaces, the connection tables and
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
//! One socket can be IPv6 and IPv4 at once, as on Linux: an IPv6 socket
//! bound to `::` takes IPv4 traffic too, its peers seen as mapped
//! addresses, unless it is IPv6-only.
//!
//! Every [`Socket`] operation returns at once (`EAGAIN` and
//! `EINPROGRESS` where it would wait); the caller waits, told by
//! [`Hooks::changed`] when to look again.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

mod bytes;
pub mod device;
pub mod dhcp;
pub mod ether;
pub mod iface;
pub mod ipconfig;
pub mod packet;
pub mod raw;
pub mod reassembly;
pub mod tcp;
pub mod wire;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

pub use iface::{IfAddress, Interface, Link, Route, RxMode};
use tcp::{State, Tcb};
pub use wire::{Address, mapped, v4};
use wire::{Datagram, PROTOCOL_ICMP, PROTOCOL_ICMPV6, PROTOCOL_TCP, PROTOCOL_UDP, Packet, Segment};

/// `::`, any address.
pub const ANY: Address = [0; 16];
/// `0.0.0.0`, any IPv4 address.
pub const ANY4: Address = mapped([0; 4]);
pub const LOOPBACK: Address = mapped([127, 0, 0, 1]);
/// `::1`.
pub const LOOPBACK6: Address = {
    let mut address = [0; 16];
    address[15] = 1;
    address
};
/// The largest IPv4 packet, which loopback carries whole.
pub const MTU: usize = 65535;
/// TCP segment size on loopback.
pub const MSS: usize = 16384;
/// The largest UDP payload over IPv4.
pub const MAX_DATAGRAM: usize = MTU - 28;
/// The largest UDP payload over IPv6, whose length field leaves out the
/// fixed header.
pub const MAX_DATAGRAM6: usize = MTU - 8;
/// What holding a datagram costs besides its bytes, so that a buffer of
/// tiny datagrams cannot hold without end (Linux counts the `sk_buff`).
const DATAGRAM_OVERHEAD: usize = 256;
/// The buffers a datagram socket starts with (Linux's `rmem_default` and
/// `wmem_default`).
pub const DATAGRAM_BUFFER: usize = 212_992;
const EPHEMERAL: core::ops::RangeInclusive<u16> = 49152..=65535;

/// An address and a port.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Endpoint {
    pub address: Address,
    pub port: u16,
}

/// Whether `address` is on loopback, 127.0.0.0/8 or `::1`.
pub fn is_local(address: Address) -> bool {
    match v4(&address) {
        Some(v4) => v4[0] == 127,
        None => address == LOOPBACK6,
    }
}

/// How long a connection with `peer` lingers in `TIME_WAIT`: a second on
/// loopback, where nothing lingers in the network to be mistaken for the
/// next connection's, and Linux's minute elsewhere.
fn time_wait(peer: Address) -> Duration {
    if is_local(peer) {
        Duration::from_secs(1)
    } else {
        tcp::TIME_WAIT
    }
}

/// Whether `address` is `::` or `0.0.0.0`.
pub fn is_any(address: Address) -> bool {
    address == ANY || address == ANY4
}

/// A destination of 0.0.0.0 (or `::`) is this host, as Linux has it.
fn to_this_host(peer: Endpoint) -> Endpoint {
    match peer.address {
        ANY => Endpoint {
            address: LOOPBACK6,
            ..peer
        },
        ANY4 => Endpoint {
            address: LOOPBACK,
            ..peer
        },
        _ => peer,
    }
}

/// What a listener or UDP port takes: packets for its address, or for
/// either family's addresses when it is bound to any.
#[derive(Clone, Copy, Debug)]
struct Accepts {
    address: Address,
    v4: bool,
    v6: bool,
}

impl Accepts {
    fn takes(&self, destination: &Address) -> bool {
        if is_any(self.address) {
            if v4(destination).is_some() {
                self.v4
            } else {
                self.v6
            }
        } else {
            *destination == self.address
        }
    }

    /// Whether some packet could be for both.
    fn overlaps(&self, other: &Accepts) -> bool {
        let families = |one: &Accepts| {
            if is_any(one.address) {
                (one.v4, one.v6)
            } else {
                let v4 = v4(&one.address).is_some();
                (v4, !v4)
            }
        };
        let (one, two) = (families(self), families(other));
        (one.0 && two.0 || one.1 && two.1)
            && (is_any(self.address) || is_any(other.address) || self.address == other.address)
    }
}

/// What the stack needs from the kernel.
#[derive(Clone, Copy)]
pub struct Hooks {
    /// The time, for timers.
    pub now: fn() -> Duration,
    /// The readiness of the socket with this key ([`Socket::key`],
    /// [`packet::PacketSocket::key`]) may have changed, or, with key 0, of
    /// any: waiters look again.
    pub changed: fn(usize),
    /// [`Stack::timers_due`] is earlier now: whoever runs the timers then
    /// looks at it again.
    pub timer_armed: fn(),
}

/// A key for a socket, by which those who wait for it hear of its changes.
/// Even, and never 0.
fn new_key() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(2);
    NEXT.fetch_add(2, Ordering::Relaxed)
}

/// Local address and port, remote address and port.
type Quad = (Address, u16, Address, u16);

/// A packet on its way out, and the interface it has to take, of a socket
/// bound to one, or 0.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Out {
    pub(crate) packet: Vec<u8>,
    pub(crate) device: u32,
}

/// Whether a socket bound to the interface `device` (0: to none) has to do
/// with what came from `from`.
fn on_device(device: u32, from: u32) -> bool {
    device == 0 || device == from
}

/// A connection in `TIME_WAIT` a new one replaces, and the sequence
/// number the new one starts at.
type TakenOver = (Arc<Connection>, u32);

struct Connection {
    quad: Quad,
    /// Its socket's: that of the one that connected, or, for one that is
    /// accepted, of the socket `accept` makes for it.
    key: usize,
    tcb: SpinLock<Tcb>,
    /// The listener whose accept queue it joins once established.
    listener: SpinLock<Option<Weak<Listener>>>,
    /// Its claim on its local port: its own when it connected, a share of
    /// the listener's when it was accepted.
    claim: u64,
    /// The interface it is bound to, or 0.
    device: AtomicU32,
}

/// One user of a TCP port: a bound or listening socket, or a connection.
#[derive(Clone, Copy, Debug)]
struct Claim {
    id: u64,
    /// A port `connect` picked, which connections to other peers may
    /// share once no port is free (Linux's `__inet_hash_connect`).
    connecting: bool,
    /// `SO_REUSEADDR`.
    reuse: bool,
    listening: bool,
}

/// Linux's `inet_bind_conflict`: a new user of a port conflicts with one
/// already there unless both have `SO_REUSEADDR` and the other is not
/// listening. (Linux also lets sockets bound to different addresses
/// share a port; Kestrel does not yet.)
fn conflicts(reuse: bool, other: &Claim) -> bool {
    !(reuse && other.reuse && !other.listening)
}

struct Listener {
    port: u16,
    key: usize,
    claim: u64,
    reuse: bool,
    /// The options its connections start with.
    options: SpinLock<tcp::Options>,
    accepts: Accepts,
    /// The interface it is bound to, or 0.
    device: AtomicU32,
    /// The family of the sockets it hands out.
    family: Family,
    backlog: usize,
    queue: SpinLock<VecDeque<Arc<Connection>>>,
    /// Connections in the handshake that will join the queue.
    embryonic: AtomicU32,
}

struct Udp {
    local: Endpoint,
    key: usize,
    accepts: Accepts,
    /// Datagrams, and what they take of the buffer.
    queue: SpinLock<(Datagrams, usize)>,
    /// `SO_RCVBUF`.
    rcv_buf: AtomicUsize,
    /// `SO_REUSEADDR`.
    reuse: AtomicBool,
    /// The interface it is bound to, or 0.
    device: AtomicU32,
    /// Who it is connected to: it takes nothing from others.
    peer: SpinLock<Option<Endpoint>>,
}

/// The UDP sockets, or ping sockets, of each port.
type Ports = BTreeMap<u16, Vec<Arc<Udp>>>;

/// Datagrams waiting to be read, with where they came from.
type Datagrams = VecDeque<(Endpoint, Vec<u8>)>;

impl Udp {
    /// Whether it takes a datagram from `from` to `destination` that came
    /// by the interface `device`, and how well it fits: a socket with the
    /// address first, then one with the peer, then one with the interface
    /// (Linux's `compute_score`).
    fn fits(&self, from: &Endpoint, destination: &Address, device: u32) -> Option<u32> {
        let bound = self.device.load(Ordering::Relaxed);
        let peer = *self.peer.lock();
        if !self.accepts.takes(destination)
            || !on_device(bound, device)
            || peer.is_some_and(|peer| peer != *from)
        {
            return None;
        }
        Some(
            u32::from(!is_any(self.accepts.address)) * 4
                + u32::from(peer.is_some()) * 2
                + u32::from(bound != 0),
        )
    }

    /// Linux's `udp_lib_lport_inuse`: `self` and a new socket cannot share
    /// the port, unless both have `SO_REUSEADDR`, they are bound to
    /// different interfaces or no packet could be for both.
    fn conflicts(&self, reuse: bool, device: u32, accepts: &Accepts) -> bool {
        let bound = self.device.load(Ordering::Relaxed);
        !(reuse && self.reuse.load(Ordering::Relaxed))
            && (bound == 0 || device == 0 || bound == device)
            && self.accepts.overlaps(accepts)
    }

    /// Queue a datagram, if the buffer has room. It takes its length and
    /// an allowance for what holding it costs; one always fits in an
    /// empty buffer, as on Linux.
    fn deliver(&self, from: Endpoint, payload: Vec<u8>) {
        let cost = payload.len() + DATAGRAM_OVERHEAD;
        let mut queue = self.queue.lock();
        let (datagrams, held) = &mut *queue;
        if *held == 0 || *held + cost <= self.rcv_buf.load(Ordering::Relaxed) {
            datagrams.push_back((from, payload));
            *held += cost;
        }
    }
}

/// The stack: tables of connections, listeners, UDP ports, ping
/// identifiers and raw sockets.
pub struct Stack {
    shards: Vec<SpinLock<BTreeMap<Quad, Arc<Connection>>>>,
    listeners: SpinLock<BTreeMap<u16, Arc<Listener>>>,
    udp: SpinLock<Ports>,
    /// Ping sockets, by the identifier of their echo requests.
    ping: SpinLock<Ports>,
    raw: SpinLock<BTreeMap<u32, Arc<raw::Raw>>>,
    next_raw: AtomicU32,
    /// Packet sockets.
    taps: Arc<packet::Taps>,
    /// When [`Stack::run_timers`] is to run next, in nanoseconds;
    /// `u64::MAX` if nothing is due. What asked for it may be over by then
    /// (most of what TCP sends is acknowledged in time): it stays, so that
    /// a stream of packets does not move it for each one.
    timers_due: AtomicU64,
    /// Whether loopback is up: a stack made for a new network namespace
    /// starts with it down, as on Linux, and reaches nothing then.
    up: AtomicBool,
    /// Interfaces other than loopback, and the routes through them.
    interfaces: SpinLock<Vec<Arc<Interface>>>,
    routes: SpinLock<Vec<Route>>,
    /// TCP ports in use: bound, listening, or the local port of an outgoing
    /// connection.
    tcp_ports: SpinLock<BTreeMap<u16, Vec<Claim>>>,
    next_claim: AtomicU64,
    /// IPv4 packets that arrived in pieces, being put together.
    reassembly: SpinLock<reassembly::Reassembly>,
    next_port: AtomicU32,
    /// The ephemeral ports, `low << 16 | high` (Linux's
    /// `net.ipv4.ip_local_port_range`).
    port_range: AtomicU32,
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
            ping: SpinLock::new(BTreeMap::new()),
            raw: SpinLock::new(BTreeMap::new()),
            next_raw: AtomicU32::new(0),
            taps: Arc::new(packet::Taps::new(hooks.changed)),
            up: AtomicBool::new(true),
            interfaces: SpinLock::new(Vec::new()),
            routes: SpinLock::new(Vec::new()),
            tcp_ports: SpinLock::new(BTreeMap::new()),
            next_claim: AtomicU64::new(1),
            timers_due: AtomicU64::new(u64::MAX),
            reassembly: SpinLock::new(reassembly::Reassembly::new()),
            next_port: AtomicU32::new(u32::from(*EPHEMERAL.start())),
            port_range: AtomicU32::new(
                u32::from(*EPHEMERAL.start()) << 16 | u32::from(*EPHEMERAL.end()),
            ),
            next_id: AtomicU32::new(0x1234_5678),
            hooks,
        })
    }

    fn now(&self) -> Duration {
        (self.hooks.now)()
    }

    /// Whether loopback is up (`IFF_UP`).
    pub fn is_up(&self) -> bool {
        self.up.load(Ordering::Acquire)
    }

    /// Bring loopback up or down. Down, nothing is sent or received.
    pub fn set_up(&self, up: bool) {
        self.up.store(up, Ordering::Release);
    }

    fn shard(&self, quad: &Quad) -> &SpinLock<BTreeMap<Quad, Arc<Connection>>> {
        // The ports spread connections; addresses on loopback differ little.
        let hash = (u32::from(quad.1) * 31 + u32::from(quad.3))
            ^ u32::from_be_bytes([quad.2[12], quad.2[13], quad.2[14], quad.2[15]]);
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

    /// The ephemeral ports `connect` and an unbound `listen` or `sendto`
    /// pick from: Linux's `ip_local_port_range`, an inclusive range.
    pub fn set_local_port_range(&self, low: u16, high: u16) -> Result<()> {
        if low == 0 || low > high {
            return Err(Errno::EINVAL);
        }
        self.port_range
            .store(u32::from(low) << 16 | u32::from(high), Ordering::Relaxed);
        Ok(())
    }

    pub fn local_port_range(&self) -> (u16, u16) {
        let range = self.port_range.load(Ordering::Relaxed);
        ((range >> 16) as u16, range as u16)
    }

    /// The next ephemeral port to try, of `count`.
    fn next_ephemeral(&self) -> (u16, u32) {
        let (low, high) = self.local_port_range();
        let count = u32::from(high - low) + 1;
        let offset = self.next_port.fetch_add(1, Ordering::Relaxed) % count;
        (low + offset as u16, count)
    }

    /// Claim `port` for TCP, or a free ephemeral port when 0: the port and
    /// the claim.
    fn take_tcp_port(&self, port: u16, reuse: bool) -> Result<(u16, u64)> {
        let claim = Claim {
            id: self.next_claim.fetch_add(1, Ordering::Relaxed),
            reuse,
            connecting: false,
            listening: false,
        };
        let mut ports = self.tcp_ports.lock();
        if port != 0 {
            let users = ports.entry(port).or_default();
            if users.iter().any(|other| conflicts(reuse, other)) {
                return Err(Errno::EADDRINUSE);
            }
            users.push(claim);
            return Ok((port, claim.id));
        }
        let (_, count) = self.next_ephemeral();
        for _ in 0..count {
            let (port, _) = self.next_ephemeral();
            if let alloc::collections::btree_map::Entry::Vacant(free) = ports.entry(port) {
                free.insert(alloc::vec![claim]);
                return Ok((port, claim.id));
            }
        }
        Err(Errno::EADDRNOTAVAIL)
    }

    /// A local port for a connection from `local` to `peer`: a free one,
    /// else, as Linux does, one other connections picked whose quad with
    /// `peer` is free, or held by a connection in `TIME_WAIT` that
    /// `tw_reuse` lets this one take over. The port, the claim, and that
    /// connection with the sequence number to start past it.
    fn take_connect_port(
        &self,
        local: Address,
        peer: Endpoint,
        reuse: bool,
        tw_reuse: u8,
    ) -> Result<(u16, u64, Option<TakenOver>)> {
        let claim = Claim {
            id: self.next_claim.fetch_add(1, Ordering::Relaxed),
            reuse,
            connecting: true,
            listening: false,
        };
        let now = self.now();
        let mut ports = self.tcp_ports.lock();
        let (_, count) = self.next_ephemeral();
        for _ in 0..count {
            let (port, _) = self.next_ephemeral();
            if let alloc::collections::btree_map::Entry::Vacant(free) = ports.entry(port) {
                free.insert(alloc::vec![claim]);
                return Ok((port, claim.id, None));
            }
        }
        for _ in 0..count {
            let (port, _) = self.next_ephemeral();
            let users = ports.get_mut(&port).expect("every port is taken");
            if !users.iter().all(|other| other.connecting) {
                continue;
            }
            let quad = (local, port, peer.address, peer.port);
            let taken_over = match self.shard(&quad).lock().get(&quad) {
                None => None,
                Some(there) => {
                    let tcb = there.tcb.lock();
                    match tcb.time_wait_successor(tw_reuse, is_local(peer.address), false, now) {
                        Some(iss) => Some((there.clone(), iss)),
                        None => continue,
                    }
                }
            };
            users.push(claim);
            return Ok((port, claim.id, taken_over));
        }
        Err(Errno::EADDRNOTAVAIL)
    }

    /// A claim on `port` for a connection a listener accepted, which uses
    /// the listener's port as it is.
    fn share_tcp_port(&self, port: u16, reuse: bool) -> u64 {
        let id = self.next_claim.fetch_add(1, Ordering::Relaxed);
        self.tcp_ports.lock().entry(port).or_default().push(Claim {
            id,
            reuse,
            connecting: false,
            listening: false,
        });
        id
    }

    /// The claim `id` on `port` starts listening, if no other user of the
    /// port is in the way.
    fn listen_on(&self, port: u16, id: u64) -> Result<()> {
        let mut ports = self.tcp_ports.lock();
        let users = ports.get_mut(&port).ok_or(Errno::EINVAL)?;
        let reuse = users
            .iter()
            .find(|claim| claim.id == id)
            .ok_or(Errno::EINVAL)?
            .reuse;
        if users
            .iter()
            .any(|other| other.id != id && conflicts(reuse, other))
        {
            return Err(Errno::EADDRINUSE);
        }
        for claim in users.iter_mut().filter(|claim| claim.id == id) {
            claim.listening = true;
        }
        Ok(())
    }

    fn release_tcp_port(&self, port: u16, id: u64) {
        let mut ports = self.tcp_ports.lock();
        if let Some(users) = ports.get_mut(&port) {
            users.retain(|claim| claim.id != id);
            if users.is_empty() {
                ports.remove(&port);
            }
        }
    }

    /// Something of the socket with this key changed.
    fn tell(&self, key: usize) {
        (self.hooks.changed)(key);
    }

    /// Something is to happen at `due`: see that the timers run then.
    fn arm(&self, due: Option<Duration>) {
        let due = due.map_or(u64::MAX, |due| due.as_nanos() as u64);
        if due < self.timers_due.fetch_min(due, Ordering::SeqCst) {
            (self.hooks.timer_armed)();
        }
    }

    /// When to call [`Stack::run_timers`] next, if anything is due.
    pub fn timers_due(&self) -> Option<Duration> {
        let due = self.timers_due.load(Ordering::SeqCst);
        (due != u64::MAX).then(|| Duration::from_nanos(due))
    }

    /// The packets for what `connection` sends. Every operation on a
    /// connection ends here, whether it sends or not: it may have started
    /// a timer.
    fn encode_for(&self, connection: &Connection, segments: Vec<Segment>) -> Vec<Out> {
        let due = connection.tcb.lock().deadline();
        self.arm(due);
        let device = connection.device.load(Ordering::Relaxed);
        self.encode_tcp(&connection.quad, device, segments)
    }

    fn encode_tcp(&self, quad: &Quad, device: u32, segments: Vec<Segment>) -> Vec<Out> {
        segments
            .into_iter()
            .map(|segment| Out {
                device,
                packet: Packet {
                    source: quad.0,
                    destination: quad.2,
                    protocol: PROTOCOL_TCP,
                    ecn: segment.ecn,
                    payload: segment.encode(quad.0, quad.2),
                }
                .encode(self.id() as u16),
            })
            .collect()
    }

    /// Send packets: out of their interfaces, or, for this host, to its
    /// own input, with whatever they cause in turn, to completion.
    fn transmit(&self, packets: Vec<Out>) {
        if packets.is_empty() {
            return;
        }
        let mut queue: VecDeque<Out> = self.output(packets).into();
        while let Some(Out { packet, device }) = queue.pop_front() {
            self.taps.loops_packet(&packet);
            // As Linux, one from a socket bound to an interface counts as
            // come from there.
            let from = if device == 0 {
                iface::LOOPBACK_INDEX
            } else {
                device
            };
            let replies = self.receive(&packet, from);
            queue.extend(self.output(replies));
        }
    }

    /// A packet arrived over loopback, from a packet socket.
    pub(crate) fn receive_loopback(&self, packet: &[u8]) {
        let replies = self.receive(packet, iface::LOOPBACK_INDEX);
        self.transmit(replies);
    }

    /// A packet for this host arrived by the interface `from`: what it
    /// sends back.
    fn receive(&self, packet: &[u8], from: u32) -> Vec<Out> {
        let Some(ip) = Packet::decode(packet) else {
            return self.reassemble(packet, from);
        };
        if !self.takes_destination(ip.destination) {
            return Vec::new();
        }
        self.raw_input(&ip, packet, from);
        match ip.protocol {
            PROTOCOL_TCP => self.tcp_input(&ip, from),
            PROTOCOL_UDP => {
                self.udp_input(&ip, from);
                Vec::new()
            }
            PROTOCOL_ICMP if ip.is_v4() => self.icmp_input(&ip, from),
            PROTOCOL_ICMPV6 if !ip.is_v4() => self.icmp_input(&ip, from),
            _ => Vec::new(),
        }
    }

    /// A piece of an IPv4 packet for this host arrived: once the packet
    /// is whole, it is received as if it had come so.
    fn reassemble(&self, packet: &[u8], from: u32) -> Vec<Out> {
        let Some(fragment) = wire::Fragment::decode(packet) else {
            return Vec::new();
        };
        if !self.takes_destination(mapped(fragment.key.1)) {
            return Vec::new();
        }
        let now = self.now();
        let whole = self.reassembly.lock().insert(fragment, now);
        match whole {
            Some(whole) => self.receive(&whole, from),
            None => {
                // The piece may have started a packet, and its timer.
                (self.hooks.timer_armed)();
                Vec::new()
            }
        }
    }

    /// ICMP "fragment reassembly time exceeded" (type 11, code 1) to the
    /// sender of each packet whose pieces ran out of time, quoting its
    /// first piece's header and first 8 bytes.
    fn reassembly_timeouts(&self, now: Duration) -> Vec<Out> {
        let quoted = self.reassembly.lock().expire(now);
        quoted
            .into_iter()
            .map(|quote| {
                let source = mapped(quote[16..20].try_into().expect("an IPv4 header"));
                let destination = mapped(quote[12..16].try_into().expect("an IPv4 header"));
                let mut message = alloc::vec![11, 1, 0, 0, 0, 0, 0, 0];
                message.extend_from_slice(&quote);
                let sum = wire::checksum(&[&message]);
                message[2..4].copy_from_slice(&sum.to_be_bytes());
                let packet = Packet {
                    source,
                    destination,
                    protocol: PROTOCOL_ICMP,
                    ecn: crate::wire::NOT_ECT,
                    payload: message,
                }
                .encode(self.id() as u16);
                Out { packet, device: 0 }
            })
            .collect()
    }

    fn tcp_input(&self, ip: &Packet, from: u32) -> Vec<Out> {
        let Some(mut segment) = Segment::decode(&ip.payload, ip.source, ip.destination) else {
            return Vec::new();
        };
        segment.ecn = ip.ecn;
        let now = self.now();
        let quad = (
            ip.destination,
            segment.destination_port,
            ip.source,
            segment.source_port,
        );
        let found = self
            .shard(&quad)
            .lock()
            .get(&quad)
            .filter(|connection| on_device(connection.device.load(Ordering::Relaxed), from))
            .cloned();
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
            self.tell(connection.key);
            return self.encode_for(&connection, out);
        }
        let opening = segment.has(wire::SYN) && !segment.has(wire::ACK);
        let listener = self
            .listeners
            .lock()
            .get(&segment.destination_port)
            .filter(|listener| listener.accepts.takes(&ip.destination))
            .filter(|listener| on_device(listener.device.load(Ordering::Relaxed), from))
            .cloned();
        if let (true, Some(listener)) = (opening, listener) {
            let waiting =
                listener.queue.lock().len() + listener.embryonic.load(Ordering::Relaxed) as usize;
            if waiting >= listener.backlog {
                // A full backlog drops the SYN; the peer tries again.
                return Vec::new();
            }
            let device = listener.device.load(Ordering::Relaxed);
            let mss = self.mss_for(ip.source, device);
            let options = *listener.options.lock();
            let (mut tcb, syn_ack) = Tcb::accept(
                segment.destination_port,
                &segment,
                self.id(),
                mss,
                &options,
                now,
            );
            tcb.set_time_wait(time_wait(ip.source));
            let claim = self.share_tcp_port(listener.port, listener.reuse);
            let due = tcb.deadline();
            let connection = Arc::new(Connection {
                quad,
                key: new_key(),
                tcb: SpinLock::new(tcb),
                listener: SpinLock::new(Some(Arc::downgrade(&listener))),
                claim,
                device: AtomicU32::new(device),
            });
            listener.embryonic.fetch_add(1, Ordering::Relaxed);
            self.shard(&quad).lock().insert(quad, connection);
            self.arm(due);
            return self.encode_tcp(&quad, device, alloc::vec![syn_ack]);
        }
        let reply = (
            ip.destination,
            segment.destination_port,
            ip.source,
            segment.source_port,
        );
        self.encode_tcp(&reply, 0, Tcb::reset_for(&segment).into_iter().collect())
    }

    /// A connection finished its handshake: into its listener's queue.
    fn join_queue(&self, connection: &Arc<Connection>) {
        let Some(listener) = connection.listener.lock().take() else {
            return;
        };
        if let Some(listener) = listener.upgrade() {
            listener.embryonic.fetch_sub(1, Ordering::Relaxed);
            listener.queue.lock().push_back(connection.clone());
            self.tell(listener.key);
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
        if removed {
            self.release_tcp_port(connection.quad.1, connection.claim);
        }
    }

    fn udp_input(&self, ip: &Packet, device: u32) {
        let Some(datagram) = Datagram::decode(&ip.payload, ip.source, ip.destination) else {
            return;
        };
        let from = Endpoint {
            address: ip.source,
            port: datagram.source_port,
        };
        let all = self.is_broadcast(ip.destination);
        let port = datagram.destination_port;
        for socket in takers(&self.udp, port, &from, &ip.destination, device, all) {
            socket.deliver(from, datagram.payload.clone());
            self.tell(socket.key);
        }
    }

    /// Run every connection's timers. Returns when to run them next.
    pub fn run_timers(&self) -> Option<Duration> {
        let now = self.now();
        let mut next: Option<Duration> = None;
        let mut packets = Vec::new();
        // What is started from here on may be missed below, and sets this
        // again.
        self.timers_due.store(u64::MAX, Ordering::SeqCst);
        for shard in &self.shards {
            let connections: Vec<Arc<Connection>> = shard.lock().values().cloned().collect();
            for connection in connections {
                let (out, changed, finished, deadline) = {
                    let mut tcb = connection.tcb.lock();
                    let before = (tcb.state, tcb.error);
                    let out = tcb.timer(now);
                    let changed = (tcb.state, tcb.error) != before;
                    (out, changed, tcb.finished(), tcb.deadline())
                };
                let device = connection.device.load(Ordering::Relaxed);
                packets.extend(self.encode_tcp(&connection.quad, device, out));
                if finished {
                    self.forget(&connection);
                }
                if changed || finished {
                    self.tell(connection.key);
                }
                if let Some(deadline) = deadline {
                    next = Some(next.map_or(deadline, |next| next.min(deadline)));
                }
            }
        }
        packets.extend(self.reassembly_timeouts(now));
        self.transmit(packets);
        let reassembly = self.reassembly.lock().deadline();
        for due in [self.run_arp_timers(), reassembly].into_iter().flatten() {
            next = Some(next.map_or(due, |next| next.min(due)));
        }
        let due = next.map_or(u64::MAX, |next| next.as_nanos() as u64);
        self.timers_due.fetch_min(due, Ordering::SeqCst);
        self.timers_due()
    }
}

/// The sockets of `ports` at `port` that take a datagram from `from` to
/// `destination`: all of them for a broadcast, else the one that fits
/// best, of these the latest.
fn takers(
    ports: &SpinLock<Ports>,
    port: u16,
    from: &Endpoint,
    destination: &Address,
    device: u32,
    all: bool,
) -> Vec<Arc<Udp>> {
    let ports = ports.lock();
    let fitting = ports.get(&port).into_iter().flatten().filter_map(|socket| {
        let fit = socket.fits(from, destination, device)?;
        Some((fit, socket))
    });
    if all {
        return fitting.map(|(_, socket)| socket.clone()).collect();
    }
    fitting
        .max_by_key(|(fit, _)| *fit)
        .map(|(_, socket)| socket.clone())
        .into_iter()
        .collect()
}

/// The address family a socket was made in: `AF_INET` or `AF_INET6`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Family {
    V4,
    V6,
}

/// Stream (TCP), datagram (UDP), ping (ICMP echo) or raw (an IP
/// protocol).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Stream,
    Datagram,
    Ping,
    Raw(u8),
}

impl Kind {
    pub fn is_stream(self) -> bool {
        self == Kind::Stream
    }
}

enum SocketState {
    Fresh {
        bound: Option<Endpoint>,
    },
    Listening(Arc<Listener>),
    Connected(Arc<Connection>),
    /// A UDP port or a ping identifier.
    Udp(Arc<Udp>),
    Raw(Arc<raw::Raw>),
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
    /// What its changes are announced under, whatever becomes of it.
    key: usize,
    kind: Kind,
    /// `AF_INET6`, until `IPV6_ADDRFORM` makes it `AF_INET`.
    v6: AtomicBool,
    v6_only: AtomicBool,
    state: SpinLock<SocketState>,
    /// A UDP datagram sent in parts with `MSG_MORE`: where to, and what so
    /// far.
    pending: SpinLock<Option<(Option<Endpoint>, Vec<u8>)>>,
    /// `SO_REUSEADDR`.
    reuse: AtomicBool,
    /// `SO_BROADCAST`.
    broadcast: AtomicBool,
    /// The interface it is bound to (`SO_BINDTODEVICE`), or 0.
    device: AtomicU32,
    /// The claim on the port a stream is bound to, until a listener or a
    /// connection takes it over.
    claim: SpinLock<Option<u64>>,
    /// The options a stream's connection starts with; of a datagram
    /// socket, its buffer sizes.
    options: SpinLock<tcp::Options>,
}

impl Socket {
    /// A socket. A raw one takes packets from now on.
    pub fn new(stack: Arc<Stack>, family: Family, kind: Kind) -> Socket {
        let state = match kind {
            Kind::Raw(protocol) => SocketState::Raw(stack.new_raw(family, protocol)),
            _ => SocketState::Fresh { bound: None },
        };
        let key = match &state {
            SocketState::Raw(raw) => raw.key,
            _ => new_key(),
        };
        let options = if kind == Kind::Stream {
            tcp::Options::default()
        } else {
            tcp::Options {
                rcv_buf: DATAGRAM_BUFFER,
                snd_buf: DATAGRAM_BUFFER,
                ..tcp::Options::default()
            }
        };
        Socket {
            stack,
            key,
            kind,
            v6: AtomicBool::new(family == Family::V6),
            v6_only: AtomicBool::new(false),
            state: SpinLock::new(state),
            pending: SpinLock::new(None),
            reuse: AtomicBool::new(false),
            broadcast: AtomicBool::new(false),
            device: AtomicU32::new(0),
            claim: SpinLock::new(None),
            options: SpinLock::new(options),
        }
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// What its changes are announced under ([`Hooks::changed`]).
    pub fn key(&self) -> usize {
        self.key
    }

    pub fn family(&self) -> Family {
        if self.v6.load(Ordering::Relaxed) {
            Family::V6
        } else {
            Family::V4
        }
    }

    pub fn v6_only(&self) -> bool {
        self.v6_only.load(Ordering::Relaxed)
    }

    /// Whether it only uses its own family's addresses: IPv6-only, or a
    /// ping or raw socket, whose protocol is the family's.
    fn one_family(&self) -> bool {
        self.v6_only() || matches!(self.kind, Kind::Ping | Kind::Raw(_))
    }

    /// `IP_HDRINCL`, of a raw IPv4 socket.
    pub fn header_included(&self) -> Option<bool> {
        match &*self.state.lock() {
            SocketState::Raw(raw) if raw.family == Family::V4 => {
                Some(raw.header_included.load(Ordering::Relaxed))
            }
            _ => None,
        }
    }

    pub fn set_header_included(&self, on: bool) -> Result<()> {
        match &*self.state.lock() {
            SocketState::Raw(raw) if raw.family == Family::V4 => {
                raw.header_included.store(on, Ordering::Relaxed);
                Ok(())
            }
            _ => Err(Errno::ENOPROTOOPT),
        }
    }

    /// The ICMP types a raw ICMP socket blocks (`ICMP_FILTER` is the first
    /// word, `ICMP6_FILTER` all of them).
    pub fn icmp_filter(&self) -> Option<[u32; 8]> {
        match &*self.state.lock() {
            SocketState::Raw(raw) if raw.filters() => Some(*raw.blocked.lock()),
            _ => None,
        }
    }

    pub fn set_icmp_filter(&self, blocked: [u32; 8]) -> Result<()> {
        match &*self.state.lock() {
            SocketState::Raw(raw) if raw.filters() => {
                *raw.blocked.lock() = blocked;
                Ok(())
            }
            _ => Err(Errno::EOPNOTSUPP),
        }
    }

    /// The table of ports a datagram or ping socket takes one from.
    fn ports(&self) -> &SpinLock<Ports> {
        if self.kind == Kind::Ping {
            &self.stack.ping
        } else {
            &self.stack.udp
        }
    }

    /// `IPV6_V6ONLY`: only before the socket has an address.
    pub fn set_v6_only(&self, on: bool) -> Result<()> {
        if self.family() != Family::V6 {
            return Err(Errno::ENOPROTOOPT);
        }
        if !matches!(*self.state.lock(), SocketState::Fresh { bound: None }) {
            return Err(Errno::EINVAL);
        }
        self.v6_only.store(on, Ordering::Relaxed);
        Ok(())
    }

    /// `IPV6_ADDRFORM`: an IPv6 socket whose peer is an IPv4 address
    /// becomes an IPv4 socket. A stream has to be connected.
    pub fn make_v4(&self) -> Result<()> {
        if self.family() != Family::V6 {
            return Err(Errno::EINVAL);
        }
        let state = self.state.lock();
        let peer = match &*state {
            SocketState::Connected(connection) => connection.quad.2,
            SocketState::Udp(socket) => socket.peer.lock().ok_or(Errno::ENOTCONN)?.address,
            _ => return Err(Errno::ENOTCONN),
        };
        if v4(&peer).is_none() {
            return Err(Errno::EADDRNOTAVAIL);
        }
        self.v6.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// Any address of the socket's family.
    fn any(&self) -> Address {
        match self.family() {
            Family::V4 => ANY4,
            Family::V6 => ANY,
        }
    }

    /// An address of the other family, or IPv4 on an IPv6-only socket, is
    /// not the socket's to use.
    fn check_family(&self, address: Address) -> Result<()> {
        match (self.family(), v4(&address).is_some()) {
            (Family::V4, false) => Err(Errno::EAFNOSUPPORT),
            (Family::V6, true) if self.one_family() && address != ANY4 => Err(Errno::ENETUNREACH),
            _ => Ok(()),
        }
    }

    /// What a socket bound to `address` takes.
    fn accepts(&self, address: Address) -> Accepts {
        let v6 = self.family() == Family::V6;
        Accepts {
            address,
            v4: !v6 || !self.one_family(),
            v6,
        }
    }

    /// A socket for a connection `listener` accepted: it has the
    /// listener's options, as Linux's copy of the listening socket has.
    fn accepted(stack: Arc<Stack>, connection: Arc<Connection>, listener: &Listener) -> Socket {
        Socket {
            stack,
            key: connection.key,
            kind: Kind::Stream,
            v6: AtomicBool::new(listener.family == Family::V6),
            v6_only: AtomicBool::new(false),
            state: SpinLock::new(SocketState::Connected(connection)),
            pending: SpinLock::new(None),
            reuse: AtomicBool::new(listener.reuse),
            broadcast: AtomicBool::new(false),
            device: AtomicU32::new(listener.device.load(Ordering::Relaxed)),
            claim: SpinLock::new(None),
            options: SpinLock::new(*listener.options.lock()),
        }
    }

    /// Give the socket a local address: `bind`. Port 0 picks one.
    pub fn bind(&self, endpoint: Endpoint) -> Result<()> {
        self.check_family(endpoint.address)
            .map_err(|error| match error {
                Errno::ENETUNREACH => Errno::EINVAL,
                error => error,
            })?;
        if !is_any(endpoint.address)
            && !self.stack.is_own(endpoint.address)
            && (self.kind.is_stream() || !self.stack.is_broadcast(endpoint.address))
        {
            return Err(Errno::EADDRNOTAVAIL);
        }
        let mut state = self.state.lock();
        if let SocketState::Raw(raw) = &*state {
            raw.filter.lock().0 = endpoint.address;
            return Ok(());
        }
        let SocketState::Fresh { bound: None } = *state else {
            return Err(Errno::EINVAL);
        };
        match self.kind {
            Kind::Raw(_) => return Err(Errno::EINVAL),
            Kind::Stream => {
                let reuse = self.reuse.load(Ordering::Relaxed);
                let (port, claim) = self.stack.take_tcp_port(endpoint.port, reuse)?;
                *self.claim.lock() = Some(claim);
                *state = SocketState::Fresh {
                    bound: Some(Endpoint { port, ..endpoint }),
                };
            }
            Kind::Datagram | Kind::Ping => {
                let socket = self.bind_udp(endpoint)?;
                *state = SocketState::Udp(socket);
            }
        }
        Ok(())
    }

    fn bind_udp(&self, endpoint: Endpoint) -> Result<Arc<Udp>> {
        let accepts = self.accepts(endpoint.address);
        let reuse = self.reuse.load(Ordering::Relaxed);
        let device = self.device();
        let mut table = self.ports().lock();
        let port = if endpoint.port != 0 {
            let users = table.get(&endpoint.port).into_iter().flatten();
            if users
                .into_iter()
                .any(|other| other.conflicts(reuse, device, &accepts))
            {
                return Err(Errno::EADDRINUSE);
            }
            endpoint.port
        } else {
            let (_, count) = self.stack.next_ephemeral();
            (0..count)
                .map(|_| self.stack.next_ephemeral().0)
                .find(|port| !table.contains_key(port))
                .ok_or(Errno::EADDRNOTAVAIL)?
        };
        let socket = Arc::new(Udp {
            local: Endpoint { port, ..endpoint },
            key: self.key,
            accepts,
            queue: SpinLock::new((VecDeque::new(), 0)),
            rcv_buf: AtomicUsize::new(self.options.lock().rcv_buf),
            reuse: AtomicBool::new(reuse),
            device: AtomicU32::new(device),
            peer: SpinLock::new(None),
        });
        table.entry(port).or_default().push(socket.clone());
        Ok(socket)
    }

    /// `SO_BROADCAST`: whether it may send to broadcast addresses.
    pub fn broadcast(&self) -> bool {
        self.broadcast.load(Ordering::Relaxed)
    }

    pub fn set_broadcast(&self, on: bool) {
        self.broadcast.store(on, Ordering::Relaxed);
    }

    /// The index of the interface it is bound to, or 0.
    pub fn device(&self) -> u32 {
        self.device.load(Ordering::Relaxed)
    }

    /// Bind it to the interface with this index, or, with 0, to none
    /// (`SO_BINDTODEVICE`): it sends by that interface and takes only what
    /// comes from there.
    pub fn set_device(&self, index: u32) -> Result<()> {
        if index != 0 && self.stack.name_of(index).is_none() {
            return Err(Errno::ENODEV);
        }
        let state = self.state.lock();
        self.device.store(index, Ordering::Relaxed);
        match &*state {
            SocketState::Listening(listener) => listener.device.store(index, Ordering::Relaxed),
            SocketState::Connected(connection) => {
                connection.device.store(index, Ordering::Relaxed);
            }
            SocketState::Udp(socket) => socket.device.store(index, Ordering::Relaxed),
            SocketState::Raw(raw) => raw.device.store(index, Ordering::Relaxed),
            SocketState::Fresh { .. } | SocketState::Closed => {}
        }
        Ok(())
    }

    /// Whether there is a way to `peer`, and it may be taken: broadcasts
    /// need `SO_BROADCAST`.
    fn may_reach(&self, peer: Address) -> Result<()> {
        if !self.stack.reachable(peer, self.device()) {
            return Err(Errno::ENETUNREACH);
        }
        if self.stack.is_broadcast(peer) && !self.broadcast() {
            return Err(Errno::EACCES);
        }
        Ok(())
    }

    /// Accept connections: `listen`. An unbound socket gets a port.
    pub fn listen(&self, backlog: usize) -> Result<()> {
        if self.kind != Kind::Stream {
            return Err(Errno::EOPNOTSUPP);
        }
        let mut state = self.state.lock();
        let reuse = self.reuse.load(Ordering::Relaxed);
        let (address, port, claim) = match *state {
            SocketState::Fresh {
                bound: Some(endpoint),
            } => {
                let claim = self.claim.lock().expect("a bound stream has a claim");
                (endpoint.address, endpoint.port, claim)
            }
            SocketState::Fresh { bound: None } => {
                let (port, claim) = self.stack.take_tcp_port(0, reuse)?;
                *self.claim.lock() = Some(claim);
                (self.any(), port, claim)
            }
            SocketState::Listening(_) => return Ok(()),
            _ => return Err(Errno::EINVAL),
        };
        self.stack.listen_on(port, claim)?;
        *self.claim.lock() = None;
        let listener = Arc::new(Listener {
            port,
            key: self.key,
            claim,
            reuse,
            options: SpinLock::new(*self.options.lock()),
            accepts: self.accepts(address),
            device: AtomicU32::new(self.device()),
            family: self.family(),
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
        if !self.kind.is_stream() {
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
        Ok((
            Socket::accepted(self.stack.clone(), connection, listener),
            peer,
        ))
    }

    /// Connect to `peer`. A stream returns `EINPROGRESS` at first and,
    /// called again, `EALREADY` until the handshake ends, then `Ok` (or
    /// how it failed). A datagram socket only remembers the peer.
    pub fn connect(&self, peer: Endpoint) -> Result<()> {
        self.check_family(peer.address)?;
        let peer = to_this_host(peer);
        self.may_reach(peer.address)?;
        let device = self.device();
        let mut state = self.state.lock();
        if let SocketState::Raw(raw) = &*state {
            raw.filter.lock().1 = Some(peer.address);
            return Ok(());
        }
        if !self.kind.is_stream() {
            let socket = match &*state {
                SocketState::Udp(socket) => socket.clone(),
                SocketState::Fresh { bound: None } => self.bind_udp(Endpoint {
                    address: self.any(),
                    port: 0,
                })?,
                _ => return Err(Errno::EINVAL),
            };
            self.stack
                .source_for(socket.local.address, peer.address, device)?;
            *socket.peer.lock() = Some(peer);
            *state = SocketState::Udp(socket);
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
        let local_address = self.stack.source_for(
            bound.map_or(ANY, |bound| bound.address),
            peer.address,
            device,
        )?;
        let options = *self.options.lock();
        let (local_port, claim, mut taken_over) = match bound {
            Some(endpoint) => (
                endpoint.port,
                self.claim.lock().expect("a bound stream has a claim"),
                None,
            ),
            None => self.stack.take_connect_port(
                local_address,
                peer,
                self.reuse.load(Ordering::Relaxed),
                options.tw_reuse,
            )?,
        };
        let quad = (local_address, local_port, peer.address, peer.port);
        let now = self.stack.now();
        if bound.is_some() {
            // A port the socket was bound to takes the place of its own
            // quad in `TIME_WAIT` whenever timestamps tell the connections
            // apart (Linux's `tcp_twsk_unique` without `twp`).
            let there = self.stack.shard(&quad).lock().get(&quad).cloned();
            if let Some(there) = there {
                let successor = there.tcb.lock().time_wait_successor(
                    options.tw_reuse,
                    is_local(peer.address),
                    true,
                    now,
                );
                taken_over = successor.map(|iss| (there, iss));
            }
        }
        let iss = match taken_over {
            Some((there, iss)) => {
                self.stack.forget(&there);
                iss
            }
            None => self.stack.id(),
        };
        let mss = self.stack.mss_for(peer.address, device);
        let (mut tcb, syn) = Tcb::connect(local_port, peer.port, iss, mss, &options, now);
        tcb.set_time_wait(time_wait(peer.address));
        let due = tcb.deadline();
        let connection = Arc::new(Connection {
            quad,
            key: self.key,
            tcb: SpinLock::new(tcb),
            listener: SpinLock::new(None),
            claim,
            device: AtomicU32::new(device),
        });
        {
            let mut shard = self.stack.shard(&quad).lock();
            if shard.contains_key(&quad) {
                // That connection is there already (two sockets sharing a
                // port by SO_REUSEADDR, to the same peer).
                drop(shard);
                if bound.is_none() {
                    self.stack.release_tcp_port(local_port, claim);
                }
                return Err(Errno::EADDRINUSE);
            }
            shard.insert(quad, connection.clone());
        }
        *self.claim.lock() = None;
        *state = SocketState::Connected(connection);
        drop(state);
        self.stack.arm(due);
        self.stack.tell(self.key);
        self.stack
            .transmit(self.stack.encode_tcp(&quad, device, alloc::vec![syn]));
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
        self.send_to(data, None, false)
    }

    fn send_stream(&self, data: &[u8], more: bool) -> Result<usize> {
        // Sending on a stream that is not connected is EPIPE, as on Linux.
        let connection = self.connection().map_err(|_| Errno::EPIPE)?;
        let now = self.stack.now();
        let (taken, out) = connection.tcb.lock().send(data, more, now)?;
        self.stack.transmit(self.stack.encode_for(&connection, out));
        Ok(taken)
    }

    /// Receive from a connection: `EAGAIN` while more may come, 0 at the
    /// end. For a datagram socket, one datagram. With `peek`
    /// (`MSG_PEEK`), what is read stays to be read again.
    pub fn recv(&self, buffer: &mut [u8], peek: bool) -> Result<usize> {
        if !self.kind.is_stream() {
            return self.recv_from(buffer, peek).map(|(len, _)| len);
        }
        let connection = self.connection()?;
        let (len, out) = connection.tcb.lock().recv(buffer, peek)?;
        self.stack.transmit(self.stack.encode_for(&connection, out));
        Ok(len)
    }

    /// Send one datagram to `peer`, or the connected peer; on a stream,
    /// send on the connection. With `more` (`MSG_MORE`) more is coming:
    /// a stream holds back a short segment, and a UDP socket keeps the
    /// data to send with the next as one datagram (to where the first
    /// part was going).
    pub fn send_to(&self, data: &[u8], peer: Option<Endpoint>, more: bool) -> Result<usize> {
        if self.kind == Kind::Stream {
            return if peer.is_some() {
                Err(Errno::EISCONN)
            } else {
                self.send_stream(data, more)
            };
        }
        if self.kind == Kind::Datagram {
            let mut pending = self.pending.lock();
            if pending.is_some() || more {
                let (to, held) = pending.get_or_insert_with(|| (peer, Vec::new()));
                if held.len() + data.len() > MAX_DATAGRAM6 {
                    return Err(Errno::EMSGSIZE);
                }
                held.extend_from_slice(data);
                if more {
                    return Ok(data.len());
                }
                let (to, held) = (*to, core::mem::take(held));
                *pending = None;
                drop(pending);
                return self.send_datagram(&held, to).map(|_| data.len());
            }
        }
        self.send_datagram(data, peer)
    }

    /// Send `data` as one datagram, ping or raw packet.
    fn send_datagram(&self, data: &[u8], peer: Option<Endpoint>) -> Result<usize> {
        if let Some(peer) = peer {
            self.check_family(peer.address)?;
        }
        let mut state = self.state.lock();
        if let SocketState::Raw(raw) = &*state {
            let raw = raw.clone();
            drop(state);
            let connected = raw.filter.lock().1;
            let peer = peer
                .map(|peer| to_this_host(peer).address)
                .or(connected)
                .ok_or(Errno::EDESTADDRREQ)?;
            self.may_reach(peer)?;
            return self.stack.send_raw(&raw, data, peer);
        }
        if let SocketState::Fresh { bound: None } = *state {
            let socket = self.bind_udp(Endpoint {
                address: self.any(),
                port: 0,
            })?;
            *state = SocketState::Udp(socket);
        }
        let SocketState::Udp(socket) = &*state else {
            return Err(Errno::EINVAL);
        };
        let connected = *socket.peer.lock();
        let peer = to_this_host(peer.or(connected).ok_or(Errno::EDESTADDRREQ)?);
        self.may_reach(peer.address)?;
        let device = self.device();
        let source = self
            .stack
            .source_for(socket.local.address, peer.address, device)?;
        let most = if v4(&peer.address).is_some() {
            MAX_DATAGRAM
        } else {
            MAX_DATAGRAM6
        };
        if data.len() > most {
            return Err(Errno::EMSGSIZE);
        }
        let (protocol, payload) = if self.kind == Kind::Ping {
            raw::echo_request(data, socket.local.port, source, peer.address)?
        } else {
            let datagram = Datagram {
                source_port: socket.local.port,
                destination_port: peer.port,
                payload: data.to_vec(),
            };
            (PROTOCOL_UDP, datagram.encode(source, peer.address))
        };
        let packet = Packet {
            source,
            destination: peer.address,
            protocol,
            ecn: crate::wire::NOT_ECT,
            payload,
        }
        .encode(self.stack.id() as u16);
        drop(state);
        self.stack.transmit(alloc::vec![Out { packet, device }]);
        Ok(data.len())
    }

    /// One datagram and where it came from; a longer one is cut to fit.
    pub fn recv_from(&self, buffer: &mut [u8], peek: bool) -> Result<(usize, Endpoint)> {
        let state = self.state.lock();
        if let SocketState::Raw(raw) = &*state {
            let mut queue = raw.queue.lock();
            let (from, data) = if peek {
                queue.front().cloned()
            } else {
                queue.pop_front()
            }
            .ok_or(Errno::EAGAIN)?;
            let len = data.len().min(buffer.len());
            buffer[..len].copy_from_slice(&data[..len]);
            return Ok((
                len,
                Endpoint {
                    address: from,
                    port: 0,
                },
            ));
        }
        let SocketState::Udp(socket) = &*state else {
            return match self.kind {
                Kind::Stream => Err(Errno::EOPNOTSUPP),
                _ => Err(Errno::EAGAIN),
            };
        };
        let mut queue = socket.queue.lock();
        let (datagrams, held) = &mut *queue;
        let (from, payload) = if peek {
            datagrams.front().cloned()
        } else {
            datagrams.pop_front().inspect(|(_, payload)| {
                *held -= payload.len() + DATAGRAM_OVERHEAD;
            })
        }
        .ok_or(Errno::EAGAIN)?;
        let len = payload.len().min(buffer.len());
        buffer[..len].copy_from_slice(&payload[..len]);
        Ok((len, from))
    }

    /// `SO_REUSEADDR`.
    pub fn reuse_address(&self) -> bool {
        self.reuse.load(Ordering::Relaxed)
    }

    /// The connection's `FIN` is out and not yet acknowledged.
    pub fn closing(&self) -> bool {
        match &*self.state.lock() {
            SocketState::Connected(connection) => connection.tcb.lock().closing(),
            _ => false,
        }
    }

    /// Set `SO_REUSEADDR`. It counts from the next `bind` (or `listen` or
    /// `connect` that picks a port); a port already taken keeps its claim,
    /// as on Linux, where the flag is read when the port is.
    pub fn set_reuse_address(&self, on: bool) {
        self.reuse.store(on, Ordering::Relaxed);
        if let SocketState::Udp(socket) = &*self.state.lock() {
            socket.reuse.store(on, Ordering::Relaxed);
        }
    }

    /// The socket's options: of its connection when it has one, of its
    /// listener when it listens.
    pub fn options(&self) -> tcp::Options {
        match &*self.state.lock() {
            SocketState::Connected(connection) => connection.tcb.lock().options(),
            SocketState::Listening(listener) => *listener.options.lock(),
            _ => *self.options.lock(),
        }
    }

    /// Change the socket's options, and so its connection's, its
    /// listener's (for connections it accepts from now on) or its UDP
    /// port's buffer.
    pub fn set_options(&self, options: tcp::Options) {
        *self.options.lock() = options;
        let state = self.state.lock();
        match &*state {
            SocketState::Connected(connection) => {
                let connection = connection.clone();
                drop(state);
                let now = self.stack.now();
                let out = connection.tcb.lock().set_options(options, now);
                self.stack.transmit(self.stack.encode_for(&connection, out));
            }
            SocketState::Listening(listener) => *listener.options.lock() = options,
            SocketState::Udp(socket) => {
                socket.rcv_buf.store(options.rcv_buf, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    /// `TCP_INFO`: the connection's state and counts, or what Linux says
    /// of a listening socket (connections waiting and the most it holds)
    /// or one with no connection yet. `None` for other kinds.
    pub fn tcp_info(&self) -> Option<tcp::Info> {
        if !self.kind.is_stream() {
            return None;
        }
        match &*self.state.lock() {
            SocketState::Connected(connection) => {
                let mut info = connection.tcb.lock().info(self.stack.now());
                // The route's MTU, as the segment size came from it.
                info.pmtu = (self.stack.mss_for(connection.quad.2, self.device()) + 40) as u32;
                Some(info)
            }
            SocketState::Listening(listener) => {
                let waiting = listener.queue.lock().len();
                Some(tcp::Info::unconnected(Some((
                    waiting as u32,
                    listener.backlog as u32,
                ))))
            }
            _ => Some(tcp::Info::unconnected(None)),
        }
    }

    /// `TCP_MAXSEG`: the segment size of the connection, or what the
    /// socket asked for before it had one (Linux's 536 if nothing).
    pub fn max_segment(&self) -> usize {
        match &*self.state.lock() {
            SocketState::Connected(connection) => connection.tcb.lock().mss(),
            _ => self.options.lock().max_seg.unwrap_or(tcp::DEFAULT_MSS),
        }
    }

    /// Shut down sending (and receiving, which needs nothing here).
    pub fn shutdown(&self, write: bool) -> Result<()> {
        if !self.kind.is_stream() {
            return Ok(());
        }
        let connection = self.connection()?;
        if write {
            let now = self.stack.now();
            let out = connection.tcb.lock().shutdown(now);
            self.stack.transmit(self.stack.encode_for(&connection, out));
            self.stack.tell(self.key);
        }
        Ok(())
    }

    /// A listener goes, and resets what it never accepted.
    fn stop_listening(&self, listener: &Listener) {
        self.stack.listeners.lock().remove(&listener.port);
        self.stack.release_tcp_port(listener.port, listener.claim);
        let waiting: Vec<Arc<Connection>> = listener.queue.lock().drain(..).collect();
        for connection in waiting {
            let out = connection.tcb.lock().abort();
            self.stack.forget(&connection);
            self.stack.transmit(self.stack.encode_for(&connection, out));
        }
    }

    /// `connect` to `AF_UNSPEC`: a stream resets its connection (or stops
    /// listening) and can be bound and used again; a datagram socket
    /// forgets its peer and keeps its port.
    pub fn disconnect(&self) -> Result<()> {
        let mut state = self.state.lock();
        if let SocketState::Udp(socket) = &*state {
            *socket.peer.lock() = None;
            return Ok(());
        }
        let old = match &*state {
            SocketState::Connected(_) | SocketState::Listening(_) => {
                core::mem::replace(&mut *state, SocketState::Fresh { bound: None })
            }
            _ => return Ok(()),
        };
        drop(state);
        match old {
            SocketState::Connected(connection) => {
                let out = {
                    let mut tcb = connection.tcb.lock();
                    let out = tcb.abort();
                    tcb.release();
                    out
                };
                self.stack.forget(&connection);
                self.stack.transmit(self.stack.encode_for(&connection, out));
            }
            SocketState::Listening(listener) => self.stop_listening(&listener),
            _ => {}
        }
        self.stack.tell(self.key);
        Ok(())
    }

    /// The local address.
    pub fn local(&self) -> Endpoint {
        let any = Endpoint {
            address: self.any(),
            port: 0,
        };
        match &*self.state.lock() {
            SocketState::Fresh { bound } => bound.unwrap_or(any),
            SocketState::Listening(listener) => Endpoint {
                address: listener.accepts.address,
                port: listener.port,
            },
            SocketState::Connected(connection) => Endpoint {
                address: connection.quad.0,
                port: connection.quad.1,
            },
            SocketState::Udp(socket) => socket.local,
            // Linux shows a raw socket's protocol as its port.
            SocketState::Raw(raw) => Endpoint {
                address: raw.filter.lock().0,
                port: u16::from(raw.protocol),
            },
            SocketState::Closed => any,
        }
    }

    /// The peer's address.
    pub fn peer(&self) -> Result<Endpoint> {
        match &*self.state.lock() {
            SocketState::Connected(connection) => Ok(Endpoint {
                address: connection.quad.2,
                port: connection.quad.3,
            }),
            SocketState::Udp(socket) => socket.peer.lock().ok_or(Errno::ENOTCONN),
            SocketState::Raw(raw) => raw
                .filter
                .lock()
                .1
                .map(|address| Endpoint { address, port: 0 })
                .ok_or(Errno::ENOTCONN),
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
            SocketState::Raw(raw) => Readiness {
                readable: !raw.queue.lock().is_empty(),
                writable: true,
                hangup: false,
            },
            SocketState::Udp(socket) => Readiness {
                readable: !socket.queue.lock().0.is_empty(),
                writable: true,
                hangup: false,
            },
            SocketState::Fresh { .. } => Readiness {
                writable: !self.kind.is_stream(),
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
                if let Some(claim) = self.claim.lock().take() {
                    self.stack.release_tcp_port(endpoint.port, claim);
                }
            }
            SocketState::Listening(listener) => self.stop_listening(&listener),
            SocketState::Connected(connection) => {
                let now = self.stack.now();
                let (out, finished) = {
                    let mut tcb = connection.tcb.lock();
                    // `SO_LINGER` for no time: a reset, not a goodbye.
                    let out = if tcb.options().linger == Some(Duration::ZERO) {
                        tcb.abort()
                    } else {
                        tcb.shutdown(now)
                    };
                    tcb.release();
                    (out, tcb.finished())
                };
                self.stack.transmit(self.stack.encode_for(&connection, out));
                if finished || connection.tcb.lock().finished() {
                    self.stack.forget(&connection);
                }
            }
            SocketState::Udp(socket) => {
                let mut ports = self.ports().lock();
                if let Some(users) = ports.get_mut(&socket.local.port) {
                    users.retain(|other| !Arc::ptr_eq(other, &socket));
                    if users.is_empty() {
                        ports.remove(&socket.local.port);
                    }
                }
            }
            SocketState::Raw(raw) => {
                self.stack.raw.lock().remove(&raw.id);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod link_tests;
#[cfg(test)]
mod tests;
