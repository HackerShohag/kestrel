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
mod rootfs;
#[cfg(CONFIG_SELFTEST)]
mod selftest;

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

kestrel_core::kernel_main!(main);

fn main() {
    let architecture = if cfg!(target_arch = "aarch64") {
        "AArch64"
    } else {
        "x86-64"
    };
    board::init();
    info!(
        "Kestrel {}{} on {} ({})",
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
    rootfs::mount();

    // A deliberate crash, asked for on the command line, shows that the
    // kernel's last line of defence works: it must end in a panic message
    // and a failure status, never in silence or a reset.
    if let Some(kind) = option("crash=") {
        crash(kind);
    }

    let code = run_selftest();
    // Again at the end, where it is still on the screen.
    #[cfg(CONFIG_USB_CONSOLE)]
    report_smmu();

    // On a machine with nobody to report an exit status to, restarting
    // after a known delay is a sign of life that needs no console at all.
    if let Some(seconds) = option("reboot=").and_then(|text| text.parse::<u64>().ok()) {
        kprintln!("restarting in {} s", seconds);
        wait_showing_the_log(Duration::from_secs(seconds));
        power::reset()
    }
    power::exit(code)
}

/// How the SMMU treats the USB controller's DMA, on the screen (temporary,
/// see `CONFIG_USB_CONSOLE`).
#[cfg(CONFIG_USB_CONSOLE)]
fn report_smmu() {
    match kestrel_core::usbcon::smmu_state() {
        Ok(smmu) => info!(
            "usb: SMMU sCR0 {:#x}, {} of {} stream entries valid, USB stream entry {:x?}, context {:x?}",
            smmu.configuration, smmu.valid, smmu.entries, smmu.matched, smmu.context
        ),
        Err(why) => kestrel_core::warn!("usb: SMMU not read: {why}"),
    }
}

/// Make the phone a USB serial device and keep it answering (temporary,
/// see `CONFIG_USB_CONSOLE`).
#[cfg(CONFIG_USB_CONSOLE)]
fn start_usb_console() {
    use kestrel_core::usbcon;
    report_smmu();
    // Running the controller made the phone crash once (its DMA through
    // the SMMU, most likely): only when asked on the command line.
    if option("usbcon").is_none() {
        info!("usb: console not started (add `usbcon` to the command line)");
        return;
    }
    match usbcon::open_stream() {
        Ok(setup) => info!("usb: SMMU stream open: {setup:x?}"),
        Err(why) => {
            kestrel_core::warn!("usb: SMMU stream not opened ({why}); console not started");
            return;
        }
    }
    report_smmu();
    match usbcon::init() {
        Ok(()) => {
            info!("console over USB serial: plug the phone in, read /dev/ttyACM0");
            let found = usbcon::findings();
            info!(
                "usb: PHY power-down {:#x}, status {:#x}, after power-up {:?}",
                found.phy_powerdown, found.phy_status, found.phy_status_after
            );
            let poller = kestrel_sched::spawn("usb console", || {
                // The controller interrupts when it has events; new console
                // text waits for the next look, at most 100 ms away. An
                // idle console takes no timer interrupts but those.
                let line = usbcon::interrupt().and_then(|(number, level)| {
                    kestrel_core::irq::IrqLine::spi(number, level).ok()
                });
                if line.is_some() {
                    usbcon::unmask_interrupt();
                } else {
                    kestrel_core::warn!("usb: no interrupt line; polling");
                }
                let mut ticks = 0u32;
                loop {
                    let busy = usbcon::poll();
                    match &line {
                        Some(line) => {
                            if line.arm() == 0 {
                                kestrel_sched::park_timeout(Duration::from_millis(100));
                            }
                        }
                        // Without the line: often while there is work,
                        // seldom while there is none.
                        None => {
                            kestrel_sched::sleep(Duration::from_millis(if busy { 2 } else { 100 }))
                        }
                    }
                    // While the console is brought up: its state now and
                    // then, on the screen.
                    ticks += 1;
                    if ticks % 300 == 0
                        && ticks <= 3_000
                        && let Some(state) = usbcon::state()
                    {
                        info!(
                            "usb: DSTS {:#x} (link {}), {} events, configured {}, sent {}/{} ({} failed, {} restarted, {} bytes), TX FIFOs {:x?}",
                            state.status,
                            state.status >> 18 & 0xF,
                            state.events,
                            usbcon::connected(),
                            state.completed,
                            state.started,
                            state.failed,
                            state.restarted,
                            state.bytes,
                            state.fifos
                        );
                    }
                }
            });
            if poller.is_none() {
                kestrel_core::warn!("console over USB serial: no task to run it");
            }
        }
        Err(why) => kestrel_core::warn!("no console over USB serial: {why}"),
    }
}

/// Wait `total`. With a console on a screen, show the log on it meanwhile,
/// a page every few seconds from the start: what scrolled off is seen
/// again, without an input to scroll with.
fn wait_showing_the_log(total: Duration) {
    #[cfg(CONFIG_FB_CONSOLE)]
    if let Some(replay) = kestrel_fbcon::replay() {
        const PAGE: Duration = Duration::from_secs(6);
        let end = kestrel_core::time::now() + total;
        let mut page = 0;
        loop {
            let left = end.saturating_sub(kestrel_core::time::now());
            if left.is_zero() {
                return;
            }
            replay.show(page);
            page = (page + 1) % replay.pages();
            kestrel_sched::sleep(left.min(PAGE));
        }
    }
    kestrel_sched::sleep(total);
}

/// Run the self-test and say how it went.
#[cfg(CONFIG_SELFTEST)]
fn run_selftest() -> ExitCode {
    let failures = selftest::run();
    if failures == 0 {
        kprintln!("KESTREL-SELFTEST: PASS");
        ExitCode::Success
    } else {
        kprintln!("KESTREL-SELFTEST: FAIL ({} failed)", failures);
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
fn option(name: &str) -> Option<&'static str> {
    boot::cmdline()
        .split_whitespace()
        .find_map(|word| word.strip_prefix(name))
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
