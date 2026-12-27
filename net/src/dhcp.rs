// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A DHCP client (RFC 2131, RFC 2132) for `ip=dhcp`, before there are
//! programs. Like Linux's (`net/ipv4/ipconfig.c`), it gets an address once
//! and does not renew it; a program's client can take over.
//!
//! It talks through a packet socket, since the interface has no address
//! that packets could be for.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;

use kestrel_vfs::Result;

use crate::ether::{BROADCAST, ETHERTYPE_IPV4, Mac};
use crate::iface::Interface;
use crate::packet::{LinkAddress, PacketSocket, Style};
use crate::wire::{Datagram, NOT_ECT, PROTOCOL_UDP, Packet, mapped, v4};
use crate::{ANY4, Stack};

const SERVER_PORT: u16 = 67;
const CLIENT_PORT: u16 = 68;
/// The fixed part of a message, up to the options and their cookie.
const FIXED: usize = 236;
const COOKIE: [u8; 4] = [99, 130, 83, 99];
/// The shortest message some servers take (BOOTP's).
const MIN_MESSAGE: usize = 300;

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;

/// Linux's `CONF_SEND_RETRIES`, `CONF_BASE_TIMEOUT` and `CONF_TIMEOUT_MAX`;
/// each wait is one and three quarters of the one before.
const TRIES: u32 = 6;
const FIRST_WAIT: Duration = Duration::from_secs(2);
const LONGEST_WAIT: Duration = Duration::from_secs(30);

/// What a server gave.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lease {
    pub address: [u8; 4],
    pub netmask: Option<[u8; 4]>,
    pub gateway: Option<[u8; 4]>,
    pub nameservers: Vec<[u8; 4]>,
    pub hostname: Option<String>,
    pub domain: Option<String>,
    pub mtu: Option<u16>,
    /// The server.
    pub server: [u8; 4],
}

/// The options of a message, `None` if it is not whole.
fn options(mut bytes: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let mut found = Vec::new();
    loop {
        match *bytes {
            // Without its end: some servers leave it out.
            [] | [255, ..] => return Some(found),
            [0, ref rest @ ..] => bytes = rest,
            [code, len, ref rest @ ..] => {
                let (value, rest) = rest.split_at_checked(len.into())?;
                found.push((code, value));
                bytes = rest;
            }
            [_] => return None,
        }
    }
}

/// The conversation with the servers on one link.
struct Client {
    mac: Mac,
    /// The number that names it.
    xid: [u8; 4],
    /// The address offered, and by which server.
    offer: Option<([u8; 4], [u8; 4])>,
}

impl Client {
    /// The packet to send now, `seconds` after the first.
    fn packet(&self, seconds: u16) -> Vec<u8> {
        // A request from Ethernet with addresses of six bytes.
        let mut message = Vec::from([1, 1, 6, 0]);
        message.extend(self.xid);
        message.extend(seconds.to_be_bytes());
        message.resize(28, 0);
        message.extend(self.mac);
        message.resize(FIXED, 0);
        message.extend(COOKIE);
        let kind = if self.offer.is_some() {
            REQUEST
        } else {
            DISCOVER
        };
        message.extend([53, 1, kind]);
        if let Some((address, server)) = self.offer {
            message.extend([54, 4]);
            message.extend(server);
            message.extend([50, 4]);
            message.extend(address);
        }
        // What it wants to know: the mask, the gateway, name servers, the
        // host's name and domain, and the MTU.
        message.extend([55, 6, 1, 3, 6, 12, 15, 26]);
        message.push(255);
        message.resize(message.len().max(MIN_MESSAGE), 0);
        let (source, destination) = (ANY4, mapped([255; 4]));
        let datagram = Datagram {
            source_port: CLIENT_PORT,
            destination_port: SERVER_PORT,
            payload: message,
        };
        Packet {
            source,
            destination,
            protocol: PROTOCOL_UDP,
            ecn: NOT_ECT,
            payload: datagram.encode(source, destination),
        }
        .encode(u16::from_be_bytes([self.xid[2], self.xid[3]]))
    }

