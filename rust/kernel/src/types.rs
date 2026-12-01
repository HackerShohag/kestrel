// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Small helper types.

/// Runs a cleanup when it goes out of scope, unless dismissed.
pub struct ScopeGuard<T, F: FnOnce(T)>(Option<(T, F)>);

impl<T, F: FnOnce(T)> ScopeGuard<T, F> {
    /// Run `cleanup` on `data` when the guard is dropped.
    pub fn new_with_data(data: T, cleanup: F) -> ScopeGuard<T, F> {
        ScopeGuard(Some((data, cleanup)))
    }

    /// Do not run the cleanup; return the data.
    pub fn dismiss(mut self) -> T {
        let (data, _) = self.0.take().expect("a guard is dismissed once");
        data
    }
}

impl<F: FnOnce(())> ScopeGuard<(), F> {
    /// Run `cleanup` when the guard is dropped.
    pub fn new(cleanup: F) -> ScopeGuard<(), F> {
        ScopeGuard::new_with_data((), cleanup)
    }
}

impl<T, F: FnOnce(T)> core::ops::Deref for ScopeGuard<T, F> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0.as_ref().expect("not dismissed").0
    }
}

impl<T, F: FnOnce(T)> Drop for ScopeGuard<T, F> {
    fn drop(&mut self) {
        if let Some((data, cleanup)) = self.0.take() {
            cleanup(data);
        }
    }
}

/// A marker for types that must stay on one thread.
pub type NotThreadSafe = core::marker::PhantomData<*mut ()>;

/// The value of [`NotThreadSafe`].
#[allow(non_upper_case_globals)]
pub const NotThreadSafe: NotThreadSafe = core::marker::PhantomData;
