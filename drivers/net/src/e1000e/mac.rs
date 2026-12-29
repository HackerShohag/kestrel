// SPDX-License-Identifier: GPL-2.0-only

// Copyright(c) 1999 - 2018 Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/net/ethernet/intel/e1000e/{mac,82571,manage}.c
// (GPL-2.0-only), onto kestrel-rfl.

//! The MAC: reset and set-up, the address filters, the link and its flow
//! control.

use core::sync::atomic::Ordering;

use kernel::error::code::EIO;
use kernel::net::ETH_ALEN;
use kernel::prelude::*;

use super::hw::{FcMode, Hw, MacType, flag, sleep_us};
use super::phy::mii;
use super::regs::{
    FACTPS_MNGCG, FCRTL_XONE, GCR_L1_ACT_WITHOUT_L0S_RX, PBA_ECC_CORR_EN, RAH_AV, ctrl, ctrl_ext,
    eecd, fwsm, manc, nvm, reg, rfctl, status, swsm, tctl, txdctl,
};

/// Receive addresses the card can filter by (`E1000_RAR_ENTRIES`).
pub const RAR_ENTRIES: usize = 15;
/// Registers of the multicast table (`mta_reg_count`).
pub const MTA_REGISTERS: usize = 128;
/// `E1000_VLAN_FILTER_TBL_SIZE`.
pub const VLAN_FILTER_TBL_SIZE: usize = 128;

/// `FLOW_CONTROL_ADDRESS_LOW`, `_HIGH` and `_TYPE`: what pause frames look
/// like.
const FLOW_CONTROL_ADDRESS: (u32, u32) = (0x00c2_8001, 0x0000_0100);
const FLOW_CONTROL_TYPE: u32 = 0x8808;
/// `E1000_FC_PAUSE_TIME`, 858 us.
const FC_PAUSE_TIME: u32 = 0x0680;

const MASTER_DISABLE_TIMEOUT: u32 = 800;
const AUTO_READ_DONE_TIMEOUT: u32 = 10;

/// `e1000_mng_mode_pt` and `E1000_MNG_IAMT_MODE`.
const MNG_MODE_PT: u32 = 2;
const MNG_MODE_IAMT: u32 = 3;

/// The link's speed in Mbit/s, and whether it is full duplex.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Link {
    pub speed: u32,
    pub full_duplex: bool,
}

/// The bit of the multicast table for `addr` (`e1000_hash_mc_addr`, with
/// filter type 0): register and bit.
pub fn hash_mc_addr(addr: &[u8; ETH_ALEN]) -> (usize, u32) {
    let hash = (u32::from(addr[4]) >> 4 | u32::from(addr[5]) << 4) & 0xfff;
    ((hash >> 5) as usize, 1 << (hash & 0x1f))
}

/// How flow control turns out, by what both ends offer (IEEE 802.3 table
/// 28B-3; `e1000e_config_fc_after_link_up`).
pub fn resolve_fc(requested: FcMode, ours: u16, theirs: u16) -> FcMode {
    let has = |value: u16, bit: u16| value & bit != 0;
    let (our_pause, our_asym) = (has(ours, mii::PAUSE_CAP), has(ours, mii::PAUSE_ASYM));
    let (their_pause, their_asym) = (has(theirs, mii::PAUSE_CAP), has(theirs, mii::PAUSE_ASYM));
    match (our_pause, our_asym, their_pause, their_asym) {
        // Receiving only had to be offered as both.
        (true, _, true, _) if requested == FcMode::Full => FcMode::Full,
        (true, _, true, _) => FcMode::RxPause,
        (false, true, true, true) => FcMode::TxPause,
        (true, true, false, true) => FcMode::RxPause,
        _ => FcMode::None,
    }
}

