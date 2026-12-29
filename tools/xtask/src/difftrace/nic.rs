// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What QEMU's Intel network card is told through its registers.

use std::collections::BTreeSet;

use super::{field, number};

/// The name of the card's registers in QEMU.
const REGION: &str = "e1000e-mmio";

/// The size of the register block, which is aligned to it.
const LENGTH: u64 = 0x2_0000;

/// Registers whose use depends on timing: interrupts (their causes, masks
/// and throttling, which follows the traffic) and the rings' positions.
/// What the rings carried is compared as frames.
const DATA_PATH: &[u64] = &[
    0x000c0, 0x000c4, 0x000c8, 0x000d0, 0x000d8, 0x000e8, 0x000ec, 0x000f0, 0x000f4, 0x000f8,
    0x02810, 0x02818, 0x03810, 0x03818,
];

/// The counters: read by a timer, and whenever a program asks.
const COUNTERS: std::ops::Range<u64> = 0x4000..0x4200;

/// Where the rings are: each kernel's own.
const ADDRESSES: &[u64] = &[0x02800, 0x02804, 0x03800, 0x03804];

/// The door to the PHY's registers.
const MDIC: u64 = 0x00020;
const MDIC_READ: u64 = 2 << 26;
const MDIC_READY: u64 = 1 << 28;

// Others that `NicTrace::settings` looks at.
const CTRL: u64 = 0x00000;
const EERD: u64 = 0x00014;
const EIAC: u64 = 0x000dc;
const RCTL: u64 = 0x00100;
const EXTCNF_CTRL: u64 = 0x00f00;
const RDTR: u64 = 0x02820;
const TIDV: u64 = 0x03820;
const RXCSUM: u64 = 0x05000;
const WUC: u64 = 0x05800;
const WUFC: u64 = 0x05808;
const MRQC: u64 = 0x05818;

fn name(offset: u64) -> String {
    let known = match offset {
        0x00000 => "CTRL",
        0x00008 => "STATUS",
        0x00010 => "EECD",
        0x00014 => "EERD",
        0x00018 => "CTRL_EXT",
        0x00028 => "FCAL",
        0x0002c => "FCAH",
        0x00030 => "FCT",
        0x00038 => "VET",
        0x000dc => "EIAC",
        0x000e0 => "IAM",
        0x000e4 => "IVAR",
        0x00100 => "RCTL",
        0x00170 => "FCTTV",
        0x00400 => "TCTL",
        0x00410 => "TIPG",
        0x00458 => "AIT",
        0x00e00 => "LEDCTL",
        0x00f00 => "EXTCNF_CTRL",
        0x01000 => "PBA",
        0x01010 => "EEMNGCTL",
        0x01100 => "PBA_ECC",
        0x02160 => "FCRTL",
        0x02168 => "FCRTH",
        0x02800 => "RDBAL",
        0x02804 => "RDBAH",
        0x02808 => "RDLEN",
        0x02820 => "RDTR",
        0x02828 => "RXDCTL0",
        0x0282c => "RADV",
        0x03800 => "TDBAL",
        0x03804 => "TDBAH",
        0x03808 => "TDLEN",
        0x03820 => "TIDV",
        0x03828 => "TXDCTL0",
        0x0382c => "TADV",
        0x03840 => "TARC0",
        0x03928 => "TXDCTL1",
        0x03940 => "TARC1",
        0x05000 => "RXCSUM",
        0x05008 => "RFCTL",
        0x05800 => "WUC",
        0x05808 => "WUFC",
        0x05818 => "MRQC",
        0x05820 => "MANC",
        0x05860 => "MANC2H",
        0x05b00 => "GCR",
        0x05b30 => "FACTPS",
        0x05b50 => "SWSM",
        0x05b54 => "FWSM",
        0x05b64 => "GCR2",
        _ => "",
    };
    match offset {
        _ if !known.is_empty() => known.to_string(),
        0x05200..0x05400 => format!("MTA[{}]", (offset - 0x5200) / 4),
        0x05400..0x05480 if offset & 4 == 0 => format!("RAL[{}]", (offset - 0x5400) / 8),
        0x05400..0x05480 => format!("RAH[{}]", (offset - 0x5400) / 8),
        0x05600..0x05800 => format!("VFTA[{}]", (offset - 0x5600) / 4),
        0x05c00..0x05c80 => format!("RETA[{}]", (offset - 0x5c00) / 4),
        0x05c80..0x05ca8 => format!("RSSRK[{}]", (offset - 0x5c80) / 4),
        _ => format!("{offset:#07x}"),
    }
}

/// The pages of the PHY's registers are chosen with this one.
const PHY_PAGE: u64 = 22;
/// The PHY's power is in here.
const PHY_CONTROL: u64 = 0;

/// What an access is to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    Register(u64),
    Phy(u64),
}

/// An access to a register of the card or of its PHY.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Access {
    pub write: bool,
    pub place: Place,
    pub value: u64,
}

