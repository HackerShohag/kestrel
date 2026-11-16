// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! ACPI table discovery: just enough to find the CPUs and the interrupt
//! controllers.
//!
//! The parsing is plain bounds-checked byte-slice code and also builds for
//! the host. Only fetching the bytes from physical memory is machine-facing.

use alloc::vec::Vec;

/// Size of the header every system description table starts with.
const SDT_HEADER: usize = 36;

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

/// A processor listed in the MADT.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CpuEntry {
    /// Local APIC identifier.
    pub apic_id: u32,
}

/// An I/O APIC listed in the MADT.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct IoApicEntry {
    /// Physical address of its registers.
    pub address: u64,
    /// First global system interrupt it serves.
    pub gsi_base: u32,
}

/// An ISA interrupt that is wired to a different global system interrupt or
/// with a non-default polarity or trigger mode.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct InterruptOverride {
    /// ISA interrupt number.
    pub source: u8,
    /// Global system interrupt it arrives on.
    pub gsi: u32,
    /// MPS INTI flags.
    pub flags: u16,
}

impl InterruptOverride {
    /// Whether the line is active low.
    pub fn active_low(&self) -> bool {
        self.flags & 0b11 == 0b11
    }

    /// Whether the line is level triggered.
    pub fn level_triggered(&self) -> bool {
        (self.flags >> 2) & 0b11 == 0b11
    }
}

/// What the Multiple APIC Description Table says about the machine.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Madt {
    /// Physical address of the local APIC registers.
    pub local_apic: u64,
    /// Usable processors, in table order.
    pub cpus: Vec<CpuEntry>,
    /// I/O APICs.
    pub io_apics: Vec<IoApicEntry>,
    /// ISA interrupt overrides.
    pub overrides: Vec<InterruptOverride>,
}

impl Madt {
    /// Where ISA interrupt `irq` arrives, and how it is wired.
    pub fn isa_route(&self, irq: u8) -> InterruptOverride {
        self.overrides
            .iter()
            .copied()
            .find(|entry| entry.source == irq)
            .unwrap_or(InterruptOverride {
                source: irq,
                gsi: irq as u32,
                flags: 0,
            })
    }
}

/// Parse a MADT (signature `APIC`), header included. Malformed entries end
/// the walk; what was read up to then is returned.
pub fn parse_madt(table: &[u8]) -> Option<Madt> {
    if table.get(..4)? != b"APIC" {
        return None;
    }
    let mut madt = Madt {
        local_apic: u32_at(table, SDT_HEADER)? as u64,
        ..Madt::default()
    };
    let mut offset = SDT_HEADER + 8;
    while let (Some(&kind), Some(&len)) = (table.get(offset), table.get(offset + 1)) {
        let len = len as usize;
        let Some(entry) = table.get(offset..offset + len).filter(|_| len >= 2) else {
            break;
        };
        // Flag bit 0: enabled. Processors that are merely "online capable"
        // (hot-plug slots) are left out.
        match kind {
            0 if len >= 8 && u32_at(entry, 4)? & 1 != 0 => madt.cpus.push(CpuEntry {
                apic_id: entry[3] as u32,
            }),
            1 if len >= 12 => madt.io_apics.push(IoApicEntry {
                address: u32_at(entry, 4)? as u64,
                gsi_base: u32_at(entry, 8)?,
            }),
            2 if len >= 10 => madt.overrides.push(InterruptOverride {
                source: entry[3],
                gsi: u32_at(entry, 4)?,
                flags: u16_at(entry, 8)?,
            }),
            5 if len >= 12 => madt.local_apic = u64_at(entry, 4)?,
            9 if len >= 16 && u32_at(entry, 8)? & 1 != 0 => madt.cpus.push(CpuEntry {
                apic_id: u32_at(entry, 4)?,
            }),
            _ => {}
        }
        offset += len;
    }
    Some(madt)
}

/// A window onto PCI configuration space listed in the MCFG: buses
/// `start_bus` to `end_bus` of `segment`, one MiB each from `base`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct McfgEntry {
    pub base: u64,
    pub segment: u16,
    pub start_bus: u8,
    pub end_bus: u8,
}

/// Parse an MCFG (signature `MCFG`), header included. Malformed entries are
/// left out.
pub fn parse_mcfg(table: &[u8]) -> Vec<McfgEntry> {
    if table.get(..4) != Some(b"MCFG".as_slice()) {
        return Vec::new();
    }
    // Eight reserved bytes follow the header, then entries of 16 bytes.
    table
        .get(SDT_HEADER + 8..)
        .unwrap_or(&[])
        .as_chunks::<16>()
        .0
        .iter()
        .filter_map(|entry| {
            Some(McfgEntry {
                base: u64_at(entry, 0)?,
                segment: u16_at(entry, 8)?,
                start_bus: entry[10],
                end_bus: entry[11],
            })
        })
        .filter(|entry| entry.start_bus <= entry.end_bus && entry.base != 0)
        .collect()
}

