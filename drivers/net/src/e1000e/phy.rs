// SPDX-License-Identifier: GPL-2.0-only

// Copyright(c) 1999 - 2018 Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/net/ethernet/intel/e1000e/{phy,82571}.c
// (GPL-2.0-only), onto kestrel-rfl.

//! The PHY: the part of the card that drives the cable, reached through
//! the MAC's `MDIC` register.
//!
//! The 82571 and 82572 have an IGP PHY, the 82573 a Marvell 88E1111, the
//! 82574 and 82583 a BM one that is set up like Marvell's. Left out is what
//! only ethtool shows or changes: cable length and polarity, forced speed.

use core::sync::atomic::Ordering;

use kernel::error::code::EIO;
use kernel::prelude::*;

use super::hw::{FcMode, Hw, MacType, PhyType, delay_us, sleep_us};
use super::regs::{
    EXTCNF_CTRL_MDIO_SW_OWNERSHIP, NVM_CFG_DONE_PORT_0, ctrl, manc, mdic, reg, swsm,
};

/// Registers every PHY has (`include/uapi/linux/mii.h`).
pub mod mii {
    pub const BMCR: u32 = 0;
    pub const BMSR: u32 = 1;
    pub const PHYSID1: u32 = 2;
    pub const PHYSID2: u32 = 3;
    pub const ADVERTISE: u32 = 4;
    pub const LPA: u32 = 5;
    pub const CTRL1000: u32 = 9;

    pub const BMCR_ANRESTART: u16 = 0x0200;
    pub const BMCR_PDOWN: u16 = 0x0800;
    pub const BMCR_ANENABLE: u16 = 0x1000;
    pub const BMCR_RESET: u16 = 0x8000;
    pub const BMSR_LSTATUS: u16 = 0x0004;
    pub const BMSR_ANEGCOMPLETE: u16 = 0x0020;
    /// 10 and 100 Mbit/s, half and full duplex.
    pub const ADVERTISE_ALL: u16 = 0x01e0;
    /// In `ADVERTISE` and `LPA`.
    pub const PAUSE_CAP: u16 = 0x0400;
    pub const PAUSE_ASYM: u16 = 0x0800;
    pub const ADVERTISE_1000HALF: u16 = 0x0100;
    pub const ADVERTISE_1000FULL: u16 = 0x0200;
}

const IGP01E1000_I_PHY_ID: u32 = 0x02a8_0380;
const M88E1111_I_PHY_ID: u32 = 0x0141_0cc0;
const BME1000_E_PHY_ID_R2: u32 = 0x0141_0cb1;
const PHY_REVISION_MASK: u32 = 0xffff_fff0;

const M88E1000_PHY_SPEC_CTRL: u32 = 0x10;
const M88E1000_PHY_SPEC_STATUS: u32 = 0x11;
const M88E1000_EXT_PHY_SPEC_CTRL: u32 = 0x14;
const M88E1000_PSCR_POLARITY_REVERSAL: u16 = 0x0002;
const M88E1000_PSCR_AUTO_X_MODE: u16 = 0x0060;
const M88E1000_PSCR_ASSERT_CRS_ON_TX: u16 = 0x0800;
const BME1000_PSCR_ENABLE_DOWNSHIFT: u16 = 0x0800;
const M88E1000_PSSR_DOWNSHIFT: u16 = 0x0020;
const M88E1000_EPSCR_TX_CLK_25: u16 = 0x0070;
const M88E1000_EPSCR_DOWNSHIFT_MASK: u16 = 0x0f00;
const M88E1000_EPSCR_SLAVE_DOWNSHIFT_1X: u16 = 0x0100;
const M88EC018_EPSCR_DOWNSHIFT_COUNTER_MASK: u16 = 0x0e00;
const M88EC018_EPSCR_DOWNSHIFT_COUNTER_5X: u16 = 0x0800;