impl Hw {
    /// `e1000_init_mac_params_82571`: have the semaphore between the ports
    /// free, which boot code may have left taken.
    pub fn init_mac_params(&mut self) {
        let first = if self.mac <= MacType::M82572 {
            // Only the first port of a card does it.
            let swsm2 = self.read(reg::SWSM2);
            if swsm2 & swsm::LOCK == 0 {
                self.write(reg::SWSM2, swsm2 | swsm::LOCK);
            }
            swsm2 & swsm::LOCK == 0
        } else {
            true
        };
        if first {
            self.update(reg::SWSM, |swsm| swsm & !swsm::SMBI);
        }
        // set_lan_id.
        self.func = if self.mac <= MacType::M82572 {
            (self.read(reg::STATUS) & status::FUNC_MASK) >> status::FUNC_SHIFT
        } else {
            0
        };
    }

    /// `e1000_reset_hw_82571`.
    pub fn reset_hw(&mut self) -> Result {
        // Or the bus sticks when the card is reset in the middle of a
        // request.
        if self.disable_pcie_master().is_err() {
            kernel::pr_debug!("e1000e: PCI-E Master disable polling has failed.\n");
        }
        self.write(reg::IMC, !0);
        self.write(reg::RCTL, 0);
        self.update(reg::TCTL, |tctl| tctl & !tctl::EN);
        self.flush();
        sleep_us(10_000);

        // The firmware owns the bus to the PHY after a reset, so it has to
        // be ours before one.
        let owned = self.mac >= MacType::M82573 && self.get_mdio_ownership().is_ok();
        self.update(reg::CTRL, |ctrl| ctrl | ctrl::RST);
        if owned {
            self.put_mdio_ownership();
        }
        if self.nvm.flash {
            sleep_us(10);
            self.update(reg::CTRL_EXT, |value| value | ctrl_ext::EE_RST);
            self.flush();
        }
        // e1000e_get_auto_rd_done: the card reads its settings.
        let mut done = false;
        for _ in 0..AUTO_READ_DONE_TIMEOUT {
            done = self.read(reg::EECD) & eecd::AUTO_RD != 0;
            if done {
                break;
            }
            sleep_us(1000);
        }
        if !done {
            return Err(EIO);
        }
        // Then it sets the PHY up, which has to end before the PHY or the
        // NVM is used.
        if self.mac <= MacType::M82572 {
            self.update(reg::EECD, |value| value & !(eecd::REQ | eecd::GNT));
        } else {
            sleep_us(25_000);
        }
        self.write(reg::IMC, !0);
        self.read(reg::ICR);

        if self.mac == MacType::M82571 {
            self.check_alt_mac_addr()?;
            self.set_laa_state(true);
        }
        Ok(())
    }

    /// `e1000e_disable_pcie_master`: no new requests, and wait for the old
    /// ones.
    fn disable_pcie_master(&self) -> Result {
        self.update(reg::CTRL, |ctrl| ctrl | ctrl::GIO_MASTER_DISABLE);
        for _ in 0..MASTER_DISABLE_TIMEOUT {
            if self.read(reg::STATUS) & status::GIO_MASTER_ENABLE == 0 {
                return Ok(());
            }
            sleep_us(100);
        }
        Err(EIO)
    }

    /// `e1000_init_hw_82571`.
    pub fn init_hw(&mut self) -> Result {
        self.initialize_hw_bits();

        for offset in 0..VLAN_FILTER_TBL_SIZE {
            self.write(reg::VFTA + 4 * offset, 0);
            self.flush();
        }
        // e1000e_init_rx_addrs. The last one may hold the address already.
        let addr = self.addr;
        self.rar_set(0, &addr);
        let count = RAR_ENTRIES - usize::from(self.laa_is_present);
        for index in 1..count {
            self.rar_set(index, &[0; ETH_ALEN]);
        }
        for offset in 0..MTA_REGISTERS {
            self.write(reg::MTA + 4 * offset, 0);
        }

        let link = self.setup_link();

        let write_back =
            |value: u32| value & !txdctl::WTHRESH | txdctl::FULL_TX_DESC_WB | txdctl::COUNT_DESC;
        self.update(reg::txdctl(0), write_back);
        if self.mac >= MacType::M82573 {
            self.update(reg::GCR, |gcr| gcr | GCR_L1_ACT_WITHOUT_L0S_RX);
        } else {
            self.update(reg::txdctl(1), write_back);
        }

        // Clear the counters, now that there may be a link: without one the
        // symbol errors run up.
        for counter in reg::COUNTERS {
            self.read(counter);
        }
        link
    }

