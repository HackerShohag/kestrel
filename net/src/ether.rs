// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Ethernet II frames (IEEE 802.3, the frame without its preamble and
//! check sequence, which the card adds and removes) and ARP for IPv4 over
//! Ethernet (RFC 826). As in [`crate::wire`], parsing checks lengths, so
//! the layers above see only whole frames and messages.

use alloc::vec::Vec;

/// A hardware (MAC) address.
pub type Mac = [u8; 6];

/// The address every station on the link takes.
pub const BROADCAST: Mac = [0xff; 6];

pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;
pub const ETHERTYPE_IPV6: u16 = 0x86dd;

/// Destination, source and type.
pub const HEADER: usize = 14;
/// The shortest frame on the wire, without its check sequence. As in
/// Linux, the stack does not pad to it: the device does, or its driver
/// where the device does not (Linux's `eth_skb_pad`).
pub const MIN_FRAME: usize = 60;
/// The payload a standard frame carries.
pub const MTU: usize = 1500;

/// Whether `mac` is a group (multicast or broadcast) address.
pub fn is_group(mac: &Mac) -> bool {
    mac[0] & 1 != 0
}

/// A frame as it arrived: its addresses, its type and what it carries
/// (with the padding of a short frame, which the protocols above find by
/// their own lengths).
#[derive(Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub destination: Mac,
    pub source: Mac,
    pub ethertype: u16,
    pub payload: &'a [u8],
}

impl<'a> Frame<'a> {
    /// The frame in `bytes`, if it has a whole header and a type rather
    /// than an 802.3 length (values up to 1500 are lengths: such frames
    /// carry LLC, which nothing here speaks).
    pub fn decode(bytes: &'a [u8]) -> Option<Frame<'a>> {
        if bytes.len() < HEADER {
            return None;
        }
        let ethertype = u16::from_be_bytes([bytes[12], bytes[13]]);
        if ethertype < 0x0600 {
            return None;
        }
        Some(Frame {
            destination: bytes[0..6].try_into().ok()?,
            source: bytes[6..12].try_into().ok()?,
            ethertype,
            payload: &bytes[HEADER..],
        })
    }
}

/// A frame from `source` to `destination` carrying `payload` of type
/// `ethertype`, as long as that ([`MIN_FRAME`] says who pads).
pub fn encode(destination: Mac, source: Mac, ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(HEADER + payload.len());
    frame.extend_from_slice(&destination);
    frame.extend_from_slice(&source);
    frame.extend_from_slice(&ethertype.to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

pub const ARP_REQUEST: u16 = 1;
pub const ARP_REPLY: u16 = 2;
/// An ARP message for IPv4 over Ethernet.
const ARP_LEN: usize = 28;

/// An ARP message: who has `target_ip`, tell `sender_ip` (a request), or
/// `sender_ip` is at `sender_mac` (a reply).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arp {
    pub operation: u16,
    pub sender_mac: Mac,
    pub sender_ip: [u8; 4],
    pub target_mac: Mac,
    pub target_ip: [u8; 4],
}

impl Arp {
    /// The message in `bytes`, if it is one for IPv4 addresses over
    /// Ethernet; trailing bytes (a frame's padding) are ignored.
    pub fn decode(bytes: &[u8]) -> Option<Arp> {
        if bytes.len() < ARP_LEN || bytes[0..6] != [0, 1, 8, 0, 6, 4] {
            return None;
        }
        Some(Arp {
            operation: u16::from_be_bytes([bytes[6], bytes[7]]),
            sender_mac: bytes[8..14].try_into().ok()?,
            sender_ip: bytes[14..18].try_into().ok()?,
            target_mac: bytes[18..24].try_into().ok()?,
            target_ip: bytes[24..28].try_into().ok()?,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut message = Vec::with_capacity(ARP_LEN);
        // Hardware type 1 (Ethernet), protocol IPv4, address lengths 6 and 4.
        message.extend_from_slice(&[0, 1, 8, 0, 6, 4]);
        message.extend_from_slice(&self.operation.to_be_bytes());
        message.extend_from_slice(&self.sender_mac);
        message.extend_from_slice(&self.sender_ip);
        message.extend_from_slice(&self.target_mac);
        message.extend_from_slice(&self.target_ip);
        message
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Mac = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
    const B: Mac = [0x52, 0x55, 10, 0, 2, 2];

    #[test]
    fn a_frame_round_trips_and_short_ones_are_not_padded() {
        let frame = encode(B, A, ETHERTYPE_IPV4, &[1, 2, 3]);
        assert_eq!(frame.len(), HEADER + 3);
        let decoded = Frame::decode(&frame).unwrap();
        assert_eq!(decoded.destination, B);
        assert_eq!(decoded.source, A);
        assert_eq!(decoded.ethertype, ETHERTYPE_IPV4);
        assert_eq!(&decoded.payload[..3], &[1, 2, 3]);

        let long = encode(B, A, ETHERTYPE_IPV6, &[7; 1500]);
        assert_eq!(long.len(), HEADER + 1500);
        assert_eq!(Frame::decode(&long).unwrap().payload, &[7; 1500][..]);
    }

    #[test]
    fn truncated_frames_and_802_3_lengths_are_dropped() {
        let frame = encode(B, A, ETHERTYPE_ARP, &[]);
        assert!(Frame::decode(&frame[..13]).is_none());
        let mut llc = frame.clone();
        llc[12..14].copy_from_slice(&46u16.to_be_bytes());
        assert!(Frame::decode(&llc).is_none());
    }

    #[test]
    fn group_addresses() {
        assert!(is_group(&BROADCAST));
        assert!(is_group(&[0x33, 0x33, 0, 0, 0, 1]));
        assert!(!is_group(&A));
    }

    #[test]
    fn an_arp_message_round_trips_and_others_are_refused() {
        let request = Arp {
            operation: ARP_REQUEST,
            sender_mac: A,
            sender_ip: [10, 0, 2, 15],
            target_mac: [0; 6],
            target_ip: [10, 0, 2, 2],
        };
        let mut bytes = request.encode();
        assert_eq!(bytes.len(), 28);
        assert_eq!(Arp::decode(&bytes), Some(request));
        // A frame's padding after it changes nothing.
        bytes.resize(46, 0);
        assert_eq!(Arp::decode(&bytes), Some(request));
        assert!(Arp::decode(&bytes[..27]).is_none());
        // Another hardware type, or IPv6 addresses.
        bytes[1] = 6;
        assert!(Arp::decode(&bytes).is_none());
        bytes[1] = 1;
        bytes[2..4].copy_from_slice(&ETHERTYPE_IPV6.to_be_bytes());
        assert!(Arp::decode(&bytes).is_none());
    }
}
