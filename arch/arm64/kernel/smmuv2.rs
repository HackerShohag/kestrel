// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! SMMUv2 (Arm's MMU-500), the IOMMU of Qualcomm's phones.
//!
//! Requests carry a stream identifier. A stream match register (SMR)
//! matches identifiers to a group, and the group's S2CR sends them to a
//! context bank, which translates them through page tables in the CPU's
//! stage-1 format. Each DMA space has a bank of its own, its ASID the
//! bank's number.
//!
//! Requests no SMR matches fault (sCR0.USFCFG; the SMMU is not used if
//! the firmware left that off). Even so, every stream that a device tree
//! node names gets a group of the core's at boot, sent to a *blocking*
//! bank whose tables map nothing: whether a device is blocked then does
//! not depend on how Qualcomm's hypervisor, which traps these registers,
//! treats unmatched streams, and attaching a stream to a space is one
//! S2CR write (detaching sends it back).
//!
//! The boot loader leaves groups of its own, in banks with translation
//! off: the display scanning out the splash screen, storage. Linux keeps
//! them bypassing until a driver attaches the device. The core does not:
//! the display's streams go to a space that maps the framebuffer alone at
//! its physical address (`boot_masters`, then `dma::init`), and then
//! `seal` blocks the rest.
//!
//! Only S2CR type "translate" is ever written: Qualcomm's hypervisor turns
//! some writes of the other types into others (Linux's bypass quirk).
//! Faults are recorded, not signalled: a bank's first fault stays in its
//! fault status register until `take_faults` reads it. Without
//! `dma-coherent` the SMMU does not snoop the CPU's caches, so page tables
//! are cleaned to memory after each write and devices get non-cacheable
//! mappings.

use alloc::vec::Vec;
use core::arch::asm;

use crate::dma::{BootMaster, DmaFault, Stream};
use crate::mm::{PAGE_SIZE, frame, kspace, phys_to_virt};
use crate::streams::streams_of;
use crate::sync::{Once, SpinLock};

// Global register space 0.
const SCR0: usize = 0x00;
const SACR: usize = 0x10;
const ID0: usize = 0x20;
const ID1: usize = 0x24;
const ID2: usize = 0x28;
const ID7: usize = 0x3C;
const SGFSR: usize = 0x48;
const SGFSYNR0: usize = 0x50;
const SGFSYNR1: usize = 0x54;

const fn smr(n: usize) -> usize {
    0x800 + 4 * n
}

const fn s2cr(n: usize) -> usize {
    0xC00 + 4 * n
}

// Global register space 1, one register per context bank.
const fn cbar(n: usize) -> usize {
    4 * n
}

const fn cbfrsynra(n: usize) -> usize {
    0x400 + 4 * n
}

const fn cba2r(n: usize) -> usize {
    0x800 + 4 * n
}

// A context bank's registers.
const CB_SCTLR: usize = 0x00;
const CB_ACTLR: usize = 0x04;
const CB_TCR2: usize = 0x10;
const CB_TTBR0: usize = 0x20;
const CB_TTBR1: usize = 0x28;
const CB_TCR: usize = 0x30;
const CB_MAIR0: usize = 0x38;
const CB_MAIR1: usize = 0x3C;
const CB_FSR: usize = 0x58;
const CB_FAR: usize = 0x60;
const CB_FSYNR0: usize = 0x68;
const CB_TLBIASID: usize = 0x610;
const CB_TLBSYNC: usize = 0x7F0;
const CB_TLBSTATUS: usize = 0x7F4;

