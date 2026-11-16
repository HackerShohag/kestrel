// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Clock calibration against the programmable interval timer.

use super::{apic, io, regs};

/// Input clock of the PIT in Hz.
const PIT_HZ: u64 = 1_193_182;
/// Length of the calibration window in PIT ticks: about 10 ms.
const WINDOW: u64 = PIT_HZ / 100;

/// Measured clock rates.
pub(crate) struct Rates {
    /// Time-stamp counter increments per second.
    pub(crate) counter_hz: u64,
    /// Local APIC timer decrements per second, after its divider.
    pub(crate) timer_hz: u64,
}

/// Measure the TSC and the local APIC timer against PIT channel 2.
/// Interrupts must be masked.
pub(crate) fn init() -> Rates {
    // SAFETY: ports 0x42, 0x43 and 0x61 are the PIT's channel 2 and its gate
    // on every PC. Channel 2 drives only the speaker, which is kept off.
    let (tsc, apic_ticks) = unsafe {
        // Gate high, speaker off; channel 2, low then high byte, mode 0.
        io::outb(0x61, (io::inb(0x61) & 0xFC) | 0x01);
        io::outb(0x43, 0xB0);
        io::outb(0x42, WINDOW as u8);
        io::outb(0x42, (WINDOW >> 8) as u8);

        apic::timer_start_free_running();
        let start = regs::rdtsc();
        // The channel's output, visible in bit 5, goes high at zero.
        while io::inb(0x61) & 0x20 == 0 {
            core::hint::spin_loop();
        }
        (regs::rdtsc() - start, apic::timer_elapsed())
    };
    Rates {
        counter_hz: tsc * PIT_HZ / WINDOW,
        timer_hz: apic_ticks as u64 * PIT_HZ / WINDOW,
    }
}

/// The free-running counter behind the clock: the time-stamp counter.
pub(crate) fn counter() -> u64 {
    regs::rdtsc()
}

/// Interrupt the calling CPU every `period` timer ticks.
pub(crate) fn start_periodic(period: u64) {
    apic::timer_start_periodic(period.min(u32::MAX as u64) as u32);
}

/// Interrupt the calling CPU once, `delay` timer ticks from now. A delay
/// beyond the timer's range fires early.
pub(crate) fn start_oneshot(delay: u64) {
    apic::timer_start_oneshot(delay.min(u32::MAX as u64) as u32);
}

/// Stop the calling CPU's timer.
pub(crate) fn stop() {
    apic::timer_stop();
}
