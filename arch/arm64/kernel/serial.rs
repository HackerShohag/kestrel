// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The early console: an ARM PL011 UART found through the device tree.
//!
//! The UART is used the way the boot loader left it (clock and baud rate
//! are its business); only the data and flag registers are touched. A
//! machine without a PL011 has no serial console and output is dropped.

use core::fmt;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::fdt::Fdt;
use crate::mm::{PAGE_SIZE, align_down, phys_to_virt};

/// Data register.
const DATA: usize = 0x00;
/// Flag register.
const FLAGS: usize = 0x18;
/// The transmit FIFO is full.
const FLAGS_TX_FULL: u32 = 1 << 5;
/// The receive FIFO is empty.
const FLAGS_RX_EMPTY: u32 = 1 << 4;
/// Interrupt mask set/clear and clear registers, and the receive and
/// receive-timeout interrupts.
const INTERRUPT_MASK: usize = 0x38;
const INTERRUPT_CLEAR: usize = 0x44;
const RECEIVE_INTERRUPTS: u32 = 1 << 4 | 1 << 6;

/// Virtual address of the UART's registers, or 0 when there is none.
static BASE: AtomicUsize = AtomicUsize::new(0);
/// Physical address of the page that holds them.
static PAGE: AtomicUsize = AtomicUsize::new(0);
/// Its interrupt: shared peripheral interrupt number plus one, 0 for none,
/// and whether it is level-triggered.
static INTERRUPT: AtomicUsize = AtomicUsize::new(0);
static LEVEL: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Find the console in the device tree: the node `/chosen/stdout-path`
/// names if it is a PL011, otherwise the first enabled PL011.
///
/// # Safety
/// The direct map in force must map device memory below the kernel as
/// device memory, as the entry code's tables do, and the tree must
/// describe the machine truthfully.
pub(crate) unsafe fn discover(fdt: &Fdt<'_>) {
    let chosen = fdt
        .find("/chosen")
        .and_then(|chosen| chosen.string("stdout-path"))
        // Options such as ":115200n8" follow the path.
        .map(|path| path.split(':').next().unwrap_or(path))
        .and_then(|path| {
            if path.starts_with('/') {
                fdt.find(path)
            } else {
                fdt.find(fdt.find("/aliases")?.string(path)?)
            }
        })
        .filter(|node| node.is_compatible("arm,pl011"));
    let mut node = chosen;
    if node.is_none() {
        fdt.for_each(&mut |candidate| {
            if candidate.is_compatible("arm,pl011") && candidate.is_enabled() {
                node = Some(candidate);
            }
            node.is_none()
        });
    }
    let Some((address, _)) = node.and_then(|node| node.reg().next()) else {
        return;
    };
    if let Some(node) = node {
        let mut cells = node.cells("interrupts");
        if let (Some(0), Some(number), Some(flags)) = (cells.next(), cells.next(), cells.next()) {
            INTERRUPT.store(number as usize + 1, Ordering::Relaxed);
            LEVEL.store(flags & 0xC != 0, Ordering::Relaxed);
        }
    }
    let address = address as usize;
    PAGE.store(align_down(address, PAGE_SIZE), Ordering::Relaxed);
    BASE.store(phys_to_virt(address), Ordering::Release);
}

/// The physical page of the console's registers, which the kernel address
/// space has to map before the entry code's tables go away.
pub(crate) fn device() -> Option<usize> {
    (BASE.load(Ordering::Acquire) != 0).then(|| PAGE.load(Ordering::Relaxed))
}

/// The console's page is now mapped at `vaddr`; use it from there.
pub(crate) fn relocate(vaddr: usize) {
    let offset = BASE.load(Ordering::Acquire) % PAGE_SIZE;
    BASE.store(vaddr + offset, Ordering::Release);
}

/// The console's interrupt: shared peripheral interrupt number and whether
/// it is level-triggered.
pub(crate) fn interrupt() -> Option<(u32, bool)> {
    let number = INTERRUPT.load(Ordering::Relaxed);
    (number != 0 && BASE.load(Ordering::Acquire) != 0)
        .then(|| (number as u32 - 1, LEVEL.load(Ordering::Relaxed)))
}

/// The byte the UART received, if one is waiting.
pub(crate) fn receive() -> Option<u8> {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return None;
    }
    // SAFETY: the flag and data registers of the mapped PL011 (as in
    // `Serial::put`); reading the data register only takes a received byte
    // out of the FIFO.
    unsafe {
        if ((base + FLAGS) as *const u32).read_volatile() & FLAGS_RX_EMPTY != 0 {
            return None;
        }
        Some(((base + DATA) as *const u32).read_volatile() as u8)
    }
}

/// Acknowledge the receive interrupts, before draining the FIFO: a byte
/// that arrives after the draining raises them again.
pub(crate) fn acknowledge_receive() {
    let base = BASE.load(Ordering::Acquire);
    if base != 0 {
        // SAFETY: the interrupt-clear register of the mapped PL011.
        unsafe { ((base + INTERRUPT_CLEAR) as *mut u32).write_volatile(RECEIVE_INTERRUPTS) };
    }
}

/// Raise the UART's interrupt when bytes arrive.
pub(crate) fn enable_receive_interrupt() {
    let base = BASE.load(Ordering::Acquire);
    if base != 0 {
        // SAFETY: the interrupt mask register of the mapped PL011; the
        // interrupt is routed through the claimed line.
        unsafe {
            let mask = (base + INTERRUPT_MASK) as *mut u32;
            mask.write_volatile(mask.read_volatile() | RECEIVE_INTERRUPTS);
        }
    }
}

/// Whether physical range `start..end` contains the console's registers.
pub(crate) fn owns_memory(start: usize, end: usize) -> bool {
    device().is_some_and(|page| page < end && start < page + PAGE_SIZE)
}

/// The serial console. The type holds no state, so a second instance (as
/// the panic path creates) only risks interleaved output.
pub(crate) struct Serial;

impl Serial {
    pub(crate) fn init(&self) {}

    fn put(&self, byte: u8) {
        let base = BASE.load(Ordering::Acquire);
        if base == 0 {
            return;
        }
        // SAFETY: `base` is the mapped address of a PL011 (`discover`,
        // `relocate`); its flag and data registers are 32 bits wide and
        // writing a byte to the data register only transmits it.
        unsafe {
            let flags = (base + FLAGS) as *const u32;
            // Bounded wait so that a stuck UART cannot hang the kernel.
            for _ in 0..1_000_000 {
                if flags.read_volatile() & FLAGS_TX_FULL == 0 {
                    break;
                }
            }
            ((base + DATA) as *mut u32).write_volatile(byte as u32);
        }
    }
}

impl fmt::Write for Serial {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            if byte == b'\n' {
                self.put(b'\r');
            }
            self.put(byte);
        }
        Ok(())
    }
}
