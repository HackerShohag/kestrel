// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Network interfaces as socket `ioctl`s show them: `struct ifreq` and
//! `struct ifconf` (the `SIOCGIF*` and `SIOCSIF*` requests), routes as
//! `struct rtentry` (`SIOCADDRT`, `SIOCDELRT`), and the tables of
//! `/proc/net` (`dev`, `route`, `arp`) that BusyBox's `ifconfig`,
//! `route` and `arp` read.
//!
//! Every stack has loopback: `lo`, index 1, with 127.0.0.1/8 and ::1. It
//! can be brought up and down (a new network namespace's starts down);
//! giving it 127.0.0.1, as `ifconfig lo 127.0.0.1` does, succeeds, any
//! other address is refused. The first network namespace's stack also
//! has the Ethernet interfaces drivers registered (`eth0`, ...), which
//! take an IPv4 address and mask as Linux's do.

use alloc::string::String;
use alloc::sync::Arc;
use core::fmt::Write;

use kestrel_core::sync::SpinLock;
use kestrel_net::iface::{IfAddress, Route, class_prefix, prefix_of};
use kestrel_net::{Interface, Stack};
use kestrel_vfs::{Errno, Result};

pub const SIOCGIFNAME: u32 = 0x8910;
pub const SIOCGIFCONF: u32 = 0x8912;
pub const SIOCGIFFLAGS: u32 = 0x8913;
pub const SIOCSIFFLAGS: u32 = 0x8914;
pub const SIOCGIFADDR: u32 = 0x8915;
pub const SIOCSIFADDR: u32 = 0x8916;
pub const SIOCGIFBRDADDR: u32 = 0x8919;
pub const SIOCSIFBRDADDR: u32 = 0x891a;
pub const SIOCGIFNETMASK: u32 = 0x891b;
pub const SIOCSIFNETMASK: u32 = 0x891c;
pub const SIOCGIFMTU: u32 = 0x8921;
pub const SIOCSIFMTU: u32 = 0x8922;
pub const SIOCGIFHWADDR: u32 = 0x8927;
pub const SIOCGIFINDEX: u32 = 0x8933;
pub const SIOCGIFTXQLEN: u32 = 0x8942;
pub const SIOCSIFHWADDR: u32 = 0x8924;
pub const SIOCADDMULTI: u32 = 0x8931;
pub const SIOCDELMULTI: u32 = 0x8932;
pub const SIOCADDRT: u32 = 0x890b;
pub const SIOCDELRT: u32 = 0x890c;

/// The size of `struct ifreq`: a name, then a union of 24 bytes.
pub const IFREQ_SIZE: usize = 40;

/// `/proc/net/pnp`: what the kernel configured by itself at boot
/// ([`kestrel_net::ipconfig::summary`]).
pub static PNP: SpinLock<String> = SpinLock::new(String::new());

const NAME: &[u8] = b"lo";
const INDEX: i32 = 1;
/// IFF_LOOPBACK, and IFF_UP and IFF_RUNNING while it is up.
const IFF_LOOPBACK: u16 = 0x8;
const IFF_UP: u16 = 0x1;
const IFF_RUNNING: u16 = 0x40;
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
            | SIOCGIFBRDADDR
            | SIOCSIFBRDADDR
            | SIOCGIFNETMASK
            | SIOCSIFNETMASK
            | SIOCGIFMTU
            | SIOCSIFMTU
            | SIOCGIFHWADDR
            | SIOCSIFHWADDR
            | SIOCADDMULTI
            | SIOCDELMULTI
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

/// The interface name in `request`.
pub fn name_of(request: &[u8; IFREQ_SIZE]) -> &[u8] {
    let name = &request[..16];
    let len = name.iter().position(|&byte| byte == 0).unwrap_or(16);
    &name[..len]
}

/// Whether the interface named in `request` is loopback's.
fn names_loopback(request: &[u8; IFREQ_SIZE]) -> bool {
    name_of(request) == NAME
}

