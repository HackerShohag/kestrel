// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Shared pointers and locks: `Arc`, `ARef`, `Mutex`, `SpinLock`.
//!
//! The locks are Kestrel's: `Mutex` sleeps while it waits (spins in host
//! tests), `SpinLock` spins. Neither needs to be pinned, so
//! `new_mutex!(value)` simply makes one.

use core::fmt;
use core::ops::Deref;
use core::pin::Pin;

use crate::alloc::{AllocError, Flags};
use crate::init::{InPlaceInit, Init, PinInit};

/// A reference-counted pointer to a shared value.
pub struct Arc<T: ?Sized>(rust_alloc::sync::Arc<T>);

impl<T> Arc<T> {
    /// Share `value`.
    pub fn new(value: T, _flags: Flags) -> Result<Arc<T>, AllocError> {
        Ok(Arc(rust_alloc::sync::Arc::new(value)))
    }
}

impl<T: ?Sized> Arc<T> {
    /// Whether both point to the same value.
    pub fn ptr_eq(this: &Arc<T>, other: &Arc<T>) -> bool {
        rust_alloc::sync::Arc::ptr_eq(&this.0, &other.0)
    }

    /// Borrow it without touching the count.
    pub fn as_arc_borrow(&self) -> ArcBorrow<'_, T> {
        ArcBorrow(self)
    }

    /// The standard `Arc` inside.
    pub fn into_std(this: Arc<T>) -> rust_alloc::sync::Arc<T> {
        this.0
    }

    /// Wrap a standard `Arc`.
    pub fn from_std(arc: rust_alloc::sync::Arc<T>) -> Arc<T> {
        Arc(arc)
    }
}

impl<T: ?Sized> Clone for Arc<T> {
    fn clone(&self) -> Arc<T> {
        Arc(self.0.clone())
    }
}

impl<T: ?Sized> Deref for Arc<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for Arc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: ?Sized + crate::fmt::Display> crate::fmt::Display for Arc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        crate::fmt::Display::fmt(&**self, f)
    }
}

impl<T> InPlaceInit<T> for Arc<T> {
    // An `Arc`'s value never moves, so it is pinned as it is.
    type PinnedSelf = Arc<T>;

    fn try_pin_init<E>(init: impl PinInit<T, E>, flags: Flags) -> Result<Arc<T>, E>
    where
        E: From<AllocError>,
    {
        Ok(Arc::new(init.__pinned_init()?, flags)?)
    }

    fn try_init<E>(init: impl Init<T, E>, flags: Flags) -> Result<Arc<T>, E>
    where
        E: From<AllocError>,
    {
        Ok(Arc::new(init.__init()?, flags)?)
    }
}

impl<T> Arc<T> {
    /// Share what `init` makes.
    pub fn pin_init<E>(init: impl PinInit<T, E>, flags: Flags) -> crate::error::Result<Arc<T>>
    where
        crate::error::Error: From<E>,
    {
        Ok(Arc::new(init.__pinned_init()?, flags)?)
    }

    /// Share what `init` makes.
    pub fn init<E>(init: impl Init<T, E>, flags: Flags) -> crate::error::Result<Arc<T>>
    where
        crate::error::Error: From<E>,
    {
        Ok(Arc::new(init.__init()?, flags)?)
    }

    /// Pin a view of the value (an `Arc`'s value never moves).
    pub fn as_pin(&self) -> Pin<&T>
    where
        T: Unpin,
    {
        Pin::new(&**self)
    }
}

/// A borrowed [`Arc`].
pub struct ArcBorrow<'a, T: ?Sized>(&'a Arc<T>);

impl<T: ?Sized> Clone for ArcBorrow<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized> Copy for ArcBorrow<'_, T> {}

impl<T: ?Sized> Deref for ArcBorrow<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.0
    }
}