    /// `packet` arrived. Whether it moves the conversation on, and the
    /// lease if that ends it.
    fn input(&mut self, packet: &[u8]) -> Option<Option<Lease>> {
        let ip = Packet::decode(packet).filter(|ip| ip.protocol == PROTOCOL_UDP)?;
        let datagram = Datagram::decode(&ip.payload, ip.source, ip.destination)?;
        if (datagram.source_port, datagram.destination_port) != (SERVER_PORT, CLIENT_PORT) {
            return None;
        }
        let message = &datagram.payload;
        let rest = message.get(FIXED..)?.strip_prefix(&COOKIE)?;
        if message[..3] != [2, 1, 6] || message[4..8] != self.xid || message[28..34] != self.mac {
            return None;
        }
        let options = options(rest)?;
        let option = |code: u8| {
            let mut all = options.iter();
            all.find(|(there, _)| *there == code)
                .map(|(_, value)| *value)
        };
        let address = |code: u8| -> Option<[u8; 4]> { option(code)?.get(..4)?.try_into().ok() };
        let text = |code: u8| -> Option<String> {
            let text = core::str::from_utf8(option(code)?).ok()?;
            let text = text.trim_end_matches('\0');
            (!text.is_empty()).then(|| text.into())
        };
        let given: [u8; 4] = message[16..20].try_into().expect("4 bytes");
        let server = address(54).or(v4(&ip.source))?;
        match (*option(53)?.first()?, self.offer) {
            (OFFER, None) if given != [0; 4] => {
                self.offer = Some((given, server));
                Some(None)
            }
            (ACK, Some((_, chosen))) if server == chosen && given != [0; 4] => {
                let nameservers = option(6).unwrap_or_default().as_chunks::<4>().0;
                Some(Some(Lease {
                    address: given,
                    netmask: address(1),
                    gateway: address(3),
                    nameservers: nameservers.to_vec(),
                    hostname: text(12),
                    domain: text(15),
                    mtu: option(26)
                        .and_then(|value| value.try_into().ok())
                        .map(u16::from_be_bytes),
                    server,
                }))
            }
            // The offer no longer stands: from the start.
            (NAK, Some((_, chosen))) if server == chosen => {
                self.offer = None;
                Some(None)
            }
            _ => None,
        }
    }
}

/// An attempt to get an address for an interface, which is up.
pub struct Attempt {
    client: Client,
    socket: PacketSocket,
    interface: u32,
    started: Option<Duration>,
    tries: u32,
    wait: Duration,
    /// When to send again.
    due: Duration,
}

/// How an [`Attempt`] stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    /// Look again soon.
    Waiting,
    Done(Lease),
    /// No server answers.
    Failed,
}

impl Attempt {
    /// `random` tells this machine's requests from another's.
    pub fn new(stack: &Arc<Stack>, interface: &Interface, random: u32) -> Result<Attempt> {
        let socket = PacketSocket::new(stack.clone(), Style::Datagram, ETHERTYPE_IPV4);
        socket.bind(interface.index(), 0)?;
        Ok(Attempt {
            client: Client {
                mac: interface.mac(),
                xid: random.to_be_bytes(),
                offer: None,
            },
            socket,
            interface: interface.index(),
            started: None,
            tries: 0,
            wait: FIRST_WAIT,
            due: Duration::ZERO,
        })
    }

    fn send(&self, elapsed: Duration) {
        let mut address = [0; 8];
        address[..6].copy_from_slice(&BROADCAST);
        let to = LinkAddress {
            protocol: ETHERTYPE_IPV4,
            interface: self.interface,
            len: 6,
            address,
            ..LinkAddress::default()
        };
        let seconds = elapsed.as_secs().try_into().unwrap_or(u16::MAX);
        // If the interface went down, no answer will come.
        let _ = self.socket.send(&self.client.packet(seconds), Some(&to));
    }

