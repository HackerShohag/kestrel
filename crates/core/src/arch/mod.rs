// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Architecture support.
//!
//! Everything that depends on the processor architecture or the machine
//! lives below this module, one directory per architecture. The rest of the
//! core uses only what is listed here, and every architecture provides all
//! of it under the same names:
//!
//! - **CPU**: `halt_loop`, `breakpoint`, `exit`.
//! - **Interrupt masking**: `irq_disable_save`, `irq_enable`, `irq_enabled`,
//!   `irq_enable_and_wait`.
//! - **Per-CPU area** (`cpu`): `ArchCpu`, `init_boot_early`, `prepare`,
//!   `install`, `local_ptr`.
//! - **Platform**: `init_platform`, `platform_cpu_count`, `smp::
//!   boot_secondaries`, `LOW_MEMORY_RESERVED`.
//! - **Console**: `serial::Serial`.
//! - **Interrupt controller** (`intc`): `classify`, `end_of_interrupt`,
//!   `send_ipi`, `stop_other_cpus`, `route`, `set_line_masked`,
//!   `owns_memory`, the identifiers `RESCHEDULE` and `TLB_FLUSH`, and
//!   `DEVICE_LINES`.
//! - **Clock and timer** (`timer`): `init`, `counter`, `start_periodic`,
//!   `start_oneshot`, `stop`.
//! - **Switching** (`context`): `context_switch`, `initial_stack_pointer`,
//!   `gate_enter`, `gate_abort`.
//! - **Memory**: `copy_bytes`, `flush_page`, `flush_all`, `set_kernel_root`,
//!   `set_user_root`, `clear_user_root`, `USER_SHARES_KERNEL_TABLES`, and the
//!   page-table entry format in `mm::page_table`.
//! - **User mode** (`user`): `UserContext`, `ReturnReason`.
//! - **Floating point** (`fpu`): `FpuState`, `save`, `restore`.
//!
//! Some things exist on one architecture only and are compiled for it
//! alone: I/O ports and legacy interrupt lines on x86-64, the device tree
//! on AArch64.

#[cfg(target_arch = "x86_64")]
mod x86_64;
#[cfg(target_arch = "x86_64")]
pub use x86_64::*;