const SCR0_CLIENTPD: u32 = 1 << 0;
const SCR0_USFCFG: u32 = 1 << 10;
const ID0_SMS: u32 = 1 << 27;
const ID0_S1TS: u32 = 1 << 30;
const ID2_PTFS_4K: u32 = 1 << 12;
const SMR_VALID: u32 = 1 << 31;
/// MMU-500's auxiliary configuration: writes to the banks' ACTLRs stick
/// only with CACHE_LOCK clear (r2p0 on); unmatched streams and bypassing
/// groups may use the TLB.
const SACR_CACHE_LOCK: u32 = 1 << 26;
const SACR_S2CRB_TLBEN: u32 = 1 << 10;
const SACR_SMTNMB_TLBEN: u32 = 1 << 8;
/// MMU-500's next-page prefetcher, off for several errata (as in Linux).
const ACTLR_CPRE: u32 = 1 << 1;
/// Stage 1 translates, stage 2 bypasses; the weakest shareability and
/// memory type on bypass, so that the tables' attributes decide.
const CBAR_S1: u32 = 1 << 16 | 3 << 8 | 0xF << 12;
const CBA2R_VA64: u32 = 1;
/// Translate, take the access flag as set, report faults, ASIDs private
/// to the bank; a faulting request is terminated, not stalled.
const SCTLR: u32 = 1 | 1 << 1 | 1 << 2 | 1 << 5 | 1 << 12;
/// Every fault status bit.
const FSR_FAULT: u32 = 0xC000_01FE;
const FSYNR0_WNR: u32 = 1 << 4;
/// Memory attributes 0 to 3: non-cacheable, write-back, device, inner
/// non-cacheable outer write-back (Linux's order).
const MAIR0: u32 = 0xF404_FF44;

const PATIENCE: usize = 100_000_000;

/// The display controllers that Linux gives an identity domain on
/// Qualcomm's SMMUs because the boot loader leaves them scanning out.
const DISPLAYS: &[&str] = &[
    "qcom,mdss",
    "qcom,sc7180-mdss",
    "qcom,sc7280-mdss",
    "qcom,sc8180x-mdss",
    "qcom,sc8280xp-mdss",
    "qcom,sdm670-mdss",
    "qcom,sdm845-mdss",
    "qcom,sm6115-mdss",
    "qcom,sm6350-mdss",
    "qcom,sm8150-mdss",
    "qcom,sm8250-mdss",
];

/// A DMA space as the SMMU knows it: its context bank.
#[derive(Clone, Copy)]
pub(crate) struct Space {
    bank: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Bank {
    /// Never configured.
    Unused,
    /// Configured with the empty tables: blocks.
    Free,
    /// The bank of the blocking groups.
    Blocking,
    /// A space's.
    Space,
    /// Left by the boot loader, until `seal`.
    BootLoader,
}

/// A group of the core's, or one the boot loader left.
#[derive(Clone, Copy)]
struct Group {
    stream: Stream,
    bank: usize,
    boot_loader: bool,
}

struct Registers {
    base: usize,
    len: usize,
}

impl Registers {
    fn check(&self, offset: usize, width: usize) {
        assert!(offset + width <= self.len, "SMMU register out of range");
    }

    fn read32(&self, offset: usize) -> u32 {
        self.check(offset, 4);
        // SAFETY: the offset is inside the SMMU's register range, mapped as
        // device memory and reserved for the core; reading an SMMU register
        // has no side effect.
        unsafe { ((self.base + offset) as *const u32).read_volatile() }
    }

    fn read64(&self, offset: usize) -> u64 {
        self.check(offset, 8);
        // SAFETY: as in `read32`.
        unsafe { ((self.base + offset) as *const u64).read_volatile() }
    }

    fn write32(&self, offset: usize, value: u32) {
        self.check(offset, 4);
        // SAFETY: as in `read32`. The SMMU only changes how devices reach
        // memory, as this module directs it.
        unsafe { ((self.base + offset) as *mut u32).write_volatile(value) }
    }

    fn write64(&self, offset: usize, value: u64) {
        self.check(offset, 8);
        // SAFETY: as in `write32`.
        unsafe { ((self.base + offset) as *mut u64).write_volatile(value) }
    }
}

struct Smmu {
    registers: Registers,
    /// Where global register space 1 and the context banks begin, and the
    /// size of a register page.
    gr1: usize,
    banks_at: usize,
    page: usize,
    banks: Vec<Bank>,
    groups: Vec<Option<Group>>,
    blocking: usize,
    /// The blocking bank's tables: one zeroed frame.
    empty: usize,
    coherent: bool,
    pasize: u32,
    phandle: u32,
}

static SMMU: Once<SpinLock<Smmu>> = Once::new();
/// Whether the SMMU is coherent, readable without its lock (for
/// `leaf_entry` and `sync`, which run under the DMA space's lock).
static COHERENT: Once<bool> = Once::new();

/// Make memory writes visible to the SMMU before what follows.
fn barrier() {
    // SAFETY: a barrier has no effect besides ordering.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) }
}

impl Smmu {
    fn bank(&self, bank: usize) -> usize {
        self.banks_at + bank * self.page
    }

