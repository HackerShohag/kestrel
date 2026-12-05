// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2013, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/clk/qcom/reset.c and reset.h
// (GPL-2.0-only), onto kestrel-rfl.

//! The block resets of Qualcomm clock controllers.

use kernel::prelude::*;
use kernel::regmap::Regmap;
use kernel::reset::ResetOps;
use kernel::time::Delta;
use kernel::time::delay::fsleep;

/// One reset line, Linux's `struct qcom_reset_map`: a bit (or a mask) of
/// a register, and how long a pulse lasts.
#[derive(Clone, Copy, Debug)]
pub struct QcomResetMap {
    pub reg: u32,
    pub bit: u8,
    pub udelay: u16,
    pub bitmask: u32,
}

impl QcomResetMap {
    /// Bit `bit` of `reg`.
    pub const fn new(reg: u32, bit: u8) -> QcomResetMap {
        QcomResetMap {
            reg,
            bit,
            udelay: 0,
            bitmask: 0,
        }
    }
}

/// A controller's resets, Linux's `struct qcom_reset_controller`.
pub struct QcomReset {
    pub regmap: Regmap,
    pub reset_map: &'static [QcomResetMap],
}

impl QcomReset {
    fn set_assert(&self, id: u64, assert: bool) -> Result {
        let map = self.reset_map.get(id as usize).ok_or(EINVAL)?;
        let mask = if map.bitmask != 0 {
            map.bitmask
        } else {
            1 << map.bit
        };
        self.regmap
            .update_bits(map.reg, mask, if assert { mask } else { 0 })?;
        // Read back the register to ensure write completion, ignore the
        // value.
        let _ = self.regmap.read(map.reg);
        Ok(())
    }
}

impl ResetOps for QcomReset {
    fn reset(&self, id: u64) -> Result {
        self.assert(id)?;
        // Use 1 us as default.
        let delay = self.reset_map.get(id as usize).map_or(0, |map| map.udelay);
        fsleep(Delta::from_micros(i64::from(if delay == 0 {
            1
        } else {
            delay
        })));
        self.deassert(id)
    }

    fn assert(&self, id: u64) -> Result {
        self.set_assert(id, true)
    }

    fn deassert(&self, id: u64) -> Result {
        self.set_assert(id, false)
    }
}
