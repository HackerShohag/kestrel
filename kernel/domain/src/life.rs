// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! One life of a domain: from its creation or a restart to its fault, its
//! stop or the next restart.
//!
//! A domain that is more than a function to call, a driver with its
//! interrupt handlers, timers and work, is entered again and again by
//! kernel tasks on its behalf. What such a task calls belongs to the life
//! it was made in, not to whatever life the domain is living by then: a
//! handler registered before a restart must not run after it. So a task
//! holds a [`Life`] and enters through that; once the life is over, every
//! call is refused.
//!
//! A life ends in two steps. It is *over* as soon as a call in it faults or
//! somebody stops it: no call gets in any more. It has *ended* when the
//! last call has left and its heap is gone, and with it the devices,
//! interrupts and DMA memory it claimed. [`Life::on_over`] and
//! [`Life::on_end`] tell the kernel's side of a driver of the two.
//!
//! The kernel's objects that a domain uses need an owner that outlives a
//! fault: a reference lost with the domain's heap would never be given
//! back. [`Life::keep`] makes the life that owner, and the domain gets a
//! [`Kept`] name for the object.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::exchange::{Loaned, View};
use kestrel_core::mm::{DomainHeap, current_heap_id, in_kernel_heap};
use kestrel_core::recover::{self, AbortToken, outside};
use kestrel_core::sync::SpinLock;

use crate::{Domain, DomainError};

/// What is run once at some point of a life.
type Hook = Box<dyn FnOnce() + Send>;

/// Hooks for a moment that comes once.
struct Hooks {
    /// `None` once the moment has come.
    waiting: SpinLock<Option<Vec<Hook>>>,
}

impl Hooks {
    fn new() -> Hooks {
        Hooks {
            waiting: SpinLock::new(Some(Vec::new())),
        }
    }

    /// Run `hook` when the moment comes, or now if it has.
    fn add(&self, hook: Hook) {
        let mut waiting = self.waiting.lock();
        match waiting.as_mut() {
            Some(hooks) => hooks.push(hook),
            None => {
                drop(waiting);
                hook();
            }
        }
    }

    /// The moment has come. Runs the hooks in the order they were added,
    /// the first time.
    fn run(&self) {
        let hooks = self.waiting.lock().take();
        for hook in hooks.into_iter().flatten() {
            hook();
        }
    }
}

pub(crate) struct Inner {
    /// The domain whose life it is, to record a fault in.
    domain: Weak<Domain>,
    /// The domain's number.
    home: u64,
    /// A fault in one call stops the others ([`Domain::linked`]).
    linked: bool,
    pub(crate) heap: DomainHeap,
    /// Calls and holds that are inside.
    calls: AtomicUsize,
    /// The calls inside, by number: what a supervisor stops.
    running: SpinLock<Vec<(u64, AbortToken)>>,
    next_call: AtomicU64,
    /// Set when the life is over.
    over: AtomicBool,
    /// Set by whoever ends it, once.
    ending: AtomicBool,
    /// Set when the heap is gone.
    ended: AtomicBool,
    on_over: Hooks,
    on_end: Hooks,
    /// Objects of the kernel's that it owns ([`Life::keep`]).
    kept: SpinLock<BTreeMap<u64, Box<dyn Any + Send>>>,
    next_kept: AtomicU64,
}

/// Lives that have a record in memory.
static RECORDS: AtomicUsize = AtomicUsize::new(0);

impl Drop for Inner {
    fn drop(&mut self) {
        RECORDS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Every life whose heap exists, by the heap's identifier.
static LIVES: SpinLock<BTreeMap<u64, Weak<Inner>>> = SpinLock::new(BTreeMap::new());

/// See the module's documentation. A handle: cloning it makes another for
/// the same life.
#[derive(Clone)]
pub struct Life(pub(crate) Arc<Inner>);

impl PartialEq for Life {
    fn eq(&self, other: &Life) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Life {}

impl core::fmt::Debug for Life {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Life({})", self.0.heap.id())
    }
}

/// Keeps a life's heap, see [`Life::hold`].
pub struct Hold(Life);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.leave();
    }
}

