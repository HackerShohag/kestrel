// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Interfaces other than loopback: Ethernet links a driver provides, their
//! IPv4 addresses, the routes through them and the neighbours on them
//! (ARP, RFC 826 and RFC 1122 2.3.2).
//!
//! A driver gives the stack a [`Link`]: a way to send a frame, and its MAC
//! address and MTU. The stack makes an [`Interface`] of it, down until it
//! is brought up, as Linux has a new device. Frames the driver receives
//! go to [`Stack::receive_frame`], on the driver's task.
//!
//! Sending picks a route by the longest matching prefix among interfaces
//! that are up and have a carrier: the next hop is the route's gateway or
//! the destination itself, whose MAC address comes from the neighbour
//! table. An unknown neighbour is asked for with a broadcast ARP request,
//! and up to [`UNRESOLVED_QUEUE`] packets wait for its answer; the request
//! is repeated each second, and after [`ARP_TRIES`] the packets are
//! dropped (TCP sends again, the rest is lost, as on Linux). Frames go to
//! the driver with no lock of the stack held.
//!
//! An interface keeps what its link is to receive besides its own
//! address and broadcasts, as Linux's device flags and address lists: all
//! frames (`IFF_PROMISC`), all multicast frames (`IFF_ALLMULTI`) and the
//! multicast groups joined, one of them all hosts' (224.0.0.1) while the
//! interface is up, as Linux's `ip_mc_up` joins it. The link hears of
//! each change through [`Link::set_rx_mode`] while the interface is up
//! (Linux's `__dev_set_rx_mode`). The stack itself still takes only
//! frames to the interface's address and broadcasts: it has no multicast
//! sockets yet, and frames for other hosts are dropped, as Linux drops
//! `PACKET_OTHERHOST`.
//!
//! IPv6 over Ethernet (neighbour discovery) is not here yet: IPv6
//! destinations off this host have no route.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

use crate::ether::{self, ARP_REPLY, ARP_REQUEST, Arp, BROADCAST, Frame, Mac};
use crate::packet::{Membership, Tap, Taps};
use crate::wire::{Address, mapped, v4};
use crate::{LOOPBACK, LOOPBACK6, MSS, Out, Stack, is_local};

/// Packets that wait for one neighbour's address.
pub const UNRESOLVED_QUEUE: usize = 3;
/// ARP requests sent for a neighbour before its packets are dropped.
pub const ARP_TRIES: u32 = 3;
const ARP_INTERVAL: Duration = Duration::from_secs(1);
/// The index of loopback; other interfaces count from 2, as on Linux.
pub const LOOPBACK_INDEX: u32 = 1;

/// What a driver gives the stack: a way to send frames.
pub trait Link: Send + Sync {
    /// Send `frame` (an Ethernet frame without its check sequence). A
    /// driver whose queue is full drops it, as a card would.
    fn transmit(&self, frame: Vec<u8>);
    /// The link's hardware address.
    fn mac(&self) -> Mac;
    /// The largest payload a frame carries.
    fn mtu(&self) -> usize {
        ether::MTU
    }
    /// Whether the link has a carrier (a cable, a peer).
    fn carrier(&self) -> bool {
        true
    }
    /// The interface went up or down; `up` says which it is now. Linux
    /// calls `ndo_open` and `ndo_stop` under a lock of all devices. Here
    /// calls can overlap, so the link looks at `up` with its own lock
    /// held: whoever comes last sees how it ends. An error when it is up
    /// takes the interface down again.
    fn up_changed(&self, _up: &dyn Fn() -> bool) -> Result<()> {
        Ok(())
    }
    /// What it is to receive changed (Linux's `ndo_set_rx_mode`). Called
    /// while the interface is up, with no lock of the stack held.
    fn set_rx_mode(&self, _mode: &RxMode) {}
    /// Take `mac` as its hardware address (`ndo_set_mac_address`), the
    /// interface being `up` or not: from then on [`Link::mac`] gives it.
    /// `EOPNOTSUPP` if it cannot change.
    fn set_mac(&self, _mac: Mac, _up: bool) -> Result<()> {
        Err(Errno::EOPNOTSUPP)
    }
}

/// What a link is to receive besides frames to its own address and
/// broadcasts (what Linux's `ndo_set_rx_mode` reads from the device).
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct RxMode {
    /// Every frame (`IFF_PROMISC`).
    pub promisc: bool,
    /// Every multicast frame (`IFF_ALLMULTI`).
    pub allmulti: bool,
    /// More unicast addresses (Linux's `dev->uc`; the stack adds none).
    pub unicast: Vec<Mac>,
    /// The multicast addresses joined (`dev->mc`), oldest first.
    pub multicast: Vec<Mac>,
}

/// The multicast address of all hosts' group, 224.0.0.1.
pub const ALL_HOSTS: Mac = [0x01, 0x00, 0x5e, 0x00, 0x00, 0x01];

/// A multicast address on an interface's list (Linux's `struct
/// netdev_hw_addr`).
struct Group {
    mac: Mac,
    /// Those who added it.
    users: u32,
    /// Added by a program (`SIOCADDMULTI`, Linux's `global_use`), which
    /// counts once.
    global: bool,
}

