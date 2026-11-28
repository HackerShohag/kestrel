// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Architecture support.
//!
//! Everything that depends on the processor architecture or the machine
//! is kept apart from the rest of the core, in `arch/<architecture>/kernel/`
//! at the top of the source tree (`arch/x86` and `arch/arm64`, the names
//! Linux uses), next to the architecture's boot files. Those files are part of this crate all the same (they
//! are where most of its `unsafe` is) and are pulled in below. The rest of
//! the core uses only what is listed here, and every architecture provides
//! all of it under the same names:
//!
//! - **CPU**: `halt_loop`, `breakpoint`, `exit`, `reset`.
//! - **Interrupt masking**: `irq_disable_save`, `irq_enable`, `irq_enabled`,
//!   `irq_enable_and_wait`.
//! - **Per-CPU area** (`cpu`): `ArchCpu`, `init_boot_early`, `prepare`,
//!   `install`, `local_ptr`.
//! - **Platform**: `init_platform`, `platform_cpu_count`, `smp::
//!   boot_secondaries`, `LOW_MEMORY_RESERVED`.
//! - **Console**: `serial::Serial`, and `serial::device` with
//!   `serial::relocate` for a console whose registers are memory mapped.
//! - **Interrupt controller** (`intc`): `classify`, `end_of_interrupt`,
//!   `send_ipi`, `send_nmi`, `stop_other_cpus`, `route`, `set_line_masked`,
//!   `msi_compose` and `msi_release` with `MsiMessage`, `owns_memory`, the
//!   identifiers `RESCHEDULE` and `TLB_FLUSH`, and `DEVICE_LINES`.
//! - **Clock and timer** (`timer`): `init`, `counter`, `start_periodic`,
//!   `start_oneshot`, `stop`.
//! - **Switching** (`context`): `context_switch`, `initial_stack_pointer`,
//!   `gate_enter`, `gate_abort`.
//! - **Device ordering**: `dma_write_barrier`, `dma_read_barrier`.
//! - **Memory**: `copy_bytes`, `flush_page`, `flush_all`, `flush_kernel_all`, `set_kernel_root`,
//!   `set_user_root`, `clear_user_root`, `publish_tables`,
//!   `sync_instruction_cache`, `USER_SHARES_KERNEL_TABLES`, `DIRECT_MAP_RAM_ONLY`, and the page-table
//!   entry format in `mm::page_table`.
//! - **User mode** (`user`): `UserContext`, `ReturnReason`, `hwcap2` (the
//!   capability bits programs are told about in `AT_HWCAP2`). The register
//!   names are the architecture's; `UserContext` has accessors for what
//!   every architecture has (program counter, stack pointer, system call
//!   number, arguments and result).
//! - **Floating point** (`fpu`): `FpuState`, `save`, `restore`.
//!
//! Some things exist on one architecture only and are compiled for it
//! alone: I/O ports and legacy interrupt lines on x86-64, the device tree
//! on AArch64.

#[cfg(target_arch = "aarch64")]
#[path = "../../../arch/arm64/kernel/mod.rs"]
mod arm64;
#[cfg(target_arch = "aarch64")]
pub use arm64::*;

#[cfg(target_arch = "x86_64")]
#[path = "../../../arch/x86/kernel/mod.rs"]
mod x86;
#[cfg(target_arch = "x86_64")]
pub use x86::*;
