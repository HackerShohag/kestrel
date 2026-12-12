// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! SMMUv2 (Arm's MMU-500), the IOMMU of Qualcomm's phones.
//!
//! For now this only reads what the boot loader left configured: the
//! identification registers, the stream match registers that are valid
//! and where their streams go. Nothing is written.

use alloc::vec::Vec;

use crate::mm::kspace;

const SCR0: usize = 0x00;
const ID0: usize = 0x20;
const ID1: usize = 0x24;
const ID2: usize = 0x28;
const ID7: usize = 0x3C;
const SGFSR: usize = 0x48;

const fn smr(n: usize) -> usize {
    0x800 + 4 * n
}

const fn s2cr(n: usize) -> usize {
    0xC00 + 4 * n
}

/// Global register space 1: one context bank attribute register each.
const fn cbar(n: usize) -> usize {
    4 * n
}

const CB_SCTLR: usize = 0x00;
const CB_TCR: usize = 0x30;
const CB_TTBR0: usize = 0x20;
const CB_FSR: usize = 0x58;

/// Read-only view of the registers.
struct Registers {
    base: usize,
    len: usize,
}

impl Registers {
    fn read32(&self, offset: usize) -> u32 {
        assert!(offset + 4 <= self.len, "SMMU register out of range");
        // SAFETY: the offset is inside the SMMU's register range, mapped as
        // device memory and reserved for the core; reading an SMMU register
        // has no side effect.
        unsafe { ((self.base + offset) as *const u32).read_volatile() }
    }

    fn read64(&self, offset: usize) -> u64 {
        u64::from(self.read32(offset)) | u64::from(self.read32(offset + 4)) << 32
    }
}

/// Report how the boot loader left the MMU-500 of the device tree, if
/// there is one.
pub(crate) fn report() {
    let Some(tree) = crate::boot::device_tree() else {
        return;
    };
    let Some(node) = tree
        .compatible("arm,mmu-500")
        .filter(|node| node.is_enabled())
    else {
        return;
    };
    let Some((base, len)) = node.reg().next() else {
        return;
    };
    let (base, len) = (base as usize, len as usize);
    crate::io::reserve(base, base + len, false);
    let Some(vaddr) = kspace::map_device(base, len) else {
        return;
    };
    let registers = Registers { base: vaddr, len };
    let (scr0, id0, id1, id2, id7) = (
        registers.read32(SCR0),
        registers.read32(ID0),
        registers.read32(ID1),
        registers.read32(ID2),
        registers.read32(ID7),
    );
    let groups = (id0 & 0xFF) as usize;
    let banks = (id1 & 0xFF) as usize;
    let page = if id1 & 1 << 31 != 0 { 0x10000 } else { 0x1000 };
    let pages = 1usize << ((id1 >> 28 & 7) + 1);
    crate::info!(
        "SMMUv2 at {:#x}: r{}p{}, sCR0 {:#x}, ID0 {:#x}, ID1 {:#x}, ID2 {:#x}, sGFSR {:#x}",
        base,
        id7 >> 4 & 0xF,
        id7 & 0xF,
        scr0,
        id0,
        id1,
        id2,
        registers.read32(SGFSR)
    );
    crate::info!(
        "SMMUv2: {} stream match groups, {} context banks, {} pages of {:#x}; registers {:#x}",
        groups,
        banks,
        pages,
        page,
        len
    );
    if 2 * pages * page > len {
        crate::warn!("SMMUv2: the register layout does not fit the device tree's range");
        return;
    }
    let mut banks_used = Vec::new();
    for group in 0..groups.min(128) {
        let smr = registers.read32(smr(group));
        if smr & 1 << 31 == 0 {
            continue;
        }
        let s2cr = registers.read32(s2cr(group));
        let kind = ["translate", "bypass", "fault", "reserved"][(s2cr >> 16 & 3) as usize];
        let bank = (s2cr & 0xFF) as usize;
        crate::info!(
            "SMMUv2: group {}: stream {:#x} mask {:#x}, {} (S2CR {:#x})",
            group,
            smr & 0xFFFF,
            smr >> 16 & 0x7FFF,
            kind,
            s2cr
        );
        if s2cr >> 16 & 3 == 0 && bank < banks && !banks_used.contains(&bank) {
            banks_used.push(bank);
        }
    }
    let gr1 = page;
    let context = pages * page;
    for bank in banks_used {
        let at = context + bank * page;
        crate::info!(
            "SMMUv2: bank {}: CBAR {:#x}, SCTLR {:#x}, TCR {:#x}, TTBR0 {:#x}, FSR {:#x}",
            bank,
            registers.read32(gr1 + cbar(bank)),
            registers.read32(at + CB_SCTLR),
            registers.read32(at + CB_TCR),
            registers.read64(at + CB_TTBR0),
            registers.read32(at + CB_FSR)
        );
    }
}