/// Answer the interface request `request` on `ifreq` in place, for the
/// loopback whose state is `up`. Setting is for `privileged` callers
/// (CAP_NET_ADMIN); bringing it up or down goes to `set_up`.
pub fn answer(
    request: u32,
    ifreq: &mut [u8; IFREQ_SIZE],
    privileged: bool,
    up: bool,
    set_up: impl FnOnce(bool),
) -> Result<()> {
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
        SIOCGIFFLAGS => {
            let flags = IFF_LOOPBACK | if up { IFF_UP | IFF_RUNNING } else { 0 };
            union[..2].copy_from_slice(&flags.to_le_bytes());
        }
        SIOCGIFADDR => sockaddr_in(union, AF_INET, ADDRESS),
        SIOCGIFNETMASK => sockaddr_in(union, AF_INET, NETMASK),
        SIOCGIFMTU => int(union, MTU),
        SIOCGIFINDEX => int(union, INDEX),
        SIOCGIFTXQLEN => int(union, TX_QUEUE),
        SIOCGIFHWADDR => {
            union[..16].fill(0);
            union[..2].copy_from_slice(&ARPHRD_LOOPBACK.to_le_bytes());
        }
        SIOCSIFFLAGS | SIOCSIFADDR | SIOCSIFHWADDR | SIOCADDMULTI | SIOCDELMULTI if !privileged => {
            return Err(Errno::EPERM);
        }
        SIOCSIFFLAGS => set_up(u16::from_le_bytes([union[0], union[1]]) & IFF_UP != 0),
        // Loopback has no `ndo_set_mac_address` and no `ndo_set_rx_mode`.
        SIOCSIFHWADDR => return Err(Errno::EOPNOTSUPP),
        SIOCADDMULTI | SIOCDELMULTI => return Err(Errno::EINVAL),
        SIOCSIFADDR => {
            if union[..2] != AF_INET.to_le_bytes() || union[4..8] != ADDRESS {
                return Err(Errno::EOPNOTSUPP);
            }
        }
        _ => return Err(Errno::ENOTTY),
    }
    Ok(())
}

/// `SIOCGIFCONF`: the entries (an `ifreq` for each interface with an
/// IPv4 address, loopback first) of `stack`.
pub fn configuration(stack: &Stack) -> alloc::vec::Vec<u8> {
    let mut entries = alloc::vec::Vec::new();
    let mut entry = [0u8; IFREQ_SIZE];
    entry[..NAME.len()].copy_from_slice(NAME);
    sockaddr_in(&mut entry[16..], AF_INET, ADDRESS);
    entries.extend_from_slice(&entry);
    for interface in stack.interfaces() {
        let Some(address) = interface.address() else {
            continue;
        };
        let mut entry = [0u8; IFREQ_SIZE];
        let name = interface.name().as_bytes();
        entry[..name.len().min(15)].copy_from_slice(&name[..name.len().min(15)]);
        sockaddr_in(&mut entry[16..], AF_INET, address.address);
        entries.extend_from_slice(&entry);
    }
    entries
}

const IFF_BROADCAST: u16 = 0x2;
const IFF_PROMISC: u16 = 0x100;
const IFF_ALLMULTI: u16 = 0x200;
const IFF_MULTICAST: u16 = 0x1000;
const AF_UNSPEC: u16 = 0;
const ARPHRD_ETHER: u16 = 1;

/// The name of the interface numbered `index` in `stack`.
pub fn name_by_index(stack: &Stack, index: i32) -> Option<String> {
    if index == INDEX {
        return Some(String::from("lo"));
    }
    stack
        .interfaces()
        .into_iter()
        .find(|interface| interface.index() as i32 == index)
        .map(|interface| String::from(interface.name()))
}

