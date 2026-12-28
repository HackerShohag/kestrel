// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! PCI: configuration space through ECAM, enumeration, and handles on
//! functions.
//!
//! Configuration space belongs to the core. Through it a function's
//! registers can be moved anywhere in the physical address space (its
//! BARs), the function can be allowed to master the bus, and its interrupts
//! can be aimed at any CPU and vector (MSI). Safe code gets a handle on a
//! function, [`PciFunction`], that reads all of configuration space but
//! writes only what can do none of that.
//!
//! The host bridges come from the ACPI MCFG table on x86 and from device
//! tree nodes compatible with `pci-host-ecam-generic` otherwise. Where no
//! firmware has given the BARs addresses (QEMU's `virt` booted without
//! firmware), the core assigns them from the bridge's windows. Bus
//! mastering is switched off for every function at boot: a function
//! masters the bus only once the core lets it.

use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

/// Where a function is.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct PciAddress {
    pub segment: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl PciAddress {
    /// The requester identifier the function's memory requests carry: what
    /// an IOMMU knows it by.
    pub fn requester_id(&self) -> u16 {
        u16::from(self.bus) << 8 | u16::from(self.device) << 3 | u16::from(self.function)
    }
}

impl fmt::Display for PciAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04x}:{:02x}:{:02x}.{}",
            self.segment, self.bus, self.device, self.function
        )
    }
}

/// What a BAR or a window holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BarKind {
    Memory32,
    Memory64,
    Io,
}

/// A base address register, as the core found or assigned it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Bar {
    /// Where the CPU reaches the registers: a physical address, or for
    /// `Io` a port.
    pub address: u64,
    pub size: u64,
    pub kind: BarKind,
    pub prefetchable: bool,
}

/// A function, as enumeration found it.
#[derive(Clone, Debug)]
pub struct FunctionInfo {
    pub address: PciAddress,
    pub vendor: u16,
    pub device: u16,
    /// Class, subclass and programming interface: `0x020000` is an
    /// Ethernet controller.
    pub class: u32,
    /// The BARs that decode something. A 64-bit BAR takes two slots and is
    /// listed in the first.
    pub bars: [Option<Bar>; 6],
}

/// A range of addresses a host bridge forwards to PCI.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Window {
    pub kind: BarKind,
    pub prefetchable: bool,
    /// Where the window starts on the PCI side.
    pub pci: u64,
    /// Where it starts on the CPU side.
    pub cpu: u64,
    pub size: u64,
}

/// Parse a host bridge's `ranges`: entries of three PCI address cells,
/// `parent_cells` CPU address cells and two size cells.
pub fn parse_ranges(cells: &[u32], parent_cells: usize) -> Vec<Window> {
    if !(1..=2).contains(&parent_cells) {
        return Vec::new();
    }
    let number = |cells: &[u32]| {
        cells
            .iter()
            .fold(0u64, |sum, &cell| sum << 32 | u64::from(cell))
    };
    cells
        .chunks_exact(3 + parent_cells + 2)
        .filter_map(|entry| {
            let flags = entry[0];
            let kind = match flags >> 24 & 3 {
                1 => BarKind::Io,
                2 => BarKind::Memory32,
                3 => BarKind::Memory64,
                _ => return None,
            };
            Some(Window {
                kind,
                prefetchable: flags & 1 << 30 != 0,
                pci: number(&entry[1..3]),
                cpu: number(&entry[3..3 + parent_cells]),
                size: number(&entry[3 + parent_cells..]),
            })
        })
        .filter(|window| window.size > 0)
        .collect()
}

/// Gives BARs addresses from a host bridge's memory windows.
pub struct Allocator {
    /// The windows, each with the offset of its first free byte.
    windows: Vec<(Window, u64)>,
}

impl Allocator {
    pub fn new(windows: &[Window]) -> Allocator {
        Allocator {
            windows: windows
                .iter()
                .filter(|window| window.kind != BarKind::Io)
                .map(|&window| (window, 0))
                .collect(),
        }
    }

    /// Find room for a BAR of `size` bytes (a power of two): its address on
    /// the PCI side and on the CPU side. A 32-bit BAR needs a window below
    /// 4 GiB; a 64-bit one takes that too, and a 64-bit window when the
    /// other is full. A BAR that is not prefetchable is never put in a
    /// prefetchable window.
    pub fn allocate(&mut self, size: u64, kind: BarKind, prefetchable: bool) -> Option<(u64, u64)> {
        let wanted: &[BarKind] = match kind {
            BarKind::Memory32 => &[BarKind::Memory32],
            BarKind::Memory64 => &[BarKind::Memory32, BarKind::Memory64],
            BarKind::Io => &[],
        };
        for &want in wanted {
            for (window, used) in &mut self.windows {
                if window.kind != want || (window.prefetchable && !prefetchable) {
                    continue;
                }
                let Some(start) = window
                    .pci
                    .checked_add(*used)
                    .and_then(|free| free.checked_next_multiple_of(size))
                else {
                    continue;
                };
                let Some(end) = start.checked_add(size) else {
                    continue;
                };
                let fits = end <= window.pci + window.size
                    && (kind != BarKind::Memory32 || end <= 1 << 32);
                if fits {
                    *used = end - window.pci;
                    return Some((start, window.cpu + (start - window.pci)));
                }
            }
        }
        None
    }
}

/// Configuration space of one function, a 32-bit register at a time.
pub trait Config {
    fn read32(&self, offset: u16) -> u32;
    fn write32(&self, offset: u16, value: u32);

    fn read16(&self, offset: u16) -> u16 {
        (self.read32(offset & !3) >> (8 * (offset & 2))) as u16
    }

    fn read8(&self, offset: u16) -> u8 {
        (self.read32(offset & !3) >> (8 * (offset & 3))) as u8
    }
}

/// The command register, and its bits.
pub const COMMAND: u16 = 0x04;
pub const COMMAND_IO: u16 = 1 << 0;
pub const COMMAND_MEMORY: u16 = 1 << 1;
pub const COMMAND_BUS_MASTER: u16 = 1 << 2;
/// The command register's upper byte.
#[cfg(target_os = "none")]
const COMMAND_HIGH: u16 = COMMAND + 1;
/// The function does not drive its legacy interrupt pin.
#[cfg(target_os = "none")]
const COMMAND_INTX_DISABLE: u16 = 1 << 10;

/// Read and size the six BARs of a type 0 header, which must not be
/// decoding. With an allocator the memory BARs get new addresses from it
/// (I/O BARs are then left alone); without, the addresses already in them
/// are taken as the CPU's.
pub fn probe_bars(config: &dyn Config, mut assign: Option<&mut Allocator>) -> [Option<Bar>; 6] {
    let mut bars = [None; 6];
    let size_of = |offset: u16| {
        let original = config.read32(offset);
        config.write32(offset, !0);
        let mask = config.read32(offset);
        config.write32(offset, original);
        (original, mask)
    };
    let mut index = 0;
    while index < 6 {
        let offset = 0x10 + 4 * index as u16;
        let (low, low_mask) = size_of(offset);
        if low_mask == 0 {
            index += 1;
            continue;
        }
        if low & 1 != 0 {
            let size = u64::from(!(low_mask & !3) & 0xFFFF) + 1;
            let port = u64::from(low & !3);
            if assign.is_none() && port != 0 {
                bars[index] = Some(Bar {
                    address: port,
                    size,
                    kind: BarKind::Io,
                    prefetchable: false,
                });
            }
            index += 1;
            continue;
        }
        let wide = low >> 1 & 3 == 2;
        if wide && index == 5 {
            break;
        }
        let mut address = u64::from(low & !0xF);
        let mut mask = u64::from(low_mask & !0xF) | 0xFFFF_FFFF << 32;
        if wide {
            let (high, high_mask) = size_of(offset + 4);
            address |= u64::from(high) << 32;
            mask = mask & 0xFFFF_FFFF | u64::from(high_mask) << 32;
        }
        let size = (!mask).wrapping_add(1);
        let kind = if wide {
            BarKind::Memory64
        } else {
            BarKind::Memory32
        };
        let prefetchable = low & 8 != 0;
        let cpu = if !size.is_power_of_two() {
            None
        } else if let Some(allocator) = assign.as_deref_mut() {
            allocator
                .allocate(size, kind, prefetchable)
                .map(|(pci, cpu)| {
                    config.write32(offset, pci as u32 | (low & 0xF));
                    if wide {
                        config.write32(offset + 4, (pci >> 32) as u32);
                    }
                    cpu
                })
        } else {
            (address != 0).then_some(address)
        };
        if let Some(address) = cpu {
            bars[index] = Some(Bar {
                address,
                size,
                kind,
                prefetchable,
            });
        }
        index += if wide { 2 } else { 1 };
    }
    bars
}