    fn wait(&self, done: impl Fn(&Smmu) -> bool) {
        for _ in 0..PATIENCE {
            if done(self) {
                return;
            }
            core::hint::spin_loop();
        }
        panic!("the SMMU does not respond");
    }

    /// Drop what bank `bank` caches, and wait until it has.
    fn flush(&self, bank: usize) {
        barrier();
        let at = self.bank(bank);
        self.registers.write32(at + CB_TLBIASID, bank as u32);
        self.registers.write32(at + CB_TLBSYNC, 0);
        self.wait(|smmu| smmu.registers.read32(at + CB_TLBSTATUS) & 1 == 0);
    }

    /// Point bank `bank` at the tables at `root`, translating at stage 1
    /// with 48-bit input addresses and 4 KiB pages.
    fn configure(&self, bank: usize, root: usize) {
        let registers = &self.registers;
        let at = self.bank(bank);
        registers.write32(at + CB_SCTLR, 0);
        registers.write32(self.gr1 + cba2r(bank), CBA2R_VA64);
        registers.write32(self.gr1 + cbar(bank), CBAR_S1);
        // Accesses from upstream sign-extend nothing; 16-bit ASIDs; the
        // output size.
        registers.write32(at + CB_TCR2, 7 << 15 | 1 << 4 | self.pasize);
        // No second table (EPD1); 4 KiB granule; tables walked write-back
        // inner shareable if the SMMU snoops the caches, otherwise
        // non-cacheable outer shareable; T0SZ 16.
        let walk = if self.coherent {
            3 << 12 | 1 << 10 | 1 << 8
        } else {
            2 << 12
        };
        registers.write32(at + CB_TCR, 1 << 23 | walk | 16);
        let asid = (bank as u64) << 48;
        registers.write64(at + CB_TTBR0, root as u64 | asid);
        registers.write64(at + CB_TTBR1, asid);
        registers.write32(at + CB_MAIR0, MAIR0);
        registers.write32(at + CB_MAIR1, 0);
        let actlr = registers.read32(at + CB_ACTLR);
        registers.write32(at + CB_ACTLR, actlr & !ACTLR_CPRE);
        registers.write32(at + CB_FSR, FSR_FAULT);
        registers.write32(at + CB_SCTLR, SCTLR);
        self.flush(bank);
    }

    /// Send group `group`'s streams to bank `bank`, then, for a new group,
    /// make it match `stream`.
    fn write_group(&mut self, group: usize, stream: Stream, bank: usize, boot_loader: bool) {
        self.registers.write32(s2cr(group), bank as u32);
        self.registers.write32(
            smr(group),
            SMR_VALID | u32::from(stream.mask) << 16 | u32::from(stream.id),
        );
        self.groups[group] = Some(Group {
            stream,
            bank,
            boot_loader,
        });
    }

    /// The group that matches exactly `stream`.
    fn group_of(&self, stream: Stream) -> Option<usize> {
        self.groups
            .iter()
            .position(|group| group.is_some_and(|group| group.stream == stream))
    }

