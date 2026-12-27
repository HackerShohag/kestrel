// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Packet sockets (`AF_PACKET`): whole frames of an interface, past the
//! stack, for DHCP clients, `arping` and `tcpdump`.
//!
//! What a socket holds of the interfaces is its [`Tap`], in a list that
//! the stack and its interfaces share. Each frame that arrives on an
//! interface that is up is offered to the taps before the stack looks at
//! it, frames for other hosts too; each frame that leaves is offered to
//! those that take every protocol, but for the socket that sent it. With
//! no packet sockets that costs one load.
//!
//! Loopback carries packets without a link header. A tap sees them behind
//! an Ethernet header of zeros, as on Linux, once as they leave and once
//! as they arrive.
//!
//! Not here: rings shared with the program (`PACKET_RX_RING`), fanout
//! groups and filters run in the kernel.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

use crate::ether::{self, BROADCAST, Mac};
use crate::iface::{Interface, LOOPBACK_INDEX};
use crate::{DATAGRAM_BUFFER, DATAGRAM_OVERHEAD, Readiness, Stack};

/// Every protocol (`ETH_P_ALL`).
pub const ETH_P_ALL: u16 = 3;
/// What Linux calls a frame with a length where others have a type
/// (`ETH_P_802_2`).
const ETH_P_802_2: u16 = 4;
/// Hardware types of a [`LinkAddress`].
pub const ARPHRD_ETHER: u16 = 1;
pub const ARPHRD_LOOPBACK: u16 = 772;
/// The room for a VLAN tag that a frame may have beyond the MTU.
const VLAN_HLEN: usize = 4;
const ETH_P_8021Q: u16 = 0x8100;
/// The interface of a socket whose interface is gone, Linux's -1.
const GONE: u32 = u32::MAX;

/// Whose frame it is (`sll_pkttype`): for this host, for all, for a group,
/// for another host, or on its way out.
pub const PACKET_HOST: u8 = 0;
pub const PACKET_BROADCAST: u8 = 1;
pub const PACKET_MULTICAST: u8 = 2;
pub const PACKET_OTHERHOST: u8 = 3;
pub const PACKET_OUTGOING: u8 = 4;

/// The socket's type.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    /// `SOCK_RAW`: frames with their header.
    Raw,
    /// `SOCK_DGRAM`: what frames carry; the header is in the address.
    Datagram,
    /// `SOCK_PACKET`, from before there were the other two: whole frames,
    /// and interfaces go by name.
    Old,
}

/// A link-layer address (`struct sockaddr_ll`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct LinkAddress {
    /// In the host's byte order.
    pub protocol: u16,
    /// The interface, or 0 for any.
    pub interface: u32,
    pub hardware: u16,
    pub kind: u8,
    /// How much of `address` counts.
    pub len: u8,
    pub address: [u8; 8],
}

/// What a socket asks an interface to receive besides its own frames
/// (`PACKET_ADD_MEMBERSHIP`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Membership {
    Multicast(Mac),
    /// Every frame on the link.
    Promiscuous,
    AllMulticast,
}

/// A frame or packet as it is given to a program.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Taken {
    from: LinkAddress,
    data: Vec<u8>,
    /// Where the network layer's header is in it.
    network: usize,
}

/// What [`PacketSocket::recv`] put into the buffer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Received {
    pub len: usize,
    /// How long it was before it was cut to fit.
    pub whole: usize,
    pub from: LinkAddress,
    pub network: usize,
}

/// What a tap is bound to.
struct Binding {
    protocol: u16,
    interface: u32,
    /// The next operation's error: the interface went down.
    error: Option<Errno>,
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Taken>,
    /// What they take of the buffer.
    held: usize,
    packets: u32,
    drops: u32,
}

/// A packet socket's place in the stack.
pub(crate) struct Tap {
    style: Style,
    key: usize,
    binding: SpinLock<Binding>,
    queue: SpinLock<Queue>,
    /// `SO_RCVBUF`.
    rcv_buf: AtomicUsize,
    /// `PACKET_IGNORE_OUTGOING`.
    ignore_outgoing: AtomicBool,
}

/// A frame the taps are offered.
struct Seen<'a> {
    interface: u32,
    hardware: u16,
    kind: u8,
    frame: &'a [u8],
}

