// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The serial gadget at a simulated host, which enumerates it as a
//! computer does and then talks to its serial port.

use alloc::sync::Arc;
use alloc::vec::Vec;
use std::sync::{Mutex, MutexGuard, PoisonError};

use kernel::error::{EINVAL, EPIPE};
use kernel::serial::UartPort;
use kernel::sync::SpinLock;
use kernel::usb::ch9::*;
use kernel::usb::gadget::fake::Udc;

use crate::serial::{Gadget, Options, load};

mod configfs;
mod ncm;

const SET_LINE_CODING: (u8, u8) = (0x21, 0x20);
const GET_LINE_CODING: (u8, u8) = (0xa1, 0x21);
const SET_CONTROL_LINE_STATE: (u8, u8) = (0x21, 0x22);

fn request((kind, number): (u8, u8), value: u16, index: u16, length: u16) -> CtrlRequest {
    CtrlRequest {
        bRequestType: kind,
        bRequest: number,
        wValue: value,
        wIndex: index,
        wLength: length,
    }
}

fn configure(udc: &Udc, value: u16) {
    let set = request((0, USB_REQ_SET_CONFIGURATION), value, 0, 0);
    assert_eq!(udc.control(set, &[]), Ok(Vec::new()));
}

/// The endpoints in a configuration descriptor, with the interface each is
/// in: `(interface, address, attributes, packet size, interval)`.
fn endpoints(config: &[u8]) -> Vec<(u8, u8, u8, u16, u8)> {
    let (mut at, mut interface, mut found) = (0, 0, Vec::new());
    while at < config.len() {
        let desc = &config[at..at + usize::from(config[at])];
        match desc[1] {
            USB_DT_INTERFACE => interface = desc[2],
            USB_DT_ENDPOINT => found.push((
                interface,
                desc[2],
                desc[3],
                u16::from_le_bytes([desc[4], desc[5]]),
                desc[6],
            )),
            _ => {}
        }
        at += desc.len();
    }
    assert_eq!(at, config.len(), "descriptors that add up");
    found
}

