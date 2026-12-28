// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Drivers in domains of their own: how the two sides of this crate meet.
//!
//! A driver that runs in a domain takes this crate's part of it along: its
//! bus binding, its queues, its handlers are made by calls inside the
//! domain and live in the domain's heap, which goes when the driver fails.
//! What the rest of the kernel sees of the driver stays outside: the list
//! of a bus, the task that waits for an interrupt, the disk's place in the
//! list of disks. The rules between the two:
//!
//! - Kernel code runs the driver's code through [`Visit`] or [`Held`],
//!   which enter the [`Life`] the code was made in, and do nothing once
//!   that is over.
//! - The driver's side calls kernel services through [`outside`], which
//!   work on the kernel's heap and are finished even when the driver is
//!   being stopped. They must not wait there for something only the
//!   driver's own code can bring about.
//! - The driver's side holds what is the kernel's through [`Owned`], which
//!   the life gives back when the driver cannot.
//!
//! Without a domain, for the drivers that run in the kernel proper and on
//! the host, all of them are the direct thing.

use kestrel_core::exchange::{Loaned, View};

use crate::error::{ENOMEM, Result};

#[cfg(target_os = "none")]
pub mod domains;

#[cfg(target_os = "none")]
pub use kestrel_domain::Life;
#[cfg(target_os = "none")]
pub(crate) use kestrel_domain::inject::point;
/// Mistakes on purpose, for the drivers that talk to a device themselves.
#[cfg(target_os = "none")]
pub use kestrel_domain::inject::{Slip, slip};

/// Run `action` as the kernel, on behalf of the driver whose code calls
/// this ([`kestrel_core::recover::outside`]); from the kernel's own code,
/// just run it.
///
/// What it returns is lost if the driver fails right then. An object that
/// has to be given back is therefore put into the driver's life inside
/// ([`Owned::make`]).
#[cfg(target_os = "none")]
pub fn outside<R>(action: impl FnOnce() -> R) -> R {
    point();
    let result = kestrel_core::recover::outside(action);
    point();
    result
}

/// The host has no domains: nothing is ever in a life.
#[cfg(not(target_os = "none"))]
mod host {
    use core::convert::Infallible;

    /// Never made.
    #[derive(Clone, PartialEq, Eq, Debug)]
    pub struct Life(Infallible);

    /// See `kestrel_domain::DomainError`.
    #[derive(Debug)]
    pub enum Refused {}

    /// See `kestrel_domain::Kept`.
    pub enum Kept<T> {
        Never(Life, core::marker::PhantomData<T>),
    }

    impl Life {
        pub fn current() -> Option<Life> {
            None
        }
        pub fn is_over(&self) -> bool {
            match self.0 {}
        }
        pub fn has_ended(&self) -> bool {
            match self.0 {}
        }
        pub fn call<R>(
            &self,
            _action: impl FnOnce() -> R + Send + 'static,
        ) -> core::result::Result<R, Refused> {
            match self.0 {}
        }
        pub fn home(&self) -> u64 {
            match self.0 {}
        }
        pub fn hold(&self) -> Option<()> {
            match self.0 {}
        }
        pub fn on_over(&self, _hook: impl FnOnce() + Send + 'static) {
            match self.0 {}
        }
        pub fn on_end(&self, _hook: impl FnOnce() + Send + 'static) {
            match self.0 {}
        }
        pub fn keep<T: Send + Sync + 'static>(&self, _value: T) -> Option<Kept<T>> {
            match self.0 {}
        }
    }

    impl<T: Send + Sync + 'static> Kept<T> {
        pub fn with<R>(&self, _action: impl FnOnce(&T) -> R) -> Option<R> {
            match self {
                Kept::Never(life, _) => match life.0 {},
            }
        }
    }

    /// See `kestrel_domain::inject::Slip`.
    #[allow(dead_code)]
    pub enum Slip {
        WildAddress,
        Forget,
    }

    /// Nothing fails on purpose.
    #[inline(always)]
    pub fn point() {}

    /// No mistakes on purpose.
    #[inline(always)]
    pub fn slip() -> Option<Slip> {
        None
    }

    /// Run `action`: everything is outside.
    pub fn outside<R>(action: impl FnOnce() -> R) -> R {
        action()
    }
}

#[cfg(not(target_os = "none"))]
use host::Kept;
#[cfg(not(target_os = "none"))]
pub(crate) use host::point;
#[cfg(not(target_os = "none"))]
pub use host::{Life, Slip, outside, slip};
#[cfg(target_os = "none")]
use kestrel_domain::Kept;

/// Whether the calling code is a driver's in a domain of its own. Cheaper
/// than asking for the [`Life`].
pub fn is_isolated() -> bool {
    #[cfg(target_os = "none")]
    return kestrel_core::mm::current_heap_id().is_some();
    #[cfg(not(target_os = "none"))]
    false
}

/// Keeps what a life has while the kernel looks at it (`Life::hold`).
#[cfg(target_os = "none")]
pub(crate) type Hold = kestrel_domain::Hold;
#[cfg(not(target_os = "none"))]
pub(crate) type Hold = ();

/// A value that a driver lends to the kernel, which looks at it by running
/// code in the driver's domain. Cloned freely; good for nothing once the
/// driver has let go of the value or is gone.
pub struct Visit<T: Send + Sync + 'static> {
    life: Option<Life>,
    view: View<T>,
}

