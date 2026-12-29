// SPDX-License-Identifier: GPL-2.0-only

// Copyright(c) 1999 - 2018 Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/net/ethernet/intel/e1000e/{hw,e1000}.h
// (GPL-2.0-only), onto kestrel-rfl.

//! A card's registers, and what the driver knows about the card.

use alloc::sync::Arc;
use core::sync::atomic::AtomicBool;

use kernel::device;
use kernel::io::Io;
use kernel::net::ETH_ALEN;
use kernel::pci::DevresBar;
use kernel::sync::aref::ARef;
use kernel::time::Delta;
use kernel::time::delay::{fsleep, udelay};

use super::regs::reg;

/// The registers. Once the driver is unbound they read as all ones and
/// writes do nothing, as with a card that was pulled out: every wait in the
/// driver ends after a number of tries.
pub struct Regs {
    bar: DevresBar,
}

impl Regs {
    pub fn new(bar: DevresBar) -> Regs {
        Regs { bar }
    }

    /// `er32`.
    pub fn read(&self, offset: usize) -> u32 {
        self.bar
            .try_access()
            .and_then(|bar| (&*bar).try_read32(offset).ok())
            .unwrap_or(!0)
    }

    /// `ew32`.
    pub fn write(&self, offset: usize, value: u32) {
        if let Some(bar) = self.bar.try_access() {
            let _ = (&*bar).try_write32(value, offset);
        }
    }

    /// Read a register, change it with `change`, write it back.
    pub fn update(&self, offset: usize, change: impl FnOnce(u32) -> u32) {
        self.write(offset, change(self.read(offset)));
    }

    /// `e1e_flush`: have the writes so far reach the card.
    pub fn flush(&self) {
        self.read(reg::STATUS);
    }
}

/// `usleep_range`, or `msleep`.
pub fn sleep_us(micros: i64) {
    fsleep(Delta::from_micros(micros));
}

/// `udelay`.
pub fn delay_us(micros: i64) {
    udelay(Delta::from_micros(micros));
}

/// `enum e1000_mac_type`, in its order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum MacType {
    M82571,
    M82572,
    M82573,
    M82574,
    M82583,
}

/// `enum e1000_phy_type`, of those these cards have, with Linux's numbers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PhyType {
    M88 = 2,
    Igp2 = 4,
    Bm = 8,
}

/// `FLAG_*` and `FLAG2_*`, of those that matter here.
pub mod flag {
    pub const HAS_AMT: u32 = 1 << 0;
    pub const HAS_CTRLEXT_ON_LOAD: u32 = 1 << 1;
    pub const HAS_SWSM_ON_LOAD: u32 = 1 << 2;
    pub const HAS_MSIX: u32 = 1 << 3;
    pub const HAS_SMART_POWER_DOWN: u32 = 1 << 4;
    pub const RESET_OVERWRITES_LAA: u32 = 1 << 5;
    pub const TARC_SPEED_MODE_BIT: u32 = 1 << 6;
    pub const DISABLE_ASPM_L0S: u32 = 1 << 7;
    pub const DISABLE_ASPM_L1: u32 = 1 << 8;
    pub const DMA_BURST: u32 = 1 << 9;
    pub const CHECK_PHY_HANG: u32 = 1 << 10;
    pub const NO_DISABLE_RX: u32 = 1 << 11;
}

/// `struct e1000_info`.
#[derive(Debug)]
pub struct Info {
    pub mac: MacType,
    pub flags: u32,
    /// The receive part of the packet buffer in KiB.
    pub pba: u32,
}

pub static INFO_82571: Info = Info {
    mac: MacType::M82571,
    flags: flag::HAS_CTRLEXT_ON_LOAD
        | flag::HAS_SMART_POWER_DOWN
        | flag::RESET_OVERWRITES_LAA
        | flag::TARC_SPEED_MODE_BIT
        | flag::DISABLE_ASPM_L1
        | flag::DMA_BURST,
    pba: 38,
};

pub static INFO_82572: Info = Info {
    mac: MacType::M82572,
    flags: flag::HAS_CTRLEXT_ON_LOAD
        | flag::TARC_SPEED_MODE_BIT
        | flag::DISABLE_ASPM_L1
        | flag::DMA_BURST,
    pba: 38,
};

pub static INFO_82573: Info = Info {
    mac: MacType::M82573,
    flags: flag::HAS_SMART_POWER_DOWN
        | flag::HAS_AMT
        | flag::HAS_SWSM_ON_LOAD
        | flag::DISABLE_ASPM_L1
        | flag::DISABLE_ASPM_L0S,
    pba: 20,
};