    /// `e1000_initialize_hw_bits_82571`: settings and errata.
    fn initialize_hw_bits(&self) {
        let old = self.mac <= MacType::M82572;
        self.update(reg::txdctl(0), |value| value | 1 << 22);
        self.update(reg::txdctl(1), |value| value | 1 << 22);
        self.update(reg::tarc(0), |value| {
            let value = value & !(0xf << 27);
            match self.mac {
                MacType::M82571 | MacType::M82572 => value | 0xf << 23,
                MacType::M82573 => value,
                MacType::M82574 | MacType::M82583 => value | 1 << 26,
            }
        });
        let arbiter = self.read(reg::tarc(1));
        if old {
            let value = arbiter & !(1 << 29 | 1 << 30) | 1 << 22 | 1 << 24 | 1 << 25 | 1 << 26;
            self.write(
                reg::tarc(1),
                if self.read(reg::TCTL) & tctl::MULR != 0 {
                    value & !(1 << 28)
                } else {
                    value | 1 << 28
                },
            );
        } else {
            self.update(reg::CTRL, |ctrl| ctrl & !(1 << 29));
            self.update(reg::CTRL_EXT, |value| value & !(1 << 23) | 1 << 22);
        }
        if self.mac == MacType::M82571 {
            self.update(reg::PBA_ECC, |value| value | PBA_ECC_CORR_EN);
        }
        if old {
            self.update(reg::CTRL_EXT, |value| value & !ctrl_ext::DMA_DYN_CLK_EN);
        }
        if self.mac <= MacType::M82573 {
            // Malformed IPv6 extension headers can hang the receiver.
            self.update(reg::RFCTL, |value| {
                value | rfctl::IPV6_EX_DIS | rfctl::NEW_IPV6_EXT_DIS
            });
        }
        if self.mac >= MacType::M82574 {
            self.update(reg::GCR, |gcr| gcr | 1 << 22);
            // Unreliable PCIe completions, which time transmits out.
            self.update(reg::GCR2, |gcr2| gcr2 | 1);
        }
    }

    /// Free entry `index` of the address filter. The half that says it is
    /// valid goes first: the card must not match half an address.
    pub fn rar_clear(&self, index: usize) {
        self.write(reg::rah(index), 0);
        self.write(reg::ral(index), 0);
    }

    /// `e1000e_rar_set_generic`: filter by `addr`; all zeros frees the
    /// entry.
    pub fn rar_set(&self, index: usize, addr: &[u8; ETH_ALEN]) {
        let low = u32::from_le_bytes([addr[0], addr[1], addr[2], addr[3]]);
        let high = u32::from(u16::from_le_bytes([addr[4], addr[5]]));
        let valid = if low != 0 || high != 0 { RAH_AV } else { 0 };
        // Flushed one by one: a bridge may otherwise join the writes, which
        // some cards do not take.
        self.write(reg::ral(index), low);
        self.flush();
        self.write(reg::rah(index), high | valid);
        self.flush();
    }

    /// `e1000e_set_laa_state_82571`: a reset of one port gives the other its
    /// old address back, so an address that was set is kept in the last
    /// entry too.
    pub fn set_laa_state(&mut self, state: bool) {
        if self.mac != MacType::M82571 {
            return;
        }
        self.laa_is_present = state;
        if state {
            let addr = self.addr;
            self.rar_set(RAR_ENTRIES - 1, &addr);
        }
    }