/// A DMA remapping unit (VT-d) listed in the DMAR.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DmarUnit {
    /// Physical address of its registers.
    pub registers: u64,
    pub segment: u16,
    /// Whether it covers every function of its segment that no other unit
    /// lists.
    pub all: bool,
    /// The functions it lists, as (bus, device, function). Only functions
    /// named directly are kept; a unit that lists a bridge's subtree is
    /// reported with what it names on the bridge's own bus.
    pub functions: Vec<(u8, u8, u8)>,
}

/// What the DMAR says.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Dmar {
    pub units: Vec<DmarUnit>,
    /// Memory that devices use on the firmware's behalf (RMRR), as
    /// (segment, first byte, last byte).
    pub reserved: Vec<(u16, u64, u64)>,
}

/// Parse a DMAR (signature `DMAR`), header included. Malformed structures
/// end the list.
pub fn parse_dmar(table: &[u8]) -> Option<Dmar> {
    if table.get(..4)? != b"DMAR" {
        return None;
    }
    let mut dmar = Dmar::default();
    // Host address width, flags and ten reserved bytes follow the header.
    let mut at = SDT_HEADER + 12;
    while let (Some(kind), Some(len)) = (u16_at(table, at), u16_at(table, at + 2)) {
        let len = len as usize;
        let Some(structure) = table.get(at..at + len).filter(|_| len >= 16) else {
            break;
        };
        match kind {
            0 => {
                let mut functions = Vec::new();
                let mut scope = 16;
                while let Some(&[kind, len, _, _, _, bus]) = structure.get(scope..scope + 6) {
                    let len = len as usize;
                    if len < 8 || scope + len > structure.len() {
                        break;
                    }
                    if kind == 1 || kind == 2 {
                        functions.push((bus, structure[scope + 6], structure[scope + 7]));
                    }
                    scope += len;
                }
                dmar.units.push(DmarUnit {
                    registers: u64_at(structure, 8)?,
                    segment: u16_at(structure, 6)?,
                    all: structure[4] & 1 != 0,
                    functions,
                });
            }
            1 if len >= 24 => {
                dmar.reserved.push((
                    u16_at(structure, 6)?,
                    u64_at(structure, 8)?,
                    u64_at(structure, 16)?,
                ));
            }
            _ => {}
        }
        at += len;
    }
    Some(dmar)
}

/// A table found through the root table: signature and contents.
pub type Table<'a> = ([u8; 4], &'a [u8]);

/// Walk from the root pointer at physical address `rsdp` to every table.
/// `read` returns the bytes at a physical address, or `None` if they cannot
/// be read.
pub fn discover<'a>(rsdp: u64, read: impl Fn(u64, usize) -> Option<&'a [u8]>) -> Vec<Table<'a>> {
    let mut tables = Vec::new();
    let table_at = |paddr: u64| -> Option<Table<'a>> {
        let header = read(paddr, SDT_HEADER)?;
        let len = u32_at(header, 4)? as usize;
        if len < SDT_HEADER {
            return None;
        }
        Some((header[..4].try_into().ok()?, read(paddr, len)?))
    };

    let Some(root_pointer) = read(rsdp, 20).filter(|bytes| &bytes[..8] == b"RSD PTR ") else {
        return tables;
    };
    // Revision 2 and later carry the 64-bit XSDT address; prefer it.
    let xsdt = if root_pointer[15] >= 2 {
        read(rsdp, 36)
            .and_then(|bytes| u64_at(bytes, 24))
            .filter(|&addr| addr != 0)
    } else {
        None
    };
    let (root, entry_size) = match xsdt {
        Some(addr) => (addr, 8),
        None => (u32_at(root_pointer, 16).unwrap_or(0) as u64, 4),
    };
    let Some((_, root)) = table_at(root) else {
        return tables;
    };
    for entry in root[SDT_HEADER..].chunks_exact(entry_size) {
        let paddr = if entry_size == 8 {
            u64_at(entry, 0)
        } else {
            u32_at(entry, 0).map(u64::from)
        };
        if let Some(table) = paddr.and_then(&table_at) {
            tables.push(table);
        }
    }
    tables
}

#[cfg(all(target_os = "none", target_arch = "x86_64"))]
mod machine {
    use alloc::vec::Vec;
    use core::slice;

