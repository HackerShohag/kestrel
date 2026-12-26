// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for the console as a terminal. They need somebody to type:
//! `cargo xtask test` does (it puts `typist` on the command line and
//! answers every `KESTREL-TYPE N` line); without that they say so and pass.

use alloc::string::String;
use alloc::sync::Arc;
use core::time::Duration;

use kestrel_linux::console;
use kestrel_linux::file::{Capture, Console, Files};
use kestrel_linux::process::{Exit, Process, Program};

use crate::rootfs;

/// Whether somebody types on the console, after making sure that what is
/// typed reaches its terminal. Input starts here, after the scheduling
/// policy, rather than at boot: a task queued before the policy exists
/// makes the core move the self-test to another CPU.
pub(super) fn typist() -> bool {
    console::start_input();
    kestrel_core::boot::cmdline()
        .split_whitespace()
        .any(|word| word == "typist")
}

/// Ask for line `number` of what the typist has, and read it as a program would.
fn ask_and_read(number: usize) -> Result<Option<String>, String> {
    if !typist() {
        kestrel_core::kprintln!("        (nobody types on this console; not exercised)");
        return Ok(None);
    }
    kestrel_core::kprintln!("KESTREL-TYPE {number}");
    let mut line = [0u8; 128];
    let read = console::console()
        .read_timeout(&mut line, Duration::from_secs(20))
        .ok_or("nothing was typed within 20 s")?;
    Ok(Some(String::from_utf8_lossy(&line[..read]).into_owned()))
}

pub fn typed_lines_are_read() -> Result<(), String> {
    let Some(line) = ask_and_read(0)? else {
        return Ok(());
    };
    check!(line == "hello, kestrel\n", "read {:?}", line);
    Ok(())
}

pub fn lines_can_be_edited() -> Result<(), String> {
    // "abc", two erases, "x", return.
    let Some(line) = ask_and_read(1)? else {
        return Ok(());
    };
    check!(line == "ax\n", "read {:?}", line);
    Ok(())
}

pub fn a_program_reads_the_terminal() -> Result<(), String> {
    if !typist() {
        kestrel_core::kprintln!("        (nobody types on this console; not exercised)");
        return Ok(());
    }
    let vfs = rootfs::root();
    if vfs.stat(&vfs.root(), "/usr/test/linux", true).is_err() {
        kestrel_core::kprintln!("        (no /usr/test/linux in the initramfs; not exercised)");
        return Ok(());
    }
    let output = Arc::new(Capture::default());
    let mut files = Files::default();
    let error = |error: kestrel_vfs::Errno| alloc::format!("{error:?}");
    files.add(Arc::new(Console), false).map_err(error)?;
    files.add(output.clone(), false).map_err(error)?;
    files.add(output.clone(), false).map_err(error)?;
    let arguments: [&[u8]; 2] = [b"linux", b"read"];
    let program = Program {
        path: "/usr/test/linux",
        arguments: &arguments,
        environment: &[],
        files,
    };
    let process = Process::start(vfs, vfs.root(), program).map_err(error)?;
    kestrel_core::kprintln!("KESTREL-TYPE 2");
    let exit = process.run();
    let text = String::from_utf8_lossy(&output.contents()).into_owned();
    check!(
        exit == Exit::Code(0) && text == "got: from the keyboard\n",
        "the program ended with {:?} after {:?}",
        exit,
        text
    );
    Ok(())
}

/// A serial port wired back to itself whenever its loopback line is set.
struct LoopbackUart {
    loopback: core::sync::atomic::AtomicBool,
    log: kestrel_core::sync::SpinLock<alloc::vec::Vec<String>>,
}

impl kernel::serial::UartOps for LoopbackUart {
    fn tx_empty(&self, _port: &kernel::serial::UartPort) -> bool {
        true
    }
    fn set_mctrl(&self, _port: &kernel::serial::UartPort, mctrl: u32) {
        self.loopback.store(
            mctrl & kernel::serial::TIOCM_LOOP != 0,
            core::sync::atomic::Ordering::Release,
        );
    }
    fn get_mctrl(&self, _port: &kernel::serial::UartPort) -> u32 {
        kernel::serial::TIOCM_CTS
    }
    fn start_tx(&self, port: &kernel::serial::UartPort) {
        let mut word = [0u8; 4];
        loop {
            let count = port.fifo_out(&mut word);
            if count == 0 {
                break;
            }
            if self.loopback.load(core::sync::atomic::Ordering::Acquire) {
                port.push_rx(&word[..count]);
            }
        }
        port.write_wakeup();
    }
    fn stop_tx(&self, _port: &kernel::serial::UartPort) {}
    fn stop_rx(&self, _port: &kernel::serial::UartPort) {}
    fn startup(&self, _port: &kernel::serial::UartPort) -> kernel::error::Result {
        self.log.lock().push(String::from("startup"));
        Ok(())
    }
    fn shutdown(&self, _port: &kernel::serial::UartPort) {
        self.log.lock().push(String::from("shutdown"));
    }
    fn set_termios(
        &self,
        _port: &kernel::serial::UartPort,
        termios: &mut kernel::serial::Ktermios,
    ) {
        let baud = kernel::serial::uart_get_baud_rate(termios, 300, 4_000_000);
        self.log.lock().push(alloc::format!("baud {baud}"));
    }
}

