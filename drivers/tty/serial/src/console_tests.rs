// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use super::*;
use kernel::serial::{Ktermios, UartDriver, UartOps, add_one_port};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

fn text<const N: usize>(ring: &Ring<N>, from: &mut usize, most: usize) -> (usize, String) {
    let mut out = Vec::new();
    let lost = ring.read(from, most, &mut out);
    (lost, String::from_utf8(out).unwrap())
}

#[test]
fn the_ring_gives_everything_once_and_says_what_it_lost() {
    let ring = Ring::<8>::new();
    let mut from = 0;
    assert_eq!(text(&ring, &mut from, 100), (0, "".into()));
    ring.write(b"abcdef");
    assert_eq!(text(&ring, &mut from, 4), (0, "abcd".into()));
    ring.write(b"ghijkl");
    // Eight are unread: just as many as there is room for.
    assert_eq!(text(&ring, &mut from, 100), (0, "efghijkl".into()));
    ring.write(b"0123456789");
    assert_eq!(text(&ring, &mut from, 100), (2, "23456789".into()));
    assert_eq!(text(&ring, &mut from, 100), (0, "".into()));
}

#[test]
fn a_reader_beside_a_fast_writer_never_gets_mixed_text() {
    // The writer writes the bytes 0, 1, 2, ...: whatever the reader gets
    // has to go on from where it is.
    static RING: Ring<256> = Ring::new();
    const ALL: usize = 2_000_000;
    let writer = std::thread::spawn(|| {
        let mut next = 0;
        while next < ALL {
            let piece: Vec<u8> = (next..next + 37).map(|n| (n % 251) as u8).collect();
            RING.write(&piece);
            next += 37;
        }
        next
    });
    let (mut from, mut got, mut lost) = (0, 0, 0);
    let mut out = Vec::new();
    loop {
        let done = writer.is_finished();
        out.clear();
        lost += RING.read(&mut from, 100, &mut out);
        got += out.len();
        for (at, &byte) in out.iter().enumerate() {
            assert_eq!(byte, ((from - out.len() + at) % 251) as u8);
        }
        if done && out.is_empty() {
            break;
        }
    }
    assert_eq!(got + lost, writer.join().unwrap());
}

#[test]
fn the_console_option_names_a_port_and_its_settings() {
    let mode = |spec| {
        let (name, termios) = parse(spec);
        let cflag = termios.c_cflag & (CSIZE | PARENB | PARODD | CRTSCTS);
        (name, serial::tty_termios_baud_rate(&termios), cflag)
    };
    assert_eq!(mode("ttyGS0"), ("ttyGS0", 115200, CS8));
    assert_eq!(mode("ttyMSM0,9600"), ("ttyMSM0", 9600, CS8));
    assert_eq!(mode("ttyMSM0,115200n8"), ("ttyMSM0", 115200, CS8));
    let odd = CS7 | PARENB | PARODD | CRTSCTS;
    assert_eq!(mode("ttyHS1,57600o7r"), ("ttyHS1", 57600, odd));
    assert_eq!(mode("ttyHS1,e8"), ("ttyHS1", 115200, CS8 | PARENB));
}

/// A port that takes `room` more bytes and keeps what it took.
#[derive(Default)]
struct Wire {
    room: AtomicUsize,
    sent: Mutex<Vec<u8>>,
    /// Makes room for itself whenever it is full.
    endless: AtomicBool,
}

impl UartOps for Wire {
    fn tx_empty(&self, _port: &UartPort) -> bool {
        true
    }
    fn set_mctrl(&self, _port: &UartPort, _mctrl: u32) {}
    fn get_mctrl(&self, _port: &UartPort) -> u32 {
        TIOCM_CAR
    }
    fn start_tx(&self, port: &UartPort) {
        // One at a time: bytes are kept in the order they were taken.
        let mut sent = self.sent.lock().unwrap();
        loop {
            let room = match self.endless.load(Ordering::Relaxed) {
                true => 64,
                false => self.room.load(Ordering::Relaxed).min(64),
            };
            let mut data = [0; 64];
            let count = port.fifo_out(&mut data[..room]);
            if count == 0 {
                return;
            }
            if !self.endless.load(Ordering::Relaxed) {
                self.room.fetch_sub(count, Ordering::Relaxed);
            }
            sent.extend(&data[..count]);
        }
    }
    fn stop_tx(&self, _port: &UartPort) {}
    fn stop_rx(&self, _port: &UartPort) {}
    fn startup(&self, _port: &UartPort) -> Result {
        Ok(())
    }
    fn shutdown(&self, _port: &UartPort) {}
    fn set_termios(&self, _port: &UartPort, _termios: &mut Ktermios) {}
}

impl Wire {
    fn sent(&self) -> String {
        String::from_utf8(self.sent.lock().unwrap().clone()).unwrap()
    }
}

static WIRE: UartDriver = UartDriver {
    driver_name: "wire",
    dev_name: "ttyWIRE",
    nr: 2,
};

#[test]
fn text_waits_for_a_port_and_outlives_it() {
    let ring = Ring::<64>::new();
    let mut feeder = Feeder::new();
    ring.write(b"one\ntwo\n");

    let first = Arc::new(Wire::default());
    let registration = add_one_port(&WIRE, 0, first.clone()).unwrap();
    let port = registration.port().clone();
    port.open(Arc::new(|_: &[u8]| {})).unwrap();
    first.endless.store(true, Ordering::Relaxed);
    assert_eq!(feeder.feed(&ring, &port), Ok(true));
    assert_eq!(first.sent(), "one\r\ntwo\r\n");
    assert_eq!(feeder.feed(&ring, &port), Ok(false));

    // The port goes; what is printed meanwhile goes to the next one.
    drop(registration);
    ring.write(b"three\n");
    assert_eq!(feeder.feed(&ring, &port), Err(ENODEV));
    ring.write(&[b'x'; 70]);
    let second = Arc::new(Wire::default());
    second.endless.store(true, Ordering::Relaxed);
    let registration = add_one_port(&WIRE, 0, second.clone()).unwrap();
    let port = registration.port().clone();
    port.open(Arc::new(|_: &[u8]| {})).unwrap();
    while feeder.feed(&ring, &port).unwrap() {}
    let rest = "x".repeat(64);
    assert_eq!(
        second.sent(),
        format!("three\r\n\r\n[6 bytes of the console are lost]\r\n{rest}")
    );
}

#[test]
fn a_full_port_is_waited_for() {
    let ring: &'static Ring<16384> = std::boxed::Box::leak(std::boxed::Box::new(Ring::new()));
    let ops = Arc::new(Wire::default());
    let registration = add_one_port(&WIRE, 1, ops.clone()).unwrap();
    let port = registration.port().clone();
    port.open(Arc::new(|_: &[u8]| {})).unwrap();
    let long = "0123456789".repeat(1000);
    ring.write(long.as_bytes());
    let sender = std::thread::spawn({
        let port = port.clone();
        move || {
            let mut feeder = Feeder::new();
            while feeder.feed(ring, &port).unwrap() {}
        }
    });
    // The port holds 4 KiB; the rest needs the host.
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(!sender.is_finished());
    ops.endless.store(true, Ordering::Relaxed);
    ops.start_tx(&port);
    port.write_wakeup();
    sender.join().unwrap();
    assert_eq!(ops.sent(), long);
}