    use kestrel_bootinfo::MemoryKind;

    use super::{Madt, Table, discover, parse_madt};
    use crate::boot;
    use crate::mm::phys_to_virt;
    use crate::sync::Once;

    static TABLES: Once<Vec<Table<'static>>> = Once::new();
    static MADT: Once<Madt> = Once::new();

    /// Firmware memory at `paddr`, if it is inside the direct map and is not
    /// memory the kernel allocates from or keeps its own data in.
    fn firmware_bytes(paddr: u64, len: usize) -> Option<&'static [u8]> {
        let end = paddr.checked_add(len as u64)?;
        if end > boot::boot_info().phys_map_len {
            return None;
        }
        let kernel_owned = boot::memory_regions().iter().any(|region| {
            (region.kind == MemoryKind::USABLE || region.kind == MemoryKind::LOADER)
                && region.start < end
                && paddr < region.end()
        });
        if kernel_owned {
            return None;
        }
        // SAFETY: the range is mapped by the direct map and belongs to
        // firmware (ACPI or reserved memory), which the kernel never writes
        // and which firmware does not change after hand-over, so a shared
        // byte slice over it stays valid forever.
        Some(unsafe { slice::from_raw_parts(phys_to_virt(paddr as usize) as *const u8, len) })
    }

    /// Find the tables. Runs once on the boot CPU after memory management
    /// is up.
    pub(crate) fn init() {
        let rsdp = boot::boot_info().rsdp;
        let tables = TABLES.call_once(|| discover(rsdp, firmware_bytes));
        let madt = tables
            .iter()
            .find(|(signature, _)| signature == b"APIC")
            .and_then(|(_, bytes)| parse_madt(bytes))
            .expect("the firmware provides no usable MADT");
        MADT.call_once(|| madt);
    }

    /// The contents of the table with this signature, header included.
    pub fn table(signature: &[u8; 4]) -> Option<&'static [u8]> {
        TABLES
            .get()?
            .iter()
            .find(|(found, _)| found == signature)
            .map(|(_, bytes)| *bytes)
    }

    /// The parsed MADT.
    pub fn madt() -> &'static Madt {
        MADT.get().expect("ACPI is initialised during boot")
    }
}

#[cfg(all(target_os = "none", target_arch = "x86_64"))]
pub(crate) use machine::init;
#[cfg(all(target_os = "none", target_arch = "x86_64"))]
pub use machine::{madt, table};

#[cfg(test)]
mod tests {
    use super::*;

    fn sdt(signature: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut table = vec![0u8; SDT_HEADER];
        table[..4].copy_from_slice(signature);
        table.extend_from_slice(body);
        let len = table.len() as u32;
        table[4..8].copy_from_slice(&len.to_le_bytes());
        table
    }

    fn sample_madt() -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&0xFEE0_0000u32.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        // Two enabled CPUs, one disabled.
        for (apic_id, flags) in [(0u8, 1u32), (1, 1), (2, 0)] {
            body.extend_from_slice(&[0, 8, apic_id, apic_id]);
            body.extend_from_slice(&flags.to_le_bytes());
        }
        // I/O APIC.
        body.extend_from_slice(&[1, 12, 0, 0]);
        body.extend_from_slice(&0xFEC0_0000u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        // ISA IRQ 0 arrives on GSI 2; IRQ 9 is level triggered, active low.
        body.extend_from_slice(&[2, 10, 0, 0]);
        body.extend_from_slice(&2u32.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&[2, 10, 0, 9]);
        body.extend_from_slice(&9u32.to_le_bytes());
        body.extend_from_slice(&0x000Fu16.to_le_bytes());
        // An x2APIC processor.
        body.extend_from_slice(&[9, 16, 0, 0]);
        body.extend_from_slice(&300u32.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&7u32.to_le_bytes());
        sdt(b"APIC", &body)
    }

    #[test]
    fn parses_madt_entries() {
        let madt = parse_madt(&sample_madt()).unwrap();
        assert_eq!(madt.local_apic, 0xFEE0_0000);
        let ids: Vec<u32> = madt.cpus.iter().map(|cpu| cpu.apic_id).collect();
        assert_eq!(ids, [0, 1, 300]);
        assert_eq!(
            madt.io_apics,
            [IoApicEntry {
                address: 0xFEC0_0000,
                gsi_base: 0
            }]
        );
        assert_eq!(madt.isa_route(0).gsi, 2);
        assert!(!madt.isa_route(0).level_triggered());
        assert!(madt.isa_route(9).level_triggered() && madt.isa_route(9).active_low());
        assert_eq!(madt.isa_route(4).gsi, 4);
    }

