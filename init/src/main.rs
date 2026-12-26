// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The Kestrel kernel image.
//!
//! This crate is the composition root for everything that runs above the
//! trusted core. It contains no `unsafe`.
//!
//! What it does depends on the kernel configuration (`.config`, see the
//! `Kconfig` files): the build script makes every bool option that is set
//! a cfg, as in `#[cfg(CONFIG_SELFTEST)]`, and every string option an
//! environment variable at compile time.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

mod board;
mod drivers;
mod rootfs;
#[cfg(CONFIG_SELFTEST)]
mod selftest;
mod serial_console;

use core::time::Duration;

use kestrel_core::bootinfo::MemoryKind;
use kestrel_core::power::{self, ExitCode};
use kestrel_core::{boot, info, kprintln, mm};

// Without the self-test, nothing in the image uses these services yet.
// They stay linked so that the image is made of the same crates whatever
// the configuration.
#[cfg(not(CONFIG_SELFTEST))]
use {
    kestrel_async as _, kestrel_cap as _, kestrel_domain as _, kestrel_mem as _, kestrel_sync as _,
};

// The same for what a board without a USB device port leaves out.
#[cfg(not(CONFIG_USB_G_SERIAL))]
use kestrel_usb_gadget as _;

kestrel_core::kernel_main!(main);

fn main() {
    let architecture = if cfg!(target_arch = "aarch64") {
        "AArch64"
    } else {
        "x86-64"
    };
    board::init();
    info!(
        "{NAME} {}{} on {} ({})",
        env!("CARGO_PKG_VERSION"),
        env!("CONFIG_LOCALVERSION"),
        architecture,
        env!("CONFIG_BOARD")
    );
    // A machine with a screen and no serial port shows its console there,
    // from the first line of the boot.
    #[cfg(CONFIG_FB_CONSOLE)]
    match kestrel_fbcon::init() {
        Ok((columns, rows)) => info!("console on the framebuffer: {columns} by {rows} characters"),
        Err(kestrel_fbcon::Error::NoDevice) => {}
        Err(error) => kestrel_core::warn!("no console on the framebuffer: {error:?}"),
    }
    report_memory();
    #[cfg(CONFIG_USB_CONSOLE)]
    start_usb_console();
    // Files get their times from the wall clock.
    kestrel_vfs::inode::set_clock(kestrel_linux::process::wall_clock);
    rootfs::mount();
    rootfs::mount_system();
    rootfs::mount_data();
    if boot::cmdline()
        .split_whitespace()
        .any(|word| word == "linux.trace")
    {
        kestrel_linux::process::TRACE.store(true, core::sync::atomic::Ordering::Relaxed);
    }

    // Linux's `panic=`: restart that long after a panic. A phone with no
    // buttons in reach comes back by itself.
    if let Some(seconds) = option("panic=").and_then(|text| text.parse().ok()) {
        power::restart_after_panic(seconds);
    }
    // A deliberate crash, asked for on the command line, shows that the
    // kernel's last line of defence works: it must end in a panic message
    // and a failure status, never in silence or a reset.
    if let Some(kind) = option("crash=") {
        crash(kind);
    }

    // `rdinit=PATH` names the first program, as it does for Linux booting
    // from an initramfs. Not `init=`: Linux ignores that with an
    // initramfs, and boot loaders add it for their own system (the
    // OnePlus 6's adds `init=/init`). It runs on the
    // console instead of the self-test. Without it, `root=DISK` makes the
    // disk the root file system and runs `init=` from there (by default
    // `/sbin/init`), as Linux does when the initramfs has no init. Only a
    // disk named by name counts (`rootfs::root_disk`): a boot loader's
    // `root=PARTUUID=...` is for its own system.
    let root = option("root=").and_then(|value| {
        let disk = rootfs::root_disk(value);
        if disk.is_none() {
            info!("root={value} ignored: Kestrel boots from a disk named by name (root=/dev/vda)");
        }
        disk
    });
    let code = match (option("rdinit="), root) {
        _ if flag("pstore.show") => show_old_log(),
        (Some(path), _) => run_init(path, None),
        (None, Some(device)) => run_init(option("init=").unwrap_or("/sbin/init"), Some(device)),
        (None, None) => run_selftest(),
    };

    // On a machine with nobody to report an exit status to, restarting
    // after a known delay is a sign of life that needs no console at all.
    // `reboot=SECONDS,COMMAND` passes the command on as `reboot(2)` would
    // (`bootloader` takes a phone back to fastboot).
    if let Some(text) = option("reboot=") {
        let (seconds, command) = match text.split_once(',') {
            Some((seconds, command)) => (seconds, Some(command)),
            None => (text, None),
        };
        if let Ok(seconds) = seconds.parse::<u64>() {
            kprintln!("restarting in {} s", seconds);
            kestrel_sched::sleep(Duration::from_secs(seconds));
            kernel::reboot::kernel_restart(command)
        }
    }
    power::exit(code)
}

