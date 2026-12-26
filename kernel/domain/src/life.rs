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
use kestrel_core::sync::{SpinLock, lockdep};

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
    /// Its name for others. `None` only while it is being made.
    name: SpinLock<Option<Life>>,
}

/// Lives that have a record in memory.
static RECORDS: AtomicUsize = AtomicUsize::new(0);

impl Drop for Inner {
    fn drop(&mut self) {
        RECORDS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Every life that has not ended, by its heap's identifier.
static LIVES: SpinLock<BTreeMap<u64, Loaned<Arc<Inner>>>> = SpinLock::new(BTreeMap::new());

/// See the module's documentation. A name for the life: cloning it makes
/// another for the same, and losing one, as a domain does that fails with
/// it in its hands, loses nothing.
#[derive(Clone)]
pub struct Life {
    /// Its heap's identifier, which no other life has.
    id: u64,
    home: u64,
    /// Refused once the life has ended.
    record: View<Arc<Inner>>,
}

impl PartialEq for Life {
    fn eq(&self, other: &Life) -> bool {
        self.id == other.id
    }
}

impl Eq for Life {}

impl core::fmt::Debug for Life {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Life({})", self.id)
    }
}

/// Keeps a life's heap, see [`Life::hold`].
pub struct Hold(Arc<Inner>);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.leave();
    }
}

impl Inner {
    /// Begin the first or next life of `domain`, whose heap may hold
    /// `limit` bytes.
    pub(crate) fn begin(domain: Weak<Domain>, home: u64, linked: bool, limit: usize) -> Arc<Inner> {
        // The record outlives the heap it describes: it is the kernel's.
        in_kernel_heap(|| {
            RECORDS.fetch_add(1, Ordering::Relaxed);
            let record = Arc::new(Inner {
                domain,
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
                name: SpinLock::new(None),
            });
            let id = record.heap.id();
            let Ok(named) = Loaned::try_new(record.clone()) else {
                panic!("no memory for a domain's record");
            };
            *record.name.lock() = Some(Life {
                id,
                home,
                record: named.view(),
            });
            LIVES.lock().insert(id, named);
            record
        })
    }

    /// Its name, which means nothing any more once it has ended.
    pub(crate) fn name(&self) -> Life {
        let name = self.name.lock().clone();
        name.expect("set before anyone gets the record")
    }

    /// Count a call in. Refused once the life is over.
    fn enter(&self) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.over.load(Ordering::SeqCst) {
            self.leave();
            return false;
        }
        true
    }

    /// Count a call out, and end the life if it is over and that was the
    /// last call.
    fn leave(&self) {
        if self.calls.fetch_sub(1, Ordering::SeqCst) == 1 && self.over.load(Ordering::SeqCst) {
            self.end();
        }
    }

    /// Everything the life had goes. Called with nobody inside, when nobody
    /// can get in any more; only the first caller does it.
    fn end(&self) {
        if self.ending.swap(true, Ordering::SeqCst) {
            return;
        }
        outside(|| {
            // In this order: a hook may look at what the life's code made,
            // and the objects are its until then.
            self.on_end.run();
            let kept = core::mem::take(&mut *self.kept.lock());
            drop(kept);
            self.heap.destroy();
            self.ended.store(true, Ordering::SeqCst);
            // Its names mean nothing from here on.
            let named = LIVES.lock().remove(&self.heap.id());
            drop(named);
        });
    }

    /// The life is over: refuse calls from now on, and end it if nobody is
    /// inside. The calls inside go on until they leave, or are stopped in a
    /// [linked](Domain::linked) domain.
    pub(crate) fn finish(&self) {
        // Counted in, so that it does not end before the hooks have run.
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.over.store(true, Ordering::SeqCst);
        outside(|| self.on_over.run());
        if self.linked {
            self.abort_calls(|_| true);
        }
        self.leave();
    }

    fn abort_calls(&self, which: impl Fn(&AbortToken) -> bool) -> usize {
        let chosen: Vec<AbortToken> = in_kernel_heap(|| {
            self.running
                .lock()
                .iter()
                .filter(|(_, token)| !token.is_requested() && which(token))
                .map(|(_, token)| token.clone())
                .collect()
        });
        chosen.iter().for_each(AbortToken::abort);
        chosen.len()
    }
}

impl Life {
    /// The life whose code the calling task is running; `None` in the
    /// kernel's own code, also when a domain called it
    /// ([`recover::outside`]): ask before going there.
    pub fn current() -> Option<Life> {
        let id = current_heap_id()?;
        LIVES
            .lock()
            .get(&id)?
            .view()
            .try_with(|record| record.name())
    }

    /// How many lives have begun and not ended.
    pub fn count() -> usize {
        LIVES.lock().len()
    }

    /// How many lives have a record in memory, ended ones that somebody
    /// still looks at included: to find out who forgets to let go.
    pub fn records() -> usize {
        RECORDS.load(Ordering::Relaxed)
    }

    /// The record, unless the life has ended. The caller must be the
    /// kernel, or be in [`outside`]: a domain that fails would lose it.
    fn record(&self) -> Option<Arc<Inner>> {
        self.record.try_with(Arc::clone)
    }

    /// The domain whose life it is, unless that has been dropped or the
    /// life has ended.
    pub fn domain(&self) -> Option<Arc<Domain>> {
        self.record()?.domain.upgrade()
    }

    /// Names the domain ([`Domain::id`]): the same for all its lives, and
    /// for no other domain's.
    pub fn home(&self) -> u64 {
        self.home
    }

