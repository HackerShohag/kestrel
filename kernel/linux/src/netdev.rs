// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Network interfaces as socket `ioctl`s show them: `struct ifreq` and
//! `struct ifconf` (the `SIOCGIF*` and `SIOCSIF*` requests).
//!
//! The stack has one interface, loopback: `lo`, index 1, always up, with
//! 127.0.0.1/8 and ::1. Setting what it already is (bringing it up, giving
//! it 127.0.0.1, as `ip link set lo up` and `ifconfig lo up 127.0.0.1` do)
//! succeeds; anything else is refused, since nothing could change.

use kestrel_vfs::{Errno, Result};

pub const SIOCGIFNAME: u32 = 0x8910;
pub const SIOCGIFCONF: u32 = 0x8912;
pub const SIOCGIFFLAGS: u32 = 0x8913;
pub const SIOCSIFFLAGS: u32 = 0x8914;
pub const SIOCGIFADDR: u32 = 0x8915;
pub const SIOCSIFADDR: u32 = 0x8916;
pub const SIOCGIFNETMASK: u32 = 0x891b;
pub const SIOCGIFMTU: u32 = 0x8921;
pub const SIOCGIFHWADDR: u32 = 0x8927;
pub const SIOCGIFINDEX: u32 = 0x8933;
pub const SIOCGIFTXQLEN: u32 = 0x8942;

/// The size of `struct ifreq`: a name, then a union of 24 bytes.
pub const IFREQ_SIZE: usize = 40;

const NAME: &[u8] = b"lo";
const INDEX: i32 = 1;
/// IFF_UP, IFF_LOOPBACK, IFF_RUNNING.
const FLAGS: u16 = 0x1 | 0x8 | 0x40;
const IFF_UP: u16 = 0x1;
/// Linux's loopback MTU.
const MTU: i32 = 65536;
const TX_QUEUE: i32 = 1000;
const ARPHRD_LOOPBACK: u16 = 772;
const AF_INET: u16 = 2;
const ADDRESS: [u8; 4] = [127, 0, 0, 1];
const NETMASK: [u8; 4] = [255, 0, 0, 0];

/// Whether `request` is one of the interface requests here.
pub fn is_interface_request(request: u32) -> bool {
    matches!(
        request,
        SIOCGIFNAME
            | SIOCGIFFLAGS
            | SIOCSIFFLAGS
            | SIOCGIFADDR
            | SIOCSIFADDR
            | SIOCGIFNETMASK
            | SIOCGIFMTU
            | SIOCGIFHWADDR
            | SIOCGIFINDEX
            | SIOCGIFTXQLEN
    )
}

/// Write `struct sockaddr_in` for `address` at `at`.
fn sockaddr_in(at: &mut [u8], family: u16, address: [u8; 4]) {
    at[..16].fill(0);
    at[..2].copy_from_slice(&family.to_le_bytes());
    at[4..8].copy_from_slice(&address);
}

/// Whether the interface named in `request` is loopback's.
fn names_loopback(request: &[u8; IFREQ_SIZE]) -> bool {
    let name = &request[..16];
    let len = name.iter().position(|&byte| byte == 0).unwrap_or(16);
    &name[..len] == NAME
}

