// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Packets as they are on the wire: IPv4 (RFC 791), IPv6 (RFC 8200), TCP
//! (RFC 9293), UDP (RFC 768) and ICMP (RFC 792, RFC 4443) headers with
//! their checksums. Parsing checks lengths and checksums, so a damaged or
//! truncated packet is dropped here and the layers above only ever see
//! whole ones.
//!
//! Addresses are IPv6's 16 bytes everywhere, an IPv4 address mapped into
//! them as `::ffff:a.b.c.d` (RFC 4291, 2.5.5.2), so one table and one
//! socket serve both. A packet between two mapped addresses goes out as
//! IPv4, any other as IPv6.

use alloc::vec::Vec;

pub const PROTOCOL_ICMP: u8 = 1;
pub const PROTOCOL_TCP: u8 = 6;
pub const PROTOCOL_UDP: u8 = 17;
pub const PROTOCOL_ICMPV6: u8 = 58;

pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const PSH: u8 = 0x08;
pub const ACK: u8 = 0x10;

/// An address: IPv6's, or IPv4's mapped into it.
pub type Address = [u8; 16];

/// `a.b.c.d` as `::ffff:a.b.c.d`.
pub const fn mapped(v4: [u8; 4]) -> Address {
    [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, v4[0], v4[1], v4[2], v4[3],
    ]
}

/// The IPv4 address `address` maps, if it maps one.
pub fn v4(address: &Address) -> Option<[u8; 4]> {
    (address[..12] == mapped([0; 4])[..12])
        .then(|| [address[12], address[13], address[14], address[15]])
}

