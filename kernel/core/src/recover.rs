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
//!   critical section of a spin lock in kernel memory, every `IrqGuard`
//!   section and every interrupt handler, where being abandoned would leave
//!   core state inconsistent. A spin lock in a domain's heap leaves
//!   interrupts on, and a call that panics while holding one is recovered:
//!   the lock stays taken, and the heap goes with the domain.
//! - The addresses of the abandoned stack are never used again. Its memory
//!   is unmapped and freed, so whatever still points into it faults
//!   instead of reading what is left there.
//!
//! The price of a fault is what those frames owned: locks they held stay
//! held, and their heap objects are leaked unless they came from a domain
//! heap (`mm::DomainHeap`), which is thrown away whole.

use alloc::string::String;
use core::fmt::{self, Write};
use core::mem::ManuallyDrop;
use core::panic::PanicInfo;
use core::str;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use crate::arch::context::{gate_abort, gate_enter};
use crate::cpu;
use crate::mm::DomainHeap;
use crate::mm::kspace::KStack;
use crate::sync::{SpinLock, irq};
use crate::task;
use crate::task::Task;

/// Longest panic message a [`Fault`] keeps.
const MESSAGE_MAX: usize = 192;

/// What is known about a panic that [`catch`] recovered from.
pub struct Fault {
    message: String,
}

impl Fault {
    /// A fault with `message`, for code that contains failures of its own
    /// kind (a user-mode domain that took an exception, say) and reports
    /// them the way a recovered panic is reported.
    pub fn new(message: &str) -> Fault {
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
    /// Stack pointer of the `catch` frame. Means something only while the
    /// gate is `open`.
    saved_sp: usize,
    /// Set by the closure's own side, first and last thing on its stack.
    /// The gate is the task's innermost one for a moment before that stack
    /// is entered and after it has been left, when `saved_sp` is not stored
    /// yet, or names a frame that is gone: nothing can go back to it then.
    /// Read by interrupts of the task itself.
    open: AtomicBool,
    /// Set when a panic has started to use this gate, so that a second
    /// panic on the way out is not recovered as well.
    aborting: bool,
    report: Option<Report>,
    /// For a call made with [`catch_abortable`]: how it is stopped.
    abort: Option<Arc<TokenState>>,
    /// Set while the call is in [`outside`]: neither it nor a call it is
    /// inside of may be stopped now.
    shielded: bool,
    /// The gate this one is inside of, or null. The gates of a task form
    /// a chain through its stacks, innermost first.
    previous: *mut Gate,
}

/// A way to stop a call made with [`catch_abortable`] from outside: from
/// another task, a watchdog, a supervisor.
///
/// After [`abort`](AbortToken::abort), the call ends with a fault as soon
/// as its task is interrupted while running it with interrupts enabled
/// and no preemption guard held, or wakes up from a wait inside it, or
/// comes back from user mode inside it. A call that has finished is not
/// affected. A call that never runs again (it waits for something that
/// never comes and nobody wakes it) is woken once by `abort` and then
/// ends at its next wait.
#[derive(Clone)]
pub struct AbortToken(Arc<TokenState>);

struct TokenState {
    requested: AtomicBool,
    /// When the call began, in `time::now`'s nanoseconds plus one; 0 before.
    /// Time spent in [`outside`] is added to it afterwards, so that `now`
    /// minus this is how long the call's own code has been running.
    began: AtomicU64,
    /// When the call went [`outside`], if it is there now; 0 otherwise.
    outside_since: AtomicU64,
    /// How long the call may run, in nanoseconds; 0 for as long as it wants.
    limit: u64,
    /// The task running the call, while it runs.
    task: SpinLock<Option<Arc<Task>>>,
}

impl AbortToken {
    pub fn new() -> AbortToken {
        Self::with_limit(Duration::ZERO)
    }

