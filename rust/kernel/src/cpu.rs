// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! CPUs, with the API of Linux's `kernel::cpu`: CPU numbers ([`CpuId`])
//! and each CPU's device ([`from_cpu`]), whose firmware node is the CPU's
//! node under `/cpus`, as Linux's `get_cpu_device` gives.
//!
//! CPU numbers are Kestrel's: the boot CPU is 0 and the others follow in
//! the order they started, so a CPU's node is found by its hardware id,
//! not by its place in the device tree. Linux's `unsafe` constructors
//! (`from_i32_unchecked`, `from_u32_unchecked`) are left out, and
//! [`from_cpu`] is safe: Kestrel's CPU devices are never removed.

use rust_alloc::boxed::Box;
use rust_alloc::vec::Vec;

use kestrel_core::fdt::Fdt;
use kestrel_core::sync::SpinLock;

use crate::device::property::FwNode;
use crate::device::{Device, DeviceInner};
use crate::error::{ENODEV, Result};
use crate::str::CString;

/// Each CPU's device, by number, once [`register`] made them.
static DEVICES: SpinLock<Vec<Option<&'static Device>>> = SpinLock::new(Vec::new());

/// The most CPUs Kestrel runs on (`kestrel_core::cpu::MAX_CPUS`).
const MAX_CPUS: usize = 64;

/// What the core says about the CPUs; host tests have none.
#[cfg(target_os = "none")]
mod core_cpu {
    pub(super) use kestrel_core::cpu::{count, current_id, hardware_id};
}

#[cfg(not(target_os = "none"))]
mod core_cpu {
    pub(super) fn count() -> usize {
        0
    }

    pub(super) fn current_id() -> usize {
        0
    }

    pub(super) fn hardware_id(_index: usize) -> Option<u64> {
        None
    }
}

/// The number of CPU numbers there can be: one more than the highest.
pub fn nr_cpu_ids() -> u32 {
    let devices = DEVICES.lock().len();
    core_cpu::count().max(devices).clamp(1, MAX_CPUS) as u32
}

/// A CPU number, below [`nr_cpu_ids`].
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct CpuId(u32);

impl CpuId {
    /// The CPU numbered `id`, if there can be one.
    pub fn from_i32(id: i32) -> Option<Self> {
        u32::try_from(id).ok().and_then(Self::from_u32)
    }

    /// The CPU numbered `id`, if there can be one.
    pub fn from_u32(id: u32) -> Option<Self> {
        (id < nr_cpu_ids()).then_some(CpuId(id))
    }

    /// The CPU's number.
    pub fn as_u32(&self) -> u32 {
        self.0
    }

    /// The CPU the caller runs on: a hint, as the caller may be moved to
    /// another one at any time.
    pub fn current() -> Self {
        CpuId(core_cpu::current_id() as u32)
    }
}

impl From<CpuId> for u32 {
    fn from(id: CpuId) -> Self {
        id.as_u32()
    }
}

impl From<CpuId> for i32 {
    fn from(id: CpuId) -> Self {
        id.as_u32() as i32
    }
}

/// CPU `cpu`'s device (`get_cpu_device`). `ENODEV` if it has none.
pub fn from_cpu(cpu: CpuId) -> Result<&'static Device> {
    DEVICES
        .lock()
        .get(cpu.as_u32() as usize)
        .copied()
        .flatten()
        .ok_or(ENODEV)
}

/// The CPU whose device `dev` is, if it is one.
pub(crate) fn cpu_of(dev: &Device) -> Option<CpuId> {
    let devices = DEVICES.lock();
    devices
        .iter()
        .position(|device| {
            device.is_some_and(|device| {
                rust_alloc::sync::Arc::ptr_eq(device.inner_arc(), dev.inner_arc())
            })
        })
        .map(|index| CpuId(index as u32))
}

/// The node under `/cpus` of `tree` whose hardware id (the first `reg`
/// value) is `hardware_id`.
fn cpu_node(tree: Fdt<'static>, hardware_id: u64) -> Option<FwNode> {
    let root = FwNode::root(tree)?;
    let cpus = root.get_child_by_name(c"cpus")?;
    cpus.children()
        .find(|child| {
            let node = child.node();
            node.string("device_type") == Some("cpu")
                && node.is_enabled()
                && node.reg().next().map(|(id, _)| id) == Some(hardware_id)
        })
        .map(|child| (*child).clone())
}

/// Make the devices `cpu0`, `cpu1` and so on for the CPUs that have
/// started (Linux's `register_cpu`), each with its node in the device
/// tree if there is one; a PC has its CPUs without one.
pub fn register(tree: Option<Fdt<'static>>) {
    let ids: Vec<u64> = (0..core_cpu::count())
        .map_while(core_cpu::hardware_id)
        .collect();
    register_in(tree, &ids);
}

/// [`register`] for CPUs with the hardware ids `ids`, by number: what
/// host tests use, as they have no CPUs of their own.
#[doc(hidden)]
pub fn register_ids(tree: Fdt<'static>, ids: &[u64]) {
    register_in(Some(tree), ids);
}

fn register_in(tree: Option<Fdt<'static>>, ids: &[u64]) {
    let devices: Vec<Option<&'static Device>> = ids
        .iter()
        .enumerate()
        .map(|(index, &id)| {
            let name = CString::try_from_fmt(format_args!("cpu{index}")).ok()?;
            let node = tree.and_then(|tree| cpu_node(tree, id));
            let device: &'static Device =
                Box::leak(Box::new(Device::from_inner(DeviceInner::new(name, node))));
            Some(device)
        })
        .collect();
    *DEVICES.lock() = devices;
}

/// Serialises the host tests that register CPUs, which are global.
#[cfg(test)]
pub(crate) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests;