/// An interface's receive flags and multicast list.
#[derive(Default)]
struct Filter {
    promisc: bool,
    allmulti: bool,
    /// Packet sockets that asked for either (Linux's `dev->promiscuity`
    /// and `dev->allmulti`, without the flags').
    promisc_users: u32,
    allmulti_users: u32,
    multicast: Vec<Group>,
}

/// An IPv4 address of an interface, with its prefix length.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct IfAddress {
    pub address: [u8; 4],
    pub prefix: u8,
}

impl IfAddress {
    /// The network mask.
    pub fn mask(&self) -> [u8; 4] {
        mask(self.prefix)
    }

    /// The subnet's broadcast address.
    pub fn broadcast(&self) -> [u8; 4] {
        let address = u32::from_be_bytes(self.address);
        (address | !u32::from_be_bytes(self.mask())).to_be_bytes()
    }

    pub fn contains(&self, address: [u8; 4]) -> bool {
        matches(address, self.address, self.prefix)
    }
}

/// The mask of a `prefix`-bit prefix.
pub fn mask(prefix: u8) -> [u8; 4] {
    let bits = u32::from(prefix.min(32));
    if bits == 0 {
        [0; 4]
    } else {
        (u32::MAX << (32 - bits)).to_be_bytes()
    }
}

/// The prefix Linux gives an address set alone (`inet_abc_len`): its
/// class's, from before CIDR. `None` for multicast and class E.
pub fn class_prefix(address: [u8; 4]) -> Option<u8> {
    match address[0] {
        _ if address == [0; 4] => Some(0),
        0..=127 => Some(8),
        128..=191 => Some(16),
        192..=223 => Some(24),
        _ => None,
    }
}

/// The prefix length of `mask`, if it is a contiguous one.
pub fn prefix_of(mask: [u8; 4]) -> Option<u8> {
    let mask = u32::from_be_bytes(mask);
    let ones = mask.leading_ones();
    (mask.checked_shl(ones).unwrap_or(0) == 0).then_some(ones as u8)
}

fn matches(address: [u8; 4], network: [u8; 4], prefix: u8) -> bool {
    let mask = u32::from_be_bytes(mask(prefix));
    u32::from_be_bytes(address) & mask == u32::from_be_bytes(network) & mask
}

/// Counters, as in Linux's `/proc/net/dev`.
#[derive(Default)]
pub struct Stats {
    pub rx_packets: AtomicU64,
    pub rx_bytes: AtomicU64,
    pub rx_dropped: AtomicU64,
    pub tx_packets: AtomicU64,
    pub tx_bytes: AtomicU64,
    pub tx_dropped: AtomicU64,
}

/// A neighbour's entry.
enum Neighbour {
    /// Its address is known.
    Resolved(Mac),
    /// Asked for `tries` times, next at `next`; packets wait for it.
    Incomplete {
        queue: Vec<Vec<u8>>,
        tries: u32,
        next: Duration,
    },
}

/// An interface on a [`Link`].
pub struct Interface {
    index: u32,
    name: String,
    link: Arc<dyn Link>,
    up: AtomicBool,
    mtu: AtomicUsize,
    /// Its IPv4 addresses, the first the primary one.
    addresses: SpinLock<Vec<IfAddress>>,
    neighbours: SpinLock<BTreeMap<[u8; 4], Neighbour>>,
    filter: SpinLock<Filter>,
    /// The stack's packet sockets.
    taps: Arc<Taps>,
    pub stats: Stats,
}

impl Interface {
    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn mac(&self) -> Mac {
        self.link.mac()
    }

    pub fn mtu(&self) -> usize {
        self.mtu.load(Ordering::Relaxed)
    }

    /// Set the MTU: from 68 (the least IPv4 allows) up to the link's.
    pub fn set_mtu(&self, mtu: usize) -> Result<()> {
        if !(68..=self.link.mtu()).contains(&mtu) {
            return Err(Errno::EINVAL);
        }
        self.mtu.store(mtu, Ordering::Relaxed);
        Ok(())
    }

    /// Whether it is up (`IFF_UP`).
    pub fn is_up(&self) -> bool {
        self.up.load(Ordering::Acquire)
    }

    /// Whether it is up with a carrier (`IFF_RUNNING`): only then does it
    /// send and receive.
    pub fn is_running(&self) -> bool {
        self.is_up() && self.link.carrier()
    }

    /// Bring it up or down. Up, the link starts and gets its receive
    /// mode, and the interface joins all hosts' group (Linux's `dev_open`,
    /// then `ip_mc_up`); down, it leaves the group and forgets its
    /// neighbours, and the link stops. It stays down if the link does not
    /// start.
    pub fn set_up(&self, up: bool) -> Result<()> {
        if self.up.swap(up, Ordering::AcqRel) == up {
            return Ok(());
        }
        if up {
            if let Err(error) = self.link.up_changed(&|| self.is_up()) {
                self.up.store(false, Ordering::Release);
                return Err(error);
            }
            self.sync_rx_mode();
            self.add_multicast(ALL_HOSTS, false);
            return Ok(());
        }
        let _ = self.delete_multicast(ALL_HOSTS, false);
        self.neighbours.lock().clear();
        self.taps.went_down(self.index, false);
        self.link.up_changed(&|| self.is_up())
    }