/// The Internet checksum: the ones' complement of the ones' complement sum
/// of 16-bit words, over `parts` taken as one run of bytes.
pub fn checksum(parts: &[&[u8]]) -> u16 {
    let mut sum = 0u32;
    let mut odd: Option<u8> = None;
    for part in parts {
        for &byte in *part {
            match odd.take() {
                Some(high) => sum += u32::from(u16::from_be_bytes([high, byte])),
                None => odd = Some(byte),
            }
        }
    }
    if let Some(high) = odd {
        sum += u32::from(u16::from_be_bytes([high, 0]));
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// The pseudo-header TCP, UDP and ICMPv6 checksums cover, and how much of
/// the buffer it takes: IPv4's 12 bytes or IPv6's 40.
fn pseudo_header(
    source: Address,
    destination: Address,
    protocol: u8,
    len: usize,
) -> ([u8; 40], usize) {
    let mut header = [0u8; 40];
    match (v4(&source), v4(&destination)) {
        (Some(source), Some(destination)) => {
            header[..4].copy_from_slice(&source);
            header[4..8].copy_from_slice(&destination);
            header[9] = protocol;
            header[10..12].copy_from_slice(&(len as u16).to_be_bytes());
            (header, 12)
        }
        _ => {
            header[..16].copy_from_slice(&source);
            header[16..32].copy_from_slice(&destination);
            header[32..36].copy_from_slice(&(len as u32).to_be_bytes());
            header[39] = protocol;
            (header, 40)
        }
    }
}

/// The checksum of `bytes` under the pseudo-header for these addresses.
pub fn checksum_with(source: Address, destination: Address, protocol: u8, bytes: &[u8]) -> u16 {
    let (pseudo, len) = pseudo_header(source, destination, protocol, bytes.len());
    checksum(&[&pseudo[..len], bytes])
}

/// An IP packet: its addresses, protocol and payload. Between mapped
/// addresses it is an IPv4 packet, otherwise an IPv6 one.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Packet {
    pub source: Address,
    pub destination: Address,
    pub protocol: u8,
    pub payload: Vec<u8>,
}

/// IPv6 extension headers, which Kestrel never sends; a packet with one is
/// dropped rather than read wrongly.
const EXTENSION_HEADERS: [u8; 7] = [0, 43, 44, 50, 51, 60, 135];

impl Packet {
    pub fn is_v4(&self) -> bool {
        v4(&self.source).is_some() && v4(&self.destination).is_some()
    }

    pub fn encode(&self, identification: u16) -> Vec<u8> {
        match (v4(&self.source), v4(&self.destination)) {
            (Some(source), Some(destination)) => {
                let len = 20 + self.payload.len();
                let mut packet = Vec::with_capacity(len);
                packet.extend_from_slice(&[0x45, 0]);
                packet.extend_from_slice(&(len as u16).to_be_bytes());
                packet.extend_from_slice(&identification.to_be_bytes());
                // Don't fragment, and no fragments.
                packet.extend_from_slice(&[0x40, 0, 64, self.protocol, 0, 0]);
                packet.extend_from_slice(&source);
                packet.extend_from_slice(&destination);
                let sum = checksum(&[&packet]);
                packet[10..12].copy_from_slice(&sum.to_be_bytes());
                packet.extend_from_slice(&self.payload);
                packet
            }
            _ => {
                let mut packet = Vec::with_capacity(40 + self.payload.len());
                packet.extend_from_slice(&[0x60, 0, 0, 0]);
                packet.extend_from_slice(&(self.payload.len() as u16).to_be_bytes());
                packet.extend_from_slice(&[self.protocol, 64]);
                packet.extend_from_slice(&self.source);
                packet.extend_from_slice(&self.destination);
                packet.extend_from_slice(&self.payload);
                packet
            }
        }
    }

    /// The packet, if it is a whole IPv4 packet (unfragmented, with a good
    /// header checksum) or a whole IPv6 one without extension headers.
    pub fn decode(packet: &[u8]) -> Option<Packet> {
        match *packet.first()? >> 4 {
            4 => Packet::decode_v4(packet),
            6 => Packet::decode_v6(packet),
            _ => None,
        }
    }

    /// The length of the IPv4 header at the start of `packet`.
    pub fn v4_header_len(packet: &[u8]) -> usize {
        packet
            .first()
            .map_or(0, |byte| usize::from(byte & 0x0f) * 4)
    }

    fn decode_v4(packet: &[u8]) -> Option<Packet> {
        let header_len = Packet::v4_header_len(packet);
        if header_len < 20 || packet.len() < header_len {
            return None;
        }
        let total = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
        if total < header_len || total > packet.len() || checksum(&[&packet[..header_len]]) != 0 {
            return None;
        }
        // Fragments (more-fragments set, or an offset) are not reassembled.
        let fragment = u16::from_be_bytes([packet[6], packet[7]]);
        if fragment & 0x3fff != 0 {
            return None;
        }
        Some(Packet {
            source: mapped(packet[12..16].try_into().ok()?),
            destination: mapped(packet[16..20].try_into().ok()?),
            protocol: packet[9],
            payload: packet[header_len..total].to_vec(),
        })
    }

    fn decode_v6(packet: &[u8]) -> Option<Packet> {
        if packet.len() < 40 {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([packet[4], packet[5]]));
        if 40 + len > packet.len() || EXTENSION_HEADERS.contains(&packet[6]) {
            return None;
        }
        let source: Address = packet[8..24].try_into().ok()?;
        let destination: Address = packet[24..40].try_into().ok()?;
        // Mapped addresses are IPv4's; on an IPv6 packet they are spoofed.
        if v4(&source).is_some() || v4(&destination).is_some() {
            return None;
        }
        Some(Packet {
            source,
            destination,
            protocol: packet[6],
            payload: packet[40..40 + len].to_vec(),
        })
    }
}

/// A TCP segment, without the addresses it travels between.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Segment {
    pub source_port: u16,
    pub destination_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    /// The maximum segment size option, on a SYN.
    pub mss: Option<u16>,
    pub payload: Vec<u8>,
}