impl<T: ?Sized> From<ArcBorrow<'_, T>> for Arc<T> {
    fn from(borrow: ArcBorrow<'_, T>) -> Arc<T> {
        borrow.0.clone()
    }
}

/// Reference-counted objects (`ARef`).
pub mod aref {
    use core::fmt;
    use core::ops::Deref;

    /// Objects that are always reference counted, such as devices.
    /// Kestrel's are cheap handles that clone their count, so the trait
    /// only marks them.
    pub trait AlwaysRefCounted {}

    /// A counted reference to an object.
    pub struct ARef<T: AlwaysRefCounted>(T);

    impl<T: AlwaysRefCounted> ARef<T> {
        /// Hold `object`.
        pub fn from_owned(object: T) -> ARef<T> {
            ARef(object)
        }
    }

    impl<T: AlwaysRefCounted + Clone> Clone for ARef<T> {
        fn clone(&self) -> ARef<T> {
            ARef(self.0.clone())
        }
    }

    impl<T: AlwaysRefCounted> Deref for ARef<T> {
        type Target = T;
        fn deref(&self) -> &T {
            &self.0
        }
    }

    impl<T: AlwaysRefCounted + fmt::Debug> fmt::Debug for ARef<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            fmt::Debug::fmt(&self.0, f)
        }
    }

    impl<T: AlwaysRefCounted + PartialEq> PartialEq for ARef<T> {
        fn eq(&self, other: &ARef<T>) -> bool {
            self.0 == other.0
        }
    }
}

pub use aref::{ARef, AlwaysRefCounted};

/// A lock class, which Linux's lock checker uses. Kestrel's checker
/// orders locks by their address, so this only keeps the signatures.
pub struct LockClassKey;

impl LockClassKey {
    /// A new class.
    pub const fn new() -> LockClassKey {
        LockClassKey
    }
}

impl Default for LockClassKey {
    fn default() -> LockClassKey {
        LockClassKey
    }
}

/// A lock class for the place it is written.
#[macro_export]
macro_rules! static_lock_class {
    () => {{
        static CLASS: $crate::sync::LockClassKey = $crate::sync::LockClassKey::new();
        &CLASS
    }};
}

/// A spin lock.
pub struct SpinLock<T: ?Sized>(kestrel_core::sync::SpinLock<T>);

/// Holds a [`SpinLock`] until it is dropped.
pub type SpinLockGuard<'a, T> = kestrel_core::sync::SpinLockGuard<'a, T>;

impl<T> SpinLock<T> {
    /// A lock around `value`. The name and class only matter to Linux's
    /// lock checker; Kestrel's takes the class from the caller's location,
    /// as Linux's `new_spinlock!` does with a key per call site.
    #[track_caller]
    pub const fn new(
        value: T,
        _name: &'static core::ffi::CStr,
        _key: &'static LockClassKey,
    ) -> Self {
        SpinLock(kestrel_core::sync::SpinLock::new(value))
    }

    #[doc(hidden)]
    #[track_caller]
    pub const fn __new(value: T) -> Self {
        SpinLock(kestrel_core::sync::SpinLock::new(value))
    }
}

impl<T: ?Sized> SpinLock<T> {
    /// Take the lock.
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        self.0.lock()
    }

    /// Take the lock if nobody holds it.
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        self.0.try_lock()
    }
}

/// A lock that sleeps while it waits.
#[cfg(target_os = "none")]
pub struct Mutex<T: ?Sized>(kestrel_core::sync::Mutex<T>);

/// Holds a [`Mutex`] until it is dropped.
#[cfg(target_os = "none")]
pub type MutexGuard<'a, T> = kestrel_core::sync::MutexGuard<'a, T>;

/// A lock that sleeps while it waits (spins in host tests).
#[cfg(not(target_os = "none"))]
pub struct Mutex<T: ?Sized>(kestrel_core::sync::SpinLock<T>);