    /// A token for a call that is stopped when it has been running for
    /// longer than `limit` ([`running_for`](AbortToken::running_for)),
    /// without anybody asking. Zero is no limit.
    ///
    /// The task running the call notices this itself, at the interrupts its
    /// CPU takes. That is what stops a call which hangs with preemption off
    /// on the only CPU, where no other task gets to run and ask. It is no
    /// substitute for a watchdog that looks regularly: a call that waits for
    /// something takes no interrupts, and a CPU that nothing else wants has
    /// no tick. The watchdog's own timer is the interrupt.
    pub fn with_limit(limit: Duration) -> AbortToken {
        crate::mm::in_kernel_heap(|| {
            AbortToken(Arc::new(TokenState {
                requested: AtomicBool::new(false),
                began: AtomicU64::new(0),
                outside_since: AtomicU64::new(0),
                limit: limit.as_nanos() as u64,
                task: SpinLock::new(None),
            }))
        })
    }

    /// Ask the call to stop.
    pub fn abort(&self) {
        self.0.requested.store(true, Ordering::SeqCst);
        // A task waiting inside the call is woken to notice.
        let task = self.0.task.lock().clone();
        if let Some(task) = task {
            task.unpark();
        }
        // A task running the call notices at its next interrupt; with
        // the tick switched off on idle-looking CPUs, make one happen.
        for index in 0..cpu::count() {
            cpu::kick(index);
        }
    }

    /// How long the call has been running, without the time it spent in
    /// [`outside`]. Zero before it begins.
    pub fn running_for(&self) -> Duration {
        Duration::from_nanos(self.0.running_for())
    }

    /// Whether [`abort`](AbortToken::abort) was called.
    pub fn is_requested(&self) -> bool {
        self.0.requested.load(Ordering::SeqCst)
    }
}

impl TokenState {
    fn running_for(&self) -> u64 {
        let began = self.began.load(Ordering::SeqCst);
        if began == 0 {
            return 0;
        }
        // The call may come back in between, which makes this too short for
        // one reading: whoever asks looks again later.
        let until = match self.outside_since.load(Ordering::SeqCst) {
            0 => clock(),
            since => since,
        };
        until.saturating_sub(began)
    }

    /// Whether the call is to end.
    fn wants_stop(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
            || (self.limit != 0 && self.running_for() > self.limit)
    }
}

impl Default for AbortToken {
    fn default() -> AbortToken {
        AbortToken::new()
    }
}

/// The time in nanoseconds, never 0.
fn clock() -> u64 {
    crate::time::now().as_nanos() as u64 + 1
}

/// Run `action` as the kernel's code, from inside a call into a domain:
/// for services of the kernel that domain code calls.
///
/// Until `action` returns, the task allocates from the kernel heap, has
/// access to every domain's memory, and is not stopped by the token of the
/// call it is in: what it works on is the kernel's, and must not be left
/// half-done. A stop that is asked for in the meantime happens when it
/// returns, and the time does not count as the call's
/// ([`AbortToken::running_for`]). Calls into domains that `action` makes
/// can be stopped as usual.
///
/// A panic in `action` still ends the call, as anywhere else.
///
/// Outside any call this only runs `action`.
pub fn outside<R>(action: impl FnOnce() -> R) -> R {
    let gate = task::current_gate();
    // SAFETY: a non-null gate of the running task belongs to a `catch` call
    // further up its stacks that has not returned, so it is alive; only this
    // task touches it, and no reference to it is kept across `action`.
    let shielded = !gate.is_null() && unsafe { (*gate).shielded };
    let token = if gate.is_null() || shielded {
        None
    } else {
        // SAFETY: as above.
        unsafe {
            (*gate).shielded = true;
            // Borrowed from the gate's own reference, which stays in place
            // as long as the gate does; `action` returns before that ends.
            (*gate).abort.as_ref().map(Arc::as_ptr)
        }
    };
    if let Some(token) = token {
        // SAFETY: as above.
        unsafe { (*token).outside_since.store(clock(), Ordering::SeqCst) };
    }
    let heap = task::swap_heap(core::ptr::null());
    let rights = task::swap_key_rights(0);
    let result = action();
    task::swap_key_rights(rights);
    task::swap_heap(heap);
    if let Some(token) = token {
        // SAFETY: as above.
        let token = unsafe { &*token };
        let since = token.outside_since.load(Ordering::SeqCst);
        let away = clock().saturating_sub(since);
        token.began.fetch_add(away, Ordering::SeqCst);
        token.outside_since.store(0, Ordering::SeqCst);
    }
    if !gate.is_null() && !shielded {
        // SAFETY: as above.
        unsafe { (*gate).shielded = false };
        check_abort();
    }
    result
}

/// What [`run_on`] hands to the other stack.
struct Entry<'a, B> {
    open: &'a AtomicBool,
    body: &'a mut B,
}

