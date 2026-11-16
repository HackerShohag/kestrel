// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Surviving a panic.
//!
//! The kernel is built with `panic = "abort"`: there is no unwinding. A
//! panic is nevertheless not always the end. [`catch`] runs a closure on a
//! stack of its own, and if the closure panics, the panic handler switches
//! back to the caller of `catch`, which gets `Err(Fault)`. The frames the
//! closure had on that stack are never resumed, like those of a thread that
//! never runs again; the stack itself is taken out of the address space.
//!
//! A memory fault in kernel mode is treated the same way when it happens
//! inside a `catch` with interrupts enabled: touching memory that is not
//! there (a pointer into a domain heap that has been destroyed, say) ends
//! the call that did it, not the kernel.
//!
//! Why that is sound without running any destructor:
//!
//! - The closure must be `'static`, so it cannot borrow the caller's
//!   locals. Whatever it shares with the rest of the kernel it reaches
//!   through shared references, and mutation through a shared reference is
//!   either a single atomic step or happens under a guard (a `Mutex`, an
//!   `RwLock`). A guard on the abandoned stack is never dropped, so the
//!   data stays locked: nobody gets to see it half-updated.
//! - A panic with interrupts masked is not recovered. That covers every
//!   spin-lock critical section, every `IrqGuard` section and every
//!   interrupt handler, where being abandoned would leave core state
//!   inconsistent.
//! - The addresses of the abandoned stack are never used again. Its memory
//!   is unmapped and freed, so whatever still points into it faults
//!   instead of reading what is left there.
//!
//! The price of a fault is what those frames owned: locks they held stay
//! held, and their heap objects are leaked unless they came from a domain
//! heap (`mm::DomainHeap`), which is thrown away whole.

use alloc::string::String;
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::str;

use crate::arch::context::{gate_abort, gate_enter};
use crate::mm::kspace::KStack;
use crate::task;

/// Longest panic message a [`Fault`] keeps.
const MESSAGE_MAX: usize = 192;

/// What is known about a panic that [`catch`] recovered from.
pub struct Fault {
    message: String,
}

impl Fault {
    fn new(message: &str) -> Fault {
        let mut text = String::new();
        // The fault may itself be about memory running out: if there is
        // none for the message, report the fault without one.
        if text.try_reserve_exact(message.len()).is_ok() {
            text.push_str(message);
        }
        Fault { message: text }
    }

    /// The panic message and where it was raised, possibly truncated.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl fmt::Debug for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fault({:?})", self.message())
    }
}

/// A panic message of bounded length, stored inline. The panic handler
/// fills it in; it must not allocate, since the panic may be about memory.
struct Report {
    text: [u8; MESSAGE_MAX],
    len: usize,
}

impl Report {
    fn new(arguments: fmt::Arguments) -> Report {
        let mut report = Report {
            text: [0; MESSAGE_MAX],
            len: 0,
        };
        // Truncation is reported as an error by `write_str`; the message
        // is still usable.
        let _ = report.write_fmt(arguments);
        report
    }

    fn as_str(&self) -> &str {
        // Only whole characters are ever stored.
        str::from_utf8(&self.text[..self.len]).unwrap_or("")
    }
}

impl Write for Report {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let room = MESSAGE_MAX - self.len;
        let mut take = text.len().min(room);
        while !text.is_char_boundary(take) {
            take -= 1;
        }
        self.text[self.len..self.len + take].copy_from_slice(&text.as_bytes()[..take]);
        self.len += take;
        if take < text.len() {
            Err(fmt::Error)
        } else {
            Ok(())
        }
    }
}

/// The point a panic returns to. Lives in the frame of the `catch` call it
/// belongs to; the task records its innermost one.
pub(crate) struct Gate {
    /// Stack pointer of the `catch` frame while its closure runs.
    saved_sp: usize,
    /// Set when a panic has started to use this gate, so that a second
    /// panic on the way out is not recovered as well.
    aborting: bool,
    report: Option<Report>,
}

extern "C" fn trampoline<B: FnMut()>(body: *mut u8) {
    // SAFETY: `run_on` passes a pointer to a live `B` that nothing else
    // uses while this call runs.
    unsafe { (*body.cast::<B>())() }
}

