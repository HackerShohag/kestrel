// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of network devices and NAPI.

use super::*;
use core::sync::atomic::AtomicUsize;
use core::time::Duration;
use std::sync::Mutex;

use kestrel_net::ether::{self, ARP_REPLY, Arp};
use kestrel_net::{Endpoint, Family, Hooks, IfAddress, Kind, Socket, Stack, mapped};

/// A card that keeps what it is asked to send.
struct Card {
    sent: Mutex<Vec<Vec<u8>>>,
    modes: Mutex<Vec<RxMode>>,
    addresses: Mutex<Vec<[u8; ETH_ALEN]>>,
    /// Each time it was opened (true) and stopped.
    opened: Mutex<Vec<bool>>,
}

impl NetDeviceOps for Card {
    fn open(&self) -> Result {
        self.opened.lock().unwrap().push(true);
        Ok(())
    }

    fn stop(&self) {
        self.opened.lock().unwrap().push(false);
    }

    fn start_xmit(&self, frame: &[u8]) -> NetdevTx {
        self.sent.lock().unwrap().push(frame.to_vec());
        NetdevTx::Ok
    }

    fn set_rx_mode(&self, mode: &RxMode) {
        self.modes.lock().unwrap().push(mode.clone());
    }

    fn set_mac_address(&self, addr: &[u8; ETH_ALEN]) -> Result {
        self.addresses.lock().unwrap().push(*addr);
        Ok(())
    }
}

fn stack() -> Arc<Stack> {
    fn nothing() {}
    fn now() -> Duration {
        Duration::ZERO
    }
    Stack::new(
        1,
        Hooks {
            now,
            changed: nothing,
            timer_armed: nothing,
        },
    )
}

const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
const GATEWAY_MAC: [u8; 6] = [0x52, 0x55, 10, 0, 2, 2];

// One test, since the device registry is the kernel's, one for all.
#[test]
fn a_device_joins_the_stack_and_carries_frames() {
    let card = Arc::new(Card {
        sent: Mutex::new(Vec::new()),
        modes: Mutex::new(Vec::new()),
        addresses: Mutex::new(Vec::new()),
        opened: Mutex::new(Vec::new()),
    });
    let registration = register_netdev("eth%d", MAC, ETH_DATA_LEN, card.clone()).unwrap();
    let device = registration.device().clone();
    assert_eq!(device.name(), "eth0");
    let home = stack();
    kestrel_net::device::set_home(home.clone());
    let interface = home.interface("eth0").unwrap();
    assert_eq!((interface.mac(), interface.mtu()), (MAC, ETH_DATA_LEN));
    home.set_address(
        &interface,
        Some(IfAddress {
            address: [10, 0, 2, 15],
            prefix: 24,
        }),
    );
    interface.set_up(true).unwrap();
    // No carrier until the driver says so: nothing is sent.
    assert!(!device.carrier_ok() && !interface.is_running());
    let socket = Socket::new(home.clone(), Family::V4, Kind::Datagram);
    let gateway = Endpoint {
        address: mapped([10, 0, 2, 2]),
        port: 53,
    };
    socket.send_to(b"q", Some(gateway), false).unwrap();
    assert!(card.sent.lock().unwrap().is_empty());
    device.carrier_on();
    assert!(interface.is_running());

    // A stopped queue takes nothing: the ARP request is lost, and the
    // packet waits for an answer.
    device.stop_queue();
    assert!(device.queue_stopped());
    socket.send_to(b"q", Some(gateway), false).unwrap();
    assert!(card.sent.lock().unwrap().is_empty());
    device.wake_queue();
    let reply = Arp {
        operation: ARP_REPLY,
        sender_mac: GATEWAY_MAC,
        sender_ip: [10, 0, 2, 2],
        target_mac: MAC,
        target_ip: [10, 0, 2, 15],
    };
    let frame = ether::encode(MAC, GATEWAY_MAC, ether::ETHERTYPE_ARP, &reply.encode());
    // The answer comes through the device, and the packets that waited go,
    // the one from before there was a carrier too.
    device.receive(&frame);
    let sent = core::mem::take(&mut *card.sent.lock().unwrap());
    assert_eq!(sent.len(), 2);
    assert_eq!(&sent[0][..6], &GATEWAY_MAC);
    socket.send_to(b"r", Some(gateway), false).unwrap();
    assert_eq!(card.sent.lock().unwrap().len(), 1);
    card.sent.lock().unwrap().clear();

    // The card heard what to receive when the interface came up: then
    // all hosts' group too.
    let all_hosts = [0x01, 0x00, 0x5e, 0x00, 0x00, 0x01];
    assert_eq!(
        card.modes.lock().unwrap().last().unwrap().multicast,
        [all_hosts]
    );
    // Without IFF_LIVE_ADDR_CHANGE the address changes only while down,
    // and never to a group address or zeros.
    const NEW: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x57];
    assert_eq!(interface.set_mac(NEW), Err(kestrel_vfs::Errno::EBUSY));
    interface.set_up(false).unwrap();
    for bad in [all_hosts, [0; 6]] {
        assert_eq!(
            interface.set_mac(bad),
            Err(kestrel_vfs::Errno::EADDRNOTAVAIL)
        );
    }
    assert_eq!(interface.set_mac(NEW), Ok(()));
    assert_eq!(*card.addresses.lock().unwrap(), [NEW]);
    assert_eq!(interface.mac(), NEW);
    // The driver has the stack tell the neighbours: a gratuitous ARP
    // request from the new address.
    interface.set_up(true).unwrap();
    device.notify_peers();
    let sent = core::mem::take(&mut *card.sent.lock().unwrap());
    assert_eq!(sent.len(), 1);
    assert_eq!((&sent[0][..6], &sent[0][6..12]), (&[0xff; 6][..], &NEW[..]));

    // Unregistered, the interface is gone, and the handle does nothing.
    assert_eq!(*card.opened.lock().unwrap(), [true, false, true]);
    drop(registration);
    assert!(home.interface("eth0").is_none());
    // Its driver stopped it, and hears nothing more of what is done with
    // the interface by whoever still has it.
    interface.set_up(false).unwrap();
    interface.set_up(true).unwrap();
    assert_eq!(*card.opened.lock().unwrap(), [true, false, true, false]);
    device.receive(&frame);
    assert!(kestrel_net::device::names().is_empty());
}

#[test]
fn napi_polls_until_the_work_is_done() {
    static POLLS: AtomicUsize = AtomicUsize::new(0);
    static WORK: AtomicUsize = AtomicUsize::new(0);
    let napi = Napi::new(
        "test-napi",
        4,
        HeapBox::new(|budget| {
            POLLS.fetch_add(1, Ordering::Relaxed);
            let left = WORK.load(Ordering::Relaxed);
            let done = left.min(budget);
            WORK.store(left - done, Ordering::Relaxed);
            done
        }),
    )
    .unwrap();
    WORK.store(10, Ordering::Relaxed);
    napi.schedule();
    // 4, 4, then 2 (fewer than the weight: done).
    assert_eq!(POLLS.load(Ordering::Relaxed), 3);
    assert_eq!(WORK.load(Ordering::Relaxed), 0);
    napi.schedule();
    assert_eq!(POLLS.load(Ordering::Relaxed), 4);
}