impl Life {
    /// The first or next life of `domain`, whose heap may hold `limit`
    /// bytes.
    pub(crate) fn new(domain: Weak<Domain>, home: u64, linked: bool, limit: usize) -> Life {
        // The record outlives the heap it describes: it is the kernel's.
        in_kernel_heap(|| {
            RECORDS.fetch_add(1, Ordering::Relaxed);
            let life = Life(Arc::new(Inner {
                domain,
                home,
                linked,
                heap: DomainHeap::new(limit),
                calls: AtomicUsize::new(0),
                running: SpinLock::new(Vec::new()),
                next_call: AtomicU64::new(0),
                over: AtomicBool::new(false),
                ending: AtomicBool::new(false),
                ended: AtomicBool::new(false),
                on_over: Hooks::new(),
                on_end: Hooks::new(),
                kept: SpinLock::new(BTreeMap::new()),
                next_kept: AtomicU64::new(0),
            }));
            LIVES
                .lock()
                .insert(life.0.heap.id(), Arc::downgrade(&life.0));
            life
        })
    }

    /// The life whose code the calling task is running; `None` in the
    /// kernel's own code, also when a domain called it
    /// ([`recover::outside`]): ask before going there.
    pub fn current() -> Option<Life> {
        let id = current_heap_id()?;
        LIVES.lock().get(&id)?.upgrade().map(Life)
    }

    /// How many lives have a record in memory, ended ones that somebody
    /// still has a handle of included: to find out who forgets to let go.
    pub fn records() -> usize {
        RECORDS.load(Ordering::Relaxed)
    }

    /// The domain whose life it is, unless that has been dropped.
    pub fn domain(&self) -> Option<Arc<Domain>> {
        self.0.domain.upgrade()
    }

    /// Names the domain ([`Domain::id`]): the same for all its lives, and
    /// for no other domain's.
    pub fn home(&self) -> u64 {
        self.0.home
    }

    /// Whether it is over: calls are refused from then on.
    pub fn is_over(&self) -> bool {
        self.0.over.load(Ordering::SeqCst)
    }

    /// Whether it has ended: no call is inside and everything it had is
    /// gone.
    pub fn has_ended(&self) -> bool {
        self.0.ended.load(Ordering::SeqCst)
    }

    /// Count a call in. Refused once the life is over.
    fn enter(&self) -> bool {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        if self.is_over() {
            self.leave();
            return false;
        }
        true
    }

    /// Count a call out, and end the life if it is over and that was the
    /// last call.
    fn leave(&self) {
        if self.0.calls.fetch_sub(1, Ordering::SeqCst) == 1 && self.is_over() {
            self.end();
        }
    }

    /// Everything the life had goes. Called with nobody inside, when nobody
    /// can get in any more; only the first caller does it.
    fn end(&self) {
        if self.0.ending.swap(true, Ordering::SeqCst) {
            return;
        }
        outside(|| {
            // In this order: a hook may look at what the life's code made,
            // and the objects are its until then.
            self.0.on_end.run();
            let kept = core::mem::take(&mut *self.0.kept.lock());
            drop(kept);
            LIVES.lock().remove(&self.0.heap.id());
            self.0.heap.destroy();
        });
        self.0.ended.store(true, Ordering::SeqCst);
    }

    /// The life is over: refuse calls from now on, and end it if nobody is
    /// inside. The calls inside go on until they leave, or are stopped in a
    /// [linked](Domain::linked) domain.
    pub(crate) fn finish(&self) {
        // Counted in, so that it does not end before the hooks have run.
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        self.0.over.store(true, Ordering::SeqCst);
        outside(|| self.0.on_over.run());
        if self.0.linked {
            self.abort_calls(|_| true);
        }
        self.leave();
    }

    /// End it from outside: refuse calls, and stop the ones running, each
    /// of which ends with a fault. It has [ended](Life::has_ended) when the
    /// last has left.
    pub fn stop(&self) {
        self.finish();
        self.abort_calls(|_| true);
    }

    fn abort_calls(&self, which: impl Fn(&AbortToken) -> bool) -> usize {
        let chosen: Vec<AbortToken> = in_kernel_heap(|| {
            self.0
                .running
                .lock()
                .iter()
                .filter(|(_, token)| !token.is_requested() && which(token))
                .map(|(_, token)| token.clone())
                .collect()
        });
        chosen.iter().for_each(AbortToken::abort);
        chosen.len()
    }