pub static INFO_82574: Info = Info {
    mac: MacType::M82574,
    flags: flag::HAS_MSIX
        | flag::HAS_SMART_POWER_DOWN
        | flag::HAS_AMT
        | flag::HAS_CTRLEXT_ON_LOAD
        | flag::CHECK_PHY_HANG
        | flag::DISABLE_ASPM_L0S
        | flag::DISABLE_ASPM_L1
        | flag::NO_DISABLE_RX
        | flag::DMA_BURST,
    pba: 32,
};

pub static INFO_82583: Info = Info {
    mac: MacType::M82583,
    flags: flag::HAS_SMART_POWER_DOWN
        | flag::HAS_AMT
        | flag::HAS_CTRLEXT_ON_LOAD
        | flag::DISABLE_ASPM_L0S
        | flag::DISABLE_ASPM_L1
        | flag::NO_DISABLE_RX,
    pba: 32,
};

/// `enum e1000_fc_mode`: pause frames that are obeyed (receive) and sent
/// (transmit).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FcMode {
    None,
    RxPause,
    TxPause,
    Full,
}

/// `struct e1000_fc_info`.
pub struct Fc {
    pub high_water: u32,
    pub low_water: u32,
    /// `None`: what the NVM says (`e1000_fc_default`).
    pub requested_mode: Option<FcMode>,
    pub current_mode: FcMode,
}

/// `struct e1000_phy_info`.
pub struct Phy {
    pub kind: PhyType,
    pub id: u32,
    pub revision: u32,
    pub addr: u32,
    pub speed_downgraded: bool,
}

/// `struct e1000_nvm_info`.
pub struct Nvm {
    /// The NVM is a flash chip behind the card's own logic
    /// (`e1000_nvm_flash_hw`), not an EEPROM.
    pub flash: bool,
    pub word_size: u16,
}

/// Adaptive spacing of frames on a half-duplex link.
#[derive(Default)]
pub struct Ifs {
    pub current: u32,
    pub active: bool,
}

/// `struct e1000_hw`: the card, for whoever holds its lock.
pub struct Hw {
    pub regs: Arc<Regs>,
    pub dev: ARef<device::Device>,
    pub mac: MacType,
    pub flags: u32,
    /// Which port of the card this is.
    pub func: u32,
    pub addr: [u8; ETH_ALEN],
    pub nvm: Nvm,
    pub phy: Phy,
    pub fc: Fc,
    pub ifs: Ifs,
    /// The link may have changed: ask the PHY. Set by interrupt handlers.
    pub get_link_status: Arc<AtomicBool>,
    /// The 82571's address was changed and has to be kept in the last
    /// receive address too (`laa_is_present`).
    pub laa_is_present: bool,
    /// Times the other port did not give the semaphore back.
    pub smb_counter: u32,
}

impl Hw {
    pub fn new(
        regs: Arc<Regs>,
        dev: ARef<device::Device>,
        info: &'static Info,
        get_link_status: Arc<AtomicBool>,
    ) -> Hw {
        Hw {
            regs,
            dev,
            mac: info.mac,
            flags: info.flags,
            func: 0,
            addr: [0; ETH_ALEN],
            nvm: Nvm {
                flash: false,
                word_size: 0,
            },
            phy: Phy {
                kind: match info.mac {
                    MacType::M82571 | MacType::M82572 => PhyType::Igp2,
                    MacType::M82573 => PhyType::M88,
                    MacType::M82574 | MacType::M82583 => PhyType::Bm,
                },
                id: 0,
                revision: 0,
                addr: 1,
                speed_downgraded: false,
            },
            fc: Fc {
                high_water: 0,
                low_water: 0,
                requested_mode: None,
                current_mode: FcMode::None,
            },
            ifs: Ifs::default(),
            get_link_status,
            laa_is_present: false,
            smb_counter: 0,
        }
    }

    pub fn has(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }

    pub fn read(&self, offset: usize) -> u32 {
        self.regs.read(offset)
    }

    pub fn write(&self, offset: usize, value: u32) {
        self.regs.write(offset, value);
    }

    pub fn update(&self, offset: usize, change: impl FnOnce(u32) -> u32) {
        self.regs.update(offset, change);
    }

    pub fn flush(&self) {
        self.regs.flush();
    }
}