impl Seen<'_> {
    fn protocol(&self) -> u16 {
        match u16::from_be_bytes([self.frame[12], self.frame[13]]) {
            length if length < 0x0600 => ETH_P_802_2,
            ethertype => ethertype,
        }
    }
}

impl Tap {
    fn takes(&self, seen: &Seen<'_>) -> bool {
        let binding = self.binding.lock();
        if binding.interface != 0 && binding.interface != seen.interface {
            return false;
        }
        match binding.protocol {
            0 => false,
            ETH_P_ALL => {
                seen.kind != PACKET_OUTGOING || !self.ignore_outgoing.load(Ordering::Relaxed)
            }
            protocol => seen.kind != PACKET_OUTGOING && protocol == seen.protocol(),
        }
    }

    fn deliver(&self, seen: &Seen<'_>) {
        let start = if self.style == Style::Datagram {
            ether::HEADER
        } else {
            0
        };
        let mut address = [0; 8];
        address[..6].copy_from_slice(&seen.frame[6..12]);
        let taken = Taken {
            from: LinkAddress {
                protocol: seen.protocol(),
                interface: seen.interface,
                hardware: seen.hardware,
                kind: seen.kind,
                len: 6,
                address,
            },
            data: seen.frame[start..].to_vec(),
            network: ether::HEADER - start,
        };
        let cost = taken.data.len() + DATAGRAM_OVERHEAD;
        let mut queue = self.queue.lock();
        queue.packets = queue.packets.wrapping_add(1);
        if queue.held != 0 && queue.held + cost > self.rcv_buf.load(Ordering::Relaxed) {
            queue.drops = queue.drops.wrapping_add(1);
            return;
        }
        queue.held += cost;
        queue.frames.push_back(taken);
    }
}

/// The packet sockets of a stack.
pub(crate) struct Taps {
    list: SpinLock<Vec<Arc<Tap>>>,
    /// How many there are, to pass by without the lock.
    count: AtomicUsize,
    changed: fn(usize),
}

