// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! CPU frequency drivers, translated from Linux 7.3.5's `drivers/cpufreq`
//! onto `kestrel-rfl`, one module per Linux file.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod qcom_cpufreq_hw;
// Linux's Rust cpufreq-dt driver, kept in Linux's formatting so that it
// stays identical to Linux's but for its listed change. It is a test of
// kestrel-rfl's cpufreq, OPP and cpumask API, not started by the kernel:
// nothing makes the `cpufreq-dt` device it binds (Linux's
// cpufreq-dt-platdev), and on the phone the CPUFreq hardware driver drives
// the CPUs.
#[rustfmt::skip]
pub mod rcpufreq_dt;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&qcom_cpufreq_hw::THIS_MODULE];

#[cfg(test)]
mod tests;
