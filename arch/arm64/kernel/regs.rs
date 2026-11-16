// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! System registers.
//!
//! Reading one of the registers listed here has no side effect, so the
//! readers are safe. The writers are unsafe: each changes how the CPU
//! behaves. Registers of the interrupt controller's CPU interface are
//! named by their encoding, which every assembler accepts.

use core::arch::asm;

macro_rules! system_register {
    ($(#[$doc:meta])* $read:ident, $write:ident, $name:literal) => {
        $(#[$doc])*
        #[allow(dead_code)]
        #[inline]
        pub(crate) fn $read() -> u64 {
            let value: u64;
            // SAFETY: reading this register changes nothing.
            unsafe {
                asm!(concat!("mrs {}, ", $name), out(reg) value,
                     options(nomem, nostack, preserves_flags));
            }
            value
        }

        /// Write the register.
        ///
        /// # Safety
        /// The value must be one the rest of the kernel can live with: the
        /// register controls the CPU.
        #[allow(dead_code)]
        #[inline]
        pub(crate) unsafe fn $write(value: u64) {
            // SAFETY: forwarded from the caller.
            unsafe {
                asm!(concat!("msr ", $name, ", {}"), in(reg) value,
                     options(nomem, nostack, preserves_flags));
            }
        }
    };
}

system_register!(
    /// Address of this CPU's per-CPU area.
    read_tpidr_el1,
    write_tpidr_el1,
    "tpidr_el1"
);
system_register!(
    /// Address of the exception vector table.
    read_vbar_el1,
    write_vbar_el1,
    "vbar_el1"
);
system_register!(
    /// Why the last exception was taken.
    read_esr_el1,
    write_esr_el1,
    "esr_el1"
);
system_register!(
    /// The address whose access caused the last abort.
    read_far_el1,
    write_far_el1,
    "far_el1"
);
system_register!(
    /// Root of the tables for the lower (user) half of the address space.
    read_ttbr0_el1,
    write_ttbr0_el1,
    "ttbr0_el1"
);
system_register!(
    /// Root of the tables for the upper (kernel) half.
    read_ttbr1_el1,
    write_ttbr1_el1,
    "ttbr1_el1"
);
system_register!(
    /// System control.
    read_sctlr_el1,
    write_sctlr_el1,
    "sctlr_el1"
);
system_register!(
    /// Which register groups trap; controls floating point.
    read_cpacr_el1,
    write_cpacr_el1,
    "cpacr_el1"
);
system_register!(
    /// This CPU's affinity value.
    read_mpidr_el1,
    write_mpidr_el1,
    "mpidr_el1"
);
system_register!(
    /// Memory-model features, part 1.
    read_id_aa64mmfr1_el1,
    write_id_aa64mmfr1_el1,
    "id_aa64mmfr1_el1"
);
system_register!(
    /// Frequency of the system counter in Hz.
    read_cntfrq_el0,
    write_cntfrq_el0,
    "cntfrq_el0"
);
system_register!(
    /// The virtual counter.
    read_cntvct_el0,
    write_cntvct_el0,
    "cntvct_el0"
);
system_register!(
    /// Virtual timer control: enable, mask, status.
    read_cntv_ctl_el0,
    write_cntv_ctl_el0,
    "cntv_ctl_el0"
);
system_register!(
    /// Virtual timer compare value.
    read_cntv_cval_el0,
    write_cntv_cval_el0,
    "cntv_cval_el0"
);

system_register!(
    /// Interrupt priority mask.
    read_icc_pmr,
    write_icc_pmr,
    "S3_0_C4_C6_0"
);
system_register!(
    /// End of interrupt, group 1.
    read_icc_eoir1,
    write_icc_eoir1,
    "S3_0_C12_C12_1"
);
system_register!(
    /// Binary point, group 1.
    read_icc_bpr1,
    write_icc_bpr1,
    "S3_0_C12_C12_3"
);
system_register!(
    /// CPU interface control.
    read_icc_ctlr,
    write_icc_ctlr,
    "S3_0_C12_C12_4"
);
system_register!(
    /// System register interface enable.
    read_icc_sre,
    write_icc_sre,
    "S3_0_C12_C12_5"
);
system_register!(
    /// Group 1 interrupt enable.
    read_icc_igrpen1,
    write_icc_igrpen1,
    "S3_0_C12_C12_7"
);
system_register!(
    /// Software-generated interrupt, group 1.
    read_icc_sgi1r,
    write_icc_sgi1r,
    "S3_0_C12_C11_5"
);

/// Acknowledge the highest-priority pending interrupt and return its
/// identifier. Unlike the readers above this one has an effect: the
/// interrupt becomes active.
pub(crate) fn acknowledge_interrupt() -> u32 {
    let value: u64;
    // SAFETY: acknowledging is what the interrupt handler is there to do;
    // called anywhere else it returns the spurious identifier or an
    // interrupt that then has to be handled, neither of which affects
    // memory safety.
    unsafe {
        asm!("mrs {}, S3_0_C12_C12_0", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    (value & 0xFF_FFFF) as u32
}

/// Wait until the instructions before this point have taken effect.
pub(crate) fn isb() {
    // SAFETY: a barrier changes no state.
    unsafe { asm!("isb", options(nomem, nostack, preserves_flags)) }
}
