// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A lock-order checker for debug builds.
//!
//! Deadlocks from taking two locks in opposite orders only strike when the
//! timing is unlucky. This checker finds them from the orders alone: every
//! lock belongs to a class (the source location where it was created), the
//! checker records "a lock of class B was taken while one of class A was
//! held" as an edge A -> B, and reports the moment an edge would close a
//! cycle. One run through each code path is enough; the two orders never
//! have to meet.
//!
//! It also checks a rule of the lock types themselves: a blocking lock
//! must not be taken while a spin lock is held.
//!
//! Release builds contain none of this: [`LockClass`] is empty and the
//! hooks compile to nothing.

#[cfg(debug_assertions)]
pub(crate) use checker::LockStack;
#[cfg(debug_assertions)]
use checker::{blocking_acquire, blocking_release, spin_acquire, spin_release};

/// The class of a lock: where in the source it was created.
pub(crate) struct LockClass {
    #[cfg(debug_assertions)]
    site: &'static core::panic::Location<'static>,
    /// Index in the class table plus one, or 0 while unassigned.
    #[cfg(debug_assertions)]
    id: core::sync::atomic::AtomicU16,
}

impl LockClass {
    /// The class for a lock created at the caller's location.
    #[track_caller]
    pub(crate) const fn new() -> Self {
        Self {
            #[cfg(debug_assertions)]
            site: core::panic::Location::caller(),
            #[cfg(debug_assertions)]
            id: core::sync::atomic::AtomicU16::new(0),
        }
    }
}

/// A spin lock of `class` was acquired on the calling CPU.
#[inline]
pub(crate) fn spin_acquired(class: &LockClass) {
    #[cfg(debug_assertions)]
    spin_acquire(class);
    #[cfg(not(debug_assertions))]
    let _ = class;
}

/// A spin lock of `class` is about to be released on the calling CPU.
#[inline]
pub(crate) fn spin_released(class: &LockClass) {
    #[cfg(debug_assertions)]
    spin_release(class);
    #[cfg(not(debug_assertions))]
    let _ = class;
}

/// A blocking lock of `class` was acquired by the calling task.
/// `could_block` says whether the acquisition was allowed to wait.
#[inline]
pub(crate) fn blocking_acquired(class: &LockClass, could_block: bool) {
    #[cfg(debug_assertions)]
    blocking_acquire(class, could_block);
    #[cfg(not(debug_assertions))]
    let _ = (class, could_block);
}

/// A blocking lock of `class` is about to be released by the calling task.
#[inline]
pub(crate) fn blocking_released(class: &LockClass) {
    #[cfg(debug_assertions)]
    blocking_release(class);
    #[cfg(not(debug_assertions))]
    let _ = class;
}

/// The caller is about to do `what`, which must not be done with a spin
/// lock held: a violation if one is.
#[inline]
pub fn check_no_spin_lock(what: &str) {
    #[cfg(debug_assertions)]
    checker::no_spin_lock(what);
    #[cfg(not(debug_assertions))]
    let _ = what;
}

/// Start checking. Called once the boot CPU's per-CPU area exists.
pub(crate) fn start() {
    #[cfg(debug_assertions)]
    checker::READY.store(true, core::sync::atomic::Ordering::Release);
}

/// Whether this build checks lock order.
pub fn enabled() -> bool {
    cfg!(debug_assertions)
}

/// Choose what a violation does: panic (the default) or only report and
/// count. The second is for testing the checker itself.
pub fn set_fatal(fatal: bool) {
    #[cfg(debug_assertions)]
    checker::FATAL.store(fatal, core::sync::atomic::Ordering::Release);
    #[cfg(not(debug_assertions))]
    let _ = fatal;
}

/// Number of violations reported since boot.
pub fn violation_count() -> usize {
    #[cfg(debug_assertions)]
    return checker::VIOLATIONS.load(core::sync::atomic::Ordering::Acquire);
    #[cfg(not(debug_assertions))]
    0
}

#[cfg(debug_assertions)]
mod checker {
    use core::cell::Cell;
    use core::panic::Location;
    use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use super::LockClass;
    use crate::cpu;
    use crate::sync::IrqGuard;
    use crate::task;

