// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! I/O ports, for the devices of PCs that are reached through them (the
//! CMOS clock, for example). Linux's Rust crate has no port API yet; this
//! one is Kestrel's, shaped like the memory one: a bound device's port
//! range is claimed from the core, read and written by offset, and
//! released when the handle is dropped. Only x86 has ports; elsewhere a
//! claim fails with `ENODEV`.

use core::marker::PhantomData;

use crate::device::{Bound, Device};
use crate::error::{EINVAL, Result};
use crate::io::Resource;

/// A claimed range of I/O ports, good while the device is bound (`'a`).
pub struct PortIo<'a> {
    #[cfg(all(target_os = "none", target_arch = "x86_64"))]
    ports: kestrel_core::io::IoPort,
    #[cfg(not(target_os = "none"))]
    ports: super::fake::Claim,
    // No ports on other architectures: never made there.
    #[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
    ports: (),
    len: usize,
    dev: Device,
    _bound: PhantomData<&'a ()>,
}

impl<'a> PortIo<'a> {
    /// Claim the ports of `resource`, an I/O port resource of `dev`.
    pub(crate) fn claim(dev: &'a Device<Bound>, resource: &Resource) -> Result<PortIo<'a>> {
        if !resource
            .flags()
            .contains(super::resource::Flags::IORESOURCE_IO)
        {
            return Err(EINVAL);
        }
        let len = usize::try_from(resource.size())?;
        #[cfg(all(target_os = "none", target_arch = "x86_64"))]
        {
            let base = u16::try_from(resource.start())?;
            let len16 = u16::try_from(len)?;
            let ports =
                kestrel_core::io::IoPort::claim(base, len16).map_err(|error| match error {
                    kestrel_core::io::IoError::Busy => crate::error::EBUSY,
                    _ => EINVAL,
                })?;
            Ok(PortIo {
                ports,
                len,
                dev: (**dev).clone(),
                _bound: PhantomData,
            })
        }
        #[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
        {
            let _ = (len, dev);
            Err(crate::error::ENODEV)
        }
        #[cfg(not(target_os = "none"))]
        {
            let start = usize::try_from(resource.start())?;
            Ok(PortIo {
                ports: super::fake::claim_ports(start, len)?,
                len,
                dev: (**dev).clone(),
                _bound: PhantomData,
            })
        }
    }

    /// Keep the ports beyond the device borrow, as a device resource.
    pub fn into_devres(self) -> Result<crate::devres::Devres<PortIo<'static>>> {
        let dev = self.dev.clone();
        let ports = PortIo::<'static> {
            ports: self.ports,
            len: self.len,
            dev: self.dev,
            _bound: PhantomData,
        };
        crate::devres::Devres::from_current(&dev, ports)
    }

    /// How many ports.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the range is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Read the byte at port `offset` (Linux's `inb`). Panics outside the
    /// range.
    pub fn inb(&self, offset: usize) -> u8 {
        assert!(offset < self.len, "port offset outside the claimed range");
        #[cfg(all(target_os = "none", target_arch = "x86_64"))]
        return self.ports.read8(offset as u16);
        #[cfg(not(target_os = "none"))]
        return self.ports.read8(offset);
        #[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
        unreachable!("no ports are claimed here")
    }

    /// Write a byte to port `offset` (Linux's `outb`, value first).
    pub fn outb(&self, value: u8, offset: usize) {
        assert!(offset < self.len, "port offset outside the claimed range");
        #[cfg(all(target_os = "none", target_arch = "x86_64"))]
        self.ports.write8(offset as u16, value);
        #[cfg(not(target_os = "none"))]
        self.ports.write8(offset, value);
        #[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
        let _ = value;
    }
}