/// Holds a [`Mutex`] until it is dropped.
#[cfg(not(target_os = "none"))]
pub type MutexGuard<'a, T> = kestrel_core::sync::SpinLockGuard<'a, T>;

impl<T> Mutex<T> {
    /// A lock around `value`. The name and class only matter to Linux's
    /// lock checker; Kestrel's takes the class from the caller's location.
    #[track_caller]
    pub const fn new(
        value: T,
        _name: &'static core::ffi::CStr,
        _key: &'static LockClassKey,
    ) -> Self {
        Mutex::__new(value)
    }

    #[doc(hidden)]
    #[track_caller]
    pub const fn __new(value: T) -> Self {
        #[cfg(target_os = "none")]
        return Mutex(kestrel_core::sync::Mutex::new(value));
        #[cfg(not(target_os = "none"))]
        return Mutex(kestrel_core::sync::SpinLock::new(value));
    }
}

impl<T: ?Sized> Mutex<T> {
    /// Take the lock.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock()
    }

    /// Take the lock if nobody holds it.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        self.0.try_lock()
    }
}

/// A [`Mutex`] around a value, for a field (`field <- new_mutex!(value)`)
/// or a variable.
#[macro_export]
macro_rules! new_mutex {
    ($value:expr $(, $name:literal)? $(,)?) => {{
        // Made here, as Linux's macro takes it: a `?` inside returns from
        // the function that writes the macro.
        let value = $value;
        $crate::init::pin_init_from_fn(move || {
            ::core::result::Result::Ok::<_, ::core::convert::Infallible>(
                $crate::sync::Mutex::__new(value),
            )
        })
    }};
}

/// A [`SpinLock`] around a value.
#[macro_export]
macro_rules! new_spinlock {
    ($value:expr $(, $name:literal)? $(,)?) => {{
        // Made here, as Linux's macro takes it: a `?` inside returns from
        // the function that writes the macro.
        let value = $value;
        $crate::init::pin_init_from_fn(move || {
            ::core::result::Result::Ok::<_, ::core::convert::Infallible>(
                $crate::sync::SpinLock::__new(value),
            )
        })
    }};
}

/// A queue of tasks waiting for a condition, which whoever changes the
/// condition wakes. Kestrel's wait queues in the kernel; host tests spin.
pub struct WaitQueue {
    #[cfg(target_os = "none")]
    queue: kestrel_sync::WaitQueue,
}

impl Default for WaitQueue {
    fn default() -> WaitQueue {
        WaitQueue::new()
    }
}

impl WaitQueue {
    /// An empty queue.
    pub const fn new() -> WaitQueue {
        WaitQueue {
            #[cfg(target_os = "none")]
            queue: kestrel_sync::WaitQueue::new(),
        }
    }

    /// Sleep until `condition` returns something, and return it.
    // The host's spinning loop calls the condition itself.
    #[cfg_attr(target_os = "none", allow(unused_mut))]
    pub fn wait_until<R>(&self, mut condition: impl FnMut() -> Option<R>) -> R {
        #[cfg(target_os = "none")]
        return self.queue.wait_until(condition);
        #[cfg(not(target_os = "none"))]
        loop {
            if let Some(result) = condition() {
                return result;
            }
            core::hint::spin_loop();
        }
    }

    /// [`wait_until`](WaitQueue::wait_until), giving up after `timeout`.
    #[cfg_attr(target_os = "none", allow(unused_mut))]
    pub fn wait_until_timeout<R>(
        &self,
        timeout: crate::time::Delta,
        mut condition: impl FnMut() -> Option<R>,
    ) -> Option<R> {
        #[cfg(target_os = "none")]
        return self.queue.wait_until_timeout(
            core::time::Duration::from_nanos(timeout.as_nanos().max(0) as u64),
            condition,
        );
        #[cfg(not(target_os = "none"))]
        {
            // The host's clock only moves when something sleeps: count
            // tries instead, generously.
            let _ = timeout;
            for _ in 0..10_000_000u32 {
                if let Some(result) = condition() {
                    return Some(result);
                }
                core::hint::spin_loop();
            }
            None
        }
    }