    /// Stop the calls that have been running for longer than `deadline`,
    /// not counting what the kernel did for them. Returns how many.
    pub fn stop_overdue(&self, deadline: Duration) -> usize {
        self.abort_calls(|token| token.running_for() > deadline)
    }

    /// Run `action` in this life of the domain, as [`Domain::call`] does.
    ///
    /// If the life is over, `action` is not run but forgotten: its
    /// destructor does not run either, since what it holds may lead into a
    /// heap that is gone.
    pub fn call<R>(&self, action: impl FnOnce() -> R + Send + 'static) -> Result<R, DomainError> {
        if !self.enter() {
            core::mem::forget(action);
            return Err(DomainError::Dead);
        }
        let token = AbortToken::new();
        let id = self.0.next_call.fetch_add(1, Ordering::Relaxed);
        in_kernel_heap(|| self.0.running.lock().push((id, token.clone())));
        // A life that is stopped looks at the list once: a call that was
        // counted in but not on the list yet stops itself.
        if self.is_over() {
            token.abort();
        }
        let outcome = recover::catch_in(&self.0.heap, &token, action);
        self.0.running.lock().retain(|(call, _)| *call != id);
        if let Err(fault) = &outcome {
            if let Some(domain) = self.domain() {
                domain.faulted(fault);
            }
            // Calls already running elsewhere carry on, in a heap that
            // lasts until the last of them leaves; new ones are refused.
            self.finish();
        }
        self.leave();
        outcome.map_err(DomainError::Fault)
    }

    /// Keep the life from ending, though not from being over, while the
    /// kernel looks at what the domain made. `None` if it is over already.
    ///
    /// Let go of it soon, and not with a spin lock held: the heap goes with
    /// the last hold.
    pub fn hold(&self) -> Option<Hold> {
        self.enter().then(|| Hold(self.clone()))
    }

    /// Run `hook` as soon as the life is over, in the task that ends it,
    /// which may be any; now if it is over already. Calls may still be
    /// inside, on their way out or not.
    ///
    /// The hook is the kernel's, and must not wait for the domain.
    pub fn on_over(&self, hook: impl FnOnce() + Send + 'static) {
        outside(|| self.0.on_over.add(Box::new(hook)));
    }

    /// Run `hook` when the last call has left and before the heap goes;
    /// now if that is past. This is where the kernel forgets what it knows
    /// of the domain's: it may look at it, but must not run its
    /// destructors, whose state may be half-changed.
    pub fn on_end(&self, hook: impl FnOnce() + Send + 'static) {
        outside(|| self.0.on_end.add(Box::new(hook)));
    }

    /// Make the life the owner of `value`, an object of the kernel's that
    /// the domain is to use: it is dropped when the returned name is, or
    /// when the life ends. `None` without memory, or when the life has
    /// ended.
    pub fn keep<T: Send + Sync + 'static>(&self, value: T) -> Option<Kept<T>> {
        outside(|| {
            let value = Loaned::try_new(value).ok()?;
            let view = value.view();
            let id = self.0.next_kept.fetch_add(1, Ordering::Relaxed);
            self.0.kept.lock().insert(id, Box::new(value));
            // The end empties the list once; what comes later would stay.
            if self.0.ending.load(Ordering::SeqCst) {
                let late = self.0.kept.lock().remove(&id);
                drop(late);
                return None;
            }
            Some(Kept {
                view,
                life: Arc::downgrade(&self.0),
                id,
            })
        })
    }
}

/// A domain's name for an object that its life owns ([`Life::keep`]).
/// Dropping it drops the object.
pub struct Kept<T: Send + Sync + 'static> {
    view: View<T>,
    life: Weak<Inner>,
    id: u64,
}

impl<T: Send + Sync + 'static> Kept<T> {
    /// Look at the object, as the kernel ([`recover::outside`]). `None` if
    /// it is gone.
    pub fn with<R>(&self, action: impl FnOnce(&T) -> R) -> Option<R> {
        outside(|| self.view.try_with(action))
    }

    /// A name that can be cloned, and does not drop it.
    pub fn view(&self) -> View<T> {
        self.view.clone()
    }
}

impl<T: Send + Sync + 'static> Drop for Kept<T> {
    fn drop(&mut self) {
        outside(|| {
            if let Some(life) = self.life.upgrade() {
                let value = life.kept.lock().remove(&self.id);
                drop(value);
            }
        });
    }
}
