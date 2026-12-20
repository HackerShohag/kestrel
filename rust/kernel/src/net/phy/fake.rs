// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Simulated MDIO buses and PHYs, for host tests of PHY drivers.
//!
//! A [`Bus`] holds a [`Model`] at each address it has one, and records
//! every access. [`C22Phy`] is a copper PHY as IEEE 802.3 Clause 22
//! describes it: `BMCR_RESET` clears itself, a restarted autonegotiation
//! completes at once against the link partner the test plugs in, and the
//! link bit of `BMSR` latches low. [`C45Phy`] is a register file per MMD
//! with identifiers, for Clause 45 PHYs whose behaviour a test adds.

use rust_alloc::collections::BTreeMap;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use kestrel_core::sync::SpinLock;

use super::mdio::MiiBus;
use crate::error::Result;
use crate::uapi::*;

/// What a simulated PHY answers.
pub trait Model: Send + Sync {
    fn read(&self, _regnum: u8) -> u16 {
        0xffff
    }
    fn write(&self, _regnum: u8, _val: u16) {}
    fn read_c45(&self, _devad: u8, _regnum: u16) -> u16 {
        0xffff
    }
    fn write_c45(&self, _devad: u8, _regnum: u16, _val: u16) {}
}

/// One access to a simulated bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read {
        addr: u8,
        regnum: u8,
    },
    Write {
        addr: u8,
        regnum: u8,
        val: u16,
    },
    ReadC45 {
        addr: u8,
        devad: u8,
        regnum: u16,
    },
    WriteC45 {
        addr: u8,
        devad: u8,
        regnum: u16,
        val: u16,
    },
}

/// A simulated MDIO bus.
pub struct Bus {
    models: SpinLock<BTreeMap<u8, Arc<dyn Model>>>,
    c45: bool,
    log: SpinLock<Vec<Access>>,
}

impl Bus {
    /// A bus with nothing on it; `c45` if it speaks Clause 45.
    pub fn new(c45: bool) -> Arc<Bus> {
        Arc::new(Bus {
            models: SpinLock::new(BTreeMap::new()),
            c45,
            log: SpinLock::new(Vec::new()),
        })
    }

    /// Put `model` at `addr`.
    pub fn attach(&self, addr: u8, model: Arc<dyn Model>) {
        self.models.lock().insert(addr, model);
    }

    fn model(&self, addr: u8) -> Option<Arc<dyn Model>> {
        self.models.lock().get(&addr).cloned()
    }

    /// The accesses since last asked.
    pub fn take_log(&self) -> Vec<Access> {
        core::mem::take(&mut *self.log.lock())
    }
}

impl MiiBus for Bus {
    fn read(&self, addr: u8, regnum: u8) -> Result<u16> {
        self.log.lock().push(Access::Read { addr, regnum });
        Ok(self.model(addr).map_or(0xffff, |model| model.read(regnum)))
    }

    fn write(&self, addr: u8, regnum: u8, val: u16) -> Result {
        self.log.lock().push(Access::Write { addr, regnum, val });
        if let Some(model) = self.model(addr) {
            model.write(regnum, val);
        }
        Ok(())
    }

    fn has_c45(&self) -> bool {
        self.c45
    }

    fn read_c45(&self, addr: u8, devad: u8, regnum: u16) -> Result<u16> {
        self.log.lock().push(Access::ReadC45 {
            addr,
            devad,
            regnum,
        });
        Ok(self
            .model(addr)
            .map_or(0xffff, |model| model.read_c45(devad, regnum)))
    }

    fn write_c45(&self, addr: u8, devad: u8, regnum: u16, val: u16) -> Result {
        self.log.lock().push(Access::WriteC45 {
            addr,
            devad,
            regnum,
            val,
        });
        if let Some(model) = self.model(addr) {
            model.write_c45(devad, regnum, val);
        }
        Ok(())
    }
}

