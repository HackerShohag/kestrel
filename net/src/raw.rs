// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! ICMP echo, and the sockets that work below TCP and UDP.
//!
//! - The stack answers an echo request to one of its addresses, over
//!   IPv4 (ICMP, RFC 792) and IPv6 (ICMPv6, RFC 4443).
//! - A raw socket (`SOCK_RAW`) gets a copy of every packet of its protocol
//!   for its family: IPv4 ones with their header, IPv6 ones without, as on
//!   Linux. It sends its payload under a header the stack writes, or, with
//!   `IP_HDRINCL` (always for `IPPROTO_RAW`), a whole IPv4 packet whose
//!   length, checksum, identification and source the stack fills in. An
//!   ICMP one can block message types (`ICMP_FILTER`, `ICMP6_FILTER`).
//! - A ping socket (`SOCK_DGRAM` with `IPPROTO_ICMP` or `IPPROTO_ICMPV6`)
//!   sends echo requests under an identifier the stack gives it, like a
//!   port, and gets only the replies that carry it. It uses the UDP code
//!   with a table of its own.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

use crate::wire::{Address, PROTOCOL_ICMP, PROTOCOL_ICMPV6, Packet, checksum, checksum_with, v4};
use crate::{ANY4, Endpoint, Family, MTU, Out, Stack, is_any, on_device, takers};

/// The protocol of a raw socket that only sends whole IPv4 packets.
pub const IPPROTO_RAW: u8 = 255;

const ECHO_REPLY: u8 = 0;
const ECHO_REQUEST: u8 = 8;
const ECHO_REQUEST6: u8 = 128;
const ECHO_REPLY6: u8 = 129;

/// Packets a raw socket holds before it drops new ones.
const RAW_QUEUE: usize = 256;

/// A raw socket's place in the stack.
pub(crate) struct Raw {
    pub(crate) id: u32,
    pub(crate) key: usize,
    pub(crate) family: Family,
    pub(crate) protocol: u8,
    /// The address it is bound to (only packets for it come, unless it is
    /// any) and its connected peer (only packets from it come).
    pub(crate) filter: SpinLock<(Address, Option<Address>)>,
    /// The interface it is bound to, or 0.
    pub(crate) device: AtomicU32,
    pub(crate) header_included: AtomicBool,
    /// ICMP message types it does not take, a bit each: `ICMP_FILTER`
    /// (the first word, IPv4) or `ICMP6_FILTER`.
    pub(crate) blocked: SpinLock<[u32; 8]>,
    pub(crate) queue: SpinLock<VecDeque<(Address, Vec<u8>)>>,
}

impl Raw {
    fn takes(&self, ip: &Packet, from: u32) -> bool {
        if !on_device(self.device.load(Ordering::Relaxed), from)
            || self.protocol != ip.protocol
            || self.protocol == IPPROTO_RAW
            || (self.family == Family::V4) != ip.is_v4()
        {
            return false;
        }
        let (local, peer) = *self.filter.lock();
        if !(is_any(local) || local == ip.destination) || peer.is_some_and(|peer| peer != ip.source)
        {
            return false;
        }
        let icmp = matches!(
            (self.family, self.protocol),
            (Family::V4, PROTOCOL_ICMP) | (Family::V6, PROTOCOL_ICMPV6)
        );
        match ip.payload.first() {
            Some(&kind) if icmp => {
                let kind = usize::from(kind);
                // ICMP_FILTER covers the first 32 types only.
                let covered = self.family == Family::V6 || kind < 32;
                !covered || self.blocked.lock()[kind / 32] & (1 << (kind % 32)) == 0
            }
            _ => true,
        }
    }

    /// Whether it is an ICMP socket of its family, which can filter.
    pub(crate) fn filters(&self) -> bool {
        matches!(
            (self.family, self.protocol),
            (Family::V4, PROTOCOL_ICMP) | (Family::V6, PROTOCOL_ICMPV6)
        )
    }

