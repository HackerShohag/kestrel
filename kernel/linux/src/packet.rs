// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The structures programs use with packet sockets (`AF_PACKET`): `struct
//! sockaddr_ll`, the older `struct sockaddr_pkt`, `struct packet_mreq` and
//! `struct tpacket_auxdata`.
//!
//! [`kestrel_net::packet`] has the sockets, `socket.rs` what makes files of
//! them, `process.rs` the system calls.

use alloc::string::{String, ToString};

use kestrel_net::packet::{LinkAddress, Membership, Received, Style};
use kestrel_vfs::{Errno, Result};

pub const AF_PACKET: u64 = 17;
pub const SOL_PACKET: u64 = 263;

/// The options of `SOL_PACKET` that are here.
pub const PACKET_ADD_MEMBERSHIP: u64 = 1;
pub const PACKET_DROP_MEMBERSHIP: u64 = 2;
pub const PACKET_STATISTICS: u64 = 6;
pub const PACKET_AUXDATA: u64 = 8;
pub const PACKET_ORIGDEV: u64 = 9;
pub const PACKET_VERSION: u64 = 10;
pub const PACKET_QDISC_BYPASS: u64 = 20;
pub const PACKET_IGNORE_OUTGOING: u64 = 23;

/// The size of `struct sockaddr_ll`, and where its address is.
pub const SOCKADDR_LL: usize = 20;
pub const SLL_ADDR: usize = 12;
/// The size of `struct sockaddr_pkt`.
const SOCKADDR_PKT: usize = 18;
/// The size of `struct sockaddr`, enough of a `sockaddr_pkt` for a name.
pub const SOCKADDR: usize = 16;

/// The socket type (`SOCK_RAW`, `SOCK_DGRAM`, `SOCK_PACKET`) as Linux
/// numbers it.
pub fn style(kind: u64) -> Option<Style> {
    match kind {
        2 => Some(Style::Datagram),
        3 => Some(Style::Raw),
        10 => Some(Style::Old),
        _ => None,
    }
}

/// The number of a socket type.
pub fn number_of(style: Style) -> i32 {
    match style {
        Style::Datagram => 2,
        Style::Raw => 3,
        Style::Old => 10,
    }
}

/// `address` as a `struct sockaddr_ll`.
pub fn encode_address(address: &LinkAddress) -> [u8; SOCKADDR_LL] {
    let mut bytes = [0; SOCKADDR_LL];
    bytes[..2].copy_from_slice(&(AF_PACKET as u16).to_le_bytes());
    bytes[2..4].copy_from_slice(&address.protocol.to_be_bytes());
    bytes[4..8].copy_from_slice(&address.interface.to_le_bytes());
    bytes[8..10].copy_from_slice(&address.hardware.to_le_bytes());
    bytes[10] = address.kind;
    bytes[11] = address.len;
    bytes[SLL_ADDR..].copy_from_slice(&address.address);
    bytes
}

/// A `struct sockaddr_ll` that says where to send or what to bind to.
pub fn decode_address(bytes: &[u8]) -> Result<LinkAddress> {
    if bytes.len() < SOCKADDR_LL {
        return Err(Errno::EINVAL);
    }
    let half = |at: usize| [bytes[at], bytes[at + 1]];
    Ok(LinkAddress {
        protocol: u16::from_be_bytes(half(2)),
        interface: u32::from_le_bytes(bytes[4..8].try_into().expect("4 bytes")),
        hardware: u16::from_le_bytes(half(8)),
        kind: bytes[10],
        len: bytes[11],
        address: bytes[SLL_ADDR..SOCKADDR_LL].try_into().expect("8 bytes"),
    })
}

/// A `struct sockaddr_pkt`: `family`, an interface's name, a protocol.
pub fn encode_old(family: u16, name: &str, protocol: u16) -> [u8; SOCKADDR_PKT] {
    let mut bytes = [0; SOCKADDR_PKT];
    bytes[..2].copy_from_slice(&family.to_le_bytes());
    let len = name.len().min(13);
    bytes[2..2 + len].copy_from_slice(&name.as_bytes()[..len]);
    bytes[16..].copy_from_slice(&protocol.to_be_bytes());
    bytes
}