impl Taps {
    pub(crate) fn new(changed: fn(usize)) -> Taps {
        Taps {
            list: SpinLock::new(Vec::new()),
            count: AtomicUsize::new(0),
            changed,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn offer(&self, seen: &Seen<'_>, sender: Option<&Tap>) {
        if seen.frame.len() < ether::HEADER {
            return;
        }
        let takers: Vec<Arc<Tap>> = self
            .list
            .lock()
            .iter()
            .filter(|tap| !sender.is_some_and(|sender| core::ptr::eq(sender, &***tap)))
            .filter(|tap| tap.takes(seen))
            .cloned()
            .collect();
        for tap in &takers {
            tap.deliver(seen);
            (self.changed)(tap.key);
        }
    }

    /// `frame` arrived on `interface`, which has the address `mac`.
    pub(crate) fn arrived(&self, interface: u32, mac: Mac, frame: &[u8]) {
        if self.is_empty() || frame.len() < ether::HEADER {
            return;
        }
        let seen = Seen {
            interface,
            hardware: ARPHRD_ETHER,
            kind: kind_of(frame, mac),
            frame,
        };
        self.offer(&seen, None);
    }

    /// `frame` leaves by `interface`, sent by `sender` if by a packet
    /// socket.
    pub(crate) fn leaves(&self, interface: u32, frame: &[u8], sender: Option<&Tap>) {
        if self.is_empty() {
            return;
        }
        let seen = Seen {
            interface,
            hardware: ARPHRD_ETHER,
            kind: PACKET_OUTGOING,
            frame,
        };
        self.offer(&seen, sender);
    }

    /// `frame` goes over loopback: out, and in again.
    fn loops(&self, frame: &[u8], sender: Option<&Tap>) {
        let seen = |kind| Seen {
            interface: LOOPBACK_INDEX,
            hardware: ARPHRD_LOOPBACK,
            kind,
            frame,
        };
        self.offer(&seen(PACKET_OUTGOING), sender);
        self.offer(&seen(kind_of(frame, [0; 6])), None);
    }

    /// An IP packet goes over loopback.
    pub(crate) fn loops_packet(&self, packet: &[u8]) {
        if self.is_empty() {
            return;
        }
        let ethertype = match packet.first() {
            Some(first) if first >> 4 == 6 => ether::ETHERTYPE_IPV6,
            _ => ether::ETHERTYPE_IPV4,
        };
        self.loops(&ether::encode([0; 6], [0; 6], ethertype, packet), None);
    }

    /// `interface` went down or, if `gone`, away: the sockets bound to it
    /// learn it from their next operation.
    pub(crate) fn went_down(&self, interface: u32, gone: bool) {
        if self.is_empty() {
            return;
        }
        for tap in self.list.lock().iter() {
            let mut binding = tap.binding.lock();
            if binding.interface == interface {
                binding.error = Some(Errno::ENETDOWN);
                if gone {
                    binding.interface = GONE;
                }
            }
        }
        (self.changed)(0);
    }
}

/// Whose frame `frame` is, on an interface with the address `mac`.
fn kind_of(frame: &[u8], mac: Mac) -> u8 {
    if frame[..6] == mac {
        PACKET_HOST
    } else if frame[..6] == BROADCAST {
        PACKET_BROADCAST
    } else if frame[0] & 1 != 0 {
        PACKET_MULTICAST
    } else {
        PACKET_OTHERHOST
    }
}

/// Where a packet socket sends.
enum Device {
    Loopback,
    Ethernet(Arc<Interface>),
}

impl Device {
    fn mtu(&self) -> usize {
        match self {
            Device::Loopback => 65536,
            Device::Ethernet(interface) => interface.mtu(),
        }
    }
}

/// A packet socket.
pub struct PacketSocket {
    stack: Arc<Stack>,
    tap: Arc<Tap>,
    /// What it asked interfaces for, and how often.
    memberships: SpinLock<Vec<(u32, Membership, u32)>>,
}

impl PacketSocket {
    /// A socket that takes frames of `protocol` from every interface; 0
    /// is none, until [`PacketSocket::bind`] gives one.
    pub fn new(stack: Arc<Stack>, style: Style, protocol: u16) -> PacketSocket {
        let tap = Arc::new(Tap {
            style,
            key: crate::new_key(),
            binding: SpinLock::new(Binding {
                protocol,
                interface: 0,
                error: None,
            }),
            queue: SpinLock::new(Queue::default()),
            rcv_buf: AtomicUsize::new(DATAGRAM_BUFFER),
            ignore_outgoing: AtomicBool::new(false),
        });
        let mut list = stack.taps.list.lock();
        list.push(tap.clone());
        stack.taps.count.store(list.len(), Ordering::Release);
        drop(list);
        PacketSocket {
            stack,
            tap,
            memberships: SpinLock::new(Vec::new()),
        }
    }

    pub fn style(&self) -> Style {
        self.tap.style
    }

    /// What its changes are announced under ([`crate::Hooks::changed`]).
    pub fn key(&self) -> usize {
        self.tap.key
    }

    fn device(&self, index: u32) -> Option<Device> {
        if index == LOOPBACK_INDEX {
            return Some(Device::Loopback);
        }
        self.stack.interface_by_index(index).map(Device::Ethernet)
    }

    fn is_up(&self, device: &Device) -> bool {
        match device {
            Device::Loopback => self.stack.is_up(),
            Device::Ethernet(interface) => interface.is_up(),
        }
    }

    /// Take frames of `protocol` (0: as before) from the interface with
    /// this index (0: from all). One that is down is no obstacle, but the
    /// next operation says so.
    pub fn bind(&self, index: u32, protocol: u16) -> Result<()> {
        let up = match index {
            0 => true,
            _ => {
                let device = self.device(index).ok_or(Errno::ENODEV)?;
                self.is_up(&device)
            }
        };
        let mut binding = self.tap.binding.lock();
        let protocol = if protocol == 0 {
            binding.protocol
        } else {
            protocol
        };
        if (binding.protocol, binding.interface) == (protocol, index) {
            return Ok(());
        }
        binding.protocol = protocol;
        binding.interface = index;
        if protocol != 0 && !up {
            binding.error = Some(Errno::ENETDOWN);
            drop(binding);
            self.stack.tell(self.tap.key);
        }
        Ok(())
    }

    /// [`PacketSocket::bind`] by the interface's name, as `SOCK_PACKET`
    /// has it.
    pub fn bind_to(&self, name: &str) -> Result<()> {
        self.bind(self.stack.index_of(name).ok_or(Errno::ENODEV)?, 0)
    }

    /// What it is bound to, and the interface's own address.
    pub fn local(&self) -> LinkAddress {
        let (protocol, interface) = {
            let binding = self.tap.binding.lock();
            (binding.protocol, binding.interface)
        };
        let (hardware, mac) = match self.device(interface) {
            None => {
                return LinkAddress {
                    protocol,
                    interface,
                    ..LinkAddress::default()
                };
            }
            Some(Device::Loopback) => (ARPHRD_LOOPBACK, [0; 6]),
            Some(Device::Ethernet(there)) => (ARPHRD_ETHER, there.mac()),
        };
        let mut address = [0; 8];
        address[..6].copy_from_slice(&mac);
        LinkAddress {
            protocol,
            interface,
            hardware,
            kind: PACKET_HOST,
            len: 6,
            address,
        }
    }

    /// The name of the interface with this index.
    pub fn name_of(&self, index: u32) -> Option<String> {
        self.stack.name_of(index)
    }

    /// Send `data`, a frame or, for `SOCK_DGRAM`, what goes behind the
    /// header for `to`; without `to`, by what the socket is bound to.
    pub fn send(&self, data: &[u8], to: Option<&LinkAddress>) -> Result<usize> {
        let (index, protocol) = match to {
            Some(to) => (to.interface, to.protocol),
            None => {
                let binding = self.tap.binding.lock();
                (binding.interface, binding.protocol)
            }
        };
        let device = self.device(index).ok_or(Errno::ENXIO)?;
        if !self.is_up(&device) {
            return Err(Errno::ENETDOWN);
        }
        if self.tap.style != Style::Datagram {
            return self.send_frame(&device, data.to_vec());
        }
        if data.len() > device.mtu() {
            return Err(Errno::EMSGSIZE);
        }
        // Without an address there is no header to write.
        let to = to.ok_or(Errno::EINVAL)?;
        let destination = to.address[..6].try_into().expect("6 bytes");
        let source = match &device {
            Device::Loopback => [0; 6],
            Device::Ethernet(interface) => interface.mac(),
        };
        self.send_frame(&device, ether::encode(destination, source, protocol, data))?;
        Ok(data.len())
    }

    /// Send a whole frame by the interface called `name`, as `SOCK_PACKET`
    /// has it.
    pub fn send_by(&self, data: &[u8], name: &str) -> Result<usize> {
        let index = self.stack.index_of(name).ok_or(Errno::ENODEV)?;
        let device = self.device(index).ok_or(Errno::ENODEV)?;
        if !self.is_up(&device) {
            return Err(Errno::ENETDOWN);
        }
        self.send_frame(&device, data.to_vec())
    }

    fn send_frame(&self, device: &Device, frame: Vec<u8>) -> Result<usize> {
        let most = device.mtu() + ether::HEADER;
        let len = frame.len();
        let tagged = frame.get(12..14) == Some(&ETH_P_8021Q.to_be_bytes()[..]);
        if len > most + if tagged { VLAN_HLEN } else { 0 } {
            return Err(Errno::EMSGSIZE);
        }
        if len < ether::HEADER {
            return Err(Errno::EINVAL);
        }
        match device {
            Device::Ethernet(interface) => {
                interface.send_from(alloc::vec![frame], Some(&self.tap));
            }
            Device::Loopback => {
                self.stack.taps.loops(&frame, Some(&self.tap));
                let ip = matches!(
                    u16::from_be_bytes([frame[12], frame[13]]),
                    ether::ETHERTYPE_IPV4 | ether::ETHERTYPE_IPV6
                );
                if ip && kind_of(&frame, [0; 6]) != PACKET_OTHERHOST {
                    self.stack.receive_loopback(&frame[ether::HEADER..]);
                }
            }
        }
        Ok(len)
    }

    /// The next frame, cut to fit; with `peek` it stays.
    pub fn recv(&self, buffer: &mut [u8], peek: bool) -> Result<Received> {
        if let Some(error) = self.take_error() {
            return Err(error);
        }
        let mut queue = self.tap.queue.lock();
        let cut = |taken: &Taken, buffer: &mut [u8]| {
            let len = taken.data.len().min(buffer.len());
            buffer[..len].copy_from_slice(&taken.data[..len]);
            Received {
                len,
                whole: taken.data.len(),
                from: taken.from,
                network: taken.network,
            }
        };
        if peek {
            let taken = queue.frames.front().ok_or(Errno::EAGAIN)?;
            return Ok(cut(taken, buffer));
        }
        let taken = queue.frames.pop_front().ok_or(Errno::EAGAIN)?;
        queue.held -= taken.data.len() + DATAGRAM_OVERHEAD;
        drop(queue);
        Ok(cut(&taken, buffer))
    }

    /// The pending error (`SO_ERROR`), which is told once.
    pub fn take_error(&self) -> Option<Errno> {
        self.tap.binding.lock().error.take()
    }

    pub fn readiness(&self) -> Readiness {
        let error = self.tap.binding.lock().error.is_some();
        Readiness {
            readable: error || !self.tap.queue.lock().frames.is_empty(),
            writable: true,
            hangup: false,
        }
    }

    /// The bytes of the next frame (`FIONREAD`).
    pub fn next_len(&self) -> usize {
        self.tap
            .queue
            .lock()
            .frames
            .front()
            .map_or(0, |taken| taken.data.len())
    }

    /// Frames taken and, of these, dropped for want of room, since it was
    /// last asked (`PACKET_STATISTICS`).
    pub fn take_statistics(&self) -> (u32, u32) {
        let mut queue = self.tap.queue.lock();
        (
            core::mem::take(&mut queue.packets),
            core::mem::take(&mut queue.drops),
        )
    }

    pub fn receive_buffer(&self) -> usize {
        self.tap.rcv_buf.load(Ordering::Relaxed)
    }

    pub fn set_receive_buffer(&self, size: usize) {
        self.tap.rcv_buf.store(size, Ordering::Relaxed);
    }

    pub fn ignores_outgoing(&self) -> bool {
        self.tap.ignore_outgoing.load(Ordering::Relaxed)
    }

    pub fn set_ignore_outgoing(&self, on: bool) {
        self.tap.ignore_outgoing.store(on, Ordering::Relaxed);
    }

    /// Have the interface `index` receive more, until the socket goes or
    /// [`PacketSocket::leave`] is called as often.
    pub fn join(&self, index: u32, membership: Membership) -> Result<()> {
        let device = self.device(index).ok_or(Errno::ENODEV)?;
        let mut memberships = self.memberships.lock();
        let known = memberships
            .iter_mut()
            .find(|(there, what, _)| (*there, *what) == (index, membership));
        if let Some((_, _, count)) = known {
            *count += 1;
            return Ok(());
        }
        memberships.push((index, membership, 1));
        drop(memberships);
        if let Device::Ethernet(interface) = device {
            interface.serve(membership, true);
        }
        Ok(())
    }

    /// Take one [`PacketSocket::join`] back; Linux does not mind if there
    /// was none.
    pub fn leave(&self, index: u32, membership: Membership) {
        let mut memberships = self.memberships.lock();
        let Some(at) = memberships
            .iter()
            .position(|(there, what, _)| (*there, *what) == (index, membership))
        else {
            return;
        };
        memberships[at].2 -= 1;
        if memberships[at].2 > 0 {
            return;
        }
        memberships.remove(at);
        drop(memberships);
        self.unserve(index, membership);
    }

    fn unserve(&self, index: u32, membership: Membership) {
        if let Some(Device::Ethernet(interface)) = self.device(index) {
            interface.serve(membership, false);
        }
    }
}

impl Drop for PacketSocket {
    fn drop(&mut self) {
        {
            let mut list = self.stack.taps.list.lock();
            list.retain(|tap| !Arc::ptr_eq(tap, &self.tap));
            self.stack.taps.count.store(list.len(), Ordering::Release);
        }
        let memberships = core::mem::take(&mut *self.memberships.lock());
        for (index, membership, _) in memberships {
            self.unserve(index, membership);
        }
    }
}