struct C22State {
    regs: [u16; 32],
    /// What the link partner advertises (`LPA` once negotiated), if one
    /// is plugged in.
    partner: Option<u16>,
    /// The link dropped since `BMSR` was last read.
    lost: bool,
    /// MMD registers reached through `MMD_CTRL` and `MMD_DATA`.
    mmd: BTreeMap<(u8, u16), u16>,
    mmd_select: (u8, u16, bool),
}

/// A Clause 22 copper PHY: 10 and 100 Mb/s, both duplexes, autonegotiation.
pub struct C22Phy(SpinLock<C22State>);

impl C22Phy {
    /// A PHY with identifier `id`, its link partner unplugged.
    pub fn new(id: u32) -> Arc<C22Phy> {
        let mut regs = [0u16; 32];
        regs[MII_BMCR as usize] = (BMCR_ANENABLE | BMCR_SPEED100 | BMCR_FULLDPLX) as u16;
        regs[MII_BMSR as usize] = (BMSR_100FULL
            | BMSR_100HALF
            | BMSR_10FULL
            | BMSR_10HALF
            | BMSR_ANEGCAPABLE
            | BMSR_ERCAP) as u16;
        regs[MII_PHYSID1 as usize] = (id >> 16) as u16;
        regs[MII_PHYSID2 as usize] = id as u16;
        regs[MII_ADVERTISE as usize] = (ADVERTISE_ALL | ADVERTISE_CSMA) as u16;
        Arc::new(C22Phy(SpinLock::new(C22State {
            regs,
            partner: None,
            lost: false,
            mmd: BTreeMap::new(),
            mmd_select: (0, 0, false),
        })))
    }

    /// Plug in a link partner advertising `lpa` (`LPA_*`, with
    /// `LPA_LPACK`); autonegotiation completes when next restarted, or
    /// now if it already runs.
    pub fn plug(&self, lpa: u16) {
        let mut state = self.0.lock();
        state.partner = Some(lpa);
        Self::negotiate(&mut state);
    }

    /// Unplug the link partner: the link goes down, latched.
    pub fn unplug(&self) {
        let mut state = self.0.lock();
        state.partner = None;
        state.lost = true;
        state.regs[MII_BMSR as usize] &= !((BMSR_LSTATUS | BMSR_ANEGCOMPLETE) as u16);
        state.regs[MII_LPA as usize] = 0;
    }

    /// Set register `regnum` as the PHY would.
    pub fn set(&self, regnum: u32, val: u16) {
        self.0.lock().regs[regnum as usize] = val;
    }

    /// Register `regnum`, without side effects.
    pub fn get(&self, regnum: u32) -> u16 {
        self.0.lock().regs[regnum as usize]
    }

    /// MMD register `regnum` of `devad`, reached indirectly.
    pub fn mmd(&self, devad: u8, regnum: u16) -> u16 {
        self.0
            .lock()
            .mmd
            .get(&(devad, regnum))
            .copied()
            .unwrap_or(0)
    }

    fn negotiate(state: &mut C22State) {
        let bmcr = u32::from(state.regs[MII_BMCR as usize]);
        let Some(partner) = state.partner else {
            return;
        };
        if bmcr & BMCR_PDOWN != 0 {
            return;
        }
        let bmsr = &mut state.regs[MII_BMSR as usize];
        if bmcr & BMCR_ANENABLE != 0 {
            *bmsr |= (BMSR_LSTATUS | BMSR_ANEGCOMPLETE) as u16;
            state.regs[MII_LPA as usize] = partner;
        } else {
            *bmsr |= BMSR_LSTATUS as u16;
        }
    }
}

impl Model for C22Phy {
    fn read(&self, regnum: u8) -> u16 {
        let mut state = self.0.lock();
        let regnum = u32::from(regnum);
        if regnum == MII_MMD_DATA {
            let (devad, reg, data) = state.mmd_select;
            if data {
                return state.mmd.get(&(devad, reg)).copied().unwrap_or(0);
            }
        }
        let value = state.regs[regnum as usize];
        if regnum == MII_BMSR && state.lost {
            // Latched low: read once low, then as it is.
            state.lost = false;
            return value & !(BMSR_LSTATUS as u16);
        }
        value
    }