impl<T: Send + Sync + 'static> Clone for Visit<T> {
    fn clone(&self) -> Self {
        Visit {
            life: self.life.clone(),
            view: self.view.clone(),
        }
    }
}

impl<T: Send + Sync + 'static> Visit<T> {
    /// A way to look at `value`, which the calling context lends.
    pub fn to(value: &Loaned<T>) -> Visit<T> {
        Visit {
            life: Life::current(),
            view: value.view(),
        }
    }

    /// The same from outside, for a `value` made in `life`.
    pub(crate) fn within(life: Option<Life>, value: &Loaned<T>) -> Visit<T> {
        Visit {
            life,
            view: value.view(),
        }
    }

    /// The life the value is in, if it is in a domain's.
    pub fn life(&self) -> Option<&Life> {
        self.life.as_ref()
    }

    /// Run `action` on the value, inside the domain it was lent from.
    /// `None` if it is gone, or if the driver failed meanwhile. What it gives
    /// is `Copy`: memory it allocates is the domain's, and goes with it.
    pub fn visit<R: Copy + 'static>(
        &self,
        action: impl FnOnce(&T) -> R + Send + 'static,
    ) -> Option<R> {
        match &self.life {
            None => self.view.try_with(action),
            Some(life) => {
                let view = self.view.clone();
                life.call(move || view.try_with(action)).ok().flatten()
            }
        }
    }
}

/// Lend `value` to the kernel from the calling context.
pub fn lend<T: Send + Sync + 'static>(value: T) -> Result<Loaned<T>> {
    Loaned::try_new(value).map_err(|_| ENOMEM)
}

/// A value made in a domain that the kernel holds: a driver's binding in
/// the list of its bus. It is used and dropped inside the life it was made
/// in, and forgotten if that is over, as what it leads to is gone then.
pub struct Held<T: Send + 'static> {
    life: Option<Life>,
    value: Option<T>,
}

impl<T: Send + 'static> Held<T> {
    /// Hold `value`, which was made in `life`.
    pub fn new(value: T, life: Option<Life>) -> Held<T> {
        Held {
            life,
            value: Some(value),
        }
    }

    /// The life it was made in.
    pub fn life(&self) -> Option<&Life> {
        self.life.as_ref()
    }

    /// The value as it is. What it leads to may be looked at only while
    /// its life has not ended, and that is the caller's to know.
    pub fn get(&self) -> &T {
        self.value.as_ref().expect("held until it is consumed")
    }

    /// Give the value to `action`, which runs inside its life; `None` if
    /// that is over or the driver fails in it.
    pub fn enter<R>(mut self, action: impl FnOnce(T) -> R + Send + 'static) -> Option<R> {
        let value = self.value.take()?;
        match &self.life {
            None => Some(action(value)),
            Some(life) => life.call(move || action(value)).ok(),
        }
    }

    /// Let go of the value without running its destructor.
    pub fn forget(mut self) {
        core::mem::forget(self.value.take());
    }
}

impl<T: Send + 'static> Drop for Held<T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take()
            && let Some(life) = &self.life
        {
            // Refused, the closure is forgotten with the value in it.
            let _ = life.call(move || drop(value));
        }
    }
}

/// An object of the kernel's that a driver uses and owns: it is dropped
/// when this is, or, when a fault takes this away, with the driver's life.
pub enum Owned<T: Send + Sync + 'static> {
    /// The driver runs in the kernel proper.
    Direct(T),
    /// The driver's life owns it.
    Kept(Kept<T>),
}

impl<T: Send + Sync + 'static> Owned<T> {
    /// Have `make` make an object, as the kernel ([`outside`]), and make
    /// the calling context its owner before that can fail.
    pub fn make(make: impl FnOnce() -> Result<T>) -> Result<Owned<T>> {
        let life = Life::current();
        outside(|| {
            let value = make()?;
            match &life {
                None => Ok(Owned::Direct(value)),
                Some(life) => life.keep(value).map(Owned::Kept).ok_or(ENOMEM),
            }
        })
    }

    /// Run `action` on the object, as the kernel. `None` if it is gone,
    /// which a driver whose life is over may see on its way out.
    pub fn with<R>(&self, action: impl FnOnce(&T) -> R) -> Option<R> {
        match self {
            Owned::Direct(value) => Some(action(value)),
            Owned::Kept(value) => value.with(action),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering};
    use rust_alloc::sync::Arc;

    #[test]
    fn without_a_domain_everything_is_direct() {
        let value = Arc::new(AtomicU32::new(1));
        let lent = lend(value.clone()).unwrap();
        let visit = Visit::to(&lent);
        assert_eq!(visit.visit(|v| v.fetch_add(1, Ordering::Relaxed)), Some(1));
        assert!(visit.life().is_none());
        drop(lent);
        assert_eq!(visit.visit(|v| v.load(Ordering::Relaxed)), None);

        let held = Held::new(value.clone(), None);
        assert_eq!(held.get().load(Ordering::Relaxed), 2);
        assert_eq!(held.enter(|v| v.load(Ordering::Relaxed)), Some(2));
        drop(Held::new(value.clone(), None));
        assert_eq!(Arc::strong_count(&value), 1);
        Held::new(value.clone(), None).forget();
        assert_eq!(Arc::strong_count(&value), 2);

        let owned = Owned::make(|| Ok(value.clone())).unwrap();
        assert_eq!(owned.with(|v| v.load(Ordering::Relaxed)), Some(2));
        drop(owned);
        assert_eq!(Arc::strong_count(&value), 2);
    }
}