extern "C" fn trampoline<B: FnMut()>(entry: *mut u8) {
    // SAFETY: `run_on` passes a pointer to a live `Entry<B>` that nothing
    // else uses while this call runs.
    let entry = unsafe { &mut *entry.cast::<Entry<B>>() };
    entry.open.store(true, Ordering::SeqCst);
    // Whoever asked for a stop while the gate was closed was not heard.
    check_abort();
    (entry.body)();
    entry.open.store(false, Ordering::SeqCst);
}

/// Run `body` on the stack ending at `stack_top`. Returns whether it was
/// cut short by a panic.
///
/// # Safety
/// As for [`gate_enter`]: the stack must be unused and, if `true` is
/// returned, must never be used again; and nothing outside the frames
/// `body` creates may rely on their destructors running.
unsafe fn run_on<B: FnMut()>(gate: &mut Gate, stack_top: usize, body: &mut B) -> bool {
    let mut entry = Entry {
        open: &gate.open,
        body,
    };
    // SAFETY: forwarded from the caller; `gate.saved_sp` and `entry` outlive
    // the call.
    let outcome = unsafe {
        gate_enter(
            &raw mut gate.saved_sp,
            stack_top,
            trampoline::<B>,
            (&raw mut entry).cast(),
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
    run_gated(action, None, None)
}

/// Like [`catch`], and the call can also be stopped from outside with
/// `token` (see [`AbortToken`]).
///
/// Stopping a call at an arbitrary instruction is only as sound as a
/// panic there because of what `action` can reach: it is `'static`, and
/// it is `Send`, so whatever it shares with code outside the call is
/// `Sync`, which in this kernel means atomics, or data behind a lock.
/// Spin-lock sections run with interrupts masked and are never stopped
/// in, except those of locks in a domain's heap, which goes away with what
/// the lock guards if the domain is what is being stopped; a blocking lock held by the stopped call stays locked, as after a
/// panic. Without `Send`, an `Rc<Cell<T>>` shared with the caller could
/// be left half-written.
pub fn catch_abortable<R>(
    token: &AbortToken,
    action: impl FnOnce() -> R + Send + 'static,
) -> Result<R, Fault> {
    run_gated(action, Some(token.0.clone()), None)
}

/// Like [`catch_abortable`], with `action` running in `heap`
/// ([`DomainHeap::run`]). The caller lends the heap and has it back
/// whatever happens; a handle that `action` owned would be lost with a
/// fault, and the heap's record with it.
pub fn catch_in<R>(
    heap: &DomainHeap,
    token: &AbortToken,
    action: impl FnOnce() -> R + Send + 'static,
) -> Result<R, Fault> {
    run_gated(action, Some(token.0.clone()), Some(heap))
}

fn run_gated<R>(
    action: impl FnOnce() -> R + 'static,
    abort: Option<Arc<TokenState>>,
    heap: Option<&DomainHeap>,
) -> Result<R, Fault> {
    let result = run_in_gate(action, abort, heap);
    // A call further out that is to stop: the request may have come while
    // this call's gate was closed, or have ended this call only.
    check_abort();
    result
}

fn run_in_gate<R>(
    action: impl FnOnce() -> R + 'static,
    abort: Option<Arc<TokenState>>,
    heap: Option<&DomainHeap>,
) -> Result<R, Fault> {
    let Some(stack) = KStack::new() else {
        return Err(Fault::new("no memory for a recovery stack"));
    };
    let mut gate = Gate {
        saved_sp: 0,
        open: AtomicBool::new(false),
        aborting: false,
        report: None,
        abort,
        shielded: false,
        previous: core::ptr::null_mut(),
    };
    // Dropped by nobody if the call is abandoned: it may have been stopped
    // while it took its action or left its result, which are half there
    // then.
    let mut result = ManuallyDrop::new(None);
    let mut action = ManuallyDrop::new(Some(action));
    let mut body = || {
        if let Some(action) = action.take() {
            *result = Some(match heap {
                Some(heap) => heap.run(action),
                None => action(),
            });
        }
    };

    let Some(state) = task::enter_gate(&raw mut gate) else {
        // No task yet: nothing to come back to, a panic is simply fatal.
        body();
        return ManuallyDrop::into_inner(result)
            .ok_or_else(|| Fault::new("the action did not run"));
    };
    gate.previous = state.previous();
    if let Some(abort) = &gate.abort {
        *abort.task.lock() = Some(Task::current());
        abort.began.store(clock(), Ordering::SeqCst);
    }
    // SAFETY: the stack was just created for this call. If the call is
    // abandoned the stack is forgotten below and so never reused. `action`
    // is `'static`: the abandoned frames can only have touched state that
    // stays consistent or stays locked (see the module documentation).
    let faulted = unsafe { run_on(&mut gate, stack.top(), &mut body) };
    let (abandoned, kept) = task::leave_gate(state, faulted);
    if let Some(abort) = &gate.abort {
        *abort.task.lock() = None;
    }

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
    ManuallyDrop::into_inner(result).ok_or_else(|| Fault::new("the action did not run"))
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
    if gate.aborting || !gate.open.load(Ordering::SeqCst) {
        // A panic while reporting a panic, which is not tried again, or one
        // of the gate's own code, when there is no frame to go back to.
        return;
    }
    gate.aborting = true;
    gate.report = Some(match info.location() {
        Some(location) => Report::new(format_args!("{} (at {})", info.message(), location)),
        None => Report::new(format_args!("{}", info.message())),
    });
    // SAFETY: `saved_sp` was stored by the `gate_enter` of that `catch`
    // call, which is still in progress on this task, as the gate is open.
    // Abandoning the frames above it is what `catch` is for; its own safety
    // argument covers it.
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
    if gate.is_null() || unsafe { (*gate).aborting || !(*gate).open.load(Ordering::SeqCst) } {
        return None;
    }
    Some(fault_landing as extern "C" fn(usize) -> ! as usize)
}

/// See [`landing_for_fault`].
extern "C" fn fault_landing(address: usize) -> ! {
    panic!("kernel fault at {address:#x}: there is no memory there, or it may not be used this way")
}

/// Whether the running task is inside a call that has been asked to stop,
/// at a point where it may be stopped: no preemption guard held except
/// those of spin locks in domain heaps, no panic already on its way out,
/// not in [`outside`], and not on the way into a call or out of one, when
/// its gate leads nowhere.
fn abort_wanted() -> bool {
    if task::firm_preempt_guards() > 0 {
        return false;
    }
    let mut gate = task::current_gate();
    while !gate.is_null() {
        // SAFETY: the gates on a task's chain belong to `catch` calls
        // further up its stacks that have not returned, so they are
        // alive; only this task touches them.
        let current = unsafe { &*gate };
        if current.aborting || current.shielded || !current.open.load(Ordering::SeqCst) {
            return false;
        }
        if current
            .abort
            .as_ref()
            .is_some_and(|token| token.wants_stop())
        {
            return true;
        }
        gate = current.previous;
    }
    false
}

/// Where an interrupted task continues if a call it is in has been asked
/// to stop: a function that panics, so that the innermost gate ends the
/// call. The trap handler calls this on the way back to kernel code that
/// ran with interrupts enabled, after any switch to another task.
pub(crate) fn abort_landing() -> Option<usize> {
    abort_wanted().then_some(aborted as extern "C" fn(usize) -> ! as usize)
}

/// Stop here if a call the running task is in has been asked to stop.
/// Called where a task resumes after waiting, and after user mode.
pub(crate) fn check_abort() {
    if irq::enabled() && abort_wanted() {
        aborted(0);
    }
}

extern "C" fn aborted(_: usize) -> ! {
    panic!(
        "the call was stopped from outside: it ran past its deadline or its domain is being shut down"
    )
}