    /// What its link is to receive now.
    pub fn rx_mode(&self) -> RxMode {
        let filter = self.filter.lock();
        RxMode {
            promisc: filter.promisc || filter.promisc_users > 0,
            allmulti: filter.allmulti || filter.allmulti_users > 0,
            unicast: Vec::new(),
            multicast: filter.multicast.iter().map(|group| group.mac).collect(),
        }
    }

    /// Tell the link what it is to receive, if the interface is up
    /// (`__dev_set_rx_mode`).
    fn sync_rx_mode(&self) {
        if self.is_up() {
            self.link.set_rx_mode(&self.rx_mode());
        }
    }

    /// Receive every frame (`IFF_PROMISC`) or every multicast frame
    /// (`IFF_ALLMULTI`), as `SIOCSIFFLAGS` sets them.
    pub fn set_receive_flags(&self, promisc: bool, allmulti: bool) {
        let changed = {
            let mut filter = self.filter.lock();
            let changed = (filter.promisc, filter.allmulti) != (promisc, allmulti);
            filter.promisc = promisc;
            filter.allmulti = allmulti;
            changed
        };
        if changed {
            self.sync_rx_mode();
        }
    }

    /// Receive more for a packet socket, or no longer.
    pub(crate) fn serve(&self, membership: Membership, on: bool) {
        let count = |users: &mut u32| {
            *users = if on {
                *users + 1
            } else {
                users.saturating_sub(1)
            }
        };
        match membership {
            Membership::Multicast(mac) if on => return self.add_multicast(mac, false),
            Membership::Multicast(mac) => {
                let _ = self.delete_multicast(mac, false);
                return;
            }
            Membership::Promiscuous => count(&mut self.filter.lock().promisc_users),
            Membership::AllMulticast => count(&mut self.filter.lock().allmulti_users),
        }
        self.sync_rx_mode();
    }

    /// Its flags as `SIOCSIFFLAGS` sets them (Linux's
    /// `__dev_change_flags`): the link hears the receive mode again, the
    /// interface goes up or down, then promiscuous and all-multicast
    /// reception follow.
    pub fn change_flags(&self, up: bool, promisc: bool, allmulti: bool) -> Result<()> {
        self.sync_rx_mode();
        let changed = self.set_up(up);
        let (_, old_allmulti) = self.receive_flags();
        self.set_receive_flags(promisc, old_allmulti);
        self.set_receive_flags(promisc, allmulti);
        changed
    }

    /// Its multicast list: each address, how many added it, and whether
    /// a program did (Linux's `/proc/net/dev_mcast`).
    pub fn multicast(&self) -> Vec<(Mac, u32, bool)> {
        self.filter
            .lock()
            .multicast
            .iter()
            .map(|group| (group.mac, group.users, group.global))
            .collect()
    }

    /// Whether it receives every frame, and every multicast frame.
    pub fn receive_flags(&self) -> (bool, bool) {
        let filter = self.filter.lock();
        (filter.promisc, filter.allmulti)
    }

    /// Join the multicast address `mac`, for a program (`global`, as
    /// `SIOCADDMULTI`: it counts once however often it is added) or for
    /// the stack (Linux's `dev_mc_add_global` and `dev_mc_add`).
    pub fn add_multicast(&self, mac: Mac, global: bool) {
        {
            let mut filter = self.filter.lock();
            match filter.multicast.iter_mut().find(|group| group.mac == mac) {
                Some(group) if global && group.global => {}
                Some(group) => {
                    group.global |= global;
                    group.users += 1;
                }
                None => filter.multicast.push(Group {
                    mac,
                    users: 1,
                    global,
                }),
            }
        }
        self.sync_rx_mode();
    }

    /// Leave `mac` once, as [`Interface::add_multicast`] joined it:
    /// `ENOENT` if it was not joined that way (`dev_mc_del_global`).
    pub fn delete_multicast(&self, mac: Mac, global: bool) -> Result<()> {
        {
            let mut filter = self.filter.lock();
            let at = filter
                .multicast
                .iter()
                .position(|group| group.mac == mac && (!global || group.global))
                .ok_or(Errno::ENOENT)?;
            let group = &mut filter.multicast[at];
            if global {
                group.global = false;
            }
            group.users -= 1;
            if group.users == 0 {
                filter.multicast.remove(at);
            }
        }
        self.sync_rx_mode();
        Ok(())
    }

    /// Give it the hardware address `mac` (Linux's `dev_set_mac_address`):
    /// the link takes it, and the neighbours are asked again from it
    /// (`neigh_changeaddr`).
    pub fn set_mac(&self, mac: Mac) -> Result<()> {
        self.link.set_mac(mac, self.is_up())?;
        self.neighbours.lock().clear();
        Ok(())
    }