const IGP01E1000_PHY_PORT_CTRL: u32 = 0x12;
const IGP01E1000_PHY_LINK_HEALTH: u32 = 0x13;
const IGP02E1000_PHY_POWER_MGMT: u32 = 0x19;
const IGP01E1000_PHY_PAGE_SELECT: u32 = 0x1f;
const IGP01E1000_PSCR_AUTO_MDIX: u16 = 0x1000;
const IGP01E1000_PLHR_SS_DOWNGRADE: u16 = 0x8000;
const IGP02E1000_PM_SPD: u16 = 0x0001;
const IGP02E1000_PM_D0_LPLU: u16 = 0x0002;

const BM_PHY_PAGE_SELECT: u32 = 22;
const IGP_PAGE_SHIFT: u32 = 5;
const MAX_PHY_MULTI_PAGE_REG: u32 = 0xf;
const MAX_PHY_REG_ADDRESS: u32 = 0x1f;
/// `E1000_GEN_POLL_TIMEOUT` times three.
const MDIC_TRIES: u32 = 1920;
const MDIO_OWNERSHIP_TIMEOUT: u32 = 10;
/// `PHY_CFG_TIMEOUT`.
const CFG_TRIES: u32 = 100;

/// `E1000_RECEIVE_ERROR_COUNTER` and `E1000_BASE1000T_STATUS`.
const RECEIVE_ERROR_COUNTER: u32 = 21;
const BASE1000T_STATUS: u32 = 10;

impl Hw {
    /// `e1000_init_phy_params_82571`.
    pub fn init_phy_params(&mut self) -> Result {
        let expected = match self.mac {
            // Their firmware may still be setting the PHY up, so it is not
            // asked.
            MacType::M82571 | MacType::M82572 => {
                self.phy.id = IGP01E1000_I_PHY_ID;
                return Ok(());
            }
            MacType::M82573 => M88E1111_I_PHY_ID,
            MacType::M82574 | MacType::M82583 => BME1000_E_PHY_ID_R2,
        };
        // e1000_get_phy_id_82571; the 82573's is tried twice.
        for _ in 0..2 {
            let high = u32::from(self.read_phy(mii::PHYSID1)?) << 16;
            sleep_us(20);
            let low = u32::from(self.read_phy(mii::PHYSID2)?);
            self.phy.revision = low & !PHY_REVISION_MASK;
            self.phy.id = if self.mac == MacType::M82573 {
                high | low & PHY_REVISION_MASK
            } else {
                high | low
            };
            if self.phy.id == expected {
                return Ok(());
            }
        }
        kernel::dev_err!(&*self.dev, "PHY ID unknown: type = {:#010x}\n", self.phy.id);
        Err(EIO)
    }

    /// Take the PHY from the firmware and the other port
    /// (`phy.ops.acquire`).
    fn acquire_phy(&mut self) -> Result {
        if self.mac >= MacType::M82574 {
            self.get_mdio_ownership()
        } else {
            self.get_hw_semaphore()
        }
    }

    fn release_phy(&self) {
        if self.mac >= MacType::M82574 {
            self.put_mdio_ownership();
        } else {
            self.put_hw_semaphore();
        }
    }

    /// `e1000_get_hw_semaphore_82571`.
    fn get_hw_semaphore(&mut self) -> Result {
        let tries = u32::from(self.nvm.word_size) + 1;
        // Old code on the other port may never give the semaphore back.
        let sw_tries = if self.smb_counter > 2 { 1 } else { tries };
        let mut free = false;
        for _ in 0..sw_tries {
            free = self.read(reg::SWSM) & swsm::SMBI == 0;
            if free {
                break;
            }
            sleep_us(50);
        }
        if !free {
            self.smb_counter += 1;
        }
        for _ in 0..tries {
            self.update(reg::SWSM, |swsm| swsm | swsm::SWESMBI);
            // It is ours if the bit stays.
            if self.read(reg::SWSM) & swsm::SWESMBI != 0 {
                return Ok(());
            }
            sleep_us(50);
        }
        self.put_hw_semaphore();
        Err(EIO)
    }

    /// `e1000_put_hw_semaphore_82571`.
    fn put_hw_semaphore(&self) {
        self.update(reg::SWSM, |swsm| swsm & !(swsm::SMBI | swsm::SWESMBI));
    }