static SELFTEST_UART: kernel::serial::UartDriver = kernel::serial::UartDriver {
    driver_name: "selftest_uart",
    dev_name: "ttyKST",
    nr: 1,
};

/// A serial port's terminal: bytes written go out of the port, come back
/// in through the loopback (set by the modem-control `ioctl`s), and are
/// read through the line discipline; new settings reach the driver.
pub fn serial_port_terminal() -> Result<(), String> {
    use kestrel_linux::tty::{ECHO, ICANON, OPOST};
    let ops = Arc::new(LoopbackUart {
        loopback: core::sync::atomic::AtomicBool::new(false),
        log: kestrel_core::sync::SpinLock::new(alloc::vec::Vec::new()),
    });
    let registration = kernel::serial::add_one_port(&SELFTEST_UART, 0, ops.clone())
        .map_err(|error| alloc::format!("add_one_port: {error:?}"))?;
    let port = registration.port().clone();
    let file = kestrel_linux::serialtty::open(port.minor())
        .map_err(|error| alloc::format!("open: {error:?}"))?;
    let terminal = file.terminal().ok_or("not a terminal")?;
    // Raw: a looped port with echo on would echo forever.
    let mut termios = terminal.termios();
    termios.local &= !(ECHO | ICANON);
    termios.output &= !OPOST;
    // 115200 baud (B115200 is 0o010002).
    termios.control = (termios.control & !0o010017) | 0o010002;
    terminal.set_termios(termios);
    // Loopback on through the program's ioctl (TIOCMBIS); the lines
    // read back with DTR and RTS raised at open and the driver's CTS.
    use kernel::serial::{TIOCM_CTS, TIOCM_DTR, TIOCM_LOOP, TIOCM_RTS};
    use kestrel_linux::serialtty::{TIOCMBIC, TIOCMBIS, TIOCMSET};
    let serial = file.serial().ok_or("no modem lines")?;
    let lines = || {
        serial
            .tiocmget()
            .map_err(|error| alloc::format!("TIOCMGET: {error:?}"))
    };
    let change = |request, value| {
        serial
            .tiocmset(request, value)
            .map_err(|error| alloc::format!("{request:#x}: {error:?}"))
    };
    change(TIOCMBIS, TIOCM_LOOP)?;
    check!(
        lines()? == TIOCM_DTR | TIOCM_RTS | TIOCM_LOOP | TIOCM_CTS,
        "TIOCMGET gave {:#x}",
        lines()?
    );
    let written = file
        .write(b"ping\n")
        .map_err(|error| alloc::format!("write: {error:?}"))?;
    if written != 5 {
        return Err(alloc::format!("wrote {written} bytes"));
    }
    let mut back = [0u8; 16];
    let mut got = 0;
    while got < 5 {
        got += terminal
            .read_timeout(&mut back[got..], Duration::from_secs(2))
            .ok_or_else(|| alloc::format!("only {got} bytes came back"))?;
    }
    if &back[..got] != b"ping\n" {
        return Err(alloc::format!("read back {:?}", &back[..got]));
    }
    let log = ops.log.lock().clone();
    if log.first().map(String::as_str) != Some("startup")
        || !log.iter().any(|line| line == "baud 115200")
    {
        return Err(alloc::format!("the driver saw {log:?}"));
    }
    // Loopback off again; TIOCMSET sets exactly what it is given among
    // the lines a program may change (CTS is an input).
    change(TIOCMBIC, TIOCM_LOOP)?;
    check!(
        lines()? == TIOCM_DTR | TIOCM_RTS | TIOCM_CTS,
        "after TIOCMBIC: {:#x}",
        lines()?
    );
    change(TIOCMSET, TIOCM_DTR | TIOCM_CTS)?;
    check!(
        lines()? == TIOCM_DTR | TIOCM_CTS,
        "after TIOCMSET: {:#x}",
        lines()?
    );
    drop(file);
    if ops.log.lock().last().map(String::as_str) != Some("shutdown") {
        return Err(String::from("closing did not shut the port down"));
    }
    drop(registration);
    if kestrel_linux::serialtty::open(port.minor()).is_ok() {
        return Err(String::from("a removed port opened"));
    }
    Ok(())
}