    /// Tell the neighbours where it is (Linux's `NETDEV_NOTIFY_PEERS`,
    /// after the link moved): a gratuitous ARP request for each of its
    /// addresses (`inetdev_send_gratuitous_arp`).
    pub fn notify_peers(&self) {
        let frames = self
            .addresses()
            .iter()
            .map(|own| {
                let message = Arp {
                    operation: ARP_REQUEST,
                    sender_mac: self.mac(),
                    sender_ip: own.address,
                    target_mac: [0; 6],
                    target_ip: own.address,
                };
                ether::encode(
                    BROADCAST,
                    self.mac(),
                    ether::ETHERTYPE_ARP,
                    &message.encode(),
                )
            })
            .collect();
        self.send(frames);
    }

    pub fn addresses(&self) -> Vec<IfAddress> {
        self.addresses.lock().clone()
    }

    /// The primary address.
    pub fn address(&self) -> Option<IfAddress> {
        self.addresses.lock().first().copied()
    }

    fn has_address(&self, address: [u8; 4]) -> bool {
        self.addresses
            .lock()
            .iter()
            .any(|own| own.address == address)
    }

    /// Whether `address` is a broadcast address of one of its subnets.
    fn is_broadcast(&self, address: [u8; 4]) -> bool {
        address == [255; 4]
            || self
                .addresses
                .lock()
                .iter()
                .any(|own| own.prefix < 31 && own.broadcast() == address)
    }

    /// The neighbours it knows: address and MAC address.
    pub fn neighbours(&self) -> Vec<([u8; 4], Mac)> {
        self.neighbours
            .lock()
            .iter()
            .filter_map(|(address, entry)| match entry {
                Neighbour::Resolved(mac) => Some((*address, *mac)),
                Neighbour::Incomplete { .. } => None,
            })
            .collect()
    }

    fn arp(&self, operation: u16, target_mac: Mac, target_ip: [u8; 4]) -> Option<Vec<u8>> {
        let source = self.address()?.address;
        let destination = if operation == ARP_REQUEST {
            BROADCAST
        } else {
            target_mac
        };
        let message = Arp {
            operation,
            sender_mac: self.mac(),
            sender_ip: source,
            target_mac: if operation == ARP_REQUEST {
                [0; 6]
            } else {
                target_mac
            },
            target_ip,
        };
        Some(ether::encode(
            destination,
            self.mac(),
            ether::ETHERTYPE_ARP,
            &message.encode(),
        ))
    }

    fn frame(&self, destination: Mac, packet: &[u8]) -> Vec<u8> {
        ether::encode(destination, self.mac(), ether::ETHERTYPE_IPV4, packet)
    }

    /// Frames for `packet` to `next_hop`, or nothing while its address is
    /// asked for (then the packet waits, and the request is among them).
    /// `due` is when to ask again, if this was the first time.
    fn resolve(
        &self,
        next_hop: [u8; 4],
        packet: Vec<u8>,
        now: Duration,
        due: &mut Option<Duration>,
    ) -> Vec<Vec<u8>> {
        if self.is_broadcast(next_hop) {
            return alloc::vec![self.frame(BROADCAST, &packet)];
        }
        let mut neighbours = self.neighbours.lock();
        match neighbours.get_mut(&next_hop) {
            Some(Neighbour::Resolved(mac)) => alloc::vec![self.frame(*mac, &packet)],
            Some(Neighbour::Incomplete { queue, .. }) => {
                // Linux keeps the newest of a full queue.
                if queue.len() == UNRESOLVED_QUEUE {
                    queue.remove(0);
                    self.stats.tx_dropped.fetch_add(1, Ordering::Relaxed);
                }
                queue.push(packet);
                Vec::new()
            }
            None => {
                neighbours.insert(
                    next_hop,
                    Neighbour::Incomplete {
                        queue: alloc::vec![packet],
                        tries: 1,
                        next: now + ARP_INTERVAL,
                    },
                );
                drop(neighbours);
                *due = Some(now + ARP_INTERVAL);
                self.arp(ARP_REQUEST, [0; 6], next_hop)
                    .into_iter()
                    .collect()
            }
        }
    }

    /// An ARP message arrived: frames to send (a reply, packets that
    /// waited for the sender).
    fn arp_input(&self, payload: &[u8]) -> Vec<Vec<u8>> {
        let Some(message) = Arp::decode(payload) else {
            return Vec::new();
        };
        let for_us = self.has_address(message.target_ip);
        let mut frames = Vec::new();
        // RFC 826: update the sender's entry if there is one, and make one
        // if the message is for us. A probe (sender 0.0.0.0) teaches nothing.
        if message.sender_ip != [0; 4] && !ether::is_group(&message.sender_mac) {
            let mut neighbours = self.neighbours.lock();
            if for_us || neighbours.contains_key(&message.sender_ip) {
                let old =
                    neighbours.insert(message.sender_ip, Neighbour::Resolved(message.sender_mac));
                if let Some(Neighbour::Incomplete { queue, .. }) = old {
                    for packet in queue {
                        frames.push(self.frame(message.sender_mac, &packet));
                    }
                }
            }
        }
        if for_us && message.operation == ARP_REQUEST {
            frames.extend(self.arp(ARP_REPLY, message.sender_mac, message.sender_ip));
        }
        frames
    }

