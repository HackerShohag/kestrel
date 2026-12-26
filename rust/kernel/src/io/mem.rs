// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Mapping a device's memory-mapped registers.

use core::marker::PhantomData;

use crate::device::{Bound, Device};
use crate::devres::Devres;
use crate::error::{EINVAL, Result};
use crate::io::{Io, RawIo, Resource};

/// A request to map one of a bound device's register ranges.
pub struct IoRequest<'a> {
    device: &'a Device<Bound>,
    resource: &'a Resource,
}

impl<'a> IoRequest<'a> {
    pub(crate) fn new(device: &'a Device<Bound>, resource: &'a Resource) -> IoRequest<'a> {
        IoRequest { device, resource }
    }

    /// Map the range, which must hold at least `SIZE` bytes.
    pub fn iomap_sized<const SIZE: usize>(self) -> Result<IoMem<'a, SIZE>> {
        IoMem::ioremap(self.device, self.resource)
    }

    /// Map the range for this driver alone. Kestrel's claims are always
    /// exclusive, so this is [`iomap_sized`](IoRequest::iomap_sized).
    pub fn iomap_exclusive_sized<const SIZE: usize>(self) -> Result<ExclusiveIoMem<'a, SIZE>> {
        self.iomap_sized()
    }

    /// Map the range, whatever its size.
    pub fn iomap(self) -> Result<IoMem<'a>> {
        self.iomap_sized::<0>()
    }

    /// Map a range of memory (not registers) that the machine's memory map
    /// reserves so that writes to it are gathered (`ioremap_wc`; Kestrel's,
    /// Linux's Rust crate has none). `EINVAL` for anything else.
    pub fn iomap_wc(self) -> Result<IoMem<'a>> {
        let size = usize::try_from(self.resource.size())?;
        Ok(IoMem {
            raw: RawIo::claim_wc(self.resource.start(), size)?,
            dev: (**self.device).clone(),
            _bound: PhantomData,
        })
    }

    /// Map the range for this driver alone.
    pub fn iomap_exclusive(self) -> Result<ExclusiveIoMem<'a, 0>> {
        self.iomap_sized::<0>()
    }
}

/// Mapped registers, good while the device is bound (`'a`). At least
/// `SIZE` bytes long.
pub struct IoMem<'a, const SIZE: usize = 0> {
    raw: RawIo,
    dev: Device,
    _bound: PhantomData<&'a ()>,
}

/// The same as [`IoMem`]: claims are exclusive anyway.
pub type ExclusiveIoMem<'a, const SIZE: usize> = IoMem<'a, SIZE>;

/// Mapped registers that outlive the borrow of the device, checked on
/// each access instead.
pub type DevresIoMem<const SIZE: usize = 0> = Devres<IoMem<'static, SIZE>>;

/// See [`DevresIoMem`].
pub type DevresExclusiveIoMem<const SIZE: usize> = Devres<IoMem<'static, SIZE>>;

impl<'a, const SIZE: usize> IoMem<'a, SIZE> {
    fn ioremap(dev: &'a Device<Bound>, resource: &Resource) -> Result<IoMem<'a, SIZE>> {
        let size = usize::try_from(resource.size())?;
        if size == 0 || size < SIZE {
            return Err(EINVAL);
        }
        Ok(IoMem {
            raw: RawIo::claim(resource.start(), size)?,
            dev: (**dev).clone(),
            _bound: PhantomData,
        })
    }

    /// Keep the mapping beyond the device borrow, as a device resource.
    pub fn into_devres(self) -> Result<DevresIoMem<SIZE>> {
        let dev = self.dev.clone();
        let mapping = IoMem::<'static, SIZE> {
            raw: self.raw,
            dev: self.dev,
            _bound: PhantomData,
        };
        // The mapping was made from a bound device; it stays valid for
        // the binding that is current now.
        Devres::from_current(&dev, mapping)
    }

    /// The size of the range in bytes.
    pub fn maxsize(&self) -> usize {
        self.raw.len()
    }
}

impl<'a, const SIZE: usize> Io<'a> for &'a IoMem<'_, SIZE> {
    fn size(self) -> usize {
        self.raw.len()
    }

    fn raw(self) -> &'a RawIo {
        &self.raw
    }
}