    /// `e1000_check_alt_mac_addr_generic`: an address in the NVM that goes
    /// before the card's own.
    fn check_alt_mac_addr(&self) -> Result {
        self.read_nvm(nvm::COMPAT)?;
        let pointer = self.read_nvm(nvm::ALT_MAC_ADDR_PTR)?;
        if pointer == 0 || pointer == 0xffff {
            return Ok(());
        }
        // `E1000_ALT_MAC_ADDRESS_OFFSET_LAN1`.
        let pointer = if self.func == 1 {
            pointer.wrapping_add(3)
        } else {
            pointer
        };
        let mut addr = [0; ETH_ALEN];
        for (at, bytes) in (0..).zip(addr.as_chunks_mut::<2>().0) {
            let word = self.read_nvm(pointer.wrapping_add(at))?;
            *bytes = word.to_le_bytes();
        }
        if addr[0] & 1 == 0 {
            self.rar_set(0, &addr);
        }
        Ok(())
    }

    /// `e1000_read_mac_addr_82571`.
    pub fn read_mac_addr(&mut self) -> Result {
        if self.mac == MacType::M82571 {
            self.check_alt_mac_addr()?;
        }
        let high = self.read(reg::rah(0)).to_le_bytes();
        let low = self.read(reg::ral(0)).to_le_bytes();
        self.addr = [low[0], low[1], low[2], low[3], high[0], high[1]];
        Ok(())
    }

    /// `e1000e_update_mc_addr_list_generic`.
    pub fn update_mc_addr_list(&self, addrs: &[[u8; ETH_ALEN]]) {
        let mut table = [0u32; MTA_REGISTERS];
        for addr in addrs {
            let (register, bit) = hash_mc_addr(addr);
            table[register] |= bit;
        }
        for (offset, value) in table.iter().enumerate().rev() {
            self.write(reg::MTA + 4 * offset, *value);
        }
        self.flush();
    }

    /// `e1000_setup_link_82571`.
    pub fn setup_link(&mut self) -> Result {
        if self.phy_reset_blocked() {
            // Then there is a link.
            return Ok(());
        }
        let mode = match self.fc.requested_mode {
            Some(mode) => mode,
            // The newer cards do not have it in the NVM.
            None if self.mac >= MacType::M82573 => FcMode::Full,
            None => self.default_fc()?,
        };
        self.fc.requested_mode = Some(mode);
        self.fc.current_mode = mode;
        self.setup_copper_link()?;

        self.write(reg::FCT, FLOW_CONTROL_TYPE);
        self.write(reg::FCAH, FLOW_CONTROL_ADDRESS.1);
        self.write(reg::FCAL, FLOW_CONTROL_ADDRESS.0);
        self.write(reg::FCTTV, FC_PAUSE_TIME);
        // e1000e_set_fc_watermarks: when to send pause frames, if at all.
        let (low, high) = match self.fc.current_mode {
            FcMode::TxPause | FcMode::Full => (self.fc.low_water | FCRTL_XONE, self.fc.high_water),
            FcMode::None | FcMode::RxPause => (0, 0),
        };
        self.write(reg::FCRTL, low);
        self.write(reg::FCRTH, high);
        Ok(())
    }

    /// `e1000_set_default_fc_generic`.
    fn default_fc(&self) -> Result<FcMode> {
        Ok(
            match self.read_nvm(nvm::INIT_CONTROL2_REG)? & nvm::WORD0F_PAUSE_MASK {
                0 => FcMode::None,
                nvm::WORD0F_ASM_DIR => FcMode::TxPause,
                _ => FcMode::Full,
            },
        )
    }

    /// `e1000e_config_collision_dist_generic`.
    pub fn config_collision_dist(&self) {
        self.update(reg::TCTL, |tctl| {
            tctl & !tctl::COLD | tctl::COLLISION_DISTANCE
        });
        self.flush();
    }

    /// `e1000e_force_mac_fc`: the MAC does not learn it from the PHY.
    fn force_mac_fc(&self) {
        let bits = match self.fc.current_mode {
            FcMode::None => 0,
            FcMode::RxPause => ctrl::RFCE,
            FcMode::TxPause => ctrl::TFCE,
            FcMode::Full => ctrl::RFCE | ctrl::TFCE,
        };
        self.update(reg::CTRL, |ctrl| ctrl & !(ctrl::RFCE | ctrl::TFCE) | bits);
    }