    /// Whether it sends whole IPv4 packets.
    fn sends_headers(&self) -> bool {
        self.family == Family::V4
            && (self.protocol == IPPROTO_RAW || self.header_included.load(Ordering::Relaxed))
    }
}

/// The checksum of an ICMP message: over the message alone for IPv4,
/// under the pseudo-header for IPv6.
fn icmp_checksum(source: Address, destination: Address, message: &[u8]) -> u16 {
    if v4(&source).is_some() && v4(&destination).is_some() {
        checksum(&[message])
    } else {
        checksum_with(source, destination, PROTOCOL_ICMPV6, message)
    }
}

/// Write the checksum into the ICMP message `message`.
fn seal(source: Address, destination: Address, message: &mut [u8]) {
    message[2..4].copy_from_slice(&[0, 0]);
    let sum = icmp_checksum(source, destination, message);
    message[2..4].copy_from_slice(&sum.to_be_bytes());
}

/// The echo request a ping socket sends for `data`, under its identifier
/// `ident`: `data` has to be an echo request of the family already.
pub(crate) fn echo_request(
    data: &[u8],
    ident: u16,
    source: Address,
    destination: Address,
) -> Result<(u8, Vec<u8>)> {
    let (protocol, request) = if v4(&destination).is_some() {
        (PROTOCOL_ICMP, ECHO_REQUEST)
    } else {
        (PROTOCOL_ICMPV6, ECHO_REQUEST6)
    };
    if data.len() < 8 || data[0] != request || data[1] != 0 {
        return Err(Errno::EINVAL);
    }
    let mut message = data.to_vec();
    message[4..6].copy_from_slice(&ident.to_be_bytes());
    seal(source, destination, &mut message);
    Ok((protocol, message))
}

impl Stack {
    /// A raw socket for `protocol`, in the table from now on.
    pub(crate) fn new_raw(&self, family: Family, protocol: u8) -> Arc<Raw> {
        let id = self.next_raw.fetch_add(1, Ordering::Relaxed);
        let any = match family {
            Family::V4 => crate::ANY4,
            Family::V6 => crate::ANY,
        };
        let raw = Arc::new(Raw {
            id,
            key: crate::new_key(),
            family,
            protocol,
            filter: SpinLock::new((any, None)),
            device: AtomicU32::new(0),
            header_included: AtomicBool::new(protocol == IPPROTO_RAW),
            blocked: SpinLock::new([0; 8]),
            queue: SpinLock::new(VecDeque::new()),
        });
        self.raw.lock().insert(id, raw.clone());
        raw
    }

    /// A copy of `packet` for each raw socket that takes it.
    pub(crate) fn raw_input(&self, ip: &Packet, packet: &[u8], from: u32) {
        let sockets: Vec<Arc<Raw>> = self
            .raw
            .lock()
            .values()
            .filter(|raw| raw.takes(ip, from))
            .cloned()
            .collect();
        for raw in sockets {
            let data = if ip.is_v4() {
                packet.to_vec()
            } else {
                ip.payload.clone()
            };
            let mut queue = raw.queue.lock();
            if queue.len() < RAW_QUEUE {
                queue.push_back((ip.source, data));
            }
            drop(queue);
            self.tell(raw.key);
        }
    }

