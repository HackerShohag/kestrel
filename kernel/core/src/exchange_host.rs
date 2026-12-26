// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The host's stand-in for lent values, for the unit tests of the crates
//! that use them: counted references, as there are no domains to outlive.

use alloc::sync::{Arc, Weak};

/// See the kernel's `exchange::Loaned`.
pub struct Loaned<T: Send + Sync + 'static>(Arc<T>);

/// See the kernel's `exchange::View`.
pub struct View<T: Send + Sync + 'static>(Weak<T>);

impl<T: Send + Sync + 'static> Clone for View<T> {
    fn clone(&self) -> Self {
        View(self.0.clone())
    }
}

impl<T: Send + Sync + 'static> Loaned<T> {
    pub fn try_new(value: T) -> Result<Loaned<T>, T> {
        Ok(Loaned(Arc::new(value)))
    }

    pub fn view(&self) -> View<T> {
        View(Arc::downgrade(&self.0))
    }

    /// Look at the value.
    pub fn with<R>(&self, action: impl FnOnce(&T) -> R) -> R {
        action(&self.0)
    }

    /// The value back, unless somebody is looking at it.
    pub fn into_inner(self) -> Option<T> {
        Arc::into_inner(self.0)
    }

    pub fn forget(self) {
        core::mem::forget(self);
    }
}

impl<T: Send + Sync + 'static> View<T> {
    pub fn try_with<R>(&self, action: impl FnOnce(&T) -> R) -> Option<R> {
        self.0.upgrade().map(|value| action(&value))
    }
}