    /// `e1000_get_hw_semaphore_82573`: the 82573, 82574 and 82583 have a bit
    /// of their own for the bus to the PHY.
    pub fn get_mdio_ownership(&self) -> Result {
        for _ in 0..MDIO_OWNERSHIP_TIMEOUT {
            self.update(reg::EXTCNF_CTRL, |value| {
                value | EXTCNF_CTRL_MDIO_SW_OWNERSHIP
            });
            if self.read(reg::EXTCNF_CTRL) & EXTCNF_CTRL_MDIO_SW_OWNERSHIP != 0 {
                return Ok(());
            }
            sleep_us(2000);
        }
        self.put_mdio_ownership();
        Err(EIO)
    }

    /// `e1000_put_hw_semaphore_82573`.
    pub fn put_mdio_ownership(&self) {
        self.update(reg::EXTCNF_CTRL, |value| {
            value & !EXTCNF_CTRL_MDIO_SW_OWNERSHIP
        });
    }

    /// One transaction on the bus to the PHY (`e1000e_read_phy_reg_mdic`,
    /// `e1000e_write_phy_reg_mdic`): what `MDIC` says at its end.
    fn mdic(&self, offset: u32, operation: u32) -> Result<u16> {
        self.write(
            reg::MDIC,
            operation | offset << mdic::REG_SHIFT | self.phy.addr << mdic::PHY_SHIFT,
        );
        for _ in 0..MDIC_TRIES {
            delay_us(50);
            let value = self.read(reg::MDIC);
            if value & mdic::READY != 0 {
                let same = (value & mdic::REG_MASK) >> mdic::REG_SHIFT == offset;
                return if value & mdic::ERROR == 0 && same {
                    Ok(value as u16)
                } else {
                    Err(EIO)
                };
            }
        }
        Err(EIO)
    }

    /// Select the page `offset` is on, if the PHY has pages and the register
    /// is not on all of them.
    fn select_page(&mut self, offset: u32) -> Result {
        let (register, page) = match self.phy.kind {
            PhyType::M88 => return Ok(()),
            PhyType::Igp2 => (IGP01E1000_PHY_PAGE_SELECT, offset),
            PhyType::Bm => {
                self.phy.addr = 1;
                (BM_PHY_PAGE_SELECT, offset >> IGP_PAGE_SHIFT)
            }
        };
        if offset > MAX_PHY_MULTI_PAGE_REG {
            self.mdic(register, mdic::OP_WRITE | page & 0xffff)?;
        }
        Ok(())
    }

    /// `e1e_rphy`.
    pub fn read_phy(&mut self, offset: u32) -> Result<u16> {
        self.acquire_phy()?;
        let value = self
            .select_page(offset)
            .and_then(|()| self.mdic(offset & MAX_PHY_REG_ADDRESS, mdic::OP_READ));
        self.release_phy();
        value
    }

    /// `e1e_wphy`.
    pub fn write_phy(&mut self, offset: u32, value: u16) -> Result {
        self.acquire_phy()?;
        let written = self.select_page(offset).and_then(|()| {
            self.mdic(
                offset & MAX_PHY_REG_ADDRESS,
                mdic::OP_WRITE | u32::from(value),
            )
        });
        self.release_phy();
        written.map(|_| ())
    }

    fn update_phy(&mut self, offset: u32, change: impl FnOnce(u16) -> u16) -> Result {
        let value = self.read_phy(offset)?;
        self.write_phy(offset, change(value))
    }

    /// Whether the management firmware forbids to reset the PHY
    /// (`e1000e_check_reset_block_generic`).
    pub fn phy_reset_blocked(&self) -> bool {
        self.read(reg::MANC) & manc::BLK_PHY_RST_ON_IDE != 0
    }

    /// `e1000e_phy_hw_reset_generic`.
    pub fn phy_hw_reset(&mut self) -> Result {
        if self.phy_reset_blocked() {
            return Ok(());
        }
        self.acquire_phy()?;
        let ctrl = self.read(reg::CTRL);
        self.write(reg::CTRL, ctrl | ctrl::PHY_RST);
        self.flush();
        delay_us(100);
        self.write(reg::CTRL, ctrl);
        self.flush();
        sleep_us(150);
        self.release_phy();
        if self.phy.kind != PhyType::Igp2 {
            // e1000e_get_cfg_done_generic.
            sleep_us(10_000);
            return Ok(());
        }
        // e1000_get_cfg_done_82571.
        for _ in 0..CFG_TRIES {
            if self.read(reg::EEMNGCTL) & NVM_CFG_DONE_PORT_0 != 0 {
                return Ok(());
            }
            sleep_us(1000);
        }
        Err(EIO)
    }