    /// Repeat ARP requests that are due, and give up on neighbours asked
    /// for too often. Returns the frames and when to look again.
    fn arp_timers(&self, now: Duration) -> (Vec<Vec<u8>>, Option<Duration>) {
        let mut ask = Vec::new();
        let mut next: Option<Duration> = None;
        {
            let mut neighbours = self.neighbours.lock();
            let mut failed = Vec::new();
            for (address, entry) in neighbours.iter_mut() {
                let Neighbour::Incomplete {
                    queue,
                    tries,
                    next: due,
                } = entry
                else {
                    continue;
                };
                if *due <= now {
                    if *tries >= ARP_TRIES {
                        self.stats
                            .tx_dropped
                            .fetch_add(queue.len() as u64, Ordering::Relaxed);
                        failed.push(*address);
                        continue;
                    }
                    *tries += 1;
                    *due = now + ARP_INTERVAL;
                    ask.push(*address);
                }
                next = Some(next.map_or(*due, |next| next.min(*due)));
            }
            for address in failed {
                neighbours.remove(&address);
            }
        }
        let frames = ask
            .into_iter()
            .filter_map(|address| self.arp(ARP_REQUEST, [0; 6], address))
            .collect();
        (frames, next)
    }

    fn send(&self, frames: Vec<Vec<u8>>) {
        self.send_from(frames, None);
    }

    /// Send frames, `sender`'s if a packet socket made them.
    pub(crate) fn send_from(&self, frames: Vec<Vec<u8>>, sender: Option<&Tap>) {
        for frame in frames {
            if !self.is_running() {
                self.stats.tx_dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            self.stats.tx_packets.fetch_add(1, Ordering::Relaxed);
            self.stats
                .tx_bytes
                .fetch_add(frame.len() as u64, Ordering::Relaxed);
            self.taps.leaves(self.index, &frame, sender);
            self.link.transmit(frame);
        }
    }
}

/// A route: packets for `destination/prefix` go out of `interface`, to
/// `gateway` or straight to their destination.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Route {
    pub destination: [u8; 4],
    pub prefix: u8,
    pub gateway: Option<[u8; 4]>,
    pub interface: u32,
    pub metric: u32,
}

/// Where a packet for some address goes.
#[derive(Clone)]
pub(crate) enum Via {
    /// To this host: loopback, or one of its own addresses.
    Local,
    /// Out of an interface, to a next hop, from a source address.
    Out {
        interface: Arc<Interface>,
        next_hop: [u8; 4],
        source: [u8; 4],
    },
}

/// The destination address in the header of `packet`.
fn destination_of(packet: &[u8]) -> Option<Address> {
    match *packet.first()? >> 4 {
        4 if packet.len() >= 20 => Some(mapped(packet[16..20].try_into().ok()?)),
        6 if packet.len() >= 40 => packet[24..40].try_into().ok(),
        _ => None,
    }
}

/// `packet`, made on this host, in pieces that fit `mtu` (RFC 791). The
/// stack sets "don't fragment" on what it sends, as Linux does with path
/// MTU discovery, which still lets the sending host itself fragment a
/// datagram larger than the first link takes; the pieces go without it.
/// Only IPv4 is cut; an IPv6 packet too large for the link is dropped.
fn fragment(packet: Vec<u8>, mtu: usize) -> Vec<Vec<u8>> {
    if packet.len() <= mtu {
        return alloc::vec![packet];
    }
    let header_len = usize::from(packet[0] & 0x0f) * 4;
    if packet[0] >> 4 != 4 || header_len < 20 || packet.len() < header_len {
        return Vec::new();
    }
    let header = &packet[..header_len];
    let payload = &packet[header_len..];
    let step = (mtu - header_len) & !7;
    if step == 0 {
        return Vec::new();
    }
    let mut pieces = Vec::new();
    let mut offset = 0;
    while offset < payload.len() {
        let end = (offset + step).min(payload.len());
        let mut piece = header.to_vec();
        piece.extend_from_slice(&payload[offset..end]);
        let total = piece.len() as u16;
        piece[2..4].copy_from_slice(&total.to_be_bytes());
        let more = if end < payload.len() { 0x2000 } else { 0 };
        let field = more | ((offset / 8) as u16 & 0x1fff);
        piece[6..8].copy_from_slice(&field.to_be_bytes());
        piece[10..12].copy_from_slice(&[0, 0]);
        let sum = crate::wire::checksum(&[&piece[..header_len]]);
        piece[10..12].copy_from_slice(&sum.to_be_bytes());
        pieces.push(piece);
        offset = end;
    }
    pieces
}

