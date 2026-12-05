// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Register maps: Linux's `regmap` API over memory-mapped registers.
//!
//! Many Linux drivers (Qualcomm's clock controllers, most PMIC drivers)
//! reach their registers through a `struct regmap` rather than directly,
//! so that the same code works over MMIO, I2C or SPMI. Linux's Rust crate
//! has no regmap yet; this one is Kestrel's, shaped like the C API that
//! such drivers call: [`Regmap::read`], [`write`](Regmap::write),
//! [`update_bits`](Regmap::update_bits) and the rest, on 32-bit
//! registers. It is backed by memory-mapped registers for now; a bus
//! backend (SPMI, I2C) implements [`RegmapBus`].
//!
//! The map is shared (`Clone`): a clock controller hands it to each of
//! its clocks, as Linux's clocks hold a pointer to it.

use rust_alloc::sync::Arc;

use crate::devres::Devres;
use crate::error::{EINVAL, ENXIO, ETIMEDOUT, Result};
use crate::io::Io;
use crate::io::mem::IoMem;
use crate::time::delay::{fsleep, udelay};
use crate::time::{Delta, Instant, Monotonic};

/// How a register map reaches its registers.
pub trait RegmapBus: Send + Sync + 'static {
    /// Read register `reg`.
    fn reg_read(&self, reg: u32) -> Result<u32>;
    /// Write `value` to register `reg`.
    fn reg_write(&self, reg: u32, value: u32) -> Result;
}

/// Memory-mapped registers, as Linux's `regmap_init_mmio` maps them: a
/// register's number is its byte offset.
pub struct Mmio {
    regs: Devres<IoMem<'static>>,
    max_register: u32,
}

impl RegmapBus for Mmio {
    fn reg_read(&self, reg: u32) -> Result<u32> {
        if reg > self.max_register || !reg.is_multiple_of(4) {
            return Err(EINVAL);
        }
        let regs = self.regs.try_access().ok_or(ENXIO)?;
        Ok((&*regs).read32(reg as usize))
    }

    fn reg_write(&self, reg: u32, value: u32) -> Result {
        if reg > self.max_register || !reg.is_multiple_of(4) {
            return Err(EINVAL);
        }
        let regs = self.regs.try_access().ok_or(ENXIO)?;
        (&*regs).write32(value, reg as usize);
        Ok(())
    }
}

/// A register map.
#[derive(Clone)]
pub struct Regmap {
    bus: Arc<dyn RegmapBus>,
}

impl Regmap {
    /// A map over memory-mapped registers, Linux's `devm_regmap_init_mmio`:
    /// registers 0 to `max_register`, four bytes apart.
    pub fn init_mmio(regs: Devres<IoMem<'static>>, max_register: u32) -> Regmap {
        Regmap {
            bus: Arc::new(Mmio { regs, max_register }),
        }
    }

    /// A map over another way of reaching registers.
    pub fn init(bus: Arc<dyn RegmapBus>) -> Regmap {
        Regmap { bus }
    }

    /// Read register `reg`.
    pub fn read(&self, reg: u32) -> Result<u32> {
        self.bus.reg_read(reg)
    }

    /// Write `value` to register `reg`.
    pub fn write(&self, reg: u32, value: u32) -> Result {
        self.bus.reg_write(reg, value)
    }

    /// Set the bits of `mask` in register `reg` to those of `value`,
    /// writing only if that changes the register.
    pub fn update_bits(&self, reg: u32, mask: u32, value: u32) -> Result {
        let old = self.read(reg)?;
        let new = (old & !mask) | (value & mask);
        if new != old {
            self.write(reg, new)?;
        }
        Ok(())
    }

    /// Set the bits of `bits` in register `reg`.
    pub fn set_bits(&self, reg: u32, bits: u32) -> Result {
        self.update_bits(reg, bits, bits)
    }

    /// Clear the bits of `bits` in register `reg`.
    pub fn clear_bits(&self, reg: u32, bits: u32) -> Result {
        self.update_bits(reg, bits, 0)
    }

    /// Set or clear the bits of `bits` in register `reg`.
    pub fn assign_bits(&self, reg: u32, bits: u32, value: bool) -> Result {
        if value {
            self.set_bits(reg, bits)
        } else {
            self.clear_bits(reg, bits)
        }
    }

    /// Read register `reg` until `cond` holds for its value, sleeping
    /// `sleep` between reads, for at most `timeout`: Linux's
    /// `regmap_read_poll_timeout`. The value, or `ETIMEDOUT`.
    pub fn read_poll_timeout(
        &self,
        reg: u32,
        mut cond: impl FnMut(u32) -> bool,
        sleep: Delta,
        timeout: Delta,
    ) -> Result<u32> {
        let start = Instant::<Monotonic>::now();
        loop {
            let value = self.read(reg)?;
            if cond(value) {
                return Ok(value);
            }
            if start.elapsed() > timeout {
                let value = self.read(reg)?;
                return if cond(value) {
                    Ok(value)
                } else {
                    Err(ETIMEDOUT)
                };
            }
            if sleep.is_zero() {
                udelay(Delta::from_micros(1));
            } else {
                fsleep(sleep);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::SpinLock;
    use rust_alloc::collections::BTreeMap;

    /// Registers in a map, for the test.
    struct Memory(SpinLock<BTreeMap<u32, u32>>);

    impl RegmapBus for Memory {
        fn reg_read(&self, reg: u32) -> Result<u32> {
            Ok(*self.0.lock().get(&reg).unwrap_or(&0))
        }
        fn reg_write(&self, reg: u32, value: u32) -> Result {
            self.0.lock().insert(reg, value);
            Ok(())
        }
    }

    #[test]
    fn bits_are_updated_in_place() {
        let map = Regmap::init(Arc::new(Memory(SpinLock::__new(BTreeMap::new()))));
        map.write(0x10, 0xf0f0).unwrap();
        map.update_bits(0x10, 0xff, 0x0a).unwrap();
        assert_eq!(map.read(0x10), Ok(0xf00a));
        map.set_bits(0x10, 1 << 31).unwrap();
        map.clear_bits(0x10, 0xf000).unwrap();
        assert_eq!(map.read(0x10), Ok(0x8000_000a));
        map.assign_bits(0x14, 3, true).unwrap();
        assert_eq!(map.read(0x14), Ok(3));
        assert_eq!(
            map.read_poll_timeout(0x14, |v| v == 3, Delta::ZERO, Delta::from_millis(1)),
            Ok(3)
        );
        assert_eq!(
            map.read_poll_timeout(
                0x14,
                |v| v == 4,
                Delta::from_micros(10),
                Delta::from_millis(1)
            ),
            Err(ETIMEDOUT)
        );
    }
}
