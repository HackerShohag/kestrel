// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Help for host tests of RPMh and its clients: a simulated RSC, a
//! command DB image, and the RSC's device tree node.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use kernel::io::fake;
use kernel::sync::SpinLock;
use kernel::testing::FdtBuilder;

/// Where the simulated RSC's DRV 2 registers are.
pub const DRV2: u32 = 0x179e_0000;
const TCS_BASE: usize = 0xd00;
const TCS_STRIDE: usize = 672;
const CMD_STRIDE: usize = 20;
/// The phandle of the GIC in [`rsc_tree`]'s tree.
pub const GIC_PHANDLE: u32 = 1;

/// What the simulated RPMh received: (TCS, address, data) per command.
static SENT: SpinLock<Vec<(usize, u32, u32)>> = kernel::sync::SpinLock::__new(Vec::new());

/// The commands the simulated RPMh received so far.
pub fn sent() -> Vec<(usize, u32, u32)> {
    SENT.lock().clone()
}

/// What a read of an address gets, where it is not 0x1234.
static READS: SpinLock<Vec<(u32, u32)>> = kernel::sync::SpinLock::__new(Vec::new());

/// Make a read of `addr` get `data`, as if the boot loader had voted it.
pub fn set_read(addr: u32, data: u32) {
    let mut reads = READS.lock();
    reads.retain(|&(at, _)| at != addr);
    reads.push((addr, data));
}

fn read_value(addr: u32) -> u32 {
    READS
        .lock()
        .iter()
        .find(|&&(at, _)| at == addr)
        .map_or(0x1234, |&(_, data)| data)
}

/// A simulated RSC version 2.7, at [`DRV2`]: its active TCSes complete as
/// soon as they are triggered (the commands are recorded, the TCS's
/// status bit is set and its interrupt, SPI 5, raised), and a read gets
/// 0x1234 or what [`set_read`] gave for its address.
pub fn fake_rsc() -> Arc<fake::Region> {
    let region = fake::add(DRV2 as usize, 0x10000);
    region.set(0, 4, 0x0002_0700);
    // Eight TCSes for DRV 2, sixteen commands each.
    region.set(0x0c, 4, (8 << 12) | (16 << 27));
    region.set_model(Box::new(|region, offset, _, write| {
        let tcs_reg = offset.checked_sub(TCS_BASE)?;
        match (tcs_reg, write) {
            // IRQ_CLEAR: drop the status bits written.
            (0x08, Some(value)) => {
                region.set(TCS_BASE + 4, 4, region.get(TCS_BASE + 4, 4) & !value);
                Some(0)
            }
            (reg, Some(value)) if reg % TCS_STRIDE == 0x14 => {
                region.set(offset, 4, value);
                let tcs = reg / TCS_STRIDE;
                if value & (1 << 24) != 0 {
                    let tcs_regs = TCS_BASE + tcs * TCS_STRIDE;
                    let enabled = region.get(tcs_regs + 0x1c, 4);
                    let mut response = 0x1234;
                    for cmd in (0..16).filter(|cmd| enabled & (1 << cmd) != 0) {
                        let addr = region.get(tcs_regs + 0x34 + cmd * CMD_STRIDE, 4) as u32;
                        let data = region.get(tcs_regs + 0x38 + cmd * CMD_STRIDE, 4) as u32;
                        SENT.lock().push((tcs, addr, data));
                        response = read_value(addr);
                    }
                    region.set(tcs_regs + 0x40, 4, u64::from(response));
                    region.set(TCS_BASE + 4, 4, region.get(TCS_BASE + 4, 4) | 1 << tcs);
                    kernel::irq::fake::raise(5 + 32);
                }
                Some(0)
            }
            _ => None,
        }
    }));
    region
}

/// A command DB image with `entries` (id, address, aux data), each its
/// own slave type of its address's.
pub fn cmd_db_image(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    const HEADER_OFFSET: usize = 8;
    const RSC_HDR_SIZE: usize = 16;
    const DATA_OFFSET: usize = HEADER_OFFSET + 8 * RSC_HDR_SIZE + 8;
    const ENTRY: usize = 24;
    let mut db = vec![0u8; DATA_OFFSET + 0x1000];
    db[4..8].copy_from_slice(&[0xdb, 0x30, 0x03, 0x0c]);
    // One slave holding every entry, then the aux data after the entries.
    let rsc = HEADER_OFFSET;
    let data_offset = entries.len() * ENTRY;
    db[rsc..rsc + 2].copy_from_slice(&3u16.to_le_bytes());
    db[rsc + 4..rsc + 6].copy_from_slice(&(data_offset as u16).to_le_bytes());
    db[rsc + 6..rsc + 8].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut aux_at = 0;
    for (i, (id, addr, aux)) in entries.iter().enumerate() {
        let at = DATA_OFFSET + i * ENTRY;
        db[at..at + id.len()].copy_from_slice(id.as_bytes());
        db[at + 16..at + 20].copy_from_slice(&addr.to_le_bytes());
        db[at + 20..at + 22].copy_from_slice(&(aux.len() as u16).to_le_bytes());
        db[at + 22..at + 24].copy_from_slice(&(aux_at as u16).to_le_bytes());
        let data = DATA_OFFSET + data_offset + aux_at;
        db[data..data + aux.len()].copy_from_slice(aux);
        aux_at += aux.len();
    }
    db
}

/// A tree with a GIC and the SDM845's apps RSC at its address, whose
/// children `children` adds.
pub fn rsc_tree(children: impl FnOnce(&mut FdtBuilder)) -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("intc");
    tree.strings("compatible", &["arm,gic-v3"]);
    tree.cells("#interrupt-cells", &[3]);
    tree.flag("interrupt-controller");
    tree.cells("phandle", &[GIC_PHANDLE]);
    tree.end();
    tree.begin("xo-board");
    tree.strings("compatible", &["fixed-clock"]);
    tree.cells("clock-frequency", &[38_400_000]);
    tree.cells("#clock-cells", &[0]);
    tree.strings("clock-output-names", &["xo_board"]);
    tree.cells("phandle", &[2]);
    tree.end();
    tree.begin("rsc@179c0000");
    tree.strings(
        "compatible",
        &["qcom,sdm845-rpmh-apps-rsc", "qcom,rpmh-rsc"],
    );
    tree.strings("label", &["apps_rsc"]);
    tree.cells(
        "reg",
        &[0x179c_0000, 0x10000, 0x179d_0000, 0x10000, DRV2, 0x10000],
    );
    tree.strings("reg-names", &["drv-0", "drv-1", "drv-2"]);
    tree.cells("interrupt-parent", &[GIC_PHANDLE]);
    tree.cells("interrupts", &[0, 3, 4, 0, 4, 4, 0, 5, 4]);
    tree.cells("qcom,tcs-offset", &[0xd00]);
    tree.cells("qcom,drv-id", &[2]);
    tree.cells("qcom,tcs-config", &[2, 2, 0, 3, 1, 3, 3, 1]);
    children(&mut tree);
    tree.end();
    tree.end();
    tree.finish()
}