impl Access {
    pub fn line(&self) -> String {
        let rw = if self.write { 'W' } else { 'R' };
        match self.place {
            Place::Phy(register) => format!("{rw} PHY {register} {:#06x}", self.value),
            Place::Register(offset) if ADDRESSES.contains(&offset) => {
                format!("{rw} {} <address>", name(offset))
            }
            Place::Register(offset) => format!("{rw} {} {:#x}", name(offset), self.value),
        }
    }
}

/// The accesses to the card's registers, but for those that depend on
/// timing.
#[derive(Default, Debug)]
pub struct NicTrace {
    pub accesses: Vec<Access>,
}

impl NicTrace {
    /// A line of the trace with a register access, if it is the card's.
    pub fn access(&mut self, write: bool, region: &str, line: &str) {
        if region != REGION {
            return;
        }
        let (Some(addr), Some(value)) = (
            field(line, "addr").and_then(number),
            field(line, "value").and_then(number),
        ) else {
            return;
        };
        let offset = addr % LENGTH;
        if DATA_PATH.contains(&offset) || COUNTERS.contains(&offset) {
            return;
        }
        let access = if offset == MDIC {
            // What is read is in the answer. The other reads wait for it, or
            // for a write to be done.
            let reading = value & MDIC_READ != 0;
            if write == reading || (!write && value & MDIC_READY == 0) {
                return;
            }
            Access {
                write,
                place: Place::Phy(value >> 16 & 0x1f),
                value: value & 0xffff,
            }
        } else {
            Access {
                write,
                place: Place::Register(offset),
                value,
            }
        };
        self.accesses.push(access);
    }

    /// Everything, a line for each access. One that is repeated at once,
    /// with the same outcome, is polling and has one line.
    pub fn lines(&self) -> Vec<String> {
        folded(self.accesses.iter())
    }

    /// How the card is set: what is written to it, in order. Left out is
    /// what comes at any time, from the timer that watches the link:
    ///
    /// - who may use the PHY and the NVM (`EXTCNF_CTRL`), and the PHY's page;
    /// - the words asked of the NVM ([`Self::nvm_words`] has them);
    /// - the demand to write descriptors back (`FPD` of `TIDV` and `RDTR`);
    /// - that no interrupt cause clears itself (`EIAC`): Kestrel says so to
    ///   any card that has MSI-X, Linux only where it uses it.
    ///
    /// And what Linux does with the card and Kestrel's stack has no use for:
    ///
    /// - checksums and a hash of the addresses for each frame that is
    ///   received (`RXCSUM`, `MRQC`, `RETA`, `RSSRK`);
    /// - time stamps (the registers from 0xb600 on);
    /// - VLAN tags taken out of the frames (`CTRL`'s `VME`);
    /// - waking the machine: when it is switched off, Linux stops the card
    ///   from reaching memory, sets what may wake it (`WUC` and `WUFC`) and
    ///   puts the PHY to sleep once more. The interface is down already
    ///   then.
    ///
    /// The VLAN filter is on in Kestrel and not in Linux (`RCTL`'s `VFE`):
    /// `e1000e_set_rx_mode` turns it on, and then writes back what it had
    /// read before. So Linux writes `RCTL` twice; a value that it has
    /// already is left out.
    pub fn settings(&self) -> Vec<String> {
        const VME: u64 = 1 << 30;
        const VFE: u64 = 1 << 18;
        const FPD: u64 = 1 << 31;
        let mut settings: Vec<Access> = Vec::new();
        for access in self.accesses.iter().filter(|access| access.write) {
            let mut access = *access;
            match access.place {
                Place::Phy(PHY_PAGE) => continue,
                Place::Phy(_) => {}
                Place::Register(offset) => match offset {
                    EXTCNF_CTRL | EERD => continue,
                    EIAC if access.value == 0 => continue,
                    TIDV | RDTR if access.value & FPD != 0 => continue,
                    RXCSUM | MRQC | 0x05c00..0x05ca8 | 0x0b600..0x0b700 => continue,
                    CTRL => access.value &= !VME,
                    RCTL => access.value &= !VFE,
                    _ => {}
                },
            }
            let again = |before: &Access| before.place == access.place;
            if access.place == Place::Register(RCTL)
                && settings.iter().rev().find(|before| again(before)) == Some(&access)
            {
                continue;
            }
            settings.push(access);
        }
        // Both end by giving the card back to the firmware, once more.
        let given_back = settings.pop();
        while let Some(Place::Register(WUC | WUFC | CTRL) | Place::Phy(PHY_CONTROL)) =
            settings.last().map(|last| last.place)
        {
            settings.pop();
        }
        settings.extend(given_back);
        folded(settings.iter())
    }

    /// The words of the NVM that the driver reads, each once.
    pub fn nvm_words(&self) -> Vec<String> {
        let words: BTreeSet<u64> = self
            .accesses
            .iter()
            .filter(|access| access.write && access.place == Place::Register(EERD))
            .map(|access| access.value >> 2)
            .collect();
        words
            .iter()
            .map(|word| format!("word {word:#04x}"))
            .collect()
    }
}

/// The lines of `accesses`, one for those that are the same in a row.
fn folded<'a>(accesses: impl Iterator<Item = &'a Access>) -> Vec<String> {
    let mut lines: Vec<String> = accesses.map(Access::line).collect();
    lines.dedup();
    lines
}