    /// Take the answers that came and send what is due.
    pub fn poll(&mut self, now: Duration) -> Progress {
        let started = *self.started.get_or_insert(now);
        let elapsed = now.saturating_sub(started);
        let mut buffer = alloc::vec![0; 1500];
        while let Ok(received) = self.socket.recv(&mut buffer, false) {
            match self.client.input(&buffer[..received.len]) {
                Some(Some(lease)) => return Progress::Done(lease),
                // The next message goes at once, and has its own tries.
                Some(None) => {
                    self.tries = 0;
                    self.wait = FIRST_WAIT;
                }
                None => {}
            }
        }
        if now < self.due && self.tries > 0 {
            return Progress::Waiting;
        }
        if self.tries == TRIES {
            return Progress::Failed;
        }
        self.send(elapsed);
        self.tries += 1;
        self.due = now + self.wait;
        self.wait = (self.wait * 7 / 4).min(LONGEST_WAIT);
        Progress::Waiting
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Hooks;
    use crate::ether::{self, Frame};
    use crate::iface::Link;
    use kestrel_core::sync::SpinLock;

    const MAC: Mac = [2, 0, 0, 0, 0, 1];
    const SERVER_MAC: Mac = [2, 0, 0, 0, 0, 2];
    const SERVER: [u8; 4] = [10, 0, 0, 1];
    const GIVEN: [u8; 4] = [10, 0, 0, 77];

    struct Wire(SpinLock<Vec<Vec<u8>>>);

    impl Link for Wire {
        fn transmit(&self, frame: Vec<u8>) {
            self.0.lock().push(frame);
        }
        fn mac(&self) -> Mac {
            MAC
        }
    }

    struct Host {
        stack: Arc<Stack>,
        interface: Arc<Interface>,
        wire: Arc<Wire>,
    }

    fn host() -> Host {
        let stack = Stack::new(
            1,
            Hooks {
                now: || Duration::ZERO,
                changed: |_| {},
                timer_armed: || {},
            },
        );
        let wire = Arc::new(Wire(SpinLock::new(Vec::new())));
        let interface = stack.attach("eth0", wire.clone());
        interface.set_up(true).unwrap();
        Host {
            stack,
            interface,
            wire,
        }
    }

    impl Host {
        /// The messages sent since.
        fn sent(&self) -> Vec<Vec<u8>> {
            let frames = core::mem::take(&mut *self.wire.0.lock());
            let message = |frame: &Vec<u8>| {
                let frame = Frame::decode(frame).unwrap();
                assert_eq!((frame.destination, frame.source), (BROADCAST, MAC));
                let ip = Packet::decode(frame.payload).unwrap();
                assert_eq!((ip.source, ip.destination), (ANY4, mapped([255; 4])));
                let datagram = Datagram::decode(&ip.payload, ip.source, ip.destination).unwrap();
                assert_eq!((datagram.source_port, datagram.destination_port), (68, 67));
                datagram.payload
            };
            frames.iter().map(message).collect()
        }

        /// A server answers `question` with a message of this kind.
        fn answer(&self, question: &[u8], server: [u8; 4], kind: u8, more: &[u8]) {
            let mut message = question[..FIXED].to_vec();
            message[0] = 2;
            message[16..20].copy_from_slice(&GIVEN);
            message.extend(COOKIE);
            message.extend([0, 53, 1, kind, 54, 4]);
            message.extend(server);
            message.extend(more);
            let (source, destination) = (mapped(server), mapped(GIVEN));
            let datagram = Datagram {
                source_port: 67,
                destination_port: 68,
                payload: message,
            };
            let packet = Packet {
                source,
                destination,
                protocol: PROTOCOL_UDP,
                ecn: NOT_ECT,
                payload: datagram.encode(source, destination),
            };
            let frame = ether::encode(MAC, SERVER_MAC, ETHERTYPE_IPV4, &packet.encode(1));
            self.stack.receive_frame(&self.interface, &frame);
        }
    }

    /// The message's kind, and its server and requested address if any.
    fn kind(message: &[u8]) -> (u8, Option<[u8; 4]>, Option<[u8; 4]>) {
        assert!(message.len() >= MIN_MESSAGE);
        assert_eq!(message[..8], [1, 1, 6, 0, 0xab, 0xcd, 0x12, 0x34]);
        assert_eq!(message[28..34], MAC);
        assert_eq!(message[FIXED..FIXED + 4], COOKIE);
        let options = options(&message[FIXED + 4..]).unwrap();
        let get = |code| options.iter().find(|o| o.0 == code).map(|o| o.1);
        let address = |code| get(code).map(|value| value.try_into().unwrap());
        (get(53).unwrap()[0], address(54), address(50))
    }

    #[test]
    fn an_address_is_offered_asked_for_and_given() {
        let host = host();
        let mut attempt = Attempt::new(&host.stack, &host.interface, 0xabcd_1234).unwrap();
        let now = Duration::from_secs(100);
        assert_eq!(attempt.poll(now), Progress::Waiting);
        let sent = host.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(kind(&sent[0]), (DISCOVER, None, None));

        // Answers to others, and what is not an offer, change nothing.
        let mut other = sent[0].clone();
        other[7] ^= 1;
        host.answer(&other, SERVER, OFFER, &[255]);
        let mut other = sent[0].clone();
        other[28] ^= 1;
        host.answer(&other, SERVER, OFFER, &[255]);
        host.answer(&sent[0], SERVER, ACK, &[255]);
        host.answer(&sent[0], SERVER, OFFER, &[1, 4, 255]);
        assert_eq!(attempt.poll(now), Progress::Waiting);
        assert_eq!(host.sent().len(), 0);

        // The first of two offers is taken.
        host.answer(&sent[0], SERVER, OFFER, &[255]);
        host.answer(&sent[0], [10, 0, 0, 9], OFFER, &[255]);
        assert_eq!(attempt.poll(now), Progress::Waiting);
        let sent = host.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(kind(&sent[0]), (REQUEST, Some(SERVER), Some(GIVEN)));
        host.answer(&sent[0], [10, 0, 0, 9], ACK, &[255]);
        assert_eq!(attempt.poll(now), Progress::Waiting);
        let mut more = Vec::from([1, 4, 255, 255, 255, 0, 3, 4, 10, 0, 0, 1, 26, 2, 5, 0]);
        more.extend([6, 8, 10, 0, 0, 2, 10, 0, 0, 3, 12, 4]);
        more.extend(b"box\0");
        more.extend([15, 3]);
        more.extend(b"lan");
        host.answer(&sent[0], SERVER, ACK, &more);
        let lease = Lease {
            address: GIVEN,
            netmask: Some([255, 255, 255, 0]),
            gateway: Some(SERVER),
            nameservers: alloc::vec![[10, 0, 0, 2], [10, 0, 0, 3]],
            hostname: Some("box".into()),
            domain: Some("lan".into()),
            mtu: Some(1280),
            server: SERVER,
        };
        assert_eq!(attempt.poll(now), Progress::Done(lease));
    }

    #[test]
    fn a_refused_request_starts_again() {
        let host = host();
        let mut attempt = Attempt::new(&host.stack, &host.interface, 0xabcd_1234).unwrap();
        attempt.poll(Duration::ZERO);
        host.answer(&host.sent()[0], SERVER, OFFER, &[255]);
        attempt.poll(Duration::ZERO);
        let sent = host.sent();
        // Another server's refusal is about its own offer.
        host.answer(&sent[0], [10, 0, 0, 9], NAK, &[255]);
        assert_eq!(attempt.poll(Duration::ZERO), Progress::Waiting);
        assert_eq!(host.sent().len(), 0);
        host.answer(&sent[0], SERVER, NAK, &[255]);
        attempt.poll(Duration::ZERO);
        let sent = host.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(kind(&sent[0]).0, DISCOVER);
    }

    #[test]
    fn without_an_answer_it_asks_six_times() {
        let host = host();
        let mut attempt = Attempt::new(&host.stack, &host.interface, 0xabcd_1234).unwrap();
        let mut at = Vec::new();
        let mut now = Duration::ZERO;
        let end = loop {
            let progress = attempt.poll(now);
            for message in host.sent() {
                let seconds = u16::from_be_bytes([message[8], message[9]]);
                assert_eq!(u64::from(seconds), now.as_secs());
                at.push(now.as_millis());
            }
            if progress != Progress::Waiting {
                break progress;
            }
            now += Duration::from_millis(500);
        };
        assert_eq!(end, Progress::Failed);
        assert_eq!(at, [0, 2000, 5500, 12000, 23000, 42000]);
        assert_eq!(now.as_secs(), 72);
    }
}
