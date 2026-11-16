// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The generic timer: one counter for the clock and a per-CPU compare
//! register for timer interrupts.
//!
//! The virtual timer is used, which is the one a kernel in EL1 owns
//! whether or not a hypervisor sits above it. The counter's frequency is
//! told by the firmware in a register, so nothing has to be measured.

use super::regs;
use crate::sync::IrqGuard;

/// Timer control: the timer is on.
const ENABLE: u64 = 1 << 0;
/// Timer control: the timer does not raise its interrupt.
const MASKED: u64 = 1 << 1;

/// Clock rates.
pub(crate) struct Rates {
    /// Counter increments per second.
    pub(crate) counter_hz: u64,
    /// Timer counts per second; the timer counts what the counter counts.
    pub(crate) timer_hz: u64,
}

/// Read the clock rates.
pub(crate) fn init() -> Rates {
    let hz = regs::read_cntfrq_el0() & 0xFFFF_FFFF;
    Rates {
        counter_hz: hz,
        timer_hz: hz,
    }
}

/// The free-running counter behind the clock.
pub(crate) fn counter() -> u64 {
    regs::read_cntvct_el0()
}

/// Fire the calling CPU's timer `delay` counts from now.
fn fire_in(delay: u64) {
    // SAFETY: the compare value and the control register of the virtual
    // timer affect nothing but when this CPU takes a timer interrupt.
    unsafe {
        regs::write_cntv_cval_el0(counter().saturating_add(delay));
        regs::write_cntv_ctl_el0(ENABLE);
    }
}

fn set_period(period: u64) {
    let irq = IrqGuard::new();
    crate::cpu::local(&irq).arch.timer_period.set(period);
}

/// Interrupt the calling CPU every `period` timer counts.
pub(crate) fn start_periodic(period: u64) {
    let period = period.max(1);
    set_period(period);
    fire_in(period);
}

/// Interrupt the calling CPU once, `delay` timer counts from now.
pub(crate) fn start_oneshot(delay: u64) {
    set_period(0);
    fire_in(delay);
}

/// Stop the calling CPU's timer.
pub(crate) fn stop() {
    set_period(0);
    // SAFETY: as in `fire_in`.
    unsafe { regs::write_cntv_ctl_el0(0) };
}

/// The timer fired on the calling CPU. Its interrupt is level-triggered:
/// it stays pending for as long as the compare value lies in the past. So
/// before anything else, a periodic timer is moved on by one period and a
/// one-shot timer is silenced.
pub(crate) fn on_interrupt() {
    let irq = IrqGuard::new();
    match crate::cpu::local(&irq).arch.timer_period.get() {
        0 => {
            // SAFETY: as in `fire_in`.
            unsafe { regs::write_cntv_ctl_el0(ENABLE | MASKED) };
        }
        period => fire_in(period),
    }
}
