//! Local interrupt masking.
//!
//! On the host (unit tests) there are no interrupts and these are no-ops.

/// Whether interrupts were enabled before [`disable_save`].
#[derive(Clone, Copy, Debug)]
pub struct IrqState(bool);

/// Disable interrupts on this CPU and return the previous state.
#[cfg(target_os = "none")]
pub fn disable_save() -> IrqState {
    let flags: u64;
    // SAFETY: reads RFLAGS through the stack and clears IF; masking
    // interrupts cannot violate memory safety.
    unsafe {
        core::arch::asm!("pushfq", "pop {flags}", "cli", flags = out(reg) flags);
    }
    IrqState(flags & 0x200 != 0)
}

/// Put interrupts back the way [`disable_save`] found them.
#[cfg(target_os = "none")]
pub fn restore(state: IrqState) {
    if state.0 {
        // SAFETY: interrupts were enabled when the matching `disable_save`
        // ran, so the caller was already prepared to be interrupted here.
        unsafe { core::arch::asm!("sti", options(nomem, nostack)) }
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
    // SAFETY: the caller is core code at a point where being interrupted is
    // fine; enabling interrupts touches no memory.
    unsafe { core::arch::asm!("sti", options(nomem, nostack)) }
}

/// Whether interrupts are enabled on this CPU.
#[cfg(target_os = "none")]
pub fn enabled() -> bool {
    let flags: u64;
    // SAFETY: reads RFLAGS through the stack; no other effect.
    unsafe { core::arch::asm!("pushfq", "pop {flags}", flags = out(reg) flags) }
    flags & 0x200 != 0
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