impl Stack {
    /// Make an interface of `link`, called `name`; it starts down, with
    /// no address.
    pub fn attach(&self, name: &str, link: Arc<dyn Link>) -> Arc<Interface> {
        let mtu = link.mtu();
        let mut interfaces = self.interfaces.lock();
        let index = interfaces
            .iter()
            .map(|interface| interface.index + 1)
            .max()
            .unwrap_or(LOOPBACK_INDEX + 1);
        let interface = Arc::new(Interface {
            index,
            name: String::from(name),
            link,
            up: AtomicBool::new(false),
            mtu: AtomicUsize::new(mtu),
            addresses: SpinLock::new(Vec::new()),
            neighbours: SpinLock::new(BTreeMap::new()),
            filter: SpinLock::new(Filter::default()),
            taps: self.taps.clone(),
            stats: Stats::default(),
        });
        interfaces.push(interface.clone());
        interface
    }

    /// Remove the interface `index`, with its routes.
    pub fn detach(&self, index: u32) {
        let removed = {
            let mut interfaces = self.interfaces.lock();
            let before = interfaces.len();
            interfaces.retain(|interface| interface.index != index);
            interfaces.len() != before
        };
        if removed {
            self.routes.lock().retain(|route| route.interface != index);
            self.taps.went_down(index, true);
            self.tell(0);
        }
    }

    /// The interfaces other than loopback.
    pub fn interfaces(&self) -> Vec<Arc<Interface>> {
        self.interfaces.lock().clone()
    }

    /// The interface called `name`.
    pub fn interface(&self, name: &str) -> Option<Arc<Interface>> {
        self.interfaces
            .lock()
            .iter()
            .find(|interface| interface.name == name)
            .cloned()
    }

    /// The index of the interface called `name`, loopback's too.
    pub fn index_of(&self, name: &str) -> Option<u32> {
        if name == "lo" {
            return Some(LOOPBACK_INDEX);
        }
        self.interface(name).map(|interface| interface.index)
    }

    /// The name of the interface `index`, loopback's too.
    pub fn name_of(&self, index: u32) -> Option<String> {
        if index == LOOPBACK_INDEX {
            return Some(String::from("lo"));
        }
        self.interface_by_index(index)
            .map(|interface| interface.name.clone())
    }

    pub(crate) fn interface_by_index(&self, index: u32) -> Option<Arc<Interface>> {
        self.interfaces
            .lock()
            .iter()
            .find(|interface| interface.index == index)
            .cloned()
    }

    /// Give `interface` the primary address `address`, as `SIOCSIFADDR`
    /// does, with the route to its subnet; `None` removes it.
    pub fn set_address(&self, interface: &Interface, address: Option<IfAddress>) {
        let old = {
            let mut addresses = interface.addresses.lock();
            let old = addresses.first().copied();
            match address {
                Some(address) if addresses.is_empty() => addresses.push(address),
                Some(address) => addresses[0] = address,
                None if addresses.is_empty() => {}
                None => {
                    addresses.remove(0);
                }
            }
            old
        };
        let mut routes = self.routes.lock();
        if let Some(old) = old {
            let network =
                (u32::from_be_bytes(old.address) & u32::from_be_bytes(old.mask())).to_be_bytes();
            routes.retain(|route| {
                !(route.interface == interface.index
                    && route.gateway.is_none()
                    && route.destination == network
                    && route.prefix == old.prefix)
            });
            // Routes through gateways that are no longer on a subnet of the
            // interface go, as Linux removes them.
            let left = interface.addresses();
            routes.retain(|route| {
                route.interface != interface.index
                    || route
                        .gateway
                        .is_none_or(|gateway| left.iter().any(|own| own.contains(gateway)))
            });
        }
        if let Some(address) = address {
            let network = (u32::from_be_bytes(address.address)
                & u32::from_be_bytes(address.mask()))
            .to_be_bytes();
            routes.push(Route {
                destination: network,
                prefix: address.prefix,
                gateway: None,
                interface: interface.index,
                metric: 0,
            });
        }
        drop(routes);
        self.tell(0);
    }

    /// Add `route`. Its gateway must be on a subnet of its interface.
    pub fn add_route(&self, route: Route) -> Result<()> {
        let interface = self
            .interface_by_index(route.interface)
            .ok_or(Errno::ENODEV)?;
        if route.prefix > 32 {
            return Err(Errno::EINVAL);
        }
        if let Some(gateway) = route.gateway
            && !interface
                .addresses()
                .iter()
                .any(|own| own.contains(gateway))
        {
            return Err(Errno::ENETUNREACH);
        }
        let route = Route {
            destination: (u32::from_be_bytes(route.destination)
                & u32::from_be_bytes(mask(route.prefix)))
            .to_be_bytes(),
            ..route
        };
        let mut routes = self.routes.lock();
        if routes.iter().any(|there| {
            there.destination == route.destination
                && there.prefix == route.prefix
                && there.metric == route.metric
        }) {
            return Err(Errno::EEXIST);
        }
        routes.push(route);
        Ok(())
    }