    /// `e1000e_config_fc_after_link_up`, for copper.
    pub fn config_fc_after_link_up(&mut self) -> Result {
        self.force_mac_fc();
        // Twice, as some bits remember.
        self.read_phy(mii::BMSR)?;
        if self.read_phy(mii::BMSR)? & mii::BMSR_ANEGCOMPLETE == 0 {
            return Ok(());
        }
        let ours = self.read_phy(mii::ADVERTISE)?;
        let theirs = self.read_phy(mii::LPA)?;
        let requested = self.fc.requested_mode.unwrap_or(FcMode::Full);
        self.fc.current_mode = if self.link().full_duplex {
            resolve_fc(requested, ours, theirs)
        } else {
            // There are no pause frames on a half duplex link.
            FcMode::None
        };
        self.force_mac_fc();
        Ok(())
    }

    /// The link's speed and duplex (`e1000e_get_speed_and_duplex_copper`).
    pub fn link(&self) -> Link {
        let status = self.read(reg::STATUS);
        Link {
            speed: if status & status::SPEED_1000 != 0 {
                1000
            } else if status & status::SPEED_100 != 0 {
                100
            } else {
                10
            },
            full_duplex: status & status::FD != 0,
        }
    }

    /// Whether there is a link (`e1000e_has_link` and
    /// `e1000e_check_for_copper_link`). The PHY is only asked after an
    /// interrupt said that the link changed, and until there is one.
    pub fn has_link(&mut self) -> bool {
        if !self.get_link_status.swap(false, Ordering::AcqRel) {
            return true;
        }
        if !matches!(self.phy_has_link(1, 0), Ok(true)) {
            self.get_link_status.store(true, Ordering::Release);
            return false;
        }
        // Right after the link came up, or the bit is gone.
        self.check_downshift();
        self.config_collision_dist();
        if self.config_fc_after_link_up().is_err() {
            kernel::pr_debug!("e1000e: Error configuring flow control\n");
        }
        // An interrupt may have come meanwhile.
        !self.get_link_status.load(Ordering::Acquire)
    }

    /// `e1000e_reset_adaptive`.
    pub fn reset_adaptive(&mut self) {
        self.ifs = Default::default();
        self.write(reg::AIT, 0);
    }

    /// Space frames further apart on a half duplex link with many
    /// collisions (`e1000e_update_adaptive`).
    pub fn update_adaptive(&mut self, collisions: u32, packets: u32) {
        const IFS_MAX: u32 = 80;
        const IFS_MIN: u32 = 40;
        const IFS_STEP: u32 = 10;
        const IFS_RATIO: u32 = 4;
        const MIN_NUM_XMITS: u32 = 1000;
        if collisions.saturating_mul(IFS_RATIO) > packets {
            if packets > MIN_NUM_XMITS {
                self.ifs.active = true;
                if self.ifs.current < IFS_MAX {
                    self.ifs.current = match self.ifs.current {
                        0 => IFS_MIN,
                        current => current + IFS_STEP,
                    };
                    self.write(reg::AIT, self.ifs.current);
                }
            }
        } else if self.ifs.active && packets <= MIN_NUM_XMITS {
            self.reset_adaptive();
        }
    }

    /// Tell the firmware that the driver has the card, or no longer has it
    /// (`e1000e_get_hw_control`, `e1000e_release_hw_control`).
    pub fn set_hw_control(&self, ours: bool) {
        let (offset, bit) = if self.has(flag::HAS_SWSM_ON_LOAD) {
            (reg::SWSM, swsm::DRV_LOAD)
        } else if self.has(flag::HAS_CTRLEXT_ON_LOAD) {
            (reg::CTRL_EXT, ctrl_ext::DRV_LOAD)
        } else {
            return;
        };
        self.update(
            offset,
            |value| if ours { value | bit } else { value & !bit },
        );
    }

