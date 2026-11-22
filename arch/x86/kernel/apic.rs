// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Local APIC: interrupt acknowledgement, inter-processor interrupts and the
//! per-CPU timer. Uses x2APIC (MSRs) when the CPU has it and xAPIC (MMIO
//! through the direct map) otherwise.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::intc;
use super::{io, regs};
use crate::mm::phys_to_virt;

const REG_ID: u32 = 0x20;
const REG_TASK_PRIORITY: u32 = 0x80;
const REG_EOI: u32 = 0xB0;
const REG_SPURIOUS: u32 = 0xF0;
const REG_ICR_LOW: u32 = 0x300;
const REG_ICR_HIGH: u32 = 0x310;
const REG_LVT_TIMER: u32 = 0x320;
const REG_LVT_LINT0: u32 = 0x350;
const REG_LVT_ERROR: u32 = 0x370;
const REG_TIMER_INITIAL: u32 = 0x380;
const REG_TIMER_CURRENT: u32 = 0x390;
const REG_TIMER_DIVIDE: u32 = 0x3E0;

const APIC_BASE_ENABLE: u64 = 1 << 11;
const APIC_BASE_X2APIC: u64 = 1 << 10;
const SPURIOUS_ENABLE: u32 = 1 << 8;
const LVT_MASKED: u32 = 1 << 16;
const LVT_TIMER_PERIODIC: u32 = 1 << 17;
/// Divide the bus clock by 16.
const TIMER_DIVIDE_16: u32 = 0b0011;

const ICR_DELIVERY_PENDING: u32 = 1 << 12;
const ICR_INIT_ASSERT: u32 = 0xC500;
const ICR_INIT_DEASSERT: u32 = 0x8500;
const ICR_STARTUP: u32 = 0x600;
const ICR_ALL_BUT_SELF: u32 = 0b11 << 18;

/// Set once the boot CPU's local APIC is enabled.
static READY: AtomicBool = AtomicBool::new(false);
static X2APIC: AtomicBool = AtomicBool::new(false);
/// Whether the local APICs run in x2APIC mode, with 32-bit identifiers.
pub(crate) fn x2apic() -> bool {
    X2APIC.load(Ordering::Relaxed)
}

/// Virtual address of the xAPIC registers; unused in x2APIC mode.
static MMIO_BASE: AtomicUsize = AtomicUsize::new(0);

fn read(register: u32) -> u32 {
    if X2APIC.load(Ordering::Relaxed) {
        // SAFETY: in x2APIC mode register `r` is MSR `0x800 + r / 16`, and
        // every register this module reads exists.
        unsafe { regs::rdmsr(regs::MSR_X2APIC_BASE + (register >> 4)) as u32 }
    } else {
        let address = MMIO_BASE.load(Ordering::Relaxed) + register as usize;
        // SAFETY: `init_local` stored the address of the local APIC page in
        // the direct map; its registers are 32-bit and 16-byte aligned.
        unsafe { (address as *const u32).read_volatile() }
    }
}

fn write(register: u32, value: u32) {
    if X2APIC.load(Ordering::Relaxed) {
        // SAFETY: as in `read`; the values written by this module are valid
        // for their registers.
        unsafe { regs::wrmsr(regs::MSR_X2APIC_BASE + (register >> 4), value as u64) }
    } else {
        let address = MMIO_BASE.load(Ordering::Relaxed) + register as usize;
        // SAFETY: as in `read`.
        unsafe { (address as *mut u32).write_volatile(value) }
    }
}

/// Remap the two legacy interrupt controllers away from the exception
/// vectors and mask every line. All interrupts arrive through the APICs.
fn disable_legacy_pic() {
    // SAFETY: the standard initialisation sequence of the 8259 pair on its
    // well-known ports; with every line masked they deliver nothing.
    unsafe {
        io::outb(0x20, 0x11);
        io::outb(0xA0, 0x11);
        io::outb(0x21, intc::LEGACY_BASE as u8);
        io::outb(0xA1, intc::LEGACY_BASE as u8 + 8);
        io::outb(0x21, 4);
        io::outb(0xA1, 2);
        io::outb(0x21, 1);
        io::outb(0xA1, 1);
        io::outb(0x21, 0xFF);
        io::outb(0xA1, 0xFF);
    }
}

/// Decide the access mode. Runs once on the boot CPU.
pub(crate) fn init_bsp() {
    disable_legacy_pic();
    let x2apic = regs::cpuid(1, 0).ecx & (1 << 21) != 0;
    X2APIC.store(x2apic, Ordering::Relaxed);
    if !x2apic {
        // SAFETY: the APIC base MSR exists on every x86-64 CPU.
        let base = unsafe { regs::rdmsr(regs::MSR_APIC_BASE) } & 0x000F_FFFF_FFFF_F000;
        MMIO_BASE.store(phys_to_virt(base as usize), Ordering::Relaxed);
    }
    crate::info!(
        "local APIC in {} mode",
        if x2apic { "x2APIC" } else { "xAPIC" }
    );
}

