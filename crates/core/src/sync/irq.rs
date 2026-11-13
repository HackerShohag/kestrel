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