/// Make the phone a USB serial device and keep it answering (temporary,
/// see `CONFIG_USB_CONSOLE`).
#[cfg(CONFIG_USB_CONSOLE)]
fn start_usb_console() {
    use kestrel_core::usbcon;
    // A mistake here takes the phone down (its first DMA without an SMMU
    // entry did): only when asked on the command line.
    if option("usbcon").is_none() {
        return;
    }
    // Behind an SMMU the core drives, the controller gets a space of its
    // own (`usbcon::init`); otherwise it is let through untranslated.
    let opened = if kestrel_core::dma::available() {
        Ok(())
    } else {
        usbcon::open_stream().map(drop)
    };
    // Kestrel's device on the machine the device tree names, as the kernel
    // finds it, with the serial number the boot loader passes (Android's
    // do, as `androidboot.serialno`).
    let model = boot::device_tree()
        .and_then(|tree| tree.root())
        .and_then(|root| root.string("model"));
    let names = usbcon::Names {
        manufacturer: NAME,
        product: model,
        serial: option("androidboot.serialno="),
    };
    if let Err(why) = opened.and_then(|()| usbcon::init(&names)) {
        kestrel_core::warn!("no console over USB serial: {why}");
        return;
    }
    info!("console over USB serial: plug the phone in, use /dev/ttyACM0");
    let poller = kestrel_sched::spawn("usb console", || {
        // The controller interrupts when it has events, and whoever prints
        // starts sending (`usbcon::feed`): no timer, so an idle console
        // leaves the CPUs idle.
        let line = usbcon::interrupt()
            .and_then(|(number, level)| kestrel_core::irq::IrqLine::spi(number, level).ok());
        if line.is_some() {
            usbcon::unmask_interrupt();
        }
        let mut typed = [0u8; 64];
        loop {
            let busy = usbcon::poll();
            // What the host typed goes to the console's terminal, as the
            // serial console's input does (`kestrel_linux::console`).
            loop {
                let count = usbcon::read_input(&mut typed);
                if count == 0 {
                    break;
                }
                kestrel_linux::console::console().type_bytes(&typed[..count]);
            }
            match &line {
                Some(line) => {
                    line.wait();
                }
                // Without the line: often while there is work, seldom
                // while there is none.
                None => kestrel_sched::sleep(Duration::from_millis(if busy { 2 } else { 100 })),
            }
        }
    });
    if poller.is_none() {
        kestrel_core::warn!("console over USB serial: no task to run it");
    }
}

/// Run the self-test and say how it went.
#[cfg(CONFIG_SELFTEST)]
fn run_selftest() -> ExitCode {
    let selftest::Outcome { failures, ran, all } = selftest::run();
    if ran == 0 {
        kprintln!("KESTREL-SELFTEST: FAIL (no test is called that)");
        ExitCode::Failure
    } else if failures == 0 && ran < all {
        kprintln!("KESTREL-SELFTEST: PASS ({} of {} tests)", ran, all);
        ExitCode::Success
    } else if failures == 0 {
        kprintln!("KESTREL-SELFTEST: PASS");
        ExitCode::Success
    } else {
        kprintln!("KESTREL-SELFTEST: FAIL ({} failed)", failures);
        ExitCode::Failure
    }
}

/// Print what the console showed before the restart, for a machine whose
/// log could not be read then (`pstore.show`).
fn show_old_log() -> ExitCode {
    kestrel_sched::init();
    kestrel_mem::init();
    kestrel_async::init();
    drivers::start();
    let Some(old) = kestrel_pstore::ram::old_console() else {
        kprintln!("KESTREL-PSTORE: no log");
        return ExitCode::Failure;
    };
    // As much as a console that is read later keeps, and lines that no
    // reader takes for this boot's.
    let start = old.text.len().saturating_sub(40 * 1024);
    let text = alloc::string::String::from_utf8_lossy(&old.text[start..]);
    kprintln!("KESTREL-PSTORE: {} bytes", old.text.len());
    for line in text.lines() {
        kprintln!("| {line}");
    }
    kprintln!("KESTREL-PSTORE: END");
    ExitCode::Success
}