    /// Whether it is over: calls are refused from then on.
    pub fn is_over(&self) -> bool {
        self.record
            .try_with(|record| record.over.load(Ordering::SeqCst))
            .unwrap_or(true)
    }

    /// Whether it has ended: no call is inside and everything it had is
    /// gone.
    pub fn has_ended(&self) -> bool {
        self.record
            .try_with(|record| record.ended.load(Ordering::SeqCst))
            .unwrap_or(true)
    }

    /// End it from outside: refuse calls, and stop the ones running, each
    /// of which ends with a fault. It has [ended](Life::has_ended) when the
    /// last has left.
    pub fn stop(&self) {
        outside(|| {
            if let Some(record) = self.record() {
                record.finish();
                record.abort_calls(|_| true);
            }
        });
    }

    /// Stop the calls that have been running for longer than `deadline`,
    /// not counting what the kernel did for them. Returns how many.
    pub fn stop_overdue(&self, deadline: Duration) -> usize {
        outside(|| {
            self.record().map_or(0, |record| {
                record.abort_calls(|token| token.running_for() > deadline)
            })
        })
    }

    /// Run `action` in this life of the domain, as [`Domain::call`] does.
    ///
    /// If the life is over, `action` is not run but forgotten: its
    /// destructor does not run either, since what it holds may lead into a
    /// heap that is gone.
    ///
    /// Call it with no spin lock of the kernel's held: a fault would find
    /// the lock's data half-changed, and could not be recovered.
    pub fn call<R>(&self, action: impl FnOnce() -> R + Send + 'static) -> Result<R, DomainError> {
        if current_heap_id().is_none() {
            lockdep::check_no_spin_lock("a domain is called");
        }
        // As the kernel, when another domain makes the call: a stop of that
        // one must not keep this one from noting that the call is over.
        // This call can be stopped all the same, by its own token.
        outside(|| self.call_counted(action))
    }

    fn call_counted<R>(
        &self,
        action: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, DomainError> {
        let Some(record) = self.record().filter(|record| record.enter()) else {
            core::mem::forget(action);
            return Err(DomainError::Dead);
        };
        let token = AbortToken::new();
        let id = record.next_call.fetch_add(1, Ordering::Relaxed);
        in_kernel_heap(|| record.running.lock().push((id, token.clone())));
        // The life may have got over since the call was counted in, and
        // whoever ended it have looked at the list before the call was on
        // it. It has not begun: it is refused, like one that came later.
        if record.over.load(Ordering::SeqCst) {
            record.running.lock().retain(|(call, _)| *call != id);
            record.leave();
            core::mem::forget(action);
            return Err(DomainError::Dead);
        }
        let outcome = recover::catch_in(&record.heap, &token, action);
        record.running.lock().retain(|(call, _)| *call != id);
        if let Err(fault) = &outcome {
            if let Some(domain) = record.domain.upgrade() {
                domain.faulted(fault);
            }
            // Calls already running elsewhere carry on, in a heap that
            // lasts until the last of them leaves; new ones are refused.
            record.finish();
        }
        record.leave();
        outcome.map_err(DomainError::Fault)
    }

    /// Keep the life from ending, though not from being over, while the
    /// kernel looks at what the domain made. `None` if it is over already.
    ///
    /// Let go of it soon, and not with a spin lock held: the heap goes with
    /// the last hold.
    pub fn hold(&self) -> Option<Hold> {
        self.record().filter(|record| record.enter()).map(Hold)
    }

    /// Run `hook` as soon as the life is over, in the task that ends it,
    /// which may be any; now if it is over already. Calls may still be
    /// inside, on their way out or not.
    ///
    /// The hook is the kernel's, and must not wait for the domain.
    pub fn on_over(&self, hook: impl FnOnce() + Send + 'static) {
        outside(|| match self.record() {
            Some(record) => record.on_over.add(Box::new(hook)),
            None => hook(),
        });
    }

    /// Run `hook` when the last call has left and before the heap goes;
    /// now if that is past. This is where the kernel forgets what it knows
    /// of the domain's: it may look at it, but must not run its
    /// destructors, whose state may be half-changed.
    pub fn on_end(&self, hook: impl FnOnce() + Send + 'static) {
        outside(|| match self.record() {
            Some(record) => record.on_end.add(Box::new(hook)),
            None => hook(),
        });
    }

    /// Make the life the owner of `value`, an object of the kernel's that
    /// the domain is to use: it is dropped when the returned name is, or
    /// when the life ends. `None` without memory, or when the life has
    /// ended.
    pub fn keep<T: Send + Sync + 'static>(&self, value: T) -> Option<Kept<T>> {
        outside(|| {
            let record = self.record()?;
            let value = Loaned::try_new(value).ok()?;
            let view = value.view();
            let id = record.next_kept.fetch_add(1, Ordering::Relaxed);
            record.kept.lock().insert(id, Box::new(value));
            // The end empties the list once; what comes later would stay.
            if record.ending.load(Ordering::SeqCst) {
                let late = record.kept.lock().remove(&id);
                drop(late);
                return None;
            }
            Some(Kept {
                view,
                life: self.clone(),
                id,
            })
        })
    }
}

/// A domain's name for an object that its life owns ([`Life::keep`]).
/// Dropping it drops the object.
pub struct Kept<T: Send + Sync + 'static> {
    view: View<T>,
    life: Life,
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
            if let Some(record) = self.life.record() {
                let value = record.kept.lock().remove(&self.id);
                drop(value);
            }
        });
    }
}