/// Answer the interface request `request` on `ifreq` in place. Setting is
/// for `privileged` callers (CAP_NET_ADMIN).
pub fn answer(request: u32, ifreq: &mut [u8; IFREQ_SIZE], privileged: bool) -> Result<()> {
    if request == SIOCGIFNAME {
        let index = i32::from_le_bytes(ifreq[16..20].try_into().expect("4 bytes"));
        if index != INDEX {
            return Err(Errno::ENODEV);
        }
        ifreq[..16].fill(0);
        ifreq[..NAME.len()].copy_from_slice(NAME);
        return Ok(());
    }
    if !names_loopback(ifreq) {
        return Err(Errno::ENODEV);
    }
    let union = &mut ifreq[16..];
    let int = |union: &mut [u8], value: i32| union[..4].copy_from_slice(&value.to_le_bytes());
    match request {
        SIOCGIFFLAGS => union[..2].copy_from_slice(&FLAGS.to_le_bytes()),
        SIOCGIFADDR => sockaddr_in(union, AF_INET, ADDRESS),
        SIOCGIFNETMASK => sockaddr_in(union, AF_INET, NETMASK),
        SIOCGIFMTU => int(union, MTU),
        SIOCGIFINDEX => int(union, INDEX),
        SIOCGIFTXQLEN => int(union, TX_QUEUE),
        SIOCGIFHWADDR => {
            union[..16].fill(0);
            union[..2].copy_from_slice(&ARPHRD_LOOPBACK.to_le_bytes());
        }
        SIOCSIFFLAGS | SIOCSIFADDR => {
            if !privileged {
                return Err(Errno::EPERM);
            }
            let same = if request == SIOCSIFFLAGS {
                u16::from_le_bytes([union[0], union[1]]) & IFF_UP != 0
            } else {
                union[..2] == AF_INET.to_le_bytes() && union[4..8] == ADDRESS
            };
            if !same {
                return Err(Errno::EOPNOTSUPP);
            }
        }
        _ => return Err(Errno::ENOTTY),
    }
    Ok(())
}

/// `SIOCGIFCONF`: the entries (an `ifreq` with an IPv4 address each) that
/// fit in `room` bytes, and their length.
pub fn configuration(room: usize) -> ([u8; IFREQ_SIZE], usize) {
    let mut entry = [0u8; IFREQ_SIZE];
    entry[..NAME.len()].copy_from_slice(NAME);
    sockaddr_in(&mut entry[16..], AF_INET, ADDRESS);
    let len = if room >= IFREQ_SIZE { IFREQ_SIZE } else { 0 };
    (entry, len)
}

/// What `SIOCGIFCONF` with no buffer answers: the length all entries take.
pub const CONFIGURATION_SIZE: usize = IFREQ_SIZE;

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &[u8]) -> [u8; IFREQ_SIZE] {
        let mut ifreq = [0u8; IFREQ_SIZE];
        ifreq[..name.len()].copy_from_slice(name);
        ifreq
    }

    #[test]
    fn loopback_is_the_one_interface() {
        let mut ifreq = named(b"lo");
        answer(SIOCGIFFLAGS, &mut ifreq, false).unwrap();
        assert_eq!(u16::from_le_bytes([ifreq[16], ifreq[17]]), 0x49);
        answer(SIOCGIFINDEX, &mut ifreq, false).unwrap();
        assert_eq!(ifreq[16..20], 1i32.to_le_bytes());
        answer(SIOCGIFNAME, &mut ifreq, false).unwrap();
        assert_eq!(&ifreq[..3], b"lo\0");
        answer(SIOCGIFADDR, &mut ifreq, false).unwrap();
        assert_eq!(ifreq[20..24], [127, 0, 0, 1]);
        assert_eq!(
            answer(SIOCGIFFLAGS, &mut named(b"eth0"), false),
            Err(Errno::ENODEV)
        );
        let mut index = named(b"");
        index[16] = 2;
        assert_eq!(answer(SIOCGIFNAME, &mut index, false), Err(Errno::ENODEV));
    }

    #[test]
    fn only_what_it_is_can_be_set() {
        let mut up = named(b"lo");
        up[16] = 0x49;
        assert_eq!(answer(SIOCSIFFLAGS, &mut up, false), Err(Errno::EPERM));
        assert_eq!(answer(SIOCSIFFLAGS, &mut up, true), Ok(()));
        let mut down = named(b"lo");
        down[16] = 0x48;
        assert_eq!(
            answer(SIOCSIFFLAGS, &mut down, true),
            Err(Errno::EOPNOTSUPP)
        );
        let mut address = named(b"lo");
        address[16..18].copy_from_slice(&2u16.to_le_bytes());
        address[20..24].copy_from_slice(&[127, 0, 0, 1]);
        assert_eq!(answer(SIOCSIFADDR, &mut address, true), Ok(()));
        address[23] = 2;
        assert_eq!(
            answer(SIOCSIFADDR, &mut address, true),
            Err(Errno::EOPNOTSUPP)
        );
        assert_eq!(configuration(39).1, 0);
        let (entry, len) = configuration(200);
        assert_eq!((len, &entry[..2], entry[20]), (IFREQ_SIZE, &b"lo"[..], 127));
    }
}