    /// Remove the route to `destination/prefix` (through `gateway`, when
    /// given).
    pub fn delete_route(
        &self,
        destination: [u8; 4],
        prefix: u8,
        gateway: Option<[u8; 4]>,
    ) -> Result<()> {
        let mut routes = self.routes.lock();
        let found = routes.iter().position(|route| {
            route.destination == destination
                && route.prefix == prefix
                && gateway.is_none_or(|gateway| route.gateway == Some(gateway))
        });
        match found {
            Some(at) => {
                routes.remove(at);
                Ok(())
            }
            None => Err(Errno::ESRCH),
        }
    }

    /// The routes, in the order they were made.
    pub fn routes(&self) -> Vec<Route> {
        self.routes.lock().clone()
    }

    /// Whether `address` is this host's: on loopback, or an address of an
    /// interface.
    pub fn is_own(&self, address: Address) -> bool {
        if is_local(address) {
            return true;
        }
        let Some(address) = v4(&address) else {
            return false;
        };
        self.interfaces
            .lock()
            .iter()
            .any(|interface| interface.has_address(address))
    }

    /// Whether a packet for `address` that reached this host is for it:
    /// an own address or a broadcast one, of an interface that is up
    /// (loopback too only while it is up), as Linux's local routes go
    /// with their interface.
    pub(crate) fn takes_destination(&self, address: Address) -> bool {
        if is_local(address) {
            return self.is_up();
        }
        let Some(address) = v4(&address) else {
            return false;
        };
        self.interfaces.lock().iter().any(|interface| {
            interface.is_up() && (interface.has_address(address) || interface.is_broadcast(address))
        })
    }

    /// Whether `address` is a broadcast address: everyone's, or that of a
    /// subnet of an interface that is up.
    pub(crate) fn is_broadcast(&self, address: Address) -> bool {
        let Some(address) = v4(&address) else {
            return false;
        };
        address == [255; 4]
            || self
                .interfaces
                .lock()
                .iter()
                .any(|interface| interface.is_up() && interface.is_broadcast(address))
    }

    /// Where a packet for `destination` goes, if anywhere. By the interface
    /// `device`, if that is not 0: then there does not have to be a route,
    /// and what has none is on the link (Linux's
    /// `ip_route_output_key_hash_rcu`), nor an own address yet, for a DHCP
    /// client's broadcasts.
    pub(crate) fn route(&self, destination: Address, device: u32) -> Option<Via> {
        if is_local(destination) {
            return (self.is_up() && matches!(device, 0 | LOOPBACK_INDEX)).then_some(Via::Local);
        }
        let destination = v4(&destination)?;
        let interfaces = self.interfaces();
        if interfaces
            .iter()
            .any(|interface| interface.is_up() && interface.has_address(destination))
        {
            return Some(Via::Local);
        }
        let bound = match device {
            0 => None,
            _ => Some(
                interfaces
                    .iter()
                    .find(|interface| interface.index == device && interface.is_up())?,
            ),
        };
        let on_link = |interface: &Arc<Interface>| Via::Out {
            interface: interface.clone(),
            next_hop: destination,
            source: interface.address().map_or([0; 4], |own| own.address),
        };
        if let Some(interface) = bound
            && destination == [255; 4]
        {
            return Some(on_link(interface));
        }
        let routes = self.routes.lock();
        let mut best: Option<(&Route, &Arc<Interface>)> = None;
        for route in routes.iter() {
            if !matches(destination, route.destination, route.prefix)
                || device != 0 && route.interface != device
            {
                continue;
            }
            // Also without a carrier, as on Linux (`ignore_routes_with_linkdown`
            // is off): packets are lost until it is back, and TCP repeats them.
            let Some(interface) = interfaces
                .iter()
                .find(|interface| interface.index == route.interface && interface.is_up())
            else {
                continue;
            };
            let better = best.is_none_or(|(chosen, _)| {
                route.prefix > chosen.prefix
                    || (route.prefix == chosen.prefix && route.metric < chosen.metric)
            });
            if better {
                best = Some((route, interface));
            }
        }
        let Some((route, interface)) = best else {
            return bound.map(on_link);
        };
        let source = interface.address()?.address;
        Some(Via::Out {
            interface: interface.clone(),
            next_hop: route.gateway.unwrap_or(destination),
            source,
        })
    }

    /// Whether a packet for `address` gets anywhere.
    pub(crate) fn reachable(&self, address: Address, device: u32) -> bool {
        self.route(address, device).is_some()
    }

    /// The source address for sending to `peer` from a socket bound to
    /// `bound`: the route's, unless the socket is bound to an address. An
    /// address of the other family cannot reach it.
    pub(crate) fn source_for(&self, bound: Address, peer: Address, device: u32) -> Result<Address> {
        let peer_v4 = v4(&peer).is_some();
        if !crate::is_any(bound) {
            return if v4(&bound).is_some() == peer_v4 {
                Ok(bound)
            } else {
                Err(Errno::ENETUNREACH)
            };
        }
        match self.route(peer, device) {
            Some(Via::Out { source, .. }) => Ok(mapped(source)),
            // To one of its own addresses, a host speaks from that address.
            Some(Via::Local) if !is_local(peer) => Ok(peer),
            _ => Ok(if peer_v4 { LOOPBACK } else { LOOPBACK6 }),
        }
    }

