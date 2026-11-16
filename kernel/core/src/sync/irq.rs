// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Local interrupt masking.
//!
//! On the host (unit tests) there are no interrupts and these are no-ops.

/// Whether interrupts were enabled before [`disable_save`].
#[derive(Clone, Copy, Debug)]
pub struct IrqState(
    // The host build has no interrupts to restore.
    #[cfg_attr(not(target_os = "none"), allow(dead_code))] bool,
);

/// Disable interrupts on this CPU and return the previous state.
#[cfg(target_os = "none")]
pub fn disable_save() -> IrqState {
    IrqState(crate::arch::irq_disable_save())
}

/// Put interrupts back the way [`disable_save`] found them.
#[cfg(target_os = "none")]
pub fn restore(state: IrqState) {
    if state.0 {
        crate::arch::irq_enable();
    }
}

/// Disable interrupts on this CPU and return the previous state.
#[cfg(not(target_os = "none"))]
pub fn disable_save() -> IrqState {
    IrqState(false)
}

/// Put interrupts back the way [`disable_save`] found them.
#[cfg(not(target_os = "none"))]
pub fn restore(_state: IrqState) {}

/// Enable interrupts on this CPU.
#[cfg(target_os = "none")]
pub(crate) fn enable() {
    crate::arch::irq_enable();
}

/// Enable interrupts and wait for the next one. An interrupt that became
/// pending just before cannot be slept through.
#[cfg(target_os = "none")]
pub(crate) fn enable_and_halt() {
    crate::arch::irq_enable_and_wait();
}

/// Whether interrupts are enabled on this CPU.
#[cfg(target_os = "none")]
pub fn enabled() -> bool {
    crate::arch::irq_enabled()
}

/// Whether interrupts are enabled on this CPU.
#[cfg(not(target_os = "none"))]
pub fn enabled() -> bool {
    false
}

/// Interrupts are masked on this CPU for as long as the guard lives.
///
/// The guard also pins the running code to its CPU, since it cannot be
/// preempted. It is `!Send`: the saved state belongs to one CPU.
pub struct IrqGuard {
    state: IrqState,
    _not_send: core::marker::PhantomData<*mut ()>,
}

impl IrqGuard {
    /// Mask interrupts until the guard is dropped.
    pub fn new() -> Self {
        Self {
            state: disable_save(),
            _not_send: core::marker::PhantomData,
        }
    }
}

impl Default for IrqGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for IrqGuard {
    fn drop(&mut self) {
        restore(self.state);
    }
}