/// Answer the interface request `request` on `ifreq` in place, for the
/// Ethernet `interface` of `stack`. Setting is for `privileged` callers.
pub fn answer_ethernet(
    request: u32,
    ifreq: &mut [u8; IFREQ_SIZE],
    privileged: bool,
    stack: &Stack,
    interface: &Arc<Interface>,
) -> Result<()> {
    let setting = matches!(
        request,
        SIOCSIFFLAGS
            | SIOCSIFADDR
            | SIOCSIFNETMASK
            | SIOCSIFBRDADDR
            | SIOCSIFMTU
            | SIOCSIFHWADDR
            | SIOCADDMULTI
            | SIOCDELMULTI
    );
    if setting && !privileged {
        return Err(Errno::EPERM);
    }
    let union = &mut ifreq[16..];
    let int = |union: &mut [u8], value: i32| union[..4].copy_from_slice(&value.to_le_bytes());
    let address_in = |union: &[u8]| -> Result<[u8; 4]> {
        if union[..2] != AF_INET.to_le_bytes() {
            return Err(Errno::EINVAL);
        }
        Ok(union[4..8].try_into().expect("4 bytes"))
    };
    match request {
        SIOCGIFFLAGS => {
            let mut flags = IFF_BROADCAST | IFF_MULTICAST;
            if interface.is_up() {
                flags |= IFF_UP;
            }
            if interface.is_running() {
                flags |= IFF_RUNNING;
            }
            let (promisc, allmulti) = interface.receive_flags();
            if promisc {
                flags |= IFF_PROMISC;
            }
            if allmulti {
                flags |= IFF_ALLMULTI;
            }
            union[..2].copy_from_slice(&flags.to_le_bytes());
        }
        SIOCSIFFLAGS => {
            let flags = u16::from_le_bytes([union[0], union[1]]);
            interface.change_flags(
                flags & IFF_UP != 0,
                flags & IFF_PROMISC != 0,
                flags & IFF_ALLMULTI != 0,
            )?;
        }
        SIOCSIFHWADDR => {
            if union[..2] != ARPHRD_ETHER.to_le_bytes() {
                return Err(Errno::EINVAL);
            }
            interface.set_mac(union[2..8].try_into().expect("6 bytes"))?;
        }
        SIOCADDMULTI | SIOCDELMULTI => {
            if union[..2] != AF_UNSPEC.to_le_bytes() {
                return Err(Errno::EINVAL);
            }
            let mac = union[2..8].try_into().expect("6 bytes");
            if request == SIOCADDMULTI {
                interface.add_multicast(mac, true);
            } else {
                interface.delete_multicast(mac, true)?;
            }
        }
        SIOCGIFADDR | SIOCGIFNETMASK | SIOCGIFBRDADDR => {
            let own = interface.address().ok_or(Errno::EADDRNOTAVAIL)?;
            let value = match request {
                SIOCGIFADDR => own.address,
                SIOCGIFNETMASK => own.mask(),
                _ => own.broadcast(),
            };
            sockaddr_in(union, AF_INET, value);
        }
        SIOCSIFADDR => {
            let address = address_in(union)?;
            // As Linux: the class's prefix, until a mask is set.
            let prefix = class_prefix(address).ok_or(Errno::EINVAL)?;
            if interface.address().map(|own| own.address) != Some(address) {
                let new = (address != [0; 4]).then_some(IfAddress { address, prefix });
                stack.set_address(interface, new);
            }
        }
        SIOCSIFNETMASK => {
            let prefix = prefix_of(address_in(union)?).ok_or(Errno::EINVAL)?;
            let own = interface.address().ok_or(Errno::EADDRNOTAVAIL)?;
            if own.prefix != prefix {
                stack.set_address(
                    interface,
                    Some(IfAddress {
                        address: own.address,
                        prefix,
                    }),
                );
            }
        }
        // The broadcast address follows from the address and mask here.
        SIOCSIFBRDADDR => {
            interface.address().ok_or(Errno::EADDRNOTAVAIL)?;
        }
        SIOCGIFMTU => int(union, interface.mtu() as i32),
        SIOCSIFMTU => {
            let mtu = i32::from_le_bytes(union[..4].try_into().expect("4 bytes"));
            interface.set_mtu(usize::try_from(mtu).map_err(|_| Errno::EINVAL)?)?;
        }
        SIOCGIFINDEX => int(union, interface.index() as i32),
        SIOCGIFTXQLEN => int(union, TX_QUEUE),
        SIOCGIFHWADDR => {
            union[..16].fill(0);
            union[..2].copy_from_slice(&ARPHRD_ETHER.to_le_bytes());
            union[2..8].copy_from_slice(&interface.mac());
        }
        _ => return Err(Errno::ENOTTY),
    }
    Ok(())
}

/// The size of `struct rtentry` on a 64-bit machine.
pub const RTENTRY_SIZE: usize = 120;
const RTF_UP: u16 = 0x1;
const RTF_GATEWAY: u16 = 0x2;
const RTF_HOST: u16 = 0x4;

/// A route request: the fields of `struct rtentry` a route needs, and the
/// address of the device's name (0 for none).
#[derive(Debug, PartialEq, Eq)]
pub struct RouteRequest {
    pub destination: [u8; 4],
    pub prefix: u8,
    pub gateway: Option<[u8; 4]>,
    pub metric: u32,
    pub device: u64,
}