/// The interface's name in a `struct sockaddr_pkt`, or in the `struct
/// sockaddr` that is enough of it.
pub fn decode_old(bytes: &[u8]) -> Result<String> {
    let name = bytes.get(2..SOCKADDR).ok_or(Errno::EINVAL)?;
    let len = name.iter().position(|&byte| byte == 0).unwrap_or(14);
    Ok(core::str::from_utf8(&name[..len])
        .map_err(|_| Errno::ENODEV)?
        .to_string())
}

/// What a `struct packet_mreq` asks for, and of which interface.
pub fn decode_membership(bytes: &[u8]) -> Result<(u32, Membership)> {
    if bytes.len() < 16 {
        return Err(Errno::EINVAL);
    }
    let interface = u32::from_le_bytes(bytes[..4].try_into().expect("4 bytes"));
    let len = u16::from_le_bytes([bytes[6], bytes[7]]);
    let membership = match u16::from_le_bytes([bytes[4], bytes[5]]) {
        0 if len == 6 => Membership::Multicast(bytes[8..14].try_into().expect("6 bytes")),
        0 => return Err(Errno::EINVAL),
        1 => Membership::Promiscuous,
        2 => Membership::AllMulticast,
        // PACKET_MR_UNICAST: interfaces have one address.
        _ => return Err(Errno::EOPNOTSUPP),
    };
    Ok((interface, membership))
}

/// The `struct tpacket_auxdata` that goes with a frame.
pub fn auxdata(received: &Received) -> [u8; 20] {
    const TP_STATUS_USER: u32 = 1;
    let mut bytes = [0; 20];
    bytes[..4].copy_from_slice(&TP_STATUS_USER.to_le_bytes());
    bytes[4..8].copy_from_slice(&(received.whole as u32).to_le_bytes());
    bytes[8..12].copy_from_slice(&(received.whole as u32).to_le_bytes());
    bytes[14..16].copy_from_slice(&(received.network as u16).to_le_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_have_linux_s_layout() {
        let address = LinkAddress {
            protocol: 0x0806,
            interface: 2,
            hardware: 1,
            kind: 3,
            len: 6,
            address: [1, 2, 3, 4, 5, 6, 0, 0],
        };
        let bytes = encode_address(&address);
        assert_eq!(
            bytes,
            [17, 0, 8, 6, 2, 0, 0, 0, 1, 0, 3, 6, 1, 2, 3, 4, 5, 6, 0, 0]
        );
        assert_eq!(decode_address(&bytes), Ok(address));
        assert_eq!(decode_address(&bytes[..19]), Err(Errno::EINVAL));

        let old = encode_old(1, "eth0", 0x0806);
        assert_eq!(old[..8], [1, 0, b'e', b't', b'h', b'0', 0, 0]);
        assert_eq!(old[16..], [8, 6]);
        assert_eq!(decode_old(&old), Ok("eth0".to_string()));
        assert_eq!(decode_old(&old[..16]), Ok("eth0".to_string()));
        assert_eq!(decode_old(&old[..15]), Err(Errno::EINVAL));
        // A name need not end.
        assert_eq!(decode_old(&[b'x'; 16]), Ok("x".repeat(14)));
    }

    #[test]
    fn memberships_and_auxdata_have_linux_s_layout() {
        let mreq = |kind: u8, len: u8| [2, 0, 0, 0, kind, 0, len, 0, 1, 2, 3, 4, 5, 6, 0, 0];
        let group = Membership::Multicast([1, 2, 3, 4, 5, 6]);
        assert_eq!(decode_membership(&mreq(0, 6)), Ok((2, group)));
        assert_eq!(decode_membership(&mreq(0, 7)), Err(Errno::EINVAL));
        assert_eq!(
            decode_membership(&mreq(1, 0)),
            Ok((2, Membership::Promiscuous))
        );
        assert_eq!(
            decode_membership(&mreq(2, 0)),
            Ok((2, Membership::AllMulticast))
        );
        assert_eq!(decode_membership(&mreq(3, 6)), Err(Errno::EOPNOTSUPP));
        assert_eq!(decode_membership(&mreq(1, 0)[..15]), Err(Errno::EINVAL));
        let received = Received {
            len: 10,
            whole: 60,
            from: LinkAddress::default(),
            network: 14,
        };
        let expected = [
            1, 0, 0, 0, 60, 0, 0, 0, 60, 0, 0, 0, 0, 0, 14, 0, 0, 0, 0, 0,
        ];
        assert_eq!(auxdata(&received), expected);
    }
}
