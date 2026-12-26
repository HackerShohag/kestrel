// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What the PHY drivers share: their registers behind a trait, so that
//! host tests can simulate them, and supplies switched together.

use alloc::vec::Vec;

use kernel::io::Io;
use kernel::io::mem::DevresIoMem;
use kernel::prelude::*;
use kernel::regulator::{Disabled, Enabled, Regulator};

/// The registers of a PHY, as its driver maps them. Accesses fail once
/// the driver is unbound.
pub trait Regs: Send + Sync {
    fn readl(&self, offset: usize) -> Result<u32>;
    fn writel(&self, value: u32, offset: usize) -> Result;

    /// Set the bits `mask` to those of `value`, and make sure that the
    /// write has gone out.
    fn write_mask(&self, offset: usize, value: u32, mask: u32) -> Result {
        let old = self.readl(offset)?;
        self.writel(old & !mask | value & mask, offset)?;
        self.readl(offset).map(|_| ())
    }

    fn setbits(&self, offset: usize, bits: u32) -> Result {
        self.write_mask(offset, bits, bits)
    }

    fn clrbits(&self, offset: usize, bits: u32) -> Result {
        self.write_mask(offset, 0, bits)
    }
}

/// A PHY's `SIZE` bytes of registers, mapped.
pub(crate) struct MmioRegs<const SIZE: usize>(pub(crate) DevresIoMem<SIZE>);

impl<const SIZE: usize> Regs for MmioRegs<SIZE> {
    fn readl(&self, offset: usize) -> Result<u32> {
        let io = self.0.try_access().ok_or(ENODEV)?;
        (&*io).try_read32(offset)
    }

    fn writel(&self, value: u32, offset: usize) -> Result {
        let io = self.0.try_access().ok_or(ENODEV)?;
        (&*io).try_write32(value, offset)
    }
}

/// A supply, on or off (the handle changes type when it is switched).
pub(crate) enum Supply {
    Off(Regulator<Disabled>),
    On(Regulator<Enabled>),
}

/// Linux's `regulator_bulk_enable`: all on, or none of those this turned
/// on.
pub(crate) fn bulk_enable(supplies: &mut [Option<Supply>]) -> Result {
    for index in 0..supplies.len() {
        let result = match supplies[index].take() {
            Some(Supply::Off(regulator)) => match regulator.try_into_enabled() {
                Ok(on) => {
                    supplies[index] = Some(Supply::On(on));
                    Ok(())
                }
                Err(error) => {
                    supplies[index] = Some(Supply::Off(error.regulator));
                    Err(error.error)
                }
            },
            other => {
                supplies[index] = other;
                Ok(())
            }
        };
        if let Err(error) = result {
            bulk_disable(&mut supplies[..index]);
            return Err(error);
        }
    }
    Ok(())
}

/// Linux's `regulator_bulk_disable`.
pub(crate) fn bulk_disable(supplies: &mut [Option<Supply>]) {
    for supply in supplies.iter_mut().rev() {
        *supply = match supply.take() {
            Some(Supply::On(regulator)) => match regulator.try_into_disabled() {
                Ok(off) => Some(Supply::Off(off)),
                Err(error) => Some(Supply::On(error.regulator)),
            },
            other => other,
        };
    }
}

/// Supplies that are off, as [`bulk_enable`] takes them.
pub(crate) fn supplies(vregs: Vec<Regulator<Disabled>>) -> Vec<Option<Supply>> {
    vregs
        .into_iter()
        .map(|vreg| Some(Supply::Off(vreg)))
        .collect()
}