/// Capabilities whose registers aim the function's interrupts (MSI,
/// MSI-X), with the bytes they take at most.
const PROTECTED_CAPABILITIES: &[(u8, u16)] = &[(0x05, 0x18), (0x11, 0x0C)];
/// Extended capabilities that let the function bypass or steer the IOMMU
/// (ATS, PRI, PASID), make new functions (SR-IOV) or move BARs (resizable
/// BARs).
const PROTECTED_EXTENDED: &[u16] = &[0x0F, 0x10, 0x13, 0x15, 0x1B, 0x24];

/// Where a host bridge's legacy interrupt pins go, from its device tree
/// node's `interrupt-map`: for each (masked) PCI address and pin, a shared
/// peripheral interrupt of the GIC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterruptMap {
    mask: [u32; 4],
    entries: Vec<([u32; 4], u32, bool)>,
}

impl InterruptMap {
    /// Parse `interrupt-map` with `interrupt-map-mask`, for a bridge with
    /// three address cells and one interrupt cell (the PCI binding's).
    /// `parent_cells` gives an interrupt parent's `#address-cells` and
    /// `#interrupt-cells` by phandle. Entries for anything but a GIC shared
    /// peripheral interrupt (three cells, type 0) are skipped; a map that
    /// does not parse ends where it stops making sense.
    pub fn parse(
        map: &[u32],
        mask: &[u32],
        parent_cells: impl Fn(u32) -> Option<(usize, usize)>,
    ) -> InterruptMap {
        let mut mask_cells = [!0u32; 4];
        for (cell, &value) in mask_cells.iter_mut().zip(mask) {
            *cell = value;
        }
        let mut entries = Vec::new();
        let mut at = 0;
        while let Some(child) = map.get(at..at + 4) {
            let Some(&phandle) = map.get(at + 4) else {
                break;
            };
            let Some((address_cells, interrupt_cells)) = parent_cells(phandle) else {
                break;
            };
            let start = at + 5 + address_cells;
            let Some(specifier) = map.get(start..start + interrupt_cells) else {
                break;
            };
            if let [0, number, flags] = *specifier {
                let mut key = [0; 4];
                for (index, cell) in key.iter_mut().enumerate() {
                    *cell = child[index] & mask_cells[index];
                }
                // Flags 4 and 8: level-triggered, active high or low.
                entries.push((key, number, flags & 0xC != 0));
            }
            at = start + interrupt_cells;
        }
        InterruptMap {
            mask: mask_cells,
            entries,
        }
    }

    /// The shared peripheral interrupt that pin `pin` (1 is INTA) of a
    /// function on the bridge's own bus arrives on, and whether it is
    /// level-triggered.
    pub fn route(&self, address: PciAddress, pin: u8) -> Option<(u32, bool)> {
        let child = [
            u32::from(address.bus) << 16
                | u32::from(address.device) << 11
                | u32::from(address.function) << 8,
            0,
            0,
            u32::from(pin),
        ];
        let mut key = [0; 4];
        for (index, cell) in key.iter_mut().enumerate() {
            *cell = child[index] & self.mask[index];
        }
        self.entries
            .iter()
            .find(|(entry, _, _)| *entry == key)
            .map(|&(_, number, level)| (number, level))
    }
}

/// Where capability `id` starts in configuration space, if the function
/// has it. The walk is bounded: a function could link its list into a
/// loop.
pub fn find_capability(config: &dyn Config, id: u8) -> Option<u16> {
    if config.read16(0x06) & 1 << 4 == 0 {
        return None;
    }
    let mut at = u16::from(config.read8(0x34)) & !3;
    for _ in 0..48 {
        if at < 0x40 {
            return None;
        }
        if config.read8(at) == id {
            return Some(at);
        }
        at = u16::from(config.read8(at + 1)) & !3;
    }
    None
}

/// The PCI Express capability, and what a function-level reset needs of it:
/// the device capabilities say whether there is one, the device control
/// register starts it, and the status next to it says whether requests are
/// still under way.
const CAPABILITY_EXPRESS: u8 = 0x10;
const EXPRESS_DEVICE_CAPABILITIES: u16 = 0x04;
const EXPRESS_CAN_RESET: u32 = 1 << 28;
const EXPRESS_DEVICE_CONTROL: u16 = 0x08;
const EXPRESS_RESET: u32 = 1 << 15;
const EXPRESS_PENDING: u32 = 1 << 21;

/// The registers a reset clears and the firmware or the core had set: ROM
/// and BARs, cache line and latency, the interrupt line's number. The
/// command register, which has the function decode them, comes last.
const RESET_CLEARS: [u16; 10] = [
    0x0C, 0x10, 0x14, 0x18, 0x1C, 0x20, 0x24, 0x30, 0x3C, COMMAND,
];

/// How long a function may take over a reset, and how long after it the
/// function must be left alone (PCI Express 6.6.2).
const RESET_QUIET: Duration = Duration::from_millis(100);
const RESET_PATIENCE: Duration = Duration::from_secs(10);

/// Why a function was not reset.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NotReset {
    /// It has no function-level reset.
    Unsupported,
    /// It did not come back.
    Gone,
}

/// Reset a function, waiting with `sleep`, and give it back its
/// configuration, without bus mastering. Its interrupts must be off.
pub fn reset(config: &dyn Config, sleep: &mut dyn FnMut(Duration)) -> Result<(), NotReset> {
    const STEP: Duration = Duration::from_millis(10);
    let at = find_capability(config, CAPABILITY_EXPRESS).ok_or(NotReset::Unsupported)?;
    if config.read32(at + EXPRESS_DEVICE_CAPABILITIES) & EXPRESS_CAN_RESET == 0 {
        return Err(NotReset::Unsupported);
    }
    let id = config.read32(0);
    // The upper halves are status, whose bits a one clears.
    let control = config.read32(at + EXPRESS_DEVICE_CONTROL) & 0xFFFF & !EXPRESS_RESET;
    let saved = RESET_CLEARS.map(|offset| match offset {
        COMMAND => config.read32(COMMAND) & 0xFFFF & !u32::from(COMMAND_BUS_MASTER),
        _ => config.read32(offset),
    });
    // No new requests; those under way get their time.
    config.write32(COMMAND, saved[RESET_CLEARS.len() - 1]);
    let mut waited = Duration::ZERO;
    while config.read32(at + EXPRESS_DEVICE_CONTROL) & EXPRESS_PENDING != 0 && waited < RESET_QUIET
    {
        sleep(STEP);
        waited += STEP;
    }
    config.write32(at + EXPRESS_DEVICE_CONTROL, control | EXPRESS_RESET);
    sleep(RESET_QUIET);
    let mut waited = Duration::ZERO;
    // Until then it answers with ones, or asks to be asked again.
    while config.read32(0) != id {
        if waited >= RESET_PATIENCE {
            return Err(NotReset::Gone);
        }
        sleep(STEP);
        waited += STEP;
    }
    config.write32(at + EXPRESS_DEVICE_CONTROL, control);
    for (offset, value) in RESET_CLEARS.into_iter().zip(saved) {
        config.write32(offset, value);
    }
    Ok(())
}