impl Segment {
    pub fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    /// Sequence space the segment takes: its bytes, and one each for SYN
    /// and FIN.
    pub fn len(&self) -> u32 {
        self.payload.len() as u32 + u32::from(self.has(SYN)) + u32::from(self.has(FIN))
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn encode(&self, source: Address, destination: Address) -> Vec<u8> {
        let options = if self.mss.is_some() { 4 } else { 0 };
        let header_len = 20 + options;
        let mut segment = Vec::with_capacity(header_len + self.payload.len());
        segment.extend_from_slice(&self.source_port.to_be_bytes());
        segment.extend_from_slice(&self.destination_port.to_be_bytes());
        segment.extend_from_slice(&self.seq.to_be_bytes());
        segment.extend_from_slice(&self.ack.to_be_bytes());
        segment.push(((header_len / 4) as u8) << 4);
        segment.push(self.flags);
        segment.extend_from_slice(&self.window.to_be_bytes());
        segment.extend_from_slice(&[0, 0, 0, 0]);
        if let Some(mss) = self.mss {
            segment.extend_from_slice(&[2, 4]);
            segment.extend_from_slice(&mss.to_be_bytes());
        }
        segment.extend_from_slice(&self.payload);
        let sum = checksum_with(source, destination, PROTOCOL_TCP, &segment);
        segment[16..18].copy_from_slice(&sum.to_be_bytes());
        segment
    }

    /// The segment, if its lengths add up and its checksum is right.
    pub fn decode(bytes: &[u8], source: Address, destination: Address) -> Option<Segment> {
        if bytes.len() < 20 {
            return None;
        }
        let header_len = usize::from(bytes[12] >> 4) * 4;
        if header_len < 20 || header_len > bytes.len() {
            return None;
        }
        if checksum_with(source, destination, PROTOCOL_TCP, bytes) != 0 {
            return None;
        }
        let word =
            |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().expect("in the header"));
        let half = |at: usize| u16::from_be_bytes([bytes[at], bytes[at + 1]]);
        let mut mss = None;
        let mut at = 20;
        while at < header_len {
            match bytes[at] {
                0 => break,
                1 => at += 1,
                kind => {
                    let len = usize::from(*bytes.get(at + 1)?);
                    if len < 2 || at + len > header_len {
                        return None;
                    }
                    if kind == 2 && len == 4 {
                        mss = Some(half(at + 2));
                    }
                    at += len;
                }
            }
        }
        Some(Segment {
            source_port: half(0),
            destination_port: half(2),
            seq: word(4),
            ack: word(8),
            flags: bytes[13] & 0x3f,
            window: half(14),
            mss,
            payload: bytes[header_len..].to_vec(),
        })
    }
}

/// A UDP datagram, without its addresses.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Datagram {
    pub source_port: u16,
    pub destination_port: u16,
    pub payload: Vec<u8>,
}

impl Datagram {
    pub fn encode(&self, source: Address, destination: Address) -> Vec<u8> {
        let len = 8 + self.payload.len();
        let mut datagram = Vec::with_capacity(len);
        datagram.extend_from_slice(&self.source_port.to_be_bytes());
        datagram.extend_from_slice(&self.destination_port.to_be_bytes());
        datagram.extend_from_slice(&(len as u16).to_be_bytes());
        datagram.extend_from_slice(&[0, 0]);
        datagram.extend_from_slice(&self.payload);
        // A computed zero is sent as all ones: zero means "no checksum".
        let sum = match checksum_with(source, destination, PROTOCOL_UDP, &datagram) {
            0 => 0xffff,
            sum => sum,
        };
        datagram[6..8].copy_from_slice(&sum.to_be_bytes());
        datagram
    }