/// Run `body` on the stack ending at `stack_top`. Returns whether it was
/// cut short by a panic.
///
/// # Safety
/// As for [`gate_enter`]: the stack must be unused and, if `true` is
/// returned, must never be used again; and nothing outside the frames
/// `body` creates may rely on their destructors running.
unsafe fn run_on<B: FnMut()>(gate: &mut Gate, stack_top: usize, body: &mut B) -> bool {
    // SAFETY: forwarded from the caller; `gate.saved_sp` and `body` outlive
    // the call.
    let outcome = unsafe {
        gate_enter(
            &raw mut gate.saved_sp,
            stack_top,
            trampoline::<B>,
            core::ptr::from_mut(body).cast(),
        )
    };
    outcome != 0
}

/// Run `action` and return its result, or a [`Fault`] if it panicked.
///
/// After a fault, what the abandoned call owned on the kernel heap is
/// leaked and every blocking lock it held stays locked for good. See the module
/// documentation for what that means and why it is sound.
///
/// A panic while interrupts are masked, including one while a spin lock is
/// held, is not recovered and stops the kernel.
pub fn catch<R>(action: impl FnOnce() -> R + 'static) -> Result<R, Fault> {
    let Some(stack) = KStack::new() else {
        return Err(Fault::new("no memory for a recovery stack"));
    };
    let mut gate = Gate {
        saved_sp: 0,
        aborting: false,
        report: None,
    };
    let mut result = None;
    let mut action = Some(action);
    let mut body = || {
        if let Some(action) = action.take() {
            result = Some(action());
        }
    };

    let Some(state) = task::enter_gate(&raw mut gate) else {
        // No task yet: nothing to come back to, a panic is simply fatal.
        body();
        return result.ok_or_else(|| Fault::new("the action did not run"));
    };
    // SAFETY: the stack was just created for this call. If the call is
    // abandoned the stack is forgotten below and so never reused. `action`
    // is `'static`: the abandoned frames can only have touched state that
    // stays consistent or stays locked (see the module documentation).
    let faulted = unsafe { run_on(&mut gate, stack.top(), &mut body) };
    let (abandoned, kept) = task::leave_gate(state, faulted);

    if faulted {
        // SAFETY: these are the pins of the frames that were just
        // abandoned, on a stack that is retired only after this.
        unsafe { crate::exchange::release_abandoned(abandoned, kept) };
        stack.retire();
        // Back on the caller's stack, in an ordinary context: allocating
        // is fine again.
        return Err(Fault::new(
            gate.report.as_ref().map_or("unknown fault", Report::as_str),
        ));
    }
    result.ok_or_else(|| Fault::new("the action did not run"))
}

/// Called by the panic handler: if the panicking task is inside a
/// [`catch`], end that call with a fault. Returns if there is nothing to
/// come back to, in which case the panic is fatal.
pub(crate) fn abort_to_gate(info: &PanicInfo) {
    let gate = task::current_gate();
    if gate.is_null() {
        return;
    }
    // SAFETY: a non-null gate recorded by the running task is the gate of
    // a `catch` call further up this task's stack that has not returned,
    // so it is alive; only this task touches it.
    let gate = unsafe { &mut *gate };
    if gate.aborting {
        // A panic while reporting a panic. Do not try again.
        return;
    }
    gate.aborting = true;
    gate.report = Some(match info.location() {
        Some(location) => Report::new(format_args!("{} (at {})", info.message(), location)),
        None => Report::new(format_args!("{}", info.message())),
    });
    // SAFETY: `saved_sp` was stored by the `gate_enter` of that `catch`
    // call, which is still in progress on this task. Abandoning the frames
    // above it is what `catch` is for; its own safety argument covers it.
    unsafe { gate_abort(gate.saved_sp) }
}

/// Where a kernel-mode memory fault of the calling task continues if it
/// is to end the task's innermost [`catch`]: the address of a function
/// that takes the faulting address and panics. `None` if the task is not
/// inside a `catch`, in which case the fault is fatal.
///
/// The trap handler calls this only for faults taken with interrupts
/// enabled. It then returns to the function instead of the faulting
/// instruction, on the same stack. From there on it is an ordinary panic:
/// the frames of the faulting code are abandoned, which `catch` allows at
/// any point (see the module documentation).
pub(crate) fn landing_for_fault() -> Option<usize> {
    let gate = task::current_gate();
    // SAFETY: as in `abort_to_gate`: a non-null gate of the running task
    // is alive and touched by this task only.
    if gate.is_null() || unsafe { (*gate).aborting } {
        return None;
    }
    Some(fault_landing as extern "C" fn(usize) -> ! as usize)
}

/// See [`landing_for_fault`].
extern "C" fn fault_landing(address: usize) -> ! {
    panic!("kernel fault at {address:#x}: there is no memory there, or it may not be used this way")
}