    /// Whether the management firmware needs the PHY
    /// (`mac.ops.check_mng_mode`).
    pub fn management_uses_phy(&self) -> bool {
        if self.mac >= MacType::M82574 {
            self.read_nvm(nvm::INIT_CONTROL2_REG)
                .is_ok_and(|word| word & nvm::INIT_CTRL2_MNGM != 0)
        } else {
            self.read(reg::FWSM) & fwsm::MODE_MASK == MNG_MODE_IAMT << fwsm::MODE_SHIFT
        }
    }

    /// Whether frames for the management controller come through this port
    /// (`e1000e_enable_mng_pass_thru`).
    pub fn mng_pass_thru(&self) -> bool {
        if self.read(reg::MANC) & manc::RCV_TCO_EN == 0 {
            return false;
        }
        let mode = if self.mac >= MacType::M82574 {
            match self.read_nvm(nvm::INIT_CONTROL2_REG) {
                Ok(word) => u32::from(word & nvm::INIT_CTRL2_MNGM) >> 13,
                Err(_) => return false,
            }
        } else {
            (self.read(reg::FWSM) & fwsm::MODE_MASK) >> fwsm::MODE_SHIFT
        };
        self.read(reg::FACTPS) & FACTPS_MNGCG == 0 && mode == MNG_MODE_PT
    }

    /// Have the host receive the management controller's frames too
    /// (`e1000_init_manageability_pt`): it answers what the controller does
    /// not.
    pub fn init_manageability_pt(&self) {
        let ports = manc::MDEF_PORT_623 | manc::MDEF_PORT_664;
        let mut to_host = self.read(reg::MANC2H);
        if self.mac >= MacType::M82574 {
            let filters: [u32; 8] = core::array::from_fn(|n| self.read(reg::mdef(n)));
            let mut found = 0;
            for (n, filter) in filters.iter().enumerate() {
                // Only filters for the ports of IPMI.
                if filter & !ports == 0 && *filter != 0 {
                    to_host |= 1 << n;
                    found |= filter;
                }
            }
            if found != ports {
                match filters.iter().position(|filter| *filter == 0) {
                    Some(n) => {
                        self.write(reg::mdef(n), ports);
                        to_host |= 1 << 1;
                    }
                    None => {
                        kernel::dev_warn!(&*self.dev, "Unable to create IPMI pass-through filter\n")
                    }
                }
            }
        } else {
            to_host |= manc::TO_HOST_PORT_623 | manc::TO_HOST_PORT_664;
        }
        self.write(reg::MANC2H, to_host);
        self.update(reg::MANC, |manc| manc | manc::EN_MNG2HOST);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multicast_addresses_have_a_bit_of_the_table() {
        // Bits 47 to 36 of the address: the register, then the bit.
        assert_eq!(hash_mc_addr(&[0x01, 0, 0x5e, 0, 0, 0x01]), (0, 1 << 16));
        assert_eq!(hash_mc_addr(&[0x01, 0, 0x5e, 0, 0, 0xfb]), (125, 1 << 16));
        assert_eq!(
            hash_mc_addr(&[0x33, 0x33, 0, 0, 0xff, 0xff]),
            (127, 1 << 31)
        );
    }

    #[test]
    fn flow_control_is_what_both_ends_can() {
        const PAUSE: u16 = mii::PAUSE_CAP;
        const ASYM: u16 = mii::PAUSE_ASYM;
        // IEEE 802.3, table 28B-3.
        for (ours, theirs, result) in [
            (0, PAUSE | ASYM, FcMode::None),
            (ASYM, PAUSE, FcMode::None),
            (ASYM, PAUSE | ASYM, FcMode::TxPause),
            (PAUSE, 0, FcMode::None),
            (PAUSE, PAUSE, FcMode::Full),
            (PAUSE | ASYM, 0, FcMode::None),
            (PAUSE | ASYM, PAUSE, FcMode::Full),
            (PAUSE | ASYM, ASYM, FcMode::RxPause),
        ] {
            assert_eq!(resolve_fc(FcMode::Full, ours, theirs), result);
        }
        // Offered as both, but only receiving was wanted.
        let both = PAUSE | ASYM;
        assert_eq!(resolve_fc(FcMode::RxPause, both, both), FcMode::RxPause);
    }
}