    /// The TCP segment size for a connection to `peer`.
    pub(crate) fn mss_for(&self, peer: Address, device: u32) -> usize {
        match self.route(peer, device) {
            Some(Via::Out { interface, .. }) => interface.mtu() - 40,
            _ => MSS,
        }
    }

    /// Send `packets` off this host; those for it come back for its own
    /// input.
    pub(crate) fn output(&self, packets: Vec<Out>) -> Vec<Out> {
        let now = self.now();
        let mut local = Vec::new();
        let mut out: Vec<(Arc<Interface>, Vec<Vec<u8>>)> = Vec::new();
        for Out { packet, device } in packets {
            let Some(destination) = destination_of(&packet) else {
                continue;
            };
            match self.route(destination, device) {
                Some(Via::Local) => local.push(Out { packet, device }),
                Some(Via::Out {
                    interface,
                    next_hop,
                    ..
                }) => {
                    let mut frames = Vec::new();
                    let mut due = None;
                    for piece in fragment(packet, interface.mtu()) {
                        frames.extend(interface.resolve(next_hop, piece, now, &mut due));
                    }
                    self.arm(due);
                    out.push((interface, frames));
                }
                None => {}
            }
        }
        for (interface, frames) in out {
            interface.send(frames);
        }
        local
    }

    /// A frame arrived on `interface`. Called by its driver, on its task.
    pub fn receive_frame(&self, interface: &Arc<Interface>, bytes: &[u8]) {
        interface.stats.rx_packets.fetch_add(1, Ordering::Relaxed);
        interface
            .stats
            .rx_bytes
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        if interface.is_up() {
            self.taps.arrived(interface.index, interface.mac(), bytes);
        }
        let frame = Frame::decode(bytes);
        let Some(frame) = frame.filter(|frame| {
            interface.is_running()
                && (frame.destination == interface.mac() || frame.destination == BROADCAST)
        }) else {
            interface.stats.rx_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        match frame.ethertype {
            ether::ETHERTYPE_ARP => interface.send(interface.arp_input(frame.payload)),
            ether::ETHERTYPE_IPV4 => {
                // A short frame's padding is not part of the packet.
                let payload = frame.payload;
                let total = payload
                    .get(2..4)
                    .map_or(0, |len| usize::from(u16::from_be_bytes([len[0], len[1]])));
                let packet = &payload[..total.min(payload.len())];
                let replies = self.receive(packet, interface.index);
                self.transmit(replies);
            }
            _ => {
                interface.stats.rx_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Run the neighbour tables' timers; returns when to run them next.
    pub(crate) fn run_arp_timers(&self) -> Option<Duration> {
        let now = self.now();
        let mut next: Option<Duration> = None;
        for interface in self.interfaces() {
            let (frames, due) = interface.arp_timers(now);
            interface.send(frames);
            if let Some(due) = due {
                next = Some(next.map_or(due, |next| next.min(due)));
            }
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_and_prefixes() {
        assert_eq!(mask(24), [255, 255, 255, 0]);
        assert_eq!(mask(0), [0; 4]);
        assert_eq!(mask(32), [255; 4]);
        assert_eq!(prefix_of([255, 255, 255, 0]), Some(24));
        assert_eq!(prefix_of([255, 255, 0, 255]), None);
        assert_eq!(prefix_of([0; 4]), Some(0));
        assert_eq!(prefix_of([255; 4]), Some(32));
        let address = IfAddress {
            address: [10, 0, 2, 15],
            prefix: 24,
        };
        assert_eq!(address.broadcast(), [10, 0, 2, 255]);
        assert!(address.contains([10, 0, 2, 2]));
        assert!(!address.contains([10, 0, 3, 2]));
    }

    #[test]
    fn fragments_fit_the_mtu_and_cover_the_packet() {
        let payload: Vec<u8> = (0..3000u32).map(|i| i as u8).collect();
        let mut packet = crate::wire::Packet {
            source: mapped([10, 0, 2, 15]),
            destination: mapped([10, 0, 2, 2]),
            protocol: crate::wire::PROTOCOL_UDP,
            ecn: crate::wire::NOT_ECT,
            payload: payload.clone(),
        }
        .encode(7);
        let pieces = fragment(packet.clone(), 1500);
        assert_eq!(pieces.len(), 3);
        let mut joined = Vec::new();
        for (n, piece) in pieces.iter().enumerate() {
            assert!(piece.len() <= 1500);
            assert_eq!(crate::wire::checksum(&[&piece[..20]]), 0);
            let field = u16::from_be_bytes([piece[6], piece[7]]);
            assert_eq!(usize::from(field & 0x1fff) * 8, joined.len());
            assert_eq!(field & 0x2000 != 0, n < 2);
            assert_eq!(field & 0x4000, 0);
            joined.extend_from_slice(&piece[20..]);
        }
        assert_eq!(joined, payload);
        packet.truncate(1500);
        packet[2..4].copy_from_slice(&1500u16.to_be_bytes());
        assert_eq!(fragment(packet.clone(), 1500), alloc::vec![packet]);
    }
}