/// Read `struct rtentry`.
pub fn route_request(entry: &[u8; RTENTRY_SIZE]) -> Result<RouteRequest> {
    let address = |at: usize| -> Result<[u8; 4]> {
        if entry[at..at + 2] != AF_INET.to_le_bytes() {
            return Err(Errno::EAFNOSUPPORT);
        }
        Ok(entry[at + 4..at + 8].try_into().expect("4 bytes"))
    };
    let flags = u16::from_le_bytes([entry[56], entry[57]]);
    let destination = address(8)?;
    let prefix = if flags & RTF_HOST != 0 {
        32
    } else if entry[40..42] == [0, 0] {
        // No mask given: a default route's, or none.
        0
    } else {
        prefix_of(address(40)?).ok_or(Errno::EINVAL)?
    };
    let gateway = if flags & RTF_GATEWAY != 0 {
        Some(address(24)?)
    } else {
        None
    };
    // `route` passes the metric plus one, as Linux takes it.
    let metric = i16::from_le_bytes([entry[80], entry[81]]);
    Ok(RouteRequest {
        destination,
        prefix,
        gateway,
        metric: u32::try_from(metric - 1).unwrap_or(0),
        device: u64::from_le_bytes(entry[88..96].try_into().expect("8 bytes")),
    })
}

/// Add or delete the route `request` asks for, through the interface
/// called `device` (or the one whose subnet holds its gateway or
/// destination).
pub fn change_route(
    stack: &Stack,
    add: bool,
    request: &RouteRequest,
    device: Option<&str>,
) -> Result<()> {
    if !add {
        return stack.delete_route(request.destination, request.prefix, request.gateway);
    }
    let next_hop = request.gateway.unwrap_or(request.destination);
    let interface = match device {
        Some(name) => stack.interface(name).ok_or(Errno::ENODEV)?,
        None => stack
            .interfaces()
            .into_iter()
            .find(|interface| {
                interface.addresses().iter().any(|own| {
                    kestrel_net::iface::mask(own.prefix)
                        .iter()
                        .zip(own.address.iter().zip(next_hop.iter()))
                        .all(|(mask, (own, hop))| own & mask == hop & mask)
                })
            })
            .ok_or(Errno::ENETUNREACH)?,
    };
    stack.add_route(Route {
        destination: request.destination,
        prefix: request.prefix,
        gateway: request.gateway,
        interface: interface.index(),
        metric: request.metric,
    })
}

/// An address as `/proc/net/route` writes it: the 32 bits as the machine
/// holds them, in hexadecimal.
fn route_hex(address: [u8; 4]) -> u32 {
    u32::from_le_bytes(address)
}

/// `/proc/net/route`, as Linux's `fib_route_seq_show` writes it: lines
/// padded to 127 characters.
pub fn route_table(stack: &Stack) -> String {
    let mut out = String::new();
    let mut line = |text: String| {
        let _ = writeln!(out, "{text:<127}");
    };
    line(String::from(
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT",
    ));
    let interfaces = stack.interfaces();
    for route in stack.routes() {
        let Some(interface) = interfaces
            .iter()
            .find(|interface| interface.index() == route.interface)
        else {
            continue;
        };
        let mut flags = RTF_UP;
        if route.gateway.is_some() {
            flags |= RTF_GATEWAY;
        }
        if route.prefix == 32 {
            flags |= RTF_HOST;
        }
        line(alloc::format!(
            "{}\t{:08X}\t{:08X}\t{:04X}\t0\t0\t{}\t{:08X}\t0\t0\t0",
            interface.name(),
            route_hex(route.destination),
            route_hex(route.gateway.unwrap_or([0; 4])),
            flags,
            route.metric,
            route_hex(kestrel_net::iface::mask(route.prefix)),
        ));
    }
    out
}

/// `/proc/net/dev`: the counters of loopback (none kept) and of each
/// interface, in Linux's columns.
pub fn device_table(stack: &Stack) -> String {
    use core::sync::atomic::Ordering::Relaxed;
    let mut out = String::from(
        "Inter-|   Receive                                                |  Transmit\n face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n",
    );
    let mut row = |name: &str, counts: [u64; 6]| {
        let [
            rx_bytes,
            rx_packets,
            rx_dropped,
            tx_bytes,
            tx_packets,
            tx_dropped,
        ] = counts;
        let _ = writeln!(
            out,
            "{name:>6}:{rx_bytes:>8} {rx_packets:>7} {:>4} {rx_dropped:>4} {:>4} {:>5} {:>10} {:>9} {tx_bytes:>8} {tx_packets:>7} {:>4} {tx_dropped:>4} {:>4} {:>5} {:>7} {:>10}",
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0
        );
    };
    row("lo", [0; 6]);
    for interface in stack.interfaces() {
        let stats = &interface.stats;
        row(
            interface.name(),
            [
                stats.rx_bytes.load(Relaxed),
                stats.rx_packets.load(Relaxed),
                stats.rx_dropped.load(Relaxed),
                stats.tx_bytes.load(Relaxed),
                stats.tx_packets.load(Relaxed),
                stats.tx_dropped.load(Relaxed),
            ],
        );
    }
    out
}