/// The MSI capability's identifier and its message control bits: enable,
/// and 64-bit addresses.
pub const CAPABILITY_MSI: u8 = 0x05;
#[cfg(target_os = "none")]
const MSI_ENABLE: u16 = 1;
#[cfg(target_os = "none")]
const MSI_64_BIT: u16 = 1 << 7;
/// The MSI-X capability's identifier and its message control bits: the
/// table size (minus one), the function mask and enable.
pub const CAPABILITY_MSIX: u8 = 0x11;
const MSIX_TABLE_SIZE: u16 = 0x7FF;
#[cfg(target_os = "none")]
const MSIX_FUNCTION_MASK: u16 = 1 << 14;
#[cfg(target_os = "none")]
const MSIX_ENABLE: u16 = 1 << 15;
/// Bytes per MSI-X table entry, and the vector control word's mask bit.
const MSIX_ENTRY: usize = 16;
#[cfg(target_os = "none")]
const MSIX_ENTRY_MASKED: u32 = 1;

/// Where an MSI-X table is and how many entries it has, from the
/// capability's table word and message control, if it lies inside one of
/// `bars`. The values come from the device, so a table that would reach
/// past its BAR is refused: the core would otherwise write wherever a
/// device said.
pub fn msix_table(table: u32, control: u16, bars: &[Option<Bar>; 6]) -> Option<(u64, usize)> {
    let bar = bars.get((table & 7) as usize).copied().flatten()?;
    if bar.kind == BarKind::Io {
        return None;
    }
    let offset = u64::from(table & !7);
    let entries = usize::from(control & MSIX_TABLE_SIZE) + 1;
    let end = offset.checked_add((entries * MSIX_ENTRY) as u64)?;
    (end <= bar.size).then(|| (bar.address + offset, entries))
}

/// The ranges of configuration space, past the header, that safe code may
/// not write.
pub fn protected_ranges(config: &dyn Config) -> Vec<(u16, u16)> {
    let mut ranges = Vec::new();
    // The capability list, if the status register says there is one. The
    // walks are bounded: a function could link its list into a loop.
    if config.read16(0x06) & 1 << 4 != 0 {
        let mut at = u16::from(config.read8(0x34)) & !3;
        for _ in 0..48 {
            if at < 0x40 {
                break;
            }
            let id = config.read8(at);
            if let Some(&(_, len)) = PROTECTED_CAPABILITIES
                .iter()
                .find(|(found, _)| *found == id)
            {
                let range = (at, (at + len).min(0x100));
                if !ranges.contains(&range) {
                    ranges.push(range);
                }
            }
            at = u16::from(config.read8(at + 1)) & !3;
        }
    }
    let mut at = 0x100;
    for _ in 0..960 {
        let header = config.read32(at);
        if header == 0 || header == !0 {
            break;
        }
        let next = (header >> 20) as u16 & !3;
        if PROTECTED_EXTENDED.contains(&(header as u16)) {
            let end = if next > at { next } else { 0x1000 };
            ranges.push((at, end));
        }
        if next <= at {
            break;
        }
        at = next;
    }
    ranges
}

/// Whether safe code may write `width` bytes at `offset`. In the header
/// only the command and status registers are writable (the command
/// register's bus-master bit stays the core's); past it, everything but
/// the protected ranges.
pub fn write_allowed(offset: u16, width: u16, protected: &[(u16, u16)]) -> bool {
    let end = offset + width;
    if offset < 0x40 {
        return offset >= COMMAND && end <= 0x08;
    }
    !protected
        .iter()
        .any(|&(start, stop)| offset < stop && start < end)
}

#[cfg(target_os = "none")]
mod machine {
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use core::time::Duration;

    use super::{
        Allocator, BarKind, CAPABILITY_MSI, CAPABILITY_MSIX, COMMAND, COMMAND_BUS_MASTER,
        COMMAND_HIGH, COMMAND_INTX_DISABLE, COMMAND_IO, COMMAND_MEMORY, Config, FunctionInfo,
        InterruptMap, MSI_64_BIT, MSI_ENABLE, MSIX_ENABLE, MSIX_ENTRY, MSIX_ENTRY_MASKED,
        MSIX_FUNCTION_MASK, PciAddress, Window, find_capability, msix_table, probe_bars,
        protected_ranges, write_allowed,
    };
    use crate::fdt::{Fdt, Node};
    use crate::io::{Claim, IoError, IoMem};
    use crate::mm::kspace;
    use crate::mm::{PAGE_SIZE, align_up};
    use crate::sync::{Once, SpinLock};

    /// One function's configuration space, mapped at `self.0`.
    struct Ecam(usize);

    impl Ecam {
        fn at(&self, offset: u16) -> usize {
            debug_assert!(offset < 0x1000);
            self.0 + usize::from(offset)
        }
    }

    impl Config for Ecam {
        fn read32(&self, offset: u16) -> u32 {
            // SAFETY: the address is inside the 4 KiB of configuration
            // space mapped for this function as device memory; aligned
            // 32-bit reads are what ECAM serves.
            unsafe { (self.at(offset & !3) as *const u32).read_volatile() }
        }

        fn write32(&self, offset: u16, value: u32) {
            // SAFETY: as for reading. Which writes are allowed is decided by
            // the callers in this module.
            unsafe { (self.at(offset & !3) as *mut u32).write_volatile(value) }
        }
    }

    impl Ecam {
        fn write16(&self, offset: u16, value: u16) {
            // SAFETY: as in `write32`, for an aligned 16-bit register.
            unsafe { (self.at(offset & !1) as *mut u16).write_volatile(value) }
        }

        fn write8(&self, offset: u16, value: u8) {
            // SAFETY: as in `write32`, for one byte.
            unsafe { (self.at(offset) as *mut u8).write_volatile(value) }
        }
    }

    struct Function {
        info: FunctionInfo,
        /// The shared peripheral interrupt its legacy pin arrives on, and
        /// whether it is level-triggered, where the firmware says.
        intx: Option<(u32, bool)>,
        config: Ecam,
        protected: Vec<(u16, u16)>,
        /// What the function may do with the bus. Held while configuration
        /// space is written, so that a write and a revocation cannot
        /// interleave.
        master: SpinLock<Master>,
    }

    struct Master {
        /// The DMA space the function's requests are translated through
        /// (slot and generation in `dma`'s table).
        space: Option<(usize, u64)>,
        /// Whether the function masters the bus. Only while in a space.
        enabled: bool,
        /// The interrupt line that turned the function's MSI on, by its
        /// identifier (`irq`), if one did.
        msi: Option<u64>,
        /// The interrupt line that took the function's legacy pin. The
        /// function drives the pin only while there is one: others share
        /// it, and an interrupt nobody handles would keep it from them.
        intx: Option<u64>,
        /// Which line owns each MSI-X table entry, once MSI-X is on.
        msix: Option<Vec<Option<u64>>>,
        /// Where the core mapped the MSI-X table and how many entries it
        /// has, once it did: kept, as mappings of device memory are never
        /// removed.
        msix_table: Option<(usize, usize)>,
    }