    /// Most lock classes the checker tracks. Locks beyond that go unchecked.
    const MAX_CLASSES: usize = 256;
    /// Most locks held at once that are tracked per CPU or task.
    const MAX_HELD: usize = 16;

    pub(super) static READY: AtomicBool = AtomicBool::new(false);
    pub(super) static FATAL: AtomicBool = AtomicBool::new(true);
    pub(super) static VIOLATIONS: AtomicUsize = AtomicUsize::new(0);

    /// The source location of each class, as an address; 0 marks a free
    /// slot. The checker takes no locks, so the table is claimed with
    /// compare-and-swap.
    static SITES: [AtomicUsize; MAX_CLASSES] = [const { AtomicUsize::new(0) }; MAX_CLASSES];
    /// Bit `b` of row `a` is set when class `b` was taken with `a` held.
    static EDGES: [AtomicU64; MAX_CLASSES * MAX_CLASSES / 64] =
        [const { AtomicU64::new(0) }; MAX_CLASSES * MAX_CLASSES / 64];

    /// The classes of the locks a CPU (spin locks) or a task (blocking
    /// locks) holds, in the order they were taken.
    pub(crate) struct LockStack {
        ids: Cell<[u16; MAX_HELD]>,
        len: Cell<usize>,
    }

    impl LockStack {
        pub(crate) const fn new() -> Self {
            Self {
                ids: Cell::new([0; MAX_HELD]),
                len: Cell::new(0),
            }
        }

        /// Number of locks recorded as held.
        pub(crate) fn len(&self) -> usize {
            self.len.get()
        }

        /// Forget the locks taken after the record had `len` entries.
        /// Used when the frames that hold them are abandoned.
        pub(crate) fn truncate(&self, len: usize) {
            if len < self.len.get() {
                self.len.set(len);
            }
        }

        fn held(&self) -> ([u16; MAX_HELD], usize) {
            (self.ids.get(), self.len.get().min(MAX_HELD))
        }

        fn push(&self, id: u16) {
            let len = self.len.get();
            if len < MAX_HELD {
                let mut ids = self.ids.get();
                ids[len] = id;
                self.ids.set(ids);
            }
            // Counted even when not stored, so that pops stay balanced.
            self.len.set(len + 1);
        }

        /// Remove the most recent entry for `id`. Locks are usually
        /// released in reverse order, but need not be.
        fn remove(&self, id: u16) {
            let len = self.len.get();
            if len > MAX_HELD {
                self.len.set(len - 1);
                return;
            }
            let mut ids = self.ids.get();
            if let Some(position) = ids[..len].iter().rposition(|&held| held == id) {
                ids.copy_within(position + 1..len, position);
                self.ids.set(ids);
                self.len.set(len - 1);
            }
        }
    }