/// Enable the calling CPU's local APIC and return its identifier.
pub(crate) fn init_local() -> u32 {
    let mut base_flags = APIC_BASE_ENABLE;
    if X2APIC.load(Ordering::Relaxed) {
        base_flags |= APIC_BASE_X2APIC;
    }
    // SAFETY: the APIC base MSR exists; setting the enable bits (and the
    // x2APIC bit only when CPUID reports it) is the documented way to turn
    // the local APIC on.
    unsafe {
        regs::wrmsr(
            regs::MSR_APIC_BASE,
            regs::rdmsr(regs::MSR_APIC_BASE) | base_flags,
        )
    };

    write(REG_TASK_PRIORITY, 0);
    write(REG_LVT_TIMER, LVT_MASKED);
    write(REG_LVT_LINT0, LVT_MASKED);
    write(REG_LVT_ERROR, LVT_MASKED);
    write(REG_SPURIOUS, SPURIOUS_ENABLE | intc::SPURIOUS);
    READY.store(true, Ordering::Release);
    id()
}

/// Identifier of the calling CPU's local APIC.
pub(crate) fn id() -> u32 {
    let raw = read(REG_ID);
    if X2APIC.load(Ordering::Relaxed) {
        raw
    } else {
        raw >> 24
    }
}

/// Signal the end of the interrupt being handled.
pub(crate) fn end_of_interrupt() {
    write(REG_EOI, 0);
}

fn send(destination: u32, command: u32) {
    if X2APIC.load(Ordering::Relaxed) {
        // SAFETY: in x2APIC mode the interrupt command register is the
        // single 64-bit MSR 0x830; a write sends the interrupt.
        unsafe {
            regs::wrmsr(
                regs::MSR_X2APIC_BASE + (REG_ICR_LOW >> 4),
                (destination as u64) << 32 | command as u64,
            )
        }
    } else {
        // Wait for a previous command, write the destination, then the
        // command, which sends it. Interrupts are masked so that a handler
        // cannot send in between the two writes.
        let _irq = crate::sync::IrqGuard::new();
        while read(REG_ICR_LOW) & ICR_DELIVERY_PENDING != 0 {
            core::hint::spin_loop();
        }
        write(REG_ICR_HIGH, destination << 24);
        write(REG_ICR_LOW, command);
    }
}

/// Send interrupt `vector` to the CPU with local APIC `apic_id`.
pub(crate) fn send_ipi(apic_id: u32, vector: u8) {
    send(apic_id, vector as u32);
}

/// Send a non-maskable interrupt to the CPU with local APIC `apic_id`
/// (delivery mode NMI; the vector is ignored).
pub(crate) fn send_nmi(apic_id: u32) {
    const DELIVERY_NMI: u32 = 0b100 << 8;
    send(apic_id, DELIVERY_NMI);
}

/// Send interrupt `vector` to every CPU except the caller.
pub(crate) fn send_ipi_all_but_self(vector: u8) {
    send(0, ICR_ALL_BUT_SELF | vector as u32);
}

/// Stop every other CPU for good. Used on panic, so it must work at any
/// point of boot.
pub(crate) fn halt_other_cpus() {
    if READY.load(Ordering::Acquire) {
        send_ipi_all_but_self(intc::HALT as u8);
    }
}

/// Reset the CPU with local APIC `apic_id` into its wait-for-startup state.
pub(crate) fn send_init(apic_id: u32) {
    send(apic_id, ICR_INIT_ASSERT);
    send(apic_id, ICR_INIT_DEASSERT);
}

/// Start the CPU with local APIC `apic_id` in real mode at `page * 4096`.
pub(crate) fn send_startup(apic_id: u32, page: u8) {
    send(apic_id, ICR_STARTUP | page as u32);
}

/// Start the timer counting down from the maximum, without interrupts.
/// Used for calibration together with [`timer_elapsed`].
pub(crate) fn timer_start_free_running() {
    write(REG_TIMER_DIVIDE, TIMER_DIVIDE_16);
    write(REG_LVT_TIMER, LVT_MASKED);
    write(REG_TIMER_INITIAL, u32::MAX);
}

/// Timer ticks since [`timer_start_free_running`].
pub(crate) fn timer_elapsed() -> u32 {
    u32::MAX - read(REG_TIMER_CURRENT)
}

/// Raise the timer interrupt on the calling CPU every `period` timer ticks.
pub(crate) fn timer_start_periodic(period: u32) {
    write(REG_TIMER_DIVIDE, TIMER_DIVIDE_16);
    write(REG_LVT_TIMER, LVT_TIMER_PERIODIC | intc::TIMER);
    write(REG_TIMER_INITIAL, period.max(1));
}

/// Raise the timer interrupt on the calling CPU once, `delay` timer ticks from
/// now. Replaces whatever the timer was doing.
pub(crate) fn timer_start_oneshot(delay: u32) {
    write(REG_TIMER_DIVIDE, TIMER_DIVIDE_16);
    write(REG_LVT_TIMER, intc::TIMER);
    write(REG_TIMER_INITIAL, delay.max(1));
}

/// Stop the calling CPU's timer.
pub(crate) fn timer_stop() {
    write(REG_LVT_TIMER, LVT_MASKED);
    write(REG_TIMER_INITIAL, 0);
}
