// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Device resources: values that are only good while the device's driver
//! is bound.
//!
//! A [`Devres`] remembers the binding it was made under. Once the driver
//! is unbound, it refuses access, so nothing reaches a device through a
//! resource of a driver that is gone. In Linux the value itself is also
//! dropped at unbind; here it lives until the `Devres` is dropped, which
//! is safe because Kestrel's core keeps every device handle sound on its
//! own (a register claim, for example, stays the driver's until it is
//! dropped).

use crate::device::{Bound, Device};
use crate::error::{EINVAL, ENXIO, Error, Result};
use crate::init::PinInit;
use crate::revocable::RevocableGuard;

/// A value tied to a bound device.
pub struct Devres<T: Send> {
    dev: Device,
    binding: u64,
    data: T,
}

impl<T: Send> Devres<T> {
    /// Tie what `data` makes to `dev`'s current binding.
    pub fn new<E>(dev: &Device<Bound>, data: impl PinInit<T, E>) -> Result<Devres<T>>
    where
        Error: From<E>,
    {
        Ok(Devres {
            dev: (**dev).clone(),
            binding: dev.binding(),
            data: data.__pinned_init()?,
        })
    }

    /// Tie `data` to the binding `dev` currently has; `ENXIO` if no driver
    /// is bound.
    pub(crate) fn from_current(dev: &Device, data: T) -> Result<Devres<T>> {
        let binding = dev.inner_arc().binding().ok_or(ENXIO)?;
        Ok(Devres {
            dev: dev.clone(),
            binding,
            data,
        })
    }

    /// The device it belongs to.
    pub fn device(&self) -> &Device {
        &self.dev
    }

    fn valid(&self) -> bool {
        self.dev.inner_arc().binding() == Some(self.binding)
    }

    /// The value, for code that proves with `dev` that the device is
    /// bound. `EINVAL` for another device, `ENXIO` if it is a later
    /// binding of the same device.
    pub fn access<'a>(&'a self, dev: &'a Device<Bound>) -> Result<&'a T> {
        if !self.dev.is_same(dev) {
            return Err(EINVAL);
        }
        if !self.valid() {
            return Err(ENXIO);
        }
        Ok(&self.data)
    }

    /// The value, unless the driver it belonged to was unbound.
    pub fn try_access(&self) -> Option<RevocableGuard<'_, T>> {
        self.valid().then(|| RevocableGuard::borrowed(&self.data))
    }

    /// Run `f` on the value, unless the driver it belonged to was unbound.
    pub fn try_access_with<R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        self.try_access().map(|value| f(&value))
    }
}

/// Keep `data` until `dev`'s driver is unbound, then drop it.
pub fn register<T: Send + 'static, E>(
    dev: &Device<Bound>,
    data: impl PinInit<T, E>,
    _flags: crate::alloc::Flags,
) -> Result
where
    Error: From<E>,
{
    let data = data.__pinned_init()?;
    dev.inner_arc().keep(rust_alloc::boxed::Box::new(data));
    Ok(())
}