    /// The table index of `class`, assigning one on first use.
    fn id_of(class: &LockClass) -> Option<u16> {
        match class.id.load(Ordering::Relaxed) {
            0 => {}
            cached => return Some(cached - 1),
        }
        let key = core::ptr::from_ref(class.site) as usize;
        for (index, slot) in SITES.iter().enumerate() {
            let owner = match slot.compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => key,
                Err(owner) => owner,
            };
            if owner == key {
                class.id.store(index as u16 + 1, Ordering::Relaxed);
                return Some(index as u16);
            }
        }
        None
    }

    fn site_of(id: u16) -> &'static Location<'static> {
        let address = SITES[id as usize].load(Ordering::Acquire);
        // SAFETY: a slot that has been handed out as an id holds the
        // address of the `&'static Location` of some `LockClass`.
        unsafe { &*(address as *const Location<'static>) }
    }

    fn has_edge(from: u16, to: u16) -> bool {
        let bit = from as usize * MAX_CLASSES + to as usize;
        EDGES[bit / 64].load(Ordering::Relaxed) & (1 << (bit % 64)) != 0
    }

    fn add_edge(from: u16, to: u16) {
        let bit = from as usize * MAX_CLASSES + to as usize;
        EDGES[bit / 64].fetch_or(1 << (bit % 64), Ordering::Relaxed);
    }

    /// Whether `to` can be reached from `from` along recorded edges.
    fn reaches(from: u16, to: u16) -> bool {
        let mut visited = [0u64; MAX_CLASSES / 64];
        let mut pending = [0u16; MAX_CLASSES];
        let mut count = 1;
        pending[0] = from;
        visited[from as usize / 64] |= 1 << (from % 64);
        while count > 0 {
            count -= 1;
            let node = pending[count];
            if node == to {
                return true;
            }
            for next in 0..MAX_CLASSES as u16 {
                let seen = visited[next as usize / 64] & (1 << (next % 64)) != 0;
                if !seen && has_edge(node, next) {
                    visited[next as usize / 64] |= 1 << (next % 64);
                    pending[count] = next;
                    count += 1;
                }
            }
        }
        false
    }

    fn violation(message: core::fmt::Arguments) {
        VIOLATIONS.fetch_add(1, Ordering::AcqRel);
        if FATAL.load(Ordering::Acquire) {
            panic!("lock checker: {message}");
        }
        // The console lock is itself a checked lock; go around it.
        crate::console::emergency_print(format_args!("[lock checker] {message}\n"));
    }

    /// Record that `taken` was acquired with everything in `stack` held,
    /// reporting any order that contradicts an earlier one.
    fn record(stack: &LockStack, taken: u16, same_class_is_error: bool) {
        let (held, len) = stack.held();
        for &holder in &held[..len] {
            if holder == taken {
                if same_class_is_error {
                    violation(format_args!(
                        "two locks created at {} are held at once; nothing orders them",
                        site_of(taken)
                    ));
                }
                continue;
            }
            if has_edge(holder, taken) {
                continue;
            }
            if reaches(taken, holder) {
                violation(format_args!(
                    "the lock created at {} is taken while the one created at {} is held, \
                     but they have also been taken in the opposite order",
                    site_of(taken),
                    site_of(holder)
                ));
            }
            add_edge(holder, taken);
        }
    }

    pub(super) fn spin_acquire(class: &LockClass) {
        if !READY.load(Ordering::Acquire) {
            return;
        }
        let Some(id) = id_of(class) else {
            return;
        };
        // The caller holds a spin lock, so it stays on this CPU; for a lock
        // in a domain's heap interrupts are still on, though.
        let irq = IrqGuard::new();
        let stack = &cpu::local(&irq).lock_stack;
        record(stack, id, true);
        stack.push(id);
    }

    pub(super) fn spin_release(class: &LockClass) {
        if !READY.load(Ordering::Acquire) {
            return;
        }
        if let Some(id) = id_of(class) {
            let irq = IrqGuard::new();
            cpu::local(&irq).lock_stack.remove(id);
        }
    }

    pub(super) fn no_spin_lock(what: &str) {
        if !READY.load(Ordering::Acquire) {
            return;
        }
        let (spinning, held) = {
            let irq = IrqGuard::new();
            cpu::local(&irq).lock_stack.held()
        };
        if held > 0 {
            violation(format_args!(
                "{what} while a spin lock is held (the last one taken was created at {})",
                site_of(spinning[held - 1])
            ));
        }
    }

    pub(super) fn blocking_acquire(class: &LockClass, could_block: bool) {
        if !READY.load(Ordering::Acquire) {
            return;
        }
        let Some(id) = id_of(class) else {
            return;
        };
        let irq = IrqGuard::new();
        let cpu = cpu::local(&irq);
        let (spinning, held) = cpu.lock_stack.held();
        if could_block && held > 0 {
            // The innermost spin lock is the one to look for in the caller.
            violation(format_args!(
                "the blocking lock created at {} is taken while a spin lock is held \
                 (the last one taken was created at {})",
                site_of(id),
                site_of(spinning[held - 1])
            ));
        }
        task::with_lock_stack(cpu, |stack| {
            // Several locks of one class at once is common for blocking
            // locks (one per object); only cross-class order is checked.
            record(stack, id, false);
            stack.push(id);
        });
    }

    pub(super) fn blocking_release(class: &LockClass) {
        if !READY.load(Ordering::Acquire) {
            return;
        }
        if let Some(id) = id_of(class) {
            let irq = IrqGuard::new();
            task::with_lock_stack(cpu::local(&irq), |stack| stack.remove(id));
        }
    }
}
