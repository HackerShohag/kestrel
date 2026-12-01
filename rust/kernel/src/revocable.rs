// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Values that can be taken away while others may still try to use them.

use core::ops::Deref;

use kestrel_core::sync::SpinLock;
use rust_alloc::sync::Arc;

/// A value that can be revoked. Users borrow it through
/// [`try_access`](Revocable::try_access), which fails once it is revoked;
/// a borrow taken before keeps the value alive until it ends.
pub struct Revocable<T> {
    value: SpinLock<Option<Arc<T>>>,
}

impl<T> Revocable<T> {
    /// A revocable `value`.
    pub fn new(value: T) -> Revocable<T> {
        Revocable {
            value: SpinLock::new(Some(Arc::new(value))),
        }
    }

    /// Borrow the value, unless it was revoked.
    pub fn try_access(&self) -> Option<RevocableGuard<'_, T>> {
        let value = self.value.lock().clone()?;
        Some(RevocableGuard(Inner::Shared(value)))
    }

    /// Run `f` on the value, unless it was revoked.
    pub fn try_access_with<R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        self.try_access().map(|guard| f(&guard))
    }

    /// Take the value away. Returns whether it was still there. It is
    /// dropped once the last borrow ends.
    pub fn revoke(&self) -> bool {
        let value = self.value.lock().take();
        value.is_some()
    }

    /// Whether it was revoked.
    pub fn is_revoked(&self) -> bool {
        self.value.lock().is_none()
    }
}

enum Inner<'a, T> {
    Borrowed(&'a T),
    Shared(Arc<T>),
}

/// A borrow of a revocable value.
pub struct RevocableGuard<'a, T>(Inner<'a, T>);

impl<'a, T> RevocableGuard<'a, T> {
    pub(crate) fn borrowed(value: &'a T) -> RevocableGuard<'a, T> {
        RevocableGuard(Inner::Borrowed(value))
    }
}

impl<T> Deref for RevocableGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        match &self.0 {
            Inner::Borrowed(value) => value,
            Inner::Shared(value) => value,
        }
    }
}