    impl Function {
        /// The MSI-X capability's offset, and the core's mapping of the
        /// table with its length in entries, mapping it the first time.
        fn msix(&self, master: &mut Master) -> Result<(u16, usize, usize), IoError> {
            let at = find_capability(&self.config, CAPABILITY_MSIX).ok_or(IoError::Unsupported)?;
            if let Some((table, entries)) = master.msix_table {
                return Ok((at, table, entries));
            }
            let control = self.config.read16(at + 2);
            let (paddr, entries) = msix_table(self.config.read32(at + 4), control, &self.info.bars)
                .ok_or(IoError::Unsupported)?;
            let start = paddr as usize & !(PAGE_SIZE - 1);
            let end = align_up(paddr as usize + entries * MSIX_ENTRY, PAGE_SIZE);
            let mapped = kspace::map_device(start, end - start).ok_or(IoError::OutOfMemory)?;
            let table = mapped + (paddr as usize - start);
            master.msix_table = Some((table, entries));
            Ok((at, table, entries))
        }
    }

    /// Write 32-bit word `word` of MSI-X table entry `entry`.
    fn write_msix(table: usize, entry: usize, word: usize, value: u32) {
        // SAFETY: `table` is the core's mapping of the table, as device
        // memory, checked to lie inside one of the function's memory BARs
        // (`msix_table`); callers keep `entry` below the table's length
        // and `word` below 4. The table's registers aim interrupts, which
        // interrupt remapping confines to the function's own entries.
        unsafe { ((table + entry * MSIX_ENTRY + word * 4) as *mut u32).write_volatile(value) }
    }

    struct Pci {
        functions: Vec<Function>,
    }

    static PCI: Once<Pci> = Once::new();
    static CLAIMS: SpinLock<Vec<(usize, Arc<Claim>)>> = SpinLock::new(Vec::new());

    /// A host bridge: where its configuration space is, and the windows to
    /// assign BARs from when no firmware did.
    struct Bridge {
        segment: u16,
        ecam: usize,
        buses: (u8, u8),
        windows: Option<Vec<Window>>,
        /// Where the legacy interrupt pins go, from the device tree.
        interrupts: Option<InterruptMap>,
    }

    /// A host bridge node's `interrupt-map`, if it has one in the PCI
    /// binding's shape.
    fn interrupt_map(tree: Fdt<'static>, node: &Node<'static>) -> Option<InterruptMap> {
        if node.u32("#address-cells") != Some(3) || node.u32("#interrupt-cells") != Some(1) {
            return None;
        }
        let map: Vec<u32> = node.cells("interrupt-map").collect();
        let mask: Vec<u32> = node.cells("interrupt-map-mask").collect();
        if map.is_empty() {
            return None;
        }
        Some(InterruptMap::parse(&map, &mask, |phandle| {
            let parent = tree.by_phandle(phandle)?;
            Some((
                parent.u32("#address-cells").unwrap_or(0) as usize,
                parent.u32("#interrupt-cells")? as usize,
            ))
        }))
    }

    fn bridges() -> Vec<Bridge> {
        let mut bridges = Vec::new();
        #[cfg(target_arch = "x86_64")]
        if let Some(table) = crate::acpi::table(b"MCFG") {
            for entry in crate::acpi::parse_mcfg(table) {
                bridges.push(Bridge {
                    segment: entry.segment,
                    // The table's base is that of bus 0 even when the
                    // window starts later.
                    ecam: entry.base as usize + (usize::from(entry.start_bus) << 20),
                    buses: (entry.start_bus, entry.end_bus),
                    windows: None,
                    // That is in ACPI's _PRT, which takes an AML
                    // interpreter.
                    interrupts: None,
                });
            }
        }
        if let Some(tree) = crate::boot::device_tree() {
            tree.for_each(&mut |node| {
                if node.is_compatible("pci-host-ecam-generic") && node.is_enabled() {
                    let mut range = node.cells("bus-range");
                    if let (Some((base, size)), first) = (node.reg().next(), range.next()) {
                        let last = range
                            .next()
                            .unwrap_or((size >> 20).saturating_sub(1) as u32);
                        let first = first.unwrap_or(0);
                        // The window has to cover the buses it claims.
                        let last = last.min(first + (size >> 20).saturating_sub(1) as u32);
                        let ranges: Vec<u32> = node.cells("ranges").collect();
                        bridges.push(Bridge {
                            segment: node.u32("linux,pci-domain").unwrap_or(0) as u16,
                            ecam: base as usize,
                            buses: (first.min(255) as u8, last.min(255) as u8),
                            windows: Some(super::parse_ranges(
                                &ranges,
                                node.parent_address_cells() as usize,
                            )),
                            interrupts: interrupt_map(tree, &node),
                        });
                    }
                }
                true
            });
        }
        bridges
    }

    /// Find every function. Runs once on the boot CPU, before anything
    /// else can reach a device.
    pub(crate) fn init() {
        let pci = PCI.call_once(|| {
            let mut functions = Vec::new();
            for bridge in bridges()
                .into_iter()
                .filter(|bridge| bridge.buses.0 <= bridge.buses.1)
            {
                let (start, end) = (
                    bridge.ecam,
                    bridge.ecam + ((usize::from(bridge.buses.1 - bridge.buses.0) + 1) << 20),
                );
                crate::io::reserve(start, end, false);
                let mut allocator = bridge.windows.as_deref().map(Allocator::new);
                scan(&bridge, bridge.buses.0, allocator.as_mut(), &mut functions);
            }
            Pci { functions }
        });
        if !pci.functions.is_empty() {
            crate::info!("PCI: {} functions", pci.functions.len());
        }
        for function in &pci.functions {
            for bar in function.info.bars.iter().flatten() {
                if bar.kind != BarKind::Io {
                    let start = bar.address as usize;
                    crate::io::reserve(start, start + bar.size as usize, true);
                }
            }
        }
    }

    fn scan(
        bridge: &Bridge,
        bus: u8,
        mut allocator: Option<&mut Allocator>,
        found: &mut Vec<Function>,
    ) {
        let offset = usize::from(bus - bridge.buses.0) << 20;
        let Some(base) = kspace::map_device(bridge.ecam + offset, 1 << 20) else {
            crate::warn!("PCI: no address space to map bus {bus}");
            return;
        };
        for device in 0..32u8 {
            for function in 0..8u8 {
                let config = Ecam(base + (usize::from(device) << 15 | usize::from(function) << 12));
                let id = config.read32(0);
                if id as u16 == 0xFFFF {
                    if function == 0 {
                        break;
                    }
                    continue;
                }
                let header = config.read8(0x0E);
                match header & 0x7F {
                    0 => {
                        let class = config.read32(0x08) >> 8;
                        // Decoding off while the BARs are sized; nothing
                        // masters the bus until the core allows it.
                        let command = config.read16(COMMAND);
                        config.write16(
                            COMMAND,
                            command & !(COMMAND_IO | COMMAND_MEMORY | COMMAND_BUS_MASTER),
                        );
                        let bars = probe_bars(&config, allocator.as_deref_mut());
                        let decode = bars.iter().flatten().fold(0, |bits, bar| {
                            bits | if bar.kind == BarKind::Io {
                                COMMAND_IO
                            } else {
                                COMMAND_MEMORY
                            }
                        });
                        config.write16(
                            COMMAND,
                            command & !(COMMAND_IO | COMMAND_MEMORY | COMMAND_BUS_MASTER) | decode,
                        );
                        // Until somebody takes the pin.
                        config.write16(COMMAND, config.read16(COMMAND) | COMMAND_INTX_DISABLE);
                        let protected = protected_ranges(&config);
                        let address = PciAddress {
                            segment: bridge.segment,
                            bus,
                            device,
                            function,
                        };
                        // Functions behind PCI bridges would need their
                        // pins swizzled up to the root bus: not yet.
                        let pin = config.read8(0x3D);
                        let intx = bridge
                            .interrupts
                            .as_ref()
                            .filter(|_| bus == bridge.buses.0 && (1..=4).contains(&pin))
                            .and_then(|map| map.route(address, pin));
                        found.push(Function {
                            intx,
                            info: FunctionInfo {
                                address,
                                vendor: id as u16,
                                device: (id >> 16) as u16,
                                class,
                                bars,
                            },
                            config,
                            protected,
                            master: SpinLock::new(Master {
                                space: None,
                                enabled: false,
                                msi: None,
                                intx: None,
                                msix: None,
                                msix_table: None,
                            }),
                        });
                    }
                    1 => {
                        // A bridge to another bus, numbered by firmware.
                        let secondary = config.read8(0x19);
                        if secondary > bus && secondary <= bridge.buses.1 {
                            scan(bridge, secondary, None, found);
                        }
                    }
                    _ => {}
                }
                if function == 0 && header & 0x80 == 0 {
                    break;
                }
            }
        }
    }