/// Run the program `path` from the root file system on the console, and
/// wait for it to end. With `root`, the root file system is that disk's
/// (see [`rootfs::mount_root`]).
fn run_init(path: &'static str, root: Option<&'static str>) -> ExitCode {
    use alloc::sync::Arc;
    use kestrel_linux::file::{Console, Files};
    use kestrel_linux::process::{Exit, Process, Program};

    // The self-test registers the policies as one of its tests; without
    // it, nothing would ever fire a timer.
    kestrel_sched::init();
    kestrel_mem::init();
    // Interrupt handlers of drivers run on the executors.
    kestrel_async::init();
    drivers::start();
    #[cfg(CONFIG_LOCKUP_DETECTOR)]
    kestrel_sched::watchdog::start(core::time::Duration::from_millis(500), 4);
    // What is typed on the serial console reaches /dev/console. Not
    // before there is a scheduling policy: a task waiting in the core's
    // stand-in queue makes it move the running task around.
    kestrel_linux::console::start_input();
    let vfs = rootfs::root();
    let root = match root.map(|device| rootfs::mount_root(device, flag("ro"))) {
        None => None,
        Some(Ok(root)) => Some(root),
        Some(Err(why)) => {
            kestrel_core::warn!("cannot mount the root file system: {why}");
            return ExitCode::Failure;
        }
    };
    let mut files = Files::default();
    for _ in 0..3 {
        if files.add(Arc::new(Console), false).is_err() {
            return ExitCode::Failure;
        }
    }
    let arguments: [&[u8]; 1] = [path.as_bytes()];
    let environment: [&[u8]; 3] = [
        b"HOME=/",
        b"PATH=/bin:/sbin:/usr/bin:/usr/sbin",
        b"TERM=linux",
    ];
    let program = Program {
        path,
        arguments: &arguments,
        environment: &environment,
        files,
    };
    info!("running {path}");
    let cwd = root.clone().unwrap_or_else(|| vfs.root());
    let process = match Process::start_in(vfs, root, cwd, program) {
        Ok(process) => process,
        Err(error) => {
            kestrel_core::warn!("cannot run {path}: {error:?}");
            return ExitCode::Failure;
        }
    };
    // The console is its controlling terminal: what is typed there
    // signals its group until it hands the terminal to another.
    kestrel_linux::console::console().set_foreground(process.pid());
    let exit = process.run_as_task();
    info!("{path} ended: {exit:?}");
    if exit == Exit::Code(0) {
        ExitCode::Success
    } else {
        ExitCode::Failure
    }
}

/// Without the self-test there is nothing to run yet.
#[cfg(not(CONFIG_SELFTEST))]
fn run_selftest() -> ExitCode {
    info!("the kernel is up; CONFIG_SELFTEST is not set, so there is nothing to run");
    ExitCode::Success
}

/// The value of the command-line option that starts with `name`, as in
/// `name=value`.
/// The kernel's name, in its banner and wherever it names itself.
const NAME: &str = "Kestrel";

pub(crate) fn option(name: &str) -> Option<&'static str> {
    boot::cmdline()
        .split_whitespace()
        .find_map(|word| word.strip_prefix(name))
}

/// Whether the command line has the word `name` on its own.
fn flag(name: &str) -> bool {
    boot::cmdline().split_whitespace().any(|word| word == name)
}

/// Bring the kernel down in the way `kind` names.
fn crash(kind: &str) -> ! {
    /// Recursion without an end, using a good piece of stack per call.
    #[inline(never)]
    #[allow(unconditional_recursion)]
    fn descend(depth: u64) -> u64 {
        let frame = core::hint::black_box([depth; 32]);
        descend(depth + 1) + frame[7]
    }

    match kind {
        "stack-overflow" => {
            info!("crash: running off the kernel stack");
            let depth = descend(0);
            panic!("the recursion ended at depth {depth}");
        }
        _ => panic!("crash requested on the command line: {kind}"),
    }
}

fn report_memory() {
    let boot = boot::boot_info();
    info!(
        "kernel image {:#x}..{:#x} at phys {:#x}",
        boot.kernel_virt_base,
        boot.kernel_virt_base + boot.kernel_len,
        boot.kernel_phys_base
    );
    info!("command line: {:?}", boot::cmdline());

    let mut usable = 0;
    for region in boot::memory_regions() {
        if region.kind == MemoryKind::USABLE {
            usable += region.len;
        }
    }
    let frames = mm::frame::stats();
    info!(
        "memory: {} MiB usable in {} regions; frame pool {} frames, {} free",
        usable >> 20,
        boot::memory_regions().len(),
        frames.total,
        frames.free
    );
}
