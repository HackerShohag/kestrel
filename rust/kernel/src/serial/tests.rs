// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the serial core with a port that loops what it sends
//! back to its receiver.

use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use super::*;

/// A port wired back to itself in loopback mode, sending four bytes at a
/// time as a FIFO would.
#[derive(Default)]
struct Loopback {
    log: Mutex<Vec<String>>,
    loopback: AtomicBool,
}

impl UartOps for Loopback {
    fn tx_empty(&self, _port: &UartPort) -> bool {
        true
    }
    fn set_mctrl(&self, _port: &UartPort, mctrl: u32) {
        self.loopback
            .store(mctrl & TIOCM_LOOP != 0, Ordering::Release);
        self.log.lock().unwrap().push(format!("mctrl {mctrl:#x}"));
    }
    fn get_mctrl(&self, _port: &UartPort) -> u32 {
        TIOCM_CTS | TIOCM_DSR | TIOCM_CAR
    }
    fn start_tx(&self, port: &UartPort) {
        let mut word = [0u8; 4];
        loop {
            let count = port.fifo_out(&mut word);
            if count == 0 {
                break;
            }
            if self.loopback.load(Ordering::Acquire) {
                port.push_rx(&word[..count]);
            }
        }
        port.write_wakeup();
    }
    fn stop_tx(&self, _port: &UartPort) {}
    fn stop_rx(&self, _port: &UartPort) {}
    fn startup(&self, port: &UartPort) -> Result {
        self.log
            .lock()
            .unwrap()
            .push(format!("startup {}", port.name()));
        Ok(())
    }
    fn shutdown(&self, port: &UartPort) {
        self.log
            .lock()
            .unwrap()
            .push(format!("shutdown {}", port.name()));
    }
    fn set_termios(&self, _port: &UartPort, termios: &mut Ktermios) {
        let baud = uart_get_baud_rate(termios, 300, 4_000_000);
        let bits = tty_get_char_size(termios.c_cflag);
        self.log
            .lock()
            .unwrap()
            .push(format!("termios {baud} {bits}"));
    }
}

static TEST_UART: UartDriver = UartDriver {
    driver_name: "test_uart",
    dev_name: "ttyTEST",
    nr: 2,
};

#[test]
fn bytes_go_round_and_the_port_comes_and_goes() {
    let ops = Arc::new(Loopback::default());
    assert_eq!(add_one_port(&TEST_UART, 2, ops.clone()).err(), Some(EINVAL));
    let registration = add_one_port(&TEST_UART, 1, ops.clone()).unwrap();
    assert_eq!(add_one_port(&TEST_UART, 1, ops.clone()).err(), Some(EBUSY));
    let port = registration.port().clone();
    assert_eq!(port.name(), "ttyTEST1");
    assert!(get(port.minor()).is_some_and(|found| Arc::ptr_eq(&found, &port)));

    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    port.open(Arc::new(move |bytes: &[u8]| {
        sink.lock().unwrap().extend_from_slice(bytes)
    }))
    .unwrap();
    // Opened at 9600 baud, 8 bits, with DTR and RTS raised.
    assert_eq!(
        ops.log.lock().unwrap()[..3],
        [
            "startup ttyTEST1".to_string(),
            "termios 9600 8".to_string(),
            format!("mctrl {:#x}", TIOCM_DTR | TIOCM_RTS),
        ]
    );
    assert_eq!(port.write(b"lost"), Ok(4));
    assert!(received.lock().unwrap().is_empty());
    port.tiocmset(TIOCM_LOOP, 0).unwrap();
    assert_eq!(port.write(b"hello, loop"), Ok(11));
    assert_eq!(&received.lock().unwrap()[..], b"hello, loop");
    assert_eq!(
        port.tiocmget(),
        Ok(TIOCM_DTR | TIOCM_RTS | TIOCM_LOOP | TIOCM_CTS | TIOCM_DSR | TIOCM_CAR)
    );
    assert_eq!(port.counts(), (11, 15));

    // Room is told to whoever asked: each send that makes room, and the
    // last close, which then forgets it.
    let told = Arc::new(AtomicU32::new(0));
    let counter = told.clone();
    port.set_room_notify(Some(Arc::new(move || {
        counter.fetch_add(1, Ordering::Relaxed);
    })));
    assert_eq!(port.write(b"room"), Ok(4));
    assert_eq!(told.load(Ordering::Relaxed), 1);

    // New settings: 115200 baud, 7 bits; an impossible rate becomes 9600.
    let mut termios = port.termios();
    termios.c_cflag = (termios.c_cflag & !(CBAUD | CSIZE)) | 0o010002 | CS7;
    assert_eq!(tty_termios_baud_rate(&termios), 115_200);
    port.set_termios(termios).unwrap();
    termios.c_cflag = (termios.c_cflag & !CBAUD) | BOTHER;
    termios.c_ospeed = 5_000_000;
    let chosen = port.set_termios(termios).unwrap();
    assert_eq!(tty_termios_baud_rate(&chosen), 9600);
    assert!(
        ops.log
            .lock()
            .unwrap()
            .ends_with(&["termios 115200 7".to_string(), "termios 9600 7".to_string()])
    );

    // A second open shares the port; the last close shuts it down.
    port.open(Arc::new(|_: &[u8]| {})).unwrap();
    port.close();
    assert!(
        !ops.log
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.starts_with("shutdown"))
    );
    let before = told.load(Ordering::Relaxed);
    port.close();
    assert_eq!(ops.log.lock().unwrap().last().unwrap(), "shutdown ttyTEST1");
    assert_eq!(
        told.load(Ordering::Relaxed),
        before + 1,
        "told at the last close"
    );
    port.write_wakeup();
    assert_eq!(told.load(Ordering::Relaxed), before + 1, "and forgotten");

    // Removed: its users get ENODEV, and the name keeps its number.
    let minor = port.minor();
    drop(registration);
    assert_eq!(port.write(b"x"), Err(ENODEV));
    assert!(get(minor).is_none());
    let again = add_one_port(&TEST_UART, 1, ops).unwrap();
    assert_eq!(again.port().minor(), minor);
}

#[test]
fn baud_codes_follow_linuxs_table() {
    let mut termios = Ktermios::default();
    assert_eq!(tty_termios_baud_rate(&termios), 9600);
    termios.c_cflag = (termios.c_cflag & !CBAUD) | 0o010017;
    assert_eq!(tty_termios_baud_rate(&termios), 4_000_000);
    termios.c_cflag &= !CBAUD;
    assert_eq!(tty_termios_baud_rate(&termios), 0);
    // B0 hangs up; a port is then set to 9600.
    assert_eq!(uart_get_baud_rate(&mut termios, 300, 4_000_000), 9600);
    assert_eq!(tty_get_char_size(CS5), 5);
    assert_eq!(tty_get_char_size(CS8 | PARENB), 8);
}