    fn pci() -> &'static Pci {
        PCI.get().expect("PCI is enumerated during boot")
    }

    /// Every function the core found, bridges aside.
    pub fn functions() -> impl Iterator<Item = &'static FunctionInfo> {
        pci().functions.iter().map(|function| &function.info)
    }

    /// The first function with this vendor and device identifier.
    pub fn find(vendor: u16, device: u16) -> Option<&'static FunctionInfo> {
        functions().find(|info| info.vendor == vendor && info.device == device)
    }

    /// A claimed PCI function. Dropping the handle releases it.
    pub struct PciFunction {
        index: usize,
        claim: Arc<Claim>,
    }

    impl PciFunction {
        /// Claim the function at `address`.
        pub fn claim(address: PciAddress) -> Result<PciFunction, IoError> {
            let index = pci()
                .functions
                .iter()
                .position(|function| function.info.address == address)
                .ok_or(IoError::BadRange)?;
            let claim = Claim::new();
            let mut claims = CLAIMS.lock();
            if claims.iter().any(|&(held, _)| held == index) {
                return Err(IoError::Busy);
            }
            claims.push((index, claim.clone()));
            Ok(PciFunction { index, claim })
        }

        fn function(&self) -> &'static Function {
            self.claim.check();
            &pci().functions[self.index]
        }

        /// What enumeration found about the function.
        pub fn info(&self) -> &'static FunctionInfo {
            &self.function().info
        }

        /// Check that an access of `width` bytes at `offset` is inside
        /// configuration space and aligned. Panics otherwise.
        fn check(offset: u16, width: u16) {
            assert!(
                offset < 0x1000 && offset.is_multiple_of(width) && offset + width <= 0x1000,
                "configuration offset {offset:#x} is outside configuration space or not aligned"
            );
        }

        pub fn read8(&self, offset: u16) -> u8 {
            Self::check(offset, 1);
            self.function().config.read8(offset)
        }

        pub fn read16(&self, offset: u16) -> u16 {
            Self::check(offset, 2);
            self.function().config.read16(offset)
        }

        pub fn read32(&self, offset: u16) -> u32 {
            Self::check(offset, 4);
            self.function().config.read32(offset)
        }

        /// Write `width` bytes of `value` at `offset`, if safe code may.
        fn write(&self, offset: u16, width: u16, value: u32) -> Result<(), IoError> {
            Self::check(offset, width);
            let function = self.function();
            if !write_allowed(offset, width, &function.protected) {
                return Err(IoError::Reserved);
            }
            let master = function.master.lock();
            self.claim.check();
            // The core keeps two bits of the command register: bus
            // mastering, and that a pin nobody took stays silent.
            let value = match offset {
                COMMAND => {
                    let bit = u32::from(COMMAND_BUS_MASTER);
                    let value = value & !bit | if master.enabled { bit } else { 0 };
                    if width > 1 && master.intx.is_none() {
                        value | u32::from(COMMAND_INTX_DISABLE)
                    } else {
                        value
                    }
                }
                COMMAND_HIGH if master.intx.is_none() => {
                    value | u32::from(COMMAND_INTX_DISABLE >> 8)
                }
                _ => value,
            };
            match width {
                1 => function.config.write8(offset, value as u8),
                2 => function.config.write16(offset, value as u16),
                _ => function.config.write32(offset, value),
            }
            Ok(())
        }

        pub fn write8(&self, offset: u16, value: u8) -> Result<(), IoError> {
            self.write(offset, 1, value.into())
        }

        pub fn write16(&self, offset: u16, value: u16) -> Result<(), IoError> {
            self.write(offset, 2, value.into())
        }

        pub fn write32(&self, offset: u16, value: u32) -> Result<(), IoError> {
            self.write(offset, 4, value)
        }

        /// Claim the registers behind memory BAR `index`.
        pub fn bar(&self, index: usize) -> Result<IoMem, IoError> {
            let bar = self
                .info()
                .bars
                .get(index)
                .copied()
                .flatten()
                .filter(|bar| bar.kind != BarKind::Io)
                .ok_or(IoError::BadRange)?;
            IoMem::claim_bar(bar.address as usize, bar.size as usize)
        }

        /// Put the function in DMA space `space`, by calling `hardware`
        /// with its segment and requester identifier. For
        /// `DmaSpace::attach`.
        pub(crate) fn attach(
            &self,
            space: (usize, u64),
            hardware: impl FnOnce(u16, u16) -> bool,
        ) -> Result<(), IoError> {
            let function = self.function();
            let mut master = function.master.lock();
            self.claim.check();
            let address = function.info.address;
            if !hardware(address.segment, address.requester_id()) {
                return Err(IoError::NoIommu);
            }
            master.space = Some(space);
            Ok(())
        }

        /// The shared peripheral interrupt the function's legacy pin
        /// arrives on, and whether it is level-triggered, if the firmware
        /// says. For `irq`.
        pub(crate) fn intx(&self) -> Option<(u32, bool)> {
            self.function().intx
        }

        /// Let the function drive its legacy pin, on behalf of interrupt
        /// line `line`. `Busy` if another line has it.
        #[cfg(target_arch = "aarch64")]
        pub(crate) fn enable_intx(&self, line: u64) -> Result<(), IoError> {
            let function = self.function();
            let mut master = function.master.lock();
            self.claim.check();
            if master.intx.is_some() {
                return Err(IoError::Busy);
            }
            master.intx = Some(line);
            let command = function.config.read16(COMMAND);
            function
                .config
                .write16(COMMAND, command & !COMMAND_INTX_DISABLE);
            Ok(())
        }

        /// The function's place in the core's list, which outlives this
        /// handle. For `irq`.
        pub(crate) fn index(&self) -> usize {
            self.index
        }

        /// Turn on the function's MSI, one vector, sending `data` to
        /// `address`, on behalf of interrupt line `line`. `Unsupported`
        /// without an MSI capability (or one that cannot reach `address`),
        /// `Busy` if another line has it.
        pub(crate) fn enable_msi(&self, line: u64, address: u64, data: u16) -> Result<(), IoError> {
            let function = self.function();
            let mut master = function.master.lock();
            self.claim.check();
            if master.msi.is_some() || master.msix.is_some() {
                return Err(IoError::Busy);
            }
            let at =
                find_capability(&function.config, CAPABILITY_MSI).ok_or(IoError::Unsupported)?;
            let control = function.config.read16(at + 2);
            let wide = control & MSI_64_BIT != 0;
            if !wide && address > u64::from(u32::MAX) {
                return Err(IoError::Unsupported);
            }
            // Off while it changes; one vector (multiple message enable 0).
            function
                .config
                .write16(at + 2, control & !(MSI_ENABLE | 0x70));
            function.config.write32(at + 4, address as u32);
            if wide {
                function.config.write32(at + 8, (address >> 32) as u32);
                function.config.write16(at + 12, data);
            } else {
                function.config.write16(at + 8, data);
            }
            function
                .config
                .write16(at + 2, control & !0x70 | MSI_ENABLE);
            master.msi = Some(line);
            Ok(())
        }

        /// How many MSI-X table entries the function has, if it has MSI-X.
        pub fn msix_entries(&self) -> Option<usize> {
            let function = self.function();
            let at = find_capability(&function.config, CAPABILITY_MSIX)?;
            let control = function.config.read16(at + 2);
            msix_table(function.config.read32(at + 4), control, &function.info.bars)
                .map(|(_, entries)| entries)
        }

        /// Aim MSI-X table entry `entry` at `address` with `data` and
        /// unmask it, on behalf of interrupt line `line`, turning MSI-X on
        /// with every other entry masked if it was off. `Unsupported`
        /// without MSI-X or past the table, `Busy` if MSI is on or another
        /// line has the entry.
        pub(crate) fn enable_msix_entry(
            &self,
            line: u64,
            entry: usize,
            address: u64,
            data: u32,
        ) -> Result<(), IoError> {
            let function = self.function();
            let mut master = function.master.lock();
            self.claim.check();
            if master.msi.is_some() {
                return Err(IoError::Busy);
            }
            let (at, table, entries) = function.msix(&mut master)?;
            if entry >= entries {
                return Err(IoError::Unsupported);
            }
            if master.msix.is_none() {
                // On with the function masked, every entry masked, then
                // the function unmasked: nothing fires before its entry is
                // written.
                let control = function.config.read16(at + 2);
                function
                    .config
                    .write16(at + 2, control | MSIX_ENABLE | MSIX_FUNCTION_MASK);
                for index in 0..entries {
                    write_msix(table, index, 3, MSIX_ENTRY_MASKED);
                }
                function
                    .config
                    .write16(at + 2, (control | MSIX_ENABLE) & !MSIX_FUNCTION_MASK);
                master.msix = Some(alloc::vec![None; entries]);
            }
            let owners = master.msix.as_mut().expect("MSI-X was just turned on");
            if owners[entry].is_some() {
                return Err(IoError::Busy);
            }
            owners[entry] = Some(line);
            write_msix(table, entry, 3, MSIX_ENTRY_MASKED);
            write_msix(table, entry, 0, address as u32);
            write_msix(table, entry, 1, (address >> 32) as u32);
            write_msix(table, entry, 2, data);
            write_msix(table, entry, 3, 0);
            Ok(())
        }

        /// Reset the function, so that nothing of what its last driver had
        /// it do goes on: `sleep` lets time pass, and the reset takes a
        /// tenth of a second at least. `Busy` while it is in a DMA space or
        /// has interrupts, or if it does not come back; `Unsupported` if it
        /// cannot be reset by itself. Only for the kernel: a domain that
        /// ended halfway would leave the function without its addresses.
        pub fn reset(&mut self, sleep: impl Fn(Duration)) -> Result<(), IoError> {
            if self.claim.owner() != 0 {
                return Err(IoError::Reserved);
            }
            let function = self.function();
            {
                // Nobody else changes that: it takes this handle.
                let master = function.master.lock();
                if master.space.is_some()
                    || master.msi.is_some()
                    || master.msix.is_some()
                    || master.intx.is_some()
                {
                    return Err(IoError::Busy);
                }
            }
            super::reset(&function.config, &mut |time| {
                // Whatever `sleep` does, the function gets its time.
                let start = crate::time::now();
                while crate::time::now().saturating_sub(start) < time {
                    sleep(time);
                }
            })
            .map_err(|why| match why {
                super::NotReset::Unsupported => IoError::Unsupported,
                super::NotReset::Gone => IoError::Busy,
            })
        }

        /// Let the function master the bus, or stop it. It may only while
        /// it is in a DMA space (`DmaSpace::attach`); otherwise this is
        /// `NoIommu`.
        pub fn set_bus_master(&self, enabled: bool) -> Result<(), IoError> {
            let function = self.function();
            let mut master = function.master.lock();
            self.claim.check();
            if enabled && master.space.is_none() {
                return Err(IoError::NoIommu);
            }
            master.enabled = enabled;
            let command = function.config.read16(COMMAND) & !COMMAND_BUS_MASTER;
            let bit = if enabled { COMMAND_BUS_MASTER } else { 0 };
            function.config.write16(COMMAND, command | bit);
            Ok(())
        }
    }

    impl Drop for PciFunction {
        fn drop(&mut self) {
            if !self.claim.is_revoked() {
                leave(&pci().functions[self.index], None);
            }
            CLAIMS
                .lock()
                .retain(|(_, claim)| !Arc::ptr_eq(claim, &self.claim));
        }
    }

    /// Turn MSI off for function `index`, if interrupt line `line` turned
    /// it on: a line that outlived its function's handle must not touch
    /// what the next holder set up.
    pub(crate) fn disable_msi(index: usize, line: u64) {
        let function = &pci().functions[index];
        let mut master = function.master.lock();
        if master.msi == Some(line) {
            switch_msi_off(function, &mut master);
        }
    }

    /// Silence the legacy pin of function `index`, if interrupt line `line`
    /// took it.
    pub(crate) fn disable_intx(index: usize, line: u64) {
        let function = &pci().functions[index];
        let mut master = function.master.lock();
        if master.intx == Some(line) {
            switch_intx_off(function, &mut master);
        }
    }

    fn switch_intx_off(function: &Function, master: &mut Master) {
        if master.intx.take().is_some() {
            let command = function.config.read16(COMMAND);
            function
                .config
                .write16(COMMAND, command | COMMAND_INTX_DISABLE);
        }
    }

    /// Mask MSI-X entry `entry` of function `index`, if interrupt line
    /// `line` aimed it.
    pub(crate) fn disable_msix_entry(index: usize, entry: usize, line: u64) {
        let function = &pci().functions[index];
        let mut master = function.master.lock();
        let Some((table, _)) = master.msix_table else {
            return;
        };
        if let Some(owners) = master.msix.as_mut()
            && owners.get(entry).copied().flatten() == Some(line)
        {
            owners[entry] = None;
            write_msix(table, entry, 3, MSIX_ENTRY_MASKED);
        }
    }

    fn switch_msi_off(function: &Function, master: &mut Master) {
        if master.msi.take().is_some()
            && let Some(at) = find_capability(&function.config, CAPABILITY_MSI)
        {
            let control = function.config.read16(at + 2);
            function.config.write16(at + 2, control & !MSI_ENABLE);
        }
    }

    /// Stop the function mastering the bus and take it out of its DMA
    /// space: all of it, or only if it is in `only`. A function let go of
    /// entirely (`only` is `None`) also stops interrupting.
    fn leave(function: &Function, only: Option<(usize, u64)>) {
        let mut master = function.master.lock();
        if only.is_some() && master.space != only {
            return;
        }
        if only.is_none() {
            switch_msi_off(function, &mut master);
            switch_intx_off(function, &mut master);
            if master.msix.take().is_some()
                && let Some(at) = find_capability(&function.config, CAPABILITY_MSIX)
            {
                let control = function.config.read16(at + 2);
                function.config.write16(at + 2, control & !MSIX_ENABLE);
            }
        }
        master.enabled = false;
        let command = function.config.read16(COMMAND);
        function
            .config
            .write16(COMMAND, command & !COMMAND_BUS_MASTER);
        if master.space.take().is_some() {
            let address = function.info.address;
            crate::arch::iommu::detach(address.segment, address.requester_id());
        }
    }

    /// Take every function out of DMA space `space`, which is being
    /// destroyed.
    pub(crate) fn detach_space(space: (usize, u64)) {
        if let Some(pci) = PCI.get() {
            for function in &pci.functions {
                leave(function, Some(space));
            }
        }
    }

    /// Revoke the functions that domain heap `owner` claimed: they stop
    /// mastering the bus.
    pub(crate) fn revoke(owner: u64) {
        let Some(pci) = PCI.get() else {
            return;
        };
        CLAIMS.lock().retain(|(index, claim)| {
            let held = claim.owner() == owner;
            if held {
                claim.revoke();
                leave(&pci.functions[*index], None);
            }
            !held
        });
    }
}