    /// Give `stream` a blocking group, unless a group matches it already
    /// (or matches some of the same identifiers: that group then decides,
    /// and the stream can never be attached on its own).
    fn block(&mut self, stream: Stream) -> bool {
        if self
            .groups
            .iter()
            .flatten()
            .any(|group| group.stream.overlaps(stream))
        {
            return true;
        }
        let Some(free) = self.groups.iter().position(Option::is_none) else {
            return false;
        };
        self.write_group(free, stream, self.blocking, false);
        true
    }
}

/// The MMU-500 in the device tree, if there is one, with its registers'
/// range and its phandle.
fn find() -> Option<(usize, usize, u32, bool)> {
    let tree = crate::boot::device_tree()?;
    let node = tree
        .compatible("arm,mmu-500")
        .filter(|node| node.is_enabled())?;
    let (base, len) = node.reg().next()?;
    Some((
        base as usize,
        len as usize,
        node.u32("phandle")?,
        node.property("dma-coherent").is_some(),
    ))
}

/// Find the MMU-500 and take it over: a blocking group for every stream
/// the device tree names, the boot loader's groups left as they are until
/// `seal`.
pub(crate) fn init() {
    let Some((base, len, phandle, coherent)) = find() else {
        return;
    };
    if crate::boot::cmdline()
        .split_whitespace()
        .any(|word| word == "nosmmu")
    {
        crate::warn!("SMMUv2: left as the boot loader set it (nosmmu); DMA is refused");
        return;
    }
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
    let page = if id1 & 1 << 31 != 0 { 0x10000 } else { 0x1000 };
    let pages = 1usize << ((id1 >> 28 & 7) + 1);
    // Qualcomm's hypervisor does not emulate groups past 128 reliably.
    let groups = ((id0 & 0xFF) as usize).min(128);
    let banks = (id1 & 0xFF) as usize;
    crate::info!(
        "SMMUv2 at {:#x}: MMU-500 r{}p{}, {} groups, {} context banks",
        base,
        id7 >> 4 & 0xF,
        id7 & 0xF,
        groups,
        banks
    );
    if id0 & ID0_S1TS == 0 || id0 & ID0_SMS == 0 || id2 & ID2_PTFS_4K == 0 {
        crate::warn!("SMMUv2: no stage 1, stream matching or 4 KiB pages; not used");
        return;
    }
    // The upstream bus carries 48-bit addresses, as T0SZ 16 needs.
    if id2 >> 8 & 0xF < 5 || banks < 2 || groups == 0 || 2 * pages * page > len {
        crate::warn!("SMMUv2: address size, banks or register layout unusable; not used");
        return;
    }
    if scr0 & SCR0_CLIENTPD != 0 || scr0 & SCR0_USFCFG == 0 {
        crate::warn!(
            "SMMUv2: left bypassing (sCR0 {:#x}); devices are not confined, not used",
            scr0
        );
        return;
    }
    let Some(empty) = frame::alloc_zeroed(0) else {
        crate::warn!("SMMUv2: no memory for its tables");
        return;
    };
    if !coherent {
        super::clean_invalidate_data_cache(phys_to_virt(empty), PAGE_SIZE);
    }
    let mut smmu = Smmu {
        registers,
        gr1: page,
        banks_at: pages * page,
        page,
        banks: alloc::vec![Bank::Unused; banks],
        groups: alloc::vec![None; groups],
        blocking: banks - 1,
        empty,
        coherent,
        pasize: (id2 >> 4 & 0xF).min(5),
        phandle,
    };
    let mut sacr = smmu.registers.read32(SACR);
    if id7 >> 4 & 0xF >= 2 {
        sacr &= !SACR_CACHE_LOCK;
    }
    smmu.registers
        .write32(SACR, sacr | SACR_SMTNMB_TLBEN | SACR_S2CRB_TLBEN);

    // The boot loader's groups, and the banks they use.
    for group in 0..groups {
        let smr = smmu.registers.read32(smr(group));
        if smr & SMR_VALID == 0 {
            continue;
        }
        let s2cr = smmu.registers.read32(s2cr(group));
        let bank = (s2cr & 0xFF) as usize;
        let stream = Stream {
            id: smr as u16,
            mask: (smr >> 16 & 0x7FFF) as u16,
        };
        crate::info!(
            "SMMUv2: the boot loader left stream {:#x}/{:#x} in group {}",
            stream.id,
            stream.mask,
            group
        );
        if bank < banks {
            smmu.banks[bank] = Bank::BootLoader;
        }
        smmu.groups[group] = Some(Group {
            stream,
            bank,
            boot_loader: true,
        });
    }
    let Some(blocking) = (0..banks)
        .rev()
        .find(|&bank| smmu.banks[bank] == Bank::Unused)
    else {
        crate::warn!("SMMUv2: the boot loader uses every context bank; not used");
        return;
    };
    smmu.blocking = blocking;
    smmu.banks[blocking] = Bank::Blocking;
    smmu.configure(blocking, empty);

    // Every stream the device tree names.
    let tree = crate::boot::device_tree().expect("found above");
    let mut named = Vec::new();
    tree.for_each(&mut |node| {
        if node.property("iommus").is_some()
            && let Some(streams) = streams_of(&tree, &node, phandle)
        {
            named.extend(streams);
        }
        true
    });
    let mut blocked = 0;
    for stream in named {
        if smmu.block(stream) {
            blocked += 1;
        } else {
            crate::warn!("SMMUv2: no group left for stream {:#x}", stream.id);
        }
    }
    // Clear what global faults the boot loader left.
    let sgfsr = smmu.registers.read32(SGFSR);
    smmu.registers.write32(SGFSR, sgfsr);
    crate::info!(
        "SMMUv2: {} device tree streams blocked until attached",
        blocked
    );
    // The SDM845's firmware slows non-real-time clients (USB, UFS) with
    // the wait-for-safe logic unless asked not to, as Linux does
    // (`qcom_sdm845_smmu500_reset`); without the call they only run slower.
    if tree
        .compatible("qcom,sdm845-smmu-500")
        .is_some_and(|node| node.is_enabled())
        && !super::scm::smmu_wait_safe(false)
    {
        crate::warn!("SMMUv2: the firmware did not turn the wait-for-safe logic off");
    }
    COHERENT.call_once(|| coherent);
    SMMU.call_once(|| SpinLock::new(smmu));
}

/// Whether the core drives an SMMUv2.
pub(crate) fn active() -> bool {
    SMMU.get().is_some()
}

/// The depth of the IO page tables, or 0 without an SMMUv2.
pub(crate) fn levels() -> usize {
    if active() { 4 } else { 0 }
}

/// How many DMA spaces there can be at once.
pub(crate) fn max_spaces() -> usize {
    SMMU.get().map_or(0, |smmu| smmu.lock().banks.len() - 1)
}

/// The phandle of the SMMU, which the device tree's `iommus` names.
pub(crate) fn phandle() -> Option<u32> {
    SMMU.get().map(|smmu| smmu.lock().phandle)
}

/// A page descriptor: non-cacheable and outer shareable for devices that
/// do not snoop the caches, as Linux maps them; never executable; global
/// to the bank's ASID.
pub(crate) fn leaf_entry(paddr: usize, writable: bool) -> u64 {
    let attributes = if COHERENT.get().copied().unwrap_or(false) {
        1 << 2 | 3 << 8
    } else {
        2 << 8
    };
    let access = if writable { 0b01 << 6 } else { 0b11 << 6 };
    paddr as u64 | 0b11 | attributes | access | 1 << 10 | 1 << 11 | 1 << 53 | 1 << 54
}

/// Whether the SMMU and its devices snoop the caches (`dma-coherent`).
pub(crate) fn coherent() -> bool {
    COHERENT.get().copied().unwrap_or(true)
}

/// Make CPU writes at `vaddr` visible to an SMMU, and devices, that do
/// not snoop the caches: clean them to memory and drop the lines.
pub(crate) fn sync(vaddr: usize, len: usize) {
    if !coherent() {
        super::clean_invalidate_data_cache(vaddr, len);
    }
}

/// A bank translating through the tables at `root`.
pub(crate) fn create(root: usize) -> Option<Space> {
    let mut smmu = SMMU.get()?.lock();
    let bank = smmu
        .banks
        .iter()
        .position(|&bank| bank == Bank::Free || bank == Bank::Unused)?;
    smmu.banks[bank] = Bank::Space;
    smmu.configure(bank, root);
    Some(Space { bank })
}

/// Free a space's bank, which no group sends streams to any more: it
/// blocks from now on.
pub(crate) fn destroy(space: Space) {
    let Some(smmu) = SMMU.get() else {
        return;
    };
    let mut smmu = smmu.lock();
    assert!(
        smmu.groups
            .iter()
            .flatten()
            .all(|group| group.bank != space.bank),
        "an SMMU bank freed with streams still in it"
    );
    let empty = smmu.empty;
    smmu.configure(space.bank, empty);
    smmu.banks[space.bank] = Bank::Free;
}

/// Drop what the SMMU caches of `space`'s tables.
pub(crate) fn flush(space: Space) {
    if let Some(smmu) = SMMU.get() {
        smmu.lock().flush(space.bank);
    }
}

/// Send `streams` to `space`'s bank. False, and nothing changed, if one of
/// them has no group of its own.
pub(crate) fn attach_streams(space: Space, streams: &[Stream]) -> bool {
    let Some(smmu) = SMMU.get() else {
        return false;
    };
    let mut smmu = smmu.lock();
    let Some(groups) = streams
        .iter()
        .map(|&stream| smmu.group_of(stream))
        .collect::<Option<Vec<usize>>>()
    else {
        return false;
    };
    for group in groups {
        let stream = smmu.groups[group].expect("found above").stream;
        smmu.write_group(group, stream, space.bank, false);
    }
    true
}

/// Send `streams` back to the blocking bank.
pub(crate) fn detach_streams(streams: &[Stream]) {
    let Some(smmu) = SMMU.get() else {
        return;
    };
    let mut smmu = smmu.lock();
    let blocking = smmu.blocking;
    for &stream in streams {
        if let Some(group) = smmu.group_of(stream) {
            smmu.write_group(group, stream, blocking, false);
        }
    }
}

/// The display controllers the boot loader leaves scanning out of the
/// framebuffer, and the framebuffer: they keep reading it, and nothing
/// else.
pub(crate) fn boot_masters() -> Vec<BootMaster> {
    let (Some(phandle), Some(tree)) = (phandle(), crate::boot::device_tree()) else {
        return Vec::new();
    };
    let Some(framebuffer) = tree.compatible("simple-framebuffer") else {
        return Vec::new();
    };
    let region = framebuffer
        .u32("memory-region")
        .and_then(|region| tree.by_phandle(region))
        .unwrap_or(framebuffer);
    let Some((base, len)) = region.reg().next() else {
        return Vec::new();
    };
    let mut masters = Vec::new();
    tree.for_each(&mut |node| {
        if DISPLAYS.iter().any(|&display| node.is_compatible(display))
            && let Some(streams) = streams_of(&tree, &node, phandle)
            && !streams.is_empty()
        {
            masters.push((streams, alloc::vec![(base as usize, len as usize)]));
        }
        true
    });
    masters
}

/// Block every group the boot loader left that is still in one of its
/// banks, and make those banks blocking ones.
pub(crate) fn seal() {
    let Some(smmu) = SMMU.get() else {
        return;
    };
    let mut smmu = smmu.lock();
    let blocking = smmu.blocking;
    for group in 0..smmu.groups.len() {
        let Some(found) = smmu.groups[group] else {
            continue;
        };
        if found.boot_loader {
            crate::info!(
                "SMMUv2: blocking the boot loader's stream {:#x}/{:#x}",
                found.stream.id,
                found.stream.mask
            );
            smmu.write_group(group, found.stream, blocking, false);
        }
    }
    let empty = smmu.empty;
    for bank in 0..smmu.banks.len() {
        if smmu.banks[bank] == Bank::BootLoader {
            smmu.configure(bank, empty);
            smmu.banks[bank] = Bank::Free;
        }
    }
}

/// Move the recorded faults to `out`: each bank's first since the last
/// call, and the global one (a stream no group matched).
pub(crate) fn take_faults(out: &mut Vec<DmaFault>) {
    let Some(smmu) = SMMU.get() else {
        return;
    };
    let smmu = smmu.lock();
    let registers = &smmu.registers;
    for bank in 0..smmu.banks.len() {
        if smmu.banks[bank] == Bank::Unused || smmu.banks[bank] == Bank::BootLoader {
            continue;
        }
        let at = smmu.bank(bank);
        let fsr = registers.read32(at + CB_FSR);
        if fsr & FSR_FAULT == 0 {
            continue;
        }
        out.push(DmaFault {
            requester: registers.read32(smmu.gr1 + cbfrsynra(bank)) as u16,
            address: registers.read64(at + CB_FAR) & !0xFFF,
            write: registers.read32(at + CB_FSYNR0) & FSYNR0_WNR != 0,
        });
        registers.write32(at + CB_FSR, fsr);
    }
    let sgfsr = registers.read32(SGFSR);
    if sgfsr != 0 {
        out.push(DmaFault {
            requester: registers.read32(SGFSYNR1) as u16,
            address: 0,
            write: registers.read32(SGFSYNR0) & 1 << 1 != 0,
        });
        registers.write32(SGFSR, sgfsr);
    }
}