    /// An ICMP message for this host: an echo request is answered, an echo
    /// reply goes to the ping socket whose identifier it carries.
    pub(crate) fn icmp_input(&self, ip: &Packet, device: u32) -> Vec<Out> {
        let message = &ip.payload;
        if message.len() < 8 || icmp_checksum(ip.source, ip.destination, message) != 0 {
            return Vec::new();
        }
        let (request, reply) = if ip.is_v4() {
            (ECHO_REQUEST, ECHO_REPLY)
        } else {
            (ECHO_REQUEST6, ECHO_REPLY6)
        };
        if message[1] != 0 {
            return Vec::new();
        }
        if message[0] == request {
            let mut answer = message.clone();
            answer[0] = reply;
            seal(ip.destination, ip.source, &mut answer);
            let packet = Packet {
                source: ip.destination,
                destination: ip.source,
                protocol: ip.protocol,
                ecn: crate::wire::NOT_ECT,
                payload: answer,
            };
            return alloc::vec![Out {
                packet: packet.encode(self.id() as u16),
                device: 0,
            }];
        }
        if message[0] == reply {
            let ident = u16::from_be_bytes([message[4], message[5]]);
            let from = Endpoint {
                address: ip.source,
                port: 0,
            };
            for socket in takers(&self.ping, ident, &from, &ip.destination, device, false) {
                socket.deliver(from, message.clone());
                self.tell(socket.key);
            }
        }
        Vec::new()
    }

    /// Send `data` from raw socket `raw` to `peer`, an address on this host
    /// of the socket's family.
    pub(crate) fn send_raw(&self, raw: &Raw, data: &[u8], peer: Address) -> Result<usize> {
        let device = raw.device.load(Ordering::Relaxed);
        let packet = if raw.sends_headers() {
            let header_len = Packet::v4_header_len(data);
            if data.len() < 20 || header_len < 20 || header_len > data.len() {
                return Err(Errno::EINVAL);
            }
            if data.len() > MTU {
                return Err(Errno::EMSGSIZE);
            }
            let mut packet = data.to_vec();
            packet[2..4].copy_from_slice(&(data.len() as u16).to_be_bytes());
            if packet[4..6] == [0, 0] {
                packet[4..6].copy_from_slice(&(self.id() as u16).to_be_bytes());
            }
            if packet[12..16] == [0; 4] {
                let source = self.source_for(ANY4, peer, device)?;
                packet[12..16].copy_from_slice(&source[12..]);
            }
            packet[10..12].copy_from_slice(&[0, 0]);
            let sum = checksum(&[&packet[..header_len]]);
            packet[10..12].copy_from_slice(&sum.to_be_bytes());
            packet
        } else {
            let header = if raw.family == Family::V4 { 20 } else { 0 };
            if data.len() > MTU - header {
                return Err(Errno::EMSGSIZE);
            }
            let local = raw.filter.lock().0;
            let source = self.source_for(local, peer, device)?;
            let mut payload = data.to_vec();
            // ICMPv6 is checksummed by the stack, whoever sends it.
            if raw.protocol == PROTOCOL_ICMPV6 && raw.family == Family::V6 {
                if payload.len() < 4 {
                    return Err(Errno::EINVAL);
                }
                payload[2..4].copy_from_slice(&[0, 0]);
                let sum = checksum_with(source, peer, PROTOCOL_ICMPV6, &payload);
                payload[2..4].copy_from_slice(&sum.to_be_bytes());
            }
            Packet {
                source,
                destination: peer,
                protocol: raw.protocol,
                ecn: crate::wire::NOT_ECT,
                payload,
            }
            .encode(self.id() as u16)
        };
        self.transmit(alloc::vec![Out { packet, device }]);
        Ok(data.len())
    }
}

/// An IPv4 header with nothing after it, for tests: the packet a raw
/// socket with `IP_HDRINCL` hands the stack.
#[cfg(test)]
pub(crate) fn bare_header(protocol: u8, destination: [u8; 4], payload: &[u8]) -> Vec<u8> {
    use crate::wire::mapped;
    let mut packet = Packet {
        source: mapped([0; 4]),
        destination: mapped(destination),
        protocol,
        ecn: crate::wire::NOT_ECT,
        payload: payload.to_vec(),
    }
    .encode(0);
    // What a program leaves to the stack.
    packet[2..6].copy_from_slice(&[0; 4]);
    packet[10..16].copy_from_slice(&[0; 6]);
    packet
}