    fn write(&self, regnum: u8, val: u16) {
        let mut state = self.0.lock();
        let regnum = u32::from(regnum);
        match regnum {
            MII_BMCR => {
                let val = u32::from(val);
                if val & BMCR_RESET != 0 {
                    // Reset: the defaults, and done at once.
                    state.regs[MII_BMCR as usize] =
                        (BMCR_ANENABLE | BMCR_SPEED100 | BMCR_FULLDPLX) as u16;
                    state.regs[MII_BMSR as usize] &= !((BMSR_LSTATUS | BMSR_ANEGCOMPLETE) as u16);
                    return;
                }
                let was = u32::from(state.regs[MII_BMCR as usize]);
                state.regs[MII_BMCR as usize] = (val & !BMCR_ANRESTART) as u16;
                if val & BMCR_PDOWN != 0 {
                    state.regs[MII_BMSR as usize] &= !((BMSR_LSTATUS | BMSR_ANEGCOMPLETE) as u16);
                } else if val & BMCR_ANRESTART != 0
                    || (was & BMCR_PDOWN != 0)
                    || val & BMCR_ANENABLE == 0
                {
                    Self::negotiate(&mut state);
                }
            }
            MII_MMD_CTRL => {
                let data = u32::from(val) & MII_MMD_CTRL_NOINCR != 0;
                state.mmd_select.0 = (u32::from(val) & 0x1f) as u8;
                state.mmd_select.2 = data;
            }
            MII_MMD_DATA => {
                let (devad, reg, data) = state.mmd_select;
                if data {
                    state.mmd.insert((devad, reg), val);
                } else {
                    state.mmd_select.1 = val;
                }
            }
            MII_BMSR | MII_PHYSID1 | MII_PHYSID2 | MII_LPA => {}
            _ => state.regs[regnum as usize] = val,
        }
    }
}

/// A Clause 45 PHY: registers per MMD, with its devices-in-package
/// lists and identifiers in each present MMD.
pub struct C45Phy(SpinLock<BTreeMap<(u8, u16), u16>>);

impl C45Phy {
    /// A PHY whose MMDs `mmds` (a bit for each) all have identifier
    /// `id`.
    pub fn new(id: u32, mmds: u32) -> Arc<C45Phy> {
        let mut regs = BTreeMap::new();
        for devad in 1..32u8 {
            if mmds & (1 << devad) == 0 {
                continue;
            }
            regs.insert((devad, MII_PHYSID1 as u16), (id >> 16) as u16);
            regs.insert((devad, MII_PHYSID2 as u16), id as u16);
            regs.insert((devad, MDIO_DEVS1 as u16), mmds as u16);
            regs.insert((devad, MDIO_DEVS2 as u16), (mmds >> 16) as u16);
            regs.insert((devad, MDIO_STAT2 as u16), MDIO_STAT2_DEVPRST_VAL as u16);
        }
        Arc::new(C45Phy(SpinLock::new(regs)))
    }

    pub fn set(&self, devad: u32, regnum: u32, val: u16) {
        self.0.lock().insert((devad as u8, regnum as u16), val);
    }

    pub fn get(&self, devad: u32, regnum: u32) -> u16 {
        self.0
            .lock()
            .get(&(devad as u8, regnum as u16))
            .copied()
            .unwrap_or(0)
    }
}

impl Model for C45Phy {
    fn read_c45(&self, devad: u8, regnum: u16) -> u16 {
        let regs = self.0.lock();
        if !regs.contains_key(&(devad, MII_PHYSID1 as u16)) && devad != 0 {
            return 0xffff;
        }
        regs.get(&(devad, regnum)).copied().unwrap_or(0)
    }

    fn write_c45(&self, devad: u8, regnum: u16, val: u16) {
        self.0.lock().insert((devad, regnum), val);
    }
}