fn string(udc: &Udc, id: u8) -> String {
    let bytes = udc.descriptor(USB_DT_STRING, id, 0x0409, 255).unwrap();
    assert_eq!(usize::from(bytes[0]), bytes.len());
    let words: Vec<u16> = bytes[2..]
        .chunks(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16(&words).unwrap()
}

type Turn = MutexGuard<'static, ()>;

/// One test at a time: they share the eight serial ports there can be, and
/// the one `usb_gadget`.
fn turn() -> Turn {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Setup {
    // The device goes before its controller.
    gadget: Gadget,
    udc: Udc,
    _turn: Turn,
}

impl Setup {
    fn new(name: &str, options: Options) -> Setup {
        let turn = turn();
        let udc = Udc::new(name);
        let gadget = load(Options {
            udc: Some(name.into()),
            ..options
        })
        .unwrap();
        Setup {
            gadget,
            udc,
            _turn: turn,
        }
    }

    fn uart(&self) -> Arc<UartPort> {
        self.gadget.ports()[0].line().uart().clone()
    }

    /// Open the port as a terminal does; what arrives goes to the list.
    fn open(&self) -> Arc<SpinLock<Vec<u8>>> {
        let received = Arc::new(SpinLock::__new(Vec::new()));
        let sink = received.clone();
        self.uart()
            .open(Arc::new(move |bytes: &[u8]| sink.lock().extend(bytes)))
            .unwrap();
        received
    }
}

/// Addresses in the order the function claims its endpoints.
const BULK_IN: u8 = 0x81;
const BULK_OUT: u8 = 0x01;
const NOTIFY: u8 = 0x82;

#[test]
fn a_host_enumerates_the_serial_gadget() {
    let setup = Setup::new(
        "udc.enumerate",
        Options {
            product: Some("A phone".into()),
            serial_number: Some("0123".into()),
            ..Options::default()
        },
    );
    let udc = &setup.udc;
    udc.reset(Speed::High);
    // Linux's hosts ask for 64 bytes first, then for what there is.
    let device = udc.descriptor(USB_DT_DEVICE, 0, 0, 64).unwrap();
    assert_eq!(device.len(), 18);
    assert_eq!(device[2..4], [0x01, 0x02]);
    assert_eq!((device[4], device[7], device[17]), (USB_CLASS_COMM, 64, 1));
    assert_eq!(device[8..12], [0x25, 0x05, 0xa7, 0xa4]);
    udc.control(request((0, USB_REQ_SET_ADDRESS), 5, 0, 0), &[])
        .unwrap();
    assert_eq!(udc.device_address(), 5);
    assert_eq!(udc.descriptor(USB_DT_DEVICE, 0, 0, 8).unwrap(), device[..8]);

    let bos = udc.descriptor(USB_DT_BOS, 0, 0, 255).unwrap();
    assert_eq!(bos, [5, 15, 12, 0, 1, 7, 16, 2, 6, 0, 0, 0]);
    let qualifier = udc.descriptor(USB_DT_DEVICE_QUALIFIER, 0, 0, 10).unwrap();
    assert_eq!(qualifier, [10, 6, 1, 2, 2, 0, 0, 64, 1, 0]);

    let head = udc.descriptor(USB_DT_CONFIG, 0, 0, 9).unwrap();
    let total = u16::from_le_bytes([head[2], head[3]]);
    let config = udc.descriptor(USB_DT_CONFIG, 0, 0, total).unwrap();
    assert_eq!(
        (config.len(), &config[..9]),
        (usize::from(total), &head[..])
    );
    // Two interfaces, value 2, self-powered.
    assert_eq!((config[4], config[5], config[7]), (2, 2, 0xc0));
    assert_eq!(
        endpoints(&config),
        [
            (0, NOTIFY, 3, 10, 9),
            (1, BULK_IN, 2, 512, 0),
            (1, BULK_OUT, 2, 512, 0)
        ]
    );
    // The same device at the other speed.
    let other = udc
        .descriptor(USB_DT_OTHER_SPEED_CONFIG, 0, 0, 255)
        .unwrap();
    assert_eq!(other[1], USB_DT_OTHER_SPEED_CONFIG);
    assert_eq!(
        endpoints(&other),
        [
            (0, NOTIFY, 3, 10, 32),
            (1, BULK_IN, 2, 64, 0),
            (1, BULK_OUT, 2, 64, 0)
        ]
    );

    assert_eq!(
        udc.descriptor(USB_DT_STRING, 0, 0, 255).unwrap(),
        [4, 3, 9, 4]
    );
    let manufacturer = string(udc, device[14]);
    assert!(manufacturer.starts_with("Kestrel "), "{manufacturer}");
    assert!(manufacturer.ends_with("udc.enumerate"));
    assert_eq!(string(udc, device[15]), "A phone");
    assert_eq!(string(udc, device[16]), "0123");
    assert_eq!(string(udc, config[6]), "CDC ACM config");
    // What is not there is refused.
    assert_eq!(udc.descriptor(USB_DT_STRING, 99, 0x0409, 255), Err(EPIPE));
    assert_eq!(udc.descriptor(USB_DT_STRING, 1, 0x0407, 255), Err(EPIPE));
    assert_eq!(udc.descriptor(USB_DT_CONFIG, 1, 0, 255), Err(EPIPE));

    let get = request((0x80, USB_REQ_GET_CONFIGURATION), 0, 0, 1);
    assert_eq!(udc.control(get, &[]), Ok(Vec::from([0])));
    let bad = request((0, USB_REQ_SET_CONFIGURATION), 7, 0, 0);
    assert_eq!(udc.control(bad, &[]), Err(EPIPE));
    configure(udc, 2);
    assert_eq!(udc.gadget().state(), DeviceState::Configured);
    assert!(udc.is_selfpowered());
    assert_eq!(udc.control(get, &[]), Ok(Vec::from([2])));
    for address in [BULK_IN, BULK_OUT, NOTIFY] {
        assert!(udc.is_enabled(address));
    }
    configure(udc, 0);
    for address in [BULK_IN, BULK_OUT, NOTIFY] {
        assert!(!udc.is_enabled(address));
    }
}

#[test]
fn the_line_settings_are_remembered() {
    let setup = Setup::new("udc.settings", Options::default());
    let udc = &setup.udc;
    udc.reset(Speed::High);
    let get = request(GET_LINE_CODING, 0, 0, 7);
    // Nothing before a configuration is chosen.
    assert_eq!(udc.control(get, &[]), Err(EPIPE));
    configure(udc, 2);
    assert_eq!(udc.control(get, &[]).unwrap(), [0x80, 0x25, 0, 0, 0, 0, 8]);
    // 115200 baud.
    let coding = [0x00, 0xc2, 0x01, 0x00, 0, 0, 8];
    let set = request(SET_LINE_CODING, 0, 0, 7);
    assert_eq!(udc.control(set, &coding), Ok(Vec::new()));
    assert_eq!(udc.control(get, &[]).unwrap(), coding);
    // Too little data, and too much asked.
    assert_eq!(udc.control(set, &coding[..5]), Err(EPIPE));
    assert_eq!(udc.control(get, &[]).unwrap(), coding);
    let odd = request(SET_LINE_CODING, 0, 0, 8);
    assert_eq!(udc.control(odd, &[0; 8]), Err(EPIPE));
    // To the wrong interface.
    let data = request(GET_LINE_CODING, 0, 1, 7);
    assert_eq!(udc.control(data, &[]), Err(EPIPE));
    udc.control(request(SET_CONTROL_LINE_STATE, 3, 0, 0), &[])
        .unwrap();
    assert_eq!(setup.gadget.ports()[0].handshake(), 3);
}

/// The state in a serial state notification.
fn notified(udc: &Udc) -> Option<u16> {
    let (message, _) = udc.read(NOTIFY)?;
    assert_eq!(message[..8], [0xa1, 0x20, 0, 0, 0, 0, 2, 0]);
    Some(u16::from_le_bytes([message[8], message[9]]))
}

#[test]
fn data_goes_both_ways_while_the_port_is_open() {
    let setup = Setup::new("udc.data", Options::default());
    let udc = &setup.udc;
    udc.reset(Speed::High);
    configure(udc, 2);
    assert_eq!(notified(udc), Some(0));
    // Closed: the host's data waits at the host.
    assert!(!udc.write(BULK_OUT, b"early"));
    let received = setup.open();
    assert_eq!(notified(udc), Some(3));
    assert_eq!(udc.queued(BULK_OUT), 16);
    assert!(udc.write(BULK_OUT, b"hello "));
    assert!(udc.write(BULK_OUT, b"there"));
    assert_eq!(received.lock().as_slice(), b"hello there");
    // Requests go round.
    for _ in 0..100 {
        assert!(udc.write(BULK_OUT, &[7; 512]));
    }
    assert_eq!(received.lock().len(), 11 + 51200);
    assert_eq!(udc.queued(BULK_OUT), 16);

    let uart = setup.uart();
    assert_eq!(uart.write(b"answer"), Ok(6));
    assert!(!uart.tx_empty());
    assert_eq!(udc.read(BULK_IN), Some((b"answer".to_vec(), false)));
    assert_eq!(udc.read(BULK_IN), None);
    assert!(uart.tx_empty());
    // More than fits, in order, a full last packet ended by an empty one.
    let data: Vec<u8> = (0..4096u32).map(|n| (n % 251) as u8).collect();
    let (mut given, mut got) = (0, Vec::new());
    let mut ended = false;
    while given < data.len() || !uart.tx_empty() {
        given += uart.write(&data[given..]).unwrap();
        while let Some((packet, end)) = udc.read(BULK_IN) {
            assert!(packet.len() <= 512);
            got.extend(packet);
            ended = end;
        }
    }
    assert_eq!(got, data);
    assert!(ended);

    uart.close();
    assert_eq!(notified(udc), Some(0));
}

#[test]
fn a_port_opened_before_the_host_comes_works_when_it_does() {
    let setup = Setup::new("udc.before", Options::default());
    let udc = &setup.udc;
    let received = setup.open();
    let uart = setup.uart();
    // Kept for the host; there is nobody to wait for.
    assert_eq!(uart.write(b"log"), Ok(3));
    uart.wait_until_sent(kernel::time::Delta::from_secs(30), || false);
    udc.reset(Speed::Full);
    configure(udc, 2);
    assert_eq!(notified(udc), Some(3));
    assert_eq!(udc.read(BULK_IN), Some((b"log".to_vec(), false)));
    // At full speed packets have 64 bytes.
    assert_eq!(uart.write(&[1; 100]), Ok(100));
    assert_eq!(udc.read(BULK_IN), Some((Vec::from([1; 64]), false)));
    assert!(udc.write(BULK_OUT, b"x"));
    assert_eq!(received.lock().as_slice(), b"x");
    // The cable is pulled with a packet on its way, and comes back.
    udc.unplug();
    assert!(!udc.is_enabled(BULK_IN));
    assert_eq!(uart.write(b"later"), Ok(5));
    udc.reset(Speed::High);
    configure(udc, 2);
    assert_eq!(udc.read(BULK_IN), Some((b"later".to_vec(), false)));
    assert_eq!(udc.queued(BULK_OUT), 16);
}

#[test]
fn a_host_waits_while_the_terminal_has_enough() {
    let setup = Setup::new("udc.throttle", Options::default());
    let udc = &setup.udc;
    udc.reset(Speed::High);
    configure(udc, 2);
    let received = setup.open();
    let uart = setup.uart();
    uart.set_throttled(true);
    let mut taken = 0;
    while udc.write(BULK_OUT, &[taken as u8; 512]) {
        taken += 1;
        assert!(taken <= 16, "the host is never held back");
    }
    assert_eq!(taken, 16);
    assert!(received.lock().is_empty());
    uart.set_throttled(false);
    let all = core::mem::take(&mut *received.lock());
    assert_eq!(all.len(), 16 * 512);
    assert!(all.is_sorted(), "packets in order");
    assert!(udc.write(BULK_OUT, b"on"));
}

#[test]
fn a_sleeping_host_is_woken_and_gets_its_data_then() {
    let setup = Setup::new("udc.sleep", Options::default());
    let udc = &setup.udc;
    udc.reset(Speed::High);
    configure(udc, 2);
    setup.open();
    udc.suspend();
    let uart = setup.uart();
    assert_eq!(uart.write(b"wake up"), Ok(7));
    assert_eq!(udc.wakeups(), 1);
    assert_eq!(udc.queued(BULK_IN), 0);
    udc.resume();
    assert_eq!(udc.read(BULK_IN), Some((b"wake up".to_vec(), false)));
}

#[test]
fn ports_have_endpoints_of_their_own() {
    let setup = Setup::new(
        "udc.ports",
        Options {
            n_ports: 2,
            ..Options::default()
        },
    );
    let udc = &setup.udc;
    udc.reset(Speed::High);
    let config = udc.descriptor(USB_DT_CONFIG, 0, 0, 1024).unwrap();
    let mut addresses: Vec<u8> = endpoints(&config).iter().map(|ep| ep.1).collect();
    addresses.sort_unstable();
    assert_eq!(addresses, [0x01, 0x02, 0x81, 0x82, 0x83, 0x84]);
    configure(udc, 2);
    let [first, second] = setup.gadget.ports() else {
        panic!("two ports")
    };
    assert_ne!(first.line().number(), second.line().number());
    // A request for the second port's control interface reaches it.
    udc.control(request(SET_CONTROL_LINE_STATE, 1, 2, 0), &[])
        .unwrap();
    assert_eq!((first.handshake(), second.handshake()), (0, 1));
}

#[test]
fn nonsense_options_are_refused() {
    for n_ports in [0, 9] {
        let options = Options {
            n_ports,
            ..Options::default()
        };
        assert_eq!(load(options).err(), Some(EINVAL));
    }
}