    /// `e1000e_phy_sw_reset`: makes changes of some registers count.
    fn phy_sw_reset(&mut self) -> Result {
        self.update_phy(mii::BMCR, |bmcr| bmcr | mii::BMCR_RESET)?;
        delay_us(1);
        Ok(())
    }

    /// `e1000_power_up_phy_copper`.
    pub fn power_up_phy(&mut self) {
        // It keeps its settings while it is off.
        let _ = self.update_phy(mii::BMCR, |bmcr| bmcr & !mii::BMCR_PDOWN);
    }

    /// `e1000_power_down_phy_copper_82571`: unless the management firmware
    /// uses it.
    pub fn power_down_phy(&mut self) {
        if self.management_uses_phy() || self.phy_reset_blocked() {
            return;
        }
        let _ = self.update_phy(mii::BMCR, |bmcr| bmcr | mii::BMCR_PDOWN);
        sleep_us(1000);
    }

    /// Disable smart power down, for a faster link (`e1000e_reset`).
    pub fn disable_smart_power_down(&mut self) {
        // There is nothing to do about it if this fails.
        let _ = self.update_phy(IGP02E1000_PHY_POWER_MGMT, |value| {
            value & !IGP02E1000_PM_SPD
        });
    }

    /// `e1000_setup_copper_link_82571`: set the PHY up and start
    /// autonegotiation.
    pub fn setup_copper_link(&mut self) -> Result {
        self.update(reg::CTRL, |ctrl| {
            (ctrl | ctrl::SLU) & !(ctrl::FRCSPD | ctrl::FRCDPX)
        });
        match self.phy.kind {
            PhyType::M88 | PhyType::Bm => self.copper_link_setup_m88()?,
            PhyType::Igp2 => self.copper_link_setup_igp()?,
        }
        // e1000e_setup_copper_link.
        self.phy_setup_autoneg()?;
        self.update_phy(mii::BMCR, |bmcr| {
            bmcr | mii::BMCR_ANENABLE | mii::BMCR_ANRESTART
        })?;
        self.get_link_status.store(true, Ordering::Release);
        // `COPPER_LINK_UP_LIMIT` times 10 us.
        if self.phy_has_link(10, 10)? {
            self.config_collision_dist();
            self.config_fc_after_link_up()?;
        }
        Ok(())
    }

    /// `e1000e_copper_link_setup_m88`, for automatic crossover and polarity.
    fn copper_link_setup_m88(&mut self) -> Result {
        let mut value = self.read_phy(M88E1000_PHY_SPEC_CTRL)?;
        let bm = self.phy.kind == PhyType::Bm;
        // Carrier sense on transmit, for half duplex. The BM PHY has the
        // enable bit of downshift there.
        if !bm {
            value |= M88E1000_PSCR_ASSERT_CRS_ON_TX;
        }
        value |= M88E1000_PSCR_AUTO_X_MODE;
        value &= !M88E1000_PSCR_POLARITY_REVERSAL;
        if bm {
            // Off first, then on.
            value &= !BME1000_PSCR_ENABLE_DOWNSHIFT;
            self.write_phy(M88E1000_PHY_SPEC_CTRL, value)?;
            self.phy_sw_reset()?;
            value |= BME1000_PSCR_ENABLE_DOWNSHIFT;
        }
        self.write_phy(M88E1000_PHY_SPEC_CTRL, value)?;
        if !bm && self.phy.revision < 4 {
            // TX_CLK at 25 MHz, and how often to try before a lower speed.
            let slow = self.phy.revision == 2;
            self.update_phy(M88E1000_EXT_PHY_SPEC_CTRL, |value| {
                let value = value | M88E1000_EPSCR_TX_CLK_25;
                if slow {
                    value & !M88EC018_EPSCR_DOWNSHIFT_COUNTER_MASK
                        | M88EC018_EPSCR_DOWNSHIFT_COUNTER_5X
                } else {
                    value & !M88E1000_EPSCR_DOWNSHIFT_MASK | M88E1000_EPSCR_SLAVE_DOWNSHIFT_1X
                }
            })?;
        }
        if bm {
            self.write_phy(29, 0x0003)?;
            self.write_phy(30, 0x0000)?;
        }
        self.phy_sw_reset()
    }