#[cfg(target_os = "none")]
#[cfg(target_os = "none")]
pub use machine::{PciFunction, find, functions};
#[cfg(target_os = "none")]
pub(crate) use machine::{
    detach_space, disable_intx, disable_msi, disable_msix_entry, init, revoke,
};

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;

    /// A function's configuration space with sizing behaviour: BAR bits
    /// below a BAR's size read as zero, and its type bits are fixed.
    struct Fake {
        space: RefCell<Vec<u32>>,
        /// (offset, size mask, fixed low bits) per BAR dword.
        bars: Vec<(u16, u32, u32)>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                space: RefCell::new(vec![0; 1024]),
                bars: Vec::new(),
            }
        }

        fn set(&self, offset: u16, value: u32) {
            self.space.borrow_mut()[usize::from(offset / 4)] = value;
        }
    }

    impl Config for Fake {
        fn read32(&self, offset: u16) -> u32 {
            self.space.borrow()[usize::from(offset / 4)]
        }

        fn write32(&self, offset: u16, value: u32) {
            let value = match self.bars.iter().find(|(at, ..)| *at == offset) {
                Some(&(_, mask, fixed)) => value & mask | fixed,
                None => value,
            };
            self.set(offset, value);
        }
    }

    /// A function that takes its time over a reset, which clears it.
    struct Resets {
        fake: Fake,
        id: u32,
        /// Reads of the identifier that find it not ready yet.
        away: RefCell<u32>,
        /// Reads of the status with requests under way.
        pending: RefCell<u32>,
    }

    impl Config for Resets {
        fn read32(&self, offset: u16) -> u32 {
            let less = |count: &RefCell<u32>| {
                let left = *count.borrow();
                *count.borrow_mut() = left.saturating_sub(1);
                left > 0
            };
            match offset {
                0 if less(&self.away) => !0,
                0x48 if less(&self.pending) => self.fake.read32(offset) | 1 << 21,
                _ => self.fake.read32(offset),
            }
        }

        fn write32(&self, offset: u16, value: u32) {
            if offset == 0x48 && value & 1 << 15 != 0 {
                assert_eq!(*self.pending.borrow(), 0, "requests are under way");
                for offset in (4..0x40).step_by(4) {
                    self.fake.set(offset, 0);
                }
                self.fake.set(0, self.id);
                self.fake.set(4, 0x0010_0000);
                self.fake.set(0x34, 0x40);
                self.fake.set(0x48, 0);
                *self.away.borrow_mut() = 3;
                return;
            }
            self.fake.write32(offset, value);
        }
    }

    #[test]
    fn a_reset_keeps_the_configuration() {
        let function = Resets {
            fake: Fake::new(),
            id: 0x0010_1b36,
            away: RefCell::new(0),
            pending: RefCell::new(2),
        };
        let set = |offset, value| function.fake.set(offset, value);
        set(0, function.id);
        set(0x04, 0x0010_0406);
        set(0x10, 0xfebd_0004);
        set(0x14, 0x80);
        set(0x34, 0x40);
        set(0x3c, 0x010b);
        set(0x40, 0x0002_0010);
        set(0x48, 0x0000_2810);
        let slept = RefCell::new(Duration::ZERO);
        let mut sleep = |time| *slept.borrow_mut() += time;
        assert_eq!(reset(&function, &mut sleep), Err(NotReset::Unsupported));
        set(0x44, 1 << 28);
        assert_eq!(reset(&function, &mut sleep), Ok(()));
        assert!(*slept.borrow() >= Duration::from_millis(100));
        assert_eq!(*function.away.borrow(), 0, "used before it was ready");
        let is = |offset, value| assert_eq!(function.fake.read32(offset), value, "{offset:#x}");
        // All but bus mastering.
        is(0x04, 0x0402);
        is(0x10, 0xfebd_0004);
        is(0x14, 0x80);
        is(0x3c, 0x010b);
        is(0x48, 0x2810);

        // One that never comes back.
        set(0x04, 0x0010_0002);
        let gone = Resets {
            away: RefCell::new(0),
            pending: RefCell::new(0),
            ..function
        };
        let mut sleep = |_| *gone.away.borrow_mut() = 9;
        assert_eq!(reset(&gone, &mut sleep), Err(NotReset::Gone));
    }

    #[test]
    fn parses_ranges_of_qemu_virt() {
        // IO at 0x3eff0000, 32-bit memory at 0x10000000, 64-bit at 0x80_0000_0000.
        let cells = [
            0x0100_0000,
            0,
            0,
            0,
            0x3eff_0000,
            0,
            0x1_0000,
            0x0200_0000,
            0,
            0x1000_0000,
            0,
            0x1000_0000,
            0,
            0x2eff_0000,
            0x4300_0000,
            0x80,
            0,
            0x80,
            0,
            0x80,
            0,
        ];
        let windows = parse_ranges(&cells, 2);
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].kind, BarKind::Io);
        assert_eq!(
            windows[1],
            Window {
                kind: BarKind::Memory32,
                prefetchable: false,
                pci: 0x1000_0000,
                cpu: 0x1000_0000,
                size: 0x2eff_0000
            }
        );
        assert!(windows[2].prefetchable && windows[2].kind == BarKind::Memory64);
        assert!(parse_ranges(&cells, 3).is_empty());
        assert!(parse_ranges(&cells[..5], 2).is_empty());
    }

    #[test]
    fn allocates_aligned_and_in_the_right_window() {
        let windows = [
            Window {
                kind: BarKind::Memory32,
                prefetchable: false,
                pci: 0x1000_0000,
                cpu: 0x4000_0000,
                size: 0x30_0000,
            },
            Window {
                kind: BarKind::Memory64,
                prefetchable: true,
                pci: 0x80_0000_0000,
                cpu: 0x80_0000_0000,
                size: 1 << 30,
            },
        ];
        let mut allocator = Allocator::new(&windows);
        assert_eq!(
            allocator.allocate(0x1000, BarKind::Memory32, false),
            Some((0x1000_0000, 0x4000_0000))
        );
        // Aligned to its size, past the first.
        assert_eq!(
            allocator.allocate(0x10_0000, BarKind::Memory32, false),
            Some((0x1010_0000, 0x4010_0000))
        );
        assert_eq!(
            allocator.allocate(0x10_0000, BarKind::Memory32, false),
            Some((0x1020_0000, 0x4020_0000))
        );
        // The 32-bit window is full: a 64-bit prefetchable BAR moves on, a
        // 32-bit or non-prefetchable one fails.
        assert_eq!(
            allocator.allocate(0x10_0000, BarKind::Memory64, true),
            Some((0x80_0000_0000, 0x80_0000_0000))
        );
        assert_eq!(
            allocator.allocate(0x10_0000, BarKind::Memory64, false),
            None
        );
        assert_eq!(allocator.allocate(0x10_0000, BarKind::Memory32, true), None);
    }

    #[test]
    fn sizes_and_assigns_bars() {
        let mut fake = Fake::new();
        // BAR 0: 1 MiB of 32-bit memory. BAR 1 and 2: 64-bit prefetchable,
        // 16 KiB. BAR 3: 32 ports. BAR 4, 5: nothing.
        fake.bars = vec![
            (0x10, 0xFFF0_0000, 0x0),
            (0x14, 0xFFFF_C000, 0xC),
            (0x18, 0xFFFF_FFFF, 0x0),
            (0x1C, 0xFFFF_FFE0, 0x1),
        ];
        for &(offset, _, fixed) in &fake.bars {
            fake.set(offset, fixed);
        }
        // Firmware left the ports at 0xC000 and nothing else.
        fake.set(0x1C, 0xC001);
        let found = probe_bars(&fake, None);
        assert_eq!(found[0], None);
        assert_eq!(
            found[3],
            Some(Bar {
                address: 0xC000,
                size: 32,
                kind: BarKind::Io,
                prefetchable: false
            })
        );

        let windows = [Window {
            kind: BarKind::Memory32,
            prefetchable: false,
            pci: 0x1000_0000,
            cpu: 0x1000_0000,
            size: 0x1000_0000,
        }];
        let mut allocator = Allocator::new(&windows);
        let assigned = probe_bars(&fake, Some(&mut allocator));
        assert_eq!(
            assigned[0],
            Some(Bar {
                address: 0x1000_0000,
                size: 1 << 20,
                kind: BarKind::Memory32,
                prefetchable: false
            })
        );
        assert_eq!(
            assigned[1],
            Some(Bar {
                address: 0x1010_0000,
                size: 0x4000,
                kind: BarKind::Memory64,
                prefetchable: true
            })
        );
        assert_eq!(assigned[2], None);
        assert_eq!(assigned[3], None, "ports are not assigned");
        assert_eq!(fake.read32(0x10), 0x1000_0000);
        assert_eq!(fake.read32(0x14), 0x1010_000C);
        assert_eq!(fake.read32(0x18), 0);
    }

    #[test]
    fn finds_protected_capabilities() {
        let fake = Fake::new();
        fake.set(0x04, 1 << 20); // status: capability list
        fake.set(0x34, 0x40);
        fake.set(0x40, 0x5001); // power management, next 0x50
        fake.set(0x50, 0x6005); // MSI, next 0x60
        fake.set(0x60, 0x0011); // MSI-X, last
        fake.set(0x100, 0x1401_0001); // AER, next 0x140
        fake.set(0x140, 0x0001_0010); // SR-IOV, last
        let ranges = protected_ranges(&fake);
        assert_eq!(ranges, vec![(0x50, 0x68), (0x60, 0x6C), (0x140, 0x1000)]);
        assert!(write_allowed(0x44, 4, &ranges));
        assert!(!write_allowed(0x54, 2, &ranges));
        assert!(!write_allowed(0x200, 4, &ranges));
        assert!(write_allowed(0x100, 4, &ranges));
        // The header: command and status only.
        assert!(write_allowed(COMMAND, 2, &ranges));
        assert!(write_allowed(0x06, 2, &ranges));
        assert!(!write_allowed(0x10, 4, &ranges));
        assert!(!write_allowed(0x3C, 1, &ranges));
    }

    #[test]
    fn a_looping_capability_list_ends() {
        let fake = Fake::new();
        fake.set(0x04, 1 << 20);
        fake.set(0x34, 0x40);
        fake.set(0x40, 0x4005); // MSI pointing at itself
        fake.set(0x100, 0x1000_000F); // ATS pointing at itself
        assert_eq!(protected_ranges(&fake), vec![(0x40, 0x58), (0x100, 0x1000)]);
        assert_eq!(find_capability(&fake, CAPABILITY_MSI), Some(0x40));
        assert_eq!(find_capability(&fake, 0x11), None);
    }

    #[test]
    fn routes_pins_of_qemu_virt() {
        // QEMU virt's PCIe interrupt-map: four slots by four pins onto
        // SPIs 3 to 6, swizzled, level-triggered; the GIC (phandle 0x8002)
        // has two address cells and three interrupt cells.
        let mut map = Vec::new();
        for slot in 0..4u32 {
            for pin in 0..4u32 {
                map.extend([
                    slot << 11,
                    0,
                    0,
                    pin + 1,
                    0x8002,
                    0,
                    0,
                    0,
                    3 + (slot + pin) % 4,
                    4,
                ]);
            }
        }
        let parents = |phandle| (phandle == 0x8002).then_some((2, 3));
        let routes = InterruptMap::parse(&map, &[0x1800, 0, 0, 7], parents);
        let at = |device| PciAddress {
            segment: 0,
            bus: 0,
            device,
            function: 0,
        };
        assert_eq!(routes.route(at(0), 1), Some((3, true)));
        assert_eq!(routes.route(at(1), 1), Some((4, true)));
        assert_eq!(routes.route(at(2), 3), Some((3, true)));
        // Slot 5 is slot 1 under the mask.
        assert_eq!(routes.route(at(5), 2), Some((5, true)));
        assert_eq!(routes.route(at(0), 5), None);
        // An unknown parent ends the map; a cut-off map keeps what parsed.
        assert!(
            InterruptMap::parse(&map, &[0x1800, 0, 0, 7], |_| None)
                .entries
                .is_empty()
        );
        let cut = InterruptMap::parse(&map[..25], &[0x1800, 0, 0, 7], parents);
        assert_eq!(cut.entries.len(), 2);
    }

    #[test]
    fn msix_tables_stay_inside_their_bar() {
        let memory = |address, size| {
            Some(Bar {
                address,
                size,
                kind: BarKind::Memory64,
                prefetchable: false,
            })
        };
        let mut bars = [None; 6];
        bars[1] = memory(0x1000_0000, 0x4000);
        bars[2] = Some(Bar {
            address: 0x1000,
            size: 0x100,
            kind: BarKind::Io,
            prefetchable: false,
        });
        // Eight entries at 0x3000 in BAR 1: 128 bytes.
        assert_eq!(msix_table(0x3000 | 1, 7, &bars), Some((0x1000_3000, 8)));
        // The last 16 bytes of the BAR hold one more.
        assert_eq!(msix_table(0x3FF0 | 1, 0, &bars), Some((0x1000_3FF0, 1)));
        // One byte too far, a missing BAR, an I/O BAR, an absurd offset.
        assert_eq!(msix_table(0x3FF0 | 1, 1, &bars), None);
        assert_eq!(msix_table(0x0 | 3, 0, &bars), None);
        assert_eq!(msix_table(0x0 | 2, 0, &bars), None);
        assert_eq!(msix_table(0xFFFF_FFF8 | 1, 0x7FF, &bars), None);
        assert_eq!(msix_table(7, 0, &bars), None);
    }

    #[test]
    fn finds_capabilities() {
        let fake = Fake::new();
        // Without the status bit the pointer means nothing.
        fake.set(0x34, 0x40);
        fake.set(0x40, 0x5005);
        assert_eq!(find_capability(&fake, CAPABILITY_MSI), None);
        fake.set(0x04, 1 << 20);
        fake.set(0x40, 0x5001); // power management, next 0x50
        fake.set(0x50, 0x6005); // MSI, next 0x60
        fake.set(0x60, 0x0011); // MSI-X, last
        assert_eq!(find_capability(&fake, 0x01), Some(0x40));
        assert_eq!(find_capability(&fake, CAPABILITY_MSI), Some(0x50));
        assert_eq!(find_capability(&fake, 0x11), Some(0x60));
        assert_eq!(find_capability(&fake, 0x10), None);
        // A pointer into the header ends the list.
        fake.set(0x60, 0x2011);
        assert_eq!(find_capability(&fake, 0x10), None);
    }
}