    pub fn decode(bytes: &[u8], source: Address, destination: Address) -> Option<Datagram> {
        if bytes.len() < 8 {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
        if len < 8 || len > bytes.len() {
            return None;
        }
        let bytes = &bytes[..len];
        let sent = u16::from_be_bytes([bytes[6], bytes[7]]);
        // IPv6 has no header checksum, so UDP over it must carry one.
        let v6 = v4(&source).is_none() || v4(&destination).is_none();
        if (sent != 0 || v6) && checksum_with(source, destination, PROTOCOL_UDP, bytes) != 0 {
            return None;
        }
        Some(Datagram {
            source_port: u16::from_be_bytes([bytes[0], bytes[1]]),
            destination_port: u16::from_be_bytes([bytes[2], bytes[3]]),
            payload: bytes[8..].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Address = mapped([127, 0, 0, 1]);
    const B: Address = mapped([127, 0, 0, 2]);
    const C: Address = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

    #[test]
    fn the_checksum_matches_rfc_1071() {
        // The example of RFC 1071, section 3.
        let bytes = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        assert_eq!(checksum(&[&bytes]), !0xddf2);
        // Split anywhere, the same.
        assert_eq!(checksum(&[&bytes[..3], &bytes[3..]]), !0xddf2);
    }

    #[test]
    fn packets_round_trip_and_damage_is_dropped() {
        let segment = Segment {
            source_port: 40000,
            destination_port: 80,
            seq: 0xfffffff0,
            ack: 7,
            flags: SYN | ACK,
            window: 65535,
            mss: Some(1460),
            payload: b"hello".to_vec(),
        };
        let packet = Packet {
            source: A,
            destination: B,
            protocol: PROTOCOL_TCP,
            payload: segment.encode(A, B),
        }
        .encode(1);
        let ip = Packet::decode(&packet).unwrap();
        assert_eq!(
            (ip.source, ip.destination, ip.protocol),
            (A, B, PROTOCOL_TCP)
        );
        assert_eq!(Segment::decode(&ip.payload, A, B), Some(segment.clone()));
        assert_eq!(segment.len(), 6);
        // The wrong addresses, a flipped bit, a short packet: all dropped.
        assert_eq!(Segment::decode(&ip.payload, A, A), None);
        let mut damaged = ip.payload.clone();
        damaged[25] ^= 1;
        assert_eq!(Segment::decode(&damaged, A, B), None);
        assert_eq!(Packet::decode(&packet[..10]), None);
        let mut header = packet.clone();
        header[8] ^= 1;
        assert_eq!(Packet::decode(&header), None);

        let datagram = Datagram {
            source_port: 5000,
            destination_port: 53,
            payload: b"query".to_vec(),
        };
        let bytes = datagram.encode(A, B);
        assert_eq!(Datagram::decode(&bytes, A, B), Some(datagram));
        // Swapped addresses sum the same; a different one does not.
        assert_eq!(Datagram::decode(&bytes, A, mapped([10, 0, 0, 1])), None);
    }

    #[test]
    fn ipv6_packets_round_trip() {
        let datagram = Datagram {
            source_port: 5000,
            destination_port: 53,
            payload: b"query".to_vec(),
        };
        let packet = Packet {
            source: C,
            destination: C,
            protocol: PROTOCOL_UDP,
            payload: datagram.encode(C, C),
        };
        let bytes = packet.encode(1);
        assert_eq!(bytes[0] >> 4, 6);
        assert_eq!(bytes.len(), 40 + 8 + 5);
        let decoded = Packet::decode(&bytes).unwrap();
        assert_eq!(decoded, packet);
        assert!(!decoded.is_v4());
        assert_eq!(Datagram::decode(&decoded.payload, C, C), Some(datagram));
        // Under the IPv6 pseudo-header a zero checksum is not "none".
        let mut unsummed = decoded.payload.clone();
        unsummed[6..8].copy_from_slice(&[0, 0]);
        assert_eq!(Datagram::decode(&unsummed, C, C), None);
        // Mapped addresses on both ends make an IPv4 packet.
        let v4 = Packet {
            source: A,
            destination: B,
            protocol: PROTOCOL_UDP,
            payload: Vec::new(),
        };
        assert_eq!(v4.encode(1)[0], 0x45);
        assert_eq!(Packet::decode(&bytes[..39]), None);
    }
}