    /// `e1000e_copper_link_setup_igp`, for automatic crossover.
    fn copper_link_setup_igp(&mut self) -> Result {
        self.phy_hw_reset()?;
        // The MAC sets the PHY up from the NVM.
        sleep_us(100_000);
        self.disable_lplu_d0()?;
        self.update_phy(IGP01E1000_PHY_PORT_CTRL, |value| {
            value | IGP01E1000_PSCR_AUTO_MDIX
        })
    }

    /// `e1000_set_d0_lplu_state_82571(hw, false)`: no low power link while
    /// the driver runs. SmartSpeed, which excludes it, is left as the PHY has
    /// it.
    fn disable_lplu_d0(&mut self) -> Result {
        self.update_phy(IGP02E1000_PHY_POWER_MGMT, |value| {
            value & !IGP02E1000_PM_D0_LPLU
        })
    }

    /// `e1000_phy_setup_autoneg`: offer every speed but 1000 Mbit/s half
    /// duplex, and the pause frames of `fc.current_mode`.
    fn phy_setup_autoneg(&mut self) -> Result {
        let pause = match self.fc.current_mode {
            FcMode::None => 0,
            FcMode::TxPause => mii::PAUSE_ASYM,
            // Receiving pause frames only cannot be offered: both are, and
            // sending them is turned off once the link is up.
            FcMode::RxPause | FcMode::Full => mii::PAUSE_ASYM | mii::PAUSE_CAP,
        };
        let advertise = self.read_phy(mii::ADVERTISE)?;
        let gigabit = self.read_phy(mii::CTRL1000)?;
        self.write_phy(
            mii::ADVERTISE,
            advertise & !(mii::PAUSE_ASYM | mii::PAUSE_CAP) | mii::ADVERTISE_ALL | pause,
        )?;
        self.write_phy(
            mii::CTRL1000,
            gigabit & !mii::ADVERTISE_1000HALF | mii::ADVERTISE_1000FULL,
        )
    }

    /// Whether the PHY has a link, asked up to `tries` times
    /// (`e1000e_phy_has_link_generic`).
    pub fn phy_has_link(&mut self, tries: u32, wait_us: i64) -> Result<bool> {
        for _ in 0..tries {
            // Twice, as the bit remembers that the link was down. Somebody
            // else may have the PHY the first time.
            if self.read_phy(mii::BMSR).is_err() {
                delay_us(wait_us);
            }
            if self.read_phy(mii::BMSR)? & mii::BMSR_LSTATUS != 0 {
                return Ok(true);
            }
            delay_us(wait_us);
        }
        Ok(false)
    }

    /// Whether the PHY settled for a lower speed than both ends offer
    /// (`e1000e_check_downshift`).
    pub fn check_downshift(&mut self) {
        let (offset, mask) = match self.phy.kind {
            PhyType::M88 | PhyType::Bm => (M88E1000_PHY_SPEC_STATUS, M88E1000_PSSR_DOWNSHIFT),
            PhyType::Igp2 => (IGP01E1000_PHY_LINK_HEALTH, IGP01E1000_PLHR_SS_DOWNGRADE),
        };
        if let Ok(value) = self.read_phy(offset) {
            self.phy.speed_downgraded = value & mask != 0;
        }
    }

    /// Whether the PHY hangs, by its error counters
    /// (`e1000_check_phy_82574`).
    pub fn phy_looks_hung(&mut self) -> bool {
        self.read_phy(RECEIVE_ERROR_COUNTER) == Ok(0xffff)
            && self
                .read_phy(BASE1000T_STATUS)
                .is_ok_and(|status| status & 0xff == 0xff)
    }
}