    /// Wake every waiting task, to look at its condition again.
    pub fn wake_all(&self) {
        #[cfg(target_os = "none")]
        self.queue.wake_all();
    }
}

/// Linux's `Completion`: tasks wait until somebody says that something is
/// done.
pub struct Completion {
    /// How many waiters may pass; `u32::MAX` after `complete_all`.
    done: core::sync::atomic::AtomicU32,
    waiters: WaitQueue,
}

impl Default for Completion {
    fn default() -> Completion {
        Completion::new_value()
    }
}

impl Completion {
    /// A new completion, not done.
    pub fn new() -> impl crate::init::PinInit<Self> {
        crate::init::pin_init_from_fn(
            || Ok::<_, core::convert::Infallible>(Completion::new_value()),
        )
    }

    /// A new completion, not done, as a value.
    pub const fn new_value() -> Completion {
        Completion {
            done: core::sync::atomic::AtomicU32::new(0),
            waiters: WaitQueue::new(),
        }
    }

    /// Let one waiter (present or future) pass.
    pub fn complete(&self) {
        let _ = self.done.try_update(
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Acquire,
            |done| Some(if done == u32::MAX { done } else { done + 1 }),
        );
        self.waiters.wake_all();
    }

    /// Let every waiter pass, from now on.
    pub fn complete_all(&self) {
        self.done
            .store(u32::MAX, core::sync::atomic::Ordering::Release);
        self.waiters.wake_all();
    }

    fn try_take(&self) -> Option<()> {
        self.done
            .try_update(
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
                |done| match done {
                    0 => None,
                    u32::MAX => Some(u32::MAX),
                    done => Some(done - 1),
                },
            )
            .ok()
            .map(|_| ())
    }

    /// Wait until it is done.
    pub fn wait_for_completion(&self) {
        self.waiters.wait_until(|| self.try_take())
    }

    /// Wait until it is done, for at most `timeout`. Whether it was.
    pub fn wait_for_completion_timeout(&self, timeout: crate::time::Delta) -> bool {
        self.waiters
            .wait_until_timeout(timeout, || self.try_take())
            .is_some()
    }

    /// Make it not done again.
    pub fn reinit(&self) {
        self.done.store(0, core::sync::atomic::Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::{GFP_KERNEL, KBox};

    struct Counter {
        count: Mutex<u32>,
        flag: SpinLock<bool>,
    }

    #[test]
    fn locks_are_built_by_their_macros() {
        let init = crate::pin_init!(Counter {
            count <- crate::new_mutex!(1),
            flag <- crate::new_spinlock!(false),
        });
        let counter = KBox::pin_init(init, GFP_KERNEL).unwrap();
        *counter.count.lock() += 1;
        *counter.flag.lock() = true;
        assert_eq!(*counter.count.lock(), 2);
        assert!(*counter.flag.lock());

        let shared: Arc<Mutex<u8>> = Arc::pin_init(crate::new_mutex!(5u8), GFP_KERNEL).unwrap();
        let other = shared.clone();
        assert!(Arc::ptr_eq(&shared, &other));
        assert_eq!(*Arc::from(shared.as_arc_borrow()).lock(), 5);
    }

    #[test]
    fn completions_let_waiters_pass() {
        let done = std::sync::Arc::new(Completion::new_value());
        let other = done.clone();
        let waiter = std::thread::spawn(move || other.wait_for_completion());
        done.complete();
        waiter.join().unwrap();
        assert!(!done.wait_for_completion_timeout(crate::time::Delta::from_millis(1)));
        done.complete_all();
        done.wait_for_completion();
        done.wait_for_completion();
        done.reinit();
        assert!(!done.wait_for_completion_timeout(crate::time::Delta::from_millis(1)));
    }
}