    #[test]
    fn parses_mcfg_entries() {
        let mut body = vec![0u8; 8];
        let mut entry = |base: u64, segment: u16, start: u8, end: u8| {
            body.extend_from_slice(&base.to_le_bytes());
            body.extend_from_slice(&segment.to_le_bytes());
            body.extend_from_slice(&[start, end, 0, 0, 0, 0]);
        };
        entry(0xB000_0000, 0, 0, 0xFF);
        entry(0xC000_0000, 1, 5, 2);
        entry(0, 2, 0, 1);
        let mut table = sdt(b"MCFG", &body);
        table.extend_from_slice(&[1, 2, 3]);
        assert_eq!(
            parse_mcfg(&table),
            vec![McfgEntry {
                base: 0xB000_0000,
                segment: 0,
                start_bus: 0,
                end_bus: 0xFF
            }]
        );
        assert!(parse_mcfg(&sdt(b"APIC", &body)).is_empty());
        assert!(parse_mcfg(&table[..20]).is_empty());
    }

    #[test]
    fn parses_dmar_units() {
        let mut body = vec![47, 1];
        body.extend_from_slice(&[0; 10]);
        // A unit for one endpoint, 00:02.0.
        let mut unit = vec![0, 0, 24, 0, 0, 0, 0, 0];
        unit.extend_from_slice(&0xFED9_0000u64.to_le_bytes());
        unit.extend_from_slice(&[1, 8, 0, 0, 0, 0, 2, 0]);
        // The catch-all unit of segment 0.
        let mut all = vec![0, 0, 16, 0, 1, 0, 0, 0];
        all.extend_from_slice(&0xFED9_1000u64.to_le_bytes());
        // A reserved region.
        let mut rmrr = vec![1, 0, 24, 0, 0, 0, 0, 0];
        rmrr.extend_from_slice(&0x7C00_0000u64.to_le_bytes());
        rmrr.extend_from_slice(&0x7FFF_FFFFu64.to_le_bytes());
        body.extend_from_slice(&unit);
        body.extend_from_slice(&all);
        body.extend_from_slice(&rmrr);
        let dmar = parse_dmar(&sdt(b"DMAR", &body)).unwrap();
        assert_eq!(
            dmar.units,
            vec![
                DmarUnit {
                    registers: 0xFED9_0000,
                    segment: 0,
                    all: false,
                    functions: vec![(0, 2, 0)]
                },
                DmarUnit {
                    registers: 0xFED9_1000,
                    segment: 0,
                    all: true,
                    functions: vec![]
                }
            ]
        );
        assert_eq!(dmar.reserved, vec![(0, 0x7C00_0000, 0x7FFF_FFFF)]);
        // A structure that claims to be longer than the table ends the list.
        let mut cut = sdt(b"DMAR", &body);
        let len = cut.len();
        cut.truncate(len - 4);
        assert_eq!(parse_dmar(&cut).unwrap().units.len(), 2);
        assert!(parse_dmar(&sdt(b"APIC", &body)).is_none());
    }

    #[test]
    fn truncated_madt_does_not_panic() {
        let table = sample_madt();
        for len in 0..table.len() {
            let _ = parse_madt(&table[..len]);
        }
        assert!(parse_madt(b"FACP").is_none());
    }

    #[test]
    fn walks_from_the_root_pointer() {
        // A tiny physical memory: RSDP at 0x100, XSDT at 0x200, MADT at 0x400.
        let mut memory = vec![0u8; 0x1000];
        let madt = sample_madt();
        memory[0x400..0x400 + madt.len()].copy_from_slice(&madt);
        let xsdt = sdt(
            b"XSDT",
            &[0x400u64.to_le_bytes(), 0xF000u64.to_le_bytes()].concat(),
        );
        memory[0x200..0x200 + xsdt.len()].copy_from_slice(&xsdt);
        memory[0x100..0x108].copy_from_slice(b"RSD PTR ");
        memory[0x10F] = 2;
        memory[0x118..0x120].copy_from_slice(&0x200u64.to_le_bytes());

        let read = |paddr: u64, len: usize| memory.get(paddr as usize..paddr as usize + len);
        let tables = discover(0x100, read);
        // The second XSDT entry points outside memory and is skipped.
        assert_eq!(tables.len(), 1);
        assert_eq!(&tables[0].0, b"APIC");
        assert_eq!(parse_madt(tables[0].1).unwrap().cpus.len(), 3);
        assert!(discover(0x300, read).is_empty());
    }
}