/// `/proc/net/dev_mcast`: each interface's multicast addresses, with how
/// many added each and whether a program did, as Linux prints them.
pub fn multicast_table(stack: &Stack) -> String {
    let mut out = String::new();
    for interface in stack.interfaces() {
        for (mac, users, global) in interface.multicast() {
            let _ = write!(
                out,
                "{:<4} {:<15} {:<5} {:<5} ",
                interface.index(),
                interface.name(),
                users,
                u8::from(global)
            );
            for byte in mac {
                let _ = write!(out, "{byte:02x}");
            }
            out.push('\n');
        }
    }
    out
}

/// `/proc/net/arp`: the neighbours each interface knows.
pub fn arp_table(stack: &Stack) -> String {
    let mut out = String::from(
        "IP address       HW type     Flags       HW address            Mask     Device\n",
    );
    for interface in stack.interfaces() {
        for (address, mac) in interface.neighbours() {
            let ip = alloc::format!(
                "{}.{}.{}.{}",
                address[0],
                address[1],
                address[2],
                address[3]
            );
            let hw = alloc::format!(
                "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                mac[0],
                mac[1],
                mac[2],
                mac[3],
                mac[4],
                mac[5]
            );
            // ATF_COM: a complete entry.
            let _ = writeln!(
                out,
                "{ip:<16} 0x{:<10x}0x{:<10x}{hw:<17}     *        {}",
                ARPHRD_ETHER,
                2,
                interface.name()
            );
        }
    }
    out
}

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
        answer(SIOCGIFFLAGS, &mut ifreq, false, true, |_| {}).unwrap();
        assert_eq!(u16::from_le_bytes([ifreq[16], ifreq[17]]), 0x49);
        answer(SIOCGIFINDEX, &mut ifreq, false, true, |_| {}).unwrap();
        assert_eq!(ifreq[16..20], 1i32.to_le_bytes());
        answer(SIOCGIFNAME, &mut ifreq, false, true, |_| {}).unwrap();
        assert_eq!(&ifreq[..3], b"lo\0");
        answer(SIOCGIFADDR, &mut ifreq, false, true, |_| {}).unwrap();
        assert_eq!(ifreq[20..24], [127, 0, 0, 1]);
        assert_eq!(
            answer(SIOCGIFFLAGS, &mut named(b"eth0"), false, true, |_| {}),
            Err(Errno::ENODEV)
        );
        let mut index = named(b"");
        index[16] = 2;
        assert_eq!(
            answer(SIOCGIFNAME, &mut index, false, true, |_| {}),
            Err(Errno::ENODEV)
        );
    }

    #[test]
    fn only_what_it_is_can_be_set() {
        let mut up = named(b"lo");
        up[16] = 0x49;
        assert_eq!(
            answer(SIOCSIFFLAGS, &mut up, false, true, |_| {}),
            Err(Errno::EPERM)
        );
        assert_eq!(answer(SIOCSIFFLAGS, &mut up, true, true, |_| {}), Ok(()));
        let mut down = named(b"lo");
        down[16] = 0x48;
        // Down is down now: a stack can be.
        let mut now_up = true;
        assert_eq!(
            answer(SIOCSIFFLAGS, &mut down, true, true, |up| now_up = up),
            Ok(())
        );
        assert!(!now_up);
        let mut flags = named(b"lo");
        answer(SIOCGIFFLAGS, &mut flags, false, false, |_| {}).unwrap();
        assert_eq!(u16::from_le_bytes([flags[16], flags[17]]), 0x8);
        let mut address = named(b"lo");
        address[16..18].copy_from_slice(&2u16.to_le_bytes());
        address[20..24].copy_from_slice(&[127, 0, 0, 1]);
        assert_eq!(
            answer(SIOCSIFADDR, &mut address, true, true, |_| {}),
            Ok(())
        );
        address[23] = 2;
        assert_eq!(
            answer(SIOCSIFADDR, &mut address, true, true, |_| {}),
            Err(Errno::EOPNOTSUPP)
        );
    }

    struct Card;

    impl kestrel_net::Link for Card {
        fn transmit(&self, _frame: alloc::vec::Vec<u8>) {}
        fn mac(&self) -> [u8; 6] {
            [0x52, 0x54, 0, 0x12, 0x34, 0x56]
        }
    }

    fn stack_with_card() -> (Arc<Stack>, Arc<Interface>) {
        fn nothing() {}
        fn now() -> core::time::Duration {
            core::time::Duration::ZERO
        }
        let stack = Stack::new(
            1,
            kestrel_net::Hooks {
                now,
                changed: nothing,
                timer_armed: nothing,
            },
        );
        let interface = stack.attach("eth0", Arc::new(Card));
        (stack, interface)
    }

    /// A card whose address changes, and which keeps its receive modes.
    struct Changing {
        mac: kestrel_core::sync::SpinLock<[u8; 6]>,
        modes: kestrel_core::sync::SpinLock<alloc::vec::Vec<kestrel_net::RxMode>>,
    }

    impl kestrel_net::Link for Changing {
        fn transmit(&self, _frame: alloc::vec::Vec<u8>) {}
        fn mac(&self) -> [u8; 6] {
            *self.mac.lock()
        }
        fn set_rx_mode(&self, mode: &kestrel_net::RxMode) {
            self.modes.lock().push(mode.clone());
        }
        fn set_mac(&self, mac: [u8; 6], _up: bool) -> Result<()> {
            *self.mac.lock() = mac;
            Ok(())
        }
    }

    #[test]
    fn promiscuity_multicast_and_the_hardware_address_as_ifconfig_sets_them() {
        let (stack, plain) = stack_with_card();
        let card = Arc::new(Changing {
            mac: kestrel_core::sync::SpinLock::new([0x52, 0x54, 0, 0x12, 0x34, 0x56]),
            modes: kestrel_core::sync::SpinLock::new(alloc::vec::Vec::new()),
        });
        let eth1 = stack.attach("eth1", card.clone());
        let ask = |request, ifreq: &mut [u8; IFREQ_SIZE], privileged| {
            answer_ethernet(request, ifreq, privileged, &stack, &eth1)
        };
        let with_flags = |flags: u16| {
            let mut ifreq = named(b"eth1");
            ifreq[16..18].copy_from_slice(&flags.to_le_bytes());
            ifreq
        };
        // `ifconfig eth1 up promisc`: up first, then promiscuous.
        ask(SIOCSIFFLAGS, &mut with_flags(IFF_UP | IFF_PROMISC), true).unwrap();
        let promisc: alloc::vec::Vec<bool> = card.modes.lock().iter().map(|m| m.promisc).collect();
        assert_eq!(promisc, [false, false, true]);
        let mut flags = named(b"eth1");
        ask(SIOCGIFFLAGS, &mut flags, false).unwrap();
        assert_eq!(
            u16::from_le_bytes([flags[16], flags[17]]),
            IFF_UP | IFF_BROADCAST | IFF_MULTICAST | IFF_RUNNING | IFF_PROMISC
        );
        // The same flags again: the card hears the mode once more.
        card.modes.lock().clear();
        ask(SIOCSIFFLAGS, &mut with_flags(IFF_UP | IFF_PROMISC), true).unwrap();
        assert_eq!(card.modes.lock().len(), 1);
        ask(SIOCSIFFLAGS, &mut with_flags(IFF_UP | IFF_ALLMULTI), true).unwrap();
        assert_eq!(eth1.receive_flags(), (false, true));
        // `ip maddr add`: SIOCADDMULTI with AF_UNSPEC.
        let group = |family: u16| {
            let mut ifreq = named(b"eth1");
            ifreq[16..18].copy_from_slice(&family.to_le_bytes());
            ifreq[18..24].copy_from_slice(&[0x01, 0x00, 0x5e, 0x7f, 0x00, 0x02]);
            ifreq
        };
        assert_eq!(
            ask(SIOCADDMULTI, &mut group(AF_UNSPEC), false),
            Err(Errno::EPERM)
        );
        assert_eq!(
            ask(SIOCADDMULTI, &mut group(AF_INET), true),
            Err(Errno::EINVAL)
        );
        ask(SIOCADDMULTI, &mut group(AF_UNSPEC), true).unwrap();
        ask(SIOCADDMULTI, &mut group(AF_UNSPEC), true).unwrap();
        assert_eq!(
            card.modes.lock().last().unwrap().multicast,
            [[0x01, 0x00, 0x5e, 0, 0, 1], [0x01, 0x00, 0x5e, 0x7f, 0, 2]]
        );
        assert_eq!(
            multicast_table(&stack),
            "3    eth1            1     0     01005e000001\n\
             3    eth1            1     1     01005e7f0002\n"
        );
        ask(SIOCDELMULTI, &mut group(AF_UNSPEC), true).unwrap();
        assert_eq!(
            ask(SIOCDELMULTI, &mut group(AF_UNSPEC), true),
            Err(Errno::ENOENT)
        );
        // `ifconfig eth1 hw ether 52:54:00:12:34:57`.
        let mut hwaddr = named(b"eth1");
        hwaddr[16..18].copy_from_slice(&ARPHRD_ETHER.to_le_bytes());
        hwaddr[18..24].copy_from_slice(&[0x52, 0x54, 0, 0x12, 0x34, 0x57]);
        ask(SIOCSIFHWADDR, &mut hwaddr, true).unwrap();
        assert_eq!(eth1.mac(), [0x52, 0x54, 0, 0x12, 0x34, 0x57]);
        let mut wrong = hwaddr;
        wrong[16..18].copy_from_slice(&AF_INET.to_le_bytes());
        assert_eq!(ask(SIOCSIFHWADDR, &mut wrong, true), Err(Errno::EINVAL));
        // A card that cannot change its address says so.
        assert_eq!(
            answer_ethernet(SIOCSIFHWADDR, &mut hwaddr, true, &stack, &plain),
            Err(Errno::EOPNOTSUPP)
        );
        // Loopback has neither.
        let mut lo = named(b"lo");
        assert_eq!(
            answer(SIOCSIFHWADDR, &mut lo, true, true, |_| {}),
            Err(Errno::EOPNOTSUPP)
        );
        assert_eq!(
            answer(SIOCADDMULTI, &mut lo, true, true, |_| {}),
            Err(Errno::EINVAL)
        );
        // Down, the stack's own group goes.
        ask(SIOCSIFFLAGS, &mut with_flags(0), true).unwrap();
        assert_eq!(multicast_table(&stack), "");
    }

    fn with_address(request: &[u8], address: [u8; 4]) -> [u8; IFREQ_SIZE] {
        let mut ifreq = named(request);
        ifreq[16..18].copy_from_slice(&AF_INET.to_le_bytes());
        ifreq[20..24].copy_from_slice(&address);
        ifreq
    }

    #[test]
    fn an_ethernet_interface_is_configured_as_ifconfig_does_it() {
        let (stack, eth0) = stack_with_card();
        let ask = |request, ifreq: &mut [u8; IFREQ_SIZE]| {
            answer_ethernet(request, ifreq, true, &stack, &eth0)
        };
        let mut flags = named(b"eth0");
        ask(SIOCGIFFLAGS, &mut flags).unwrap();
        // Down: broadcast and multicast only.
        assert_eq!(u16::from_le_bytes([flags[16], flags[17]]), 0x1002);
        assert_eq!(
            ask(SIOCGIFADDR, &mut named(b"eth0")),
            Err(Errno::EADDRNOTAVAIL)
        );
        // `ifconfig eth0 10.0.2.15 netmask 255.255.255.0 up`.
        ask(SIOCSIFADDR, &mut with_address(b"eth0", [10, 0, 2, 15])).unwrap();
        let mut mask = named(b"eth0");
        ask(SIOCGIFNETMASK, &mut mask).unwrap();
        assert_eq!(mask[20..24], [255, 0, 0, 0]);
        ask(
            SIOCSIFNETMASK,
            &mut with_address(b"eth0", [255, 255, 255, 0]),
        )
        .unwrap();
        assert_eq!(
            ask(SIOCSIFNETMASK, &mut with_address(b"eth0", [255, 0, 255, 0])),
            Err(Errno::EINVAL)
        );
        let mut up = named(b"eth0");
        up[16..18].copy_from_slice(&(IFF_UP | IFF_BROADCAST).to_le_bytes());
        ask(SIOCSIFFLAGS, &mut up).unwrap();
        assert!(eth0.is_running());
        let mut broadcast = named(b"eth0");
        ask(SIOCGIFBRDADDR, &mut broadcast).unwrap();
        assert_eq!(broadcast[20..24], [10, 0, 2, 255]);
        let mut hardware = named(b"eth0");
        ask(SIOCGIFHWADDR, &mut hardware).unwrap();
        assert_eq!(hardware[16..24], [1, 0, 0x52, 0x54, 0, 0x12, 0x34, 0x56]);
        let mut index = named(b"eth0");
        ask(SIOCGIFINDEX, &mut index).unwrap();
        assert_eq!(index[16..20], 2i32.to_le_bytes());
        assert_eq!(name_by_index(&stack, 2).as_deref(), Some("eth0"));
        assert_eq!(name_by_index(&stack, 3), None);
        assert_eq!(
            ask(SIOCSIFADDR, &mut with_address(b"eth0", [224, 0, 0, 1])),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            answer_ethernet(
                SIOCSIFADDR,
                &mut with_address(b"eth0", [10, 0, 2, 16]),
                false,
                &stack,
                &eth0
            ),
            Err(Errno::EPERM)
        );
        // Loopback first, then each interface with an address.
        let entries = configuration(&stack);
        assert_eq!(entries.len(), 2 * IFREQ_SIZE);
        assert_eq!(&entries[IFREQ_SIZE..IFREQ_SIZE + 4], b"eth0");
        assert_eq!(entries[IFREQ_SIZE + 20..IFREQ_SIZE + 24], [10, 0, 2, 15]);

        let table = route_table(&stack);
        let lines: alloc::vec::Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|line| line.len() == 127));
        assert!(lines[1].starts_with("eth0\t0002000A\t00000000\t0001\t0\t0\t0\t00FFFFFF"));
    }

    /// `struct rtentry` as BusyBox's `route add default gw 10.0.2.2`
    /// fills it, with `dev` at `device`.
    fn rtentry(destination: [u8; 4], gateway: Option<[u8; 4]>, device: u64) -> [u8; RTENTRY_SIZE] {
        let mut entry = [0u8; RTENTRY_SIZE];
        let sockaddr = |entry: &mut [u8; RTENTRY_SIZE], at: usize, address: [u8; 4]| {
            entry[at..at + 2].copy_from_slice(&AF_INET.to_le_bytes());
            entry[at + 4..at + 8].copy_from_slice(&address);
        };
        sockaddr(&mut entry, 8, destination);
        let mut flags = RTF_UP;
        if let Some(gateway) = gateway {
            sockaddr(&mut entry, 24, gateway);
            flags |= RTF_GATEWAY;
        }
        sockaddr(&mut entry, 40, [0; 4]);
        entry[56..58].copy_from_slice(&flags.to_le_bytes());
        entry[80..82].copy_from_slice(&1i16.to_le_bytes());
        entry[88..96].copy_from_slice(&device.to_le_bytes());
        entry
    }

    #[test]
    fn routes_are_added_and_deleted_as_route_does_it() {
        let (stack, eth0) = stack_with_card();
        stack.set_address(
            &eth0,
            Some(IfAddress {
                address: [10, 0, 2, 15],
                prefix: 24,
            }),
        );
        eth0.set_up(true).unwrap();
        let request = route_request(&rtentry([0; 4], Some([10, 0, 2, 2]), 0)).unwrap();
        assert_eq!(
            request,
            RouteRequest {
                destination: [0; 4],
                prefix: 0,
                gateway: Some([10, 0, 2, 2]),
                metric: 0,
                device: 0,
            }
        );
        // Without a device, the one whose subnet holds the gateway.
        change_route(&stack, true, &request, None).unwrap();
        assert_eq!(
            change_route(&stack, true, &request, None),
            Err(Errno::EEXIST)
        );
        assert_eq!(
            change_route(&stack, true, &request, Some("eth9")),
            Err(Errno::ENODEV)
        );
        let far = route_request(&rtentry([0; 4], Some([192, 168, 9, 1]), 0)).unwrap();
        assert_eq!(
            change_route(&stack, true, &far, None),
            Err(Errno::ENETUNREACH)
        );
        let table = route_table(&stack);
        assert!(
            table
                .lines()
                .nth(2)
                .unwrap()
                .starts_with("eth0\t00000000\t0202000A\t0003")
        );
        change_route(&stack, false, &request, None).unwrap();
        assert_eq!(
            change_route(&stack, false, &request, None),
            Err(Errno::ESRCH)
        );
        assert_eq!(stack.routes().len(), 1);
        // An IPv6 route is not for this request.
        let mut v6 = rtentry([0; 4], None, 0);
        v6[8..10].copy_from_slice(&10u16.to_le_bytes());
        assert_eq!(route_request(&v6), Err(Errno::EAFNOSUPPORT));
    }

    #[test]
    fn the_proc_net_tables() {
        let (stack, eth0) = stack_with_card();
        eth0.stats
            .rx_bytes
            .store(1234, core::sync::atomic::Ordering::Relaxed);
        let dev = device_table(&stack);
        let lines: alloc::vec::Vec<&str> = dev.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[1].starts_with(" face |bytes"));
        assert!(lines[2].starts_with("    lo:       0       0"));
        assert!(lines[3].starts_with("  eth0:    1234       0"));
        assert_eq!(lines[3].split_whitespace().count(), 17);
        assert_eq!(arp_table(&stack).lines().count(), 1);
    }
}
