// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2016-2018, 2020, The Linux Foundation. All rights reserved.
// Copyright (c) 2024, Qualcomm Innovation Center, Inc. All rights reserved.

// Translated from Linux 7.3.5's drivers/soc/qcom/cmd-db.c and
// include/soc/qcom/cmd-db.h (GPL-2.0), onto kestrel-rfl.

//! Command DB: the table, in memory the always-on processor (AOP) fills
//! in, of the shared resources RPMh manages, each with its address and
//! auxiliary data.
//!
//! At the start of the command DB memory is the cmd_db_header structure.
//! The cmd_db_header holds the version, checksum, magic key as well as an
//! array for header for each slave (depicted by the rsc_header). Each h/w
//! based accelerator is a 'slave' (shared resource) and has slave id
//! indicating the type of accelerator. The rsc_header is the header for
//! such individual slaves of a given type. The entries for each of these
//! slaves begin at the rsc_hdr.header_offset. In addition each slave could
//! have auxiliary data that may be needed by the driver. The data for the
//! slave starts at the entry_header.offset to the location pointed to by
//! the rsc_hdr.data_offset.
//!
//! Drivers have a stringified key to a slave/resource. They can query the
//! slave information and get the slave id and the auxiliary data and the
//! length of the data. Using this information, they can format the
//! request to be sent to the h/w accelerator and request a resource state.
//!
//! Linux maps the region and reads it in place; Kestrel copies it once at
//! probe, which needs no mapping kept around and lets the queries be
//! plain safe reads of a byte slice. The debugfs dump is left out.

use kernel::device::Core;
use kernel::io::Io;
use kernel::prelude::*;
use kernel::sync::SpinLock;
use kernel::{of, platform};

use alloc::sync::Arc;
use alloc::vec::Vec;

const NUM_PRIORITY: usize = 2;
const MAX_SLV_ID: usize = 8;
const SLAVE_ID_MASK: u32 = 0x7;
const SLAVE_ID_SHIFT: u32 = 16;

/// Bits 19:16 of a resource address.
const fn slave_id(addr: u32) -> u32 {
    (addr >> 16) & 0xf
}

/// Bits 19:4 of a resource address.
const fn vrm_addr(addr: u32) -> u32 {
    (addr >> 4) & 0xffff
}

/// Types of hardware accelerators, Linux's `enum cmd_db_hw_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum CmdDbHwType {
    Invalid = 0,
    Arc = 3,
    Vrm = 4,
    Bcm = 5,
}

impl CmdDbHwType {
    fn from_raw(raw: u32) -> CmdDbHwType {
        match raw {
            3 => CmdDbHwType::Arc,
            4 => CmdDbHwType::Vrm,
            5 => CmdDbHwType::Bcm,
            _ => CmdDbHwType::Invalid,
        }
    }
}

/// `struct entry_header`: the size of one entry.
///
/// ```text
/// u8 id[8]; __le32 priority[NUM_PRIORITY]; __le32 addr; __le16 len; __le16 offset;
/// ```
const ENTRY_HEADER_SIZE: usize = 8 + 4 * NUM_PRIORITY + 4 + 2 + 2;

/// `struct rsc_hdr`: the size of one resource header.
///
/// ```text
/// __le16 slv_id, header_offset, data_offset, cnt, version, reserved[3];
/// ```
const RSC_HDR_SIZE: usize = 16;

/// `struct cmd_db_header`: version, magic, the resource headers, checksum,
/// reserved, then the data the offsets count from.
const HEADER_OFFSET: usize = 8;
const DATA_OFFSET: usize = HEADER_OFFSET + MAX_SLV_ID * RSC_HDR_SIZE + 8;

const CMD_DB_MAGIC: [u8; 4] = [0xdb, 0x30, 0x03, 0x0c];

/// The database, once probed.
static CMD_DB: SpinLock<Option<Arc<[u8]>>> = kernel::sync::SpinLock::__new(None);

fn le16(bytes: &[u8], at: usize) -> Result<u16> {
    let field = bytes.get(at..at + 2).ok_or(EINVAL)?;
    Ok(u16::from_le_bytes([field[0], field[1]]))
}

fn le32(bytes: &[u8], at: usize) -> Result<u32> {
    let field = bytes.get(at..at + 4).ok_or(EINVAL)?;
    Ok(u32::from_le_bytes([field[0], field[1], field[2], field[3]]))
}

fn cmd_db_magic_matches(db: &[u8]) -> bool {
    db.get(4..8) == Some(&CMD_DB_MAGIC[..])
}

fn database() -> Result<Arc<[u8]>> {
    CMD_DB.lock().clone().ok_or(EPROBE_DEFER)
}

/// Indicates if command DB is available: `EPROBE_DEFER` until it is
/// probed, `EINVAL` if what is there is not a command DB.
pub fn cmd_db_ready() -> Result {
    let db = database()?;
    if !cmd_db_magic_matches(&db) {
        return Err(EINVAL);
    }
    Ok(())
}

/// An entry found by its id: where its header is, and its resource
/// header's.
struct Found {
    entry: usize,
    rsc: usize,
}

fn cmd_db_get_header(db: &[u8], id: &str) -> Result<Found> {
    if !cmd_db_magic_matches(db) {
        return Err(EINVAL);
    }
    // The id, padded with zeros to the field's size.
    let mut query = [0u8; 8];
    let id = id.as_bytes();
    if id.len() > query.len() {
        return Err(ENODEV);
    }
    query[..id.len()].copy_from_slice(id);

    for i in 0..MAX_SLV_ID {
        let rsc = HEADER_OFFSET + i * RSC_HDR_SIZE;
        if le16(db, rsc)? == 0 {
            break;
        }
        let header_offset = usize::from(le16(db, rsc + 2)?);
        let cnt = usize::from(le16(db, rsc + 6)?);
        for j in 0..cnt {
            let entry = DATA_OFFSET + header_offset + j * ENTRY_HEADER_SIZE;
            if db.get(entry..entry + 8) == Some(&query[..]) {
                return Ok(Found { entry, rsc });
            }
        }
    }
    Err(ENODEV)
}

/// Query command db for resource id address: the resource address, or 0
/// on error.
pub fn cmd_db_read_addr(id: &str) -> u32 {
    let Ok(db) = database() else {
        return 0;
    };
    match cmd_db_get_header(&db, id) {
        Ok(found) => le32(&db, found.entry + 8 + 4 * NUM_PRIORITY).unwrap_or(0),
        Err(_) => 0,
    }
}

/// Query command db for aux data: a copy of it.
pub fn cmd_db_read_aux_data(id: &str) -> Result<Vec<u8>> {
    let db = database()?;
    let found = cmd_db_get_header(&db, id)?;
    let len = usize::from(le16(&db, found.entry + 8 + 4 * NUM_PRIORITY + 4)?);
    let offset = usize::from(le16(&db, found.entry + 8 + 4 * NUM_PRIORITY + 6)?);
    let data_offset = usize::from(le16(&db, found.rsc + 4)?);
    let start = DATA_OFFSET + data_offset + offset;
    Ok(db.get(start..start + len).ok_or(EINVAL)?.to_vec())
}

/// Compare if both Resource addresses are same.
pub fn cmd_db_match_resource_addr(addr1: u32, addr2: u32) -> bool {
    // Each RPMh VRM accelerator resource has 3 or 4 contiguous 4-byte
    // aligned addresses associated with it. Ignore the offset to check
    // for VRM requests.
    if addr1 == addr2 {
        return true;
    }
    slave_id(addr1) == CmdDbHwType::Vrm as u32 && vrm_addr(addr1) == vrm_addr(addr2)
}

/// Get the slave ID for a given resource address.
pub fn cmd_db_read_slave_id(id: &str) -> CmdDbHwType {
    let Ok(db) = database() else {
        return CmdDbHwType::Invalid;
    };
    let Ok(found) = cmd_db_get_header(&db, id) else {
        return CmdDbHwType::Invalid;
    };
    let addr = le32(&db, found.entry + 8 + 4 * NUM_PRIORITY).unwrap_or(0);
    CmdDbHwType::from_raw((addr >> SLAVE_ID_SHIFT) & SLAVE_ID_MASK)
}

/// Install `db` as the command DB (the probe's work, and host tests').
pub fn cmd_db_install(db: Arc<[u8]>) -> Result {
    if !cmd_db_magic_matches(&db) {
        return Err(EINVAL);
    }
    *CMD_DB.lock() = Some(db);
    Ok(())
}

struct CmdDbDriver;

kernel::of_device_table!(
    CMD_DB_MATCH_TABLE,
    <CmdDbDriver as platform::Driver>::IdInfo,
    [(of::DeviceId::new(c"qcom,cmd-db"), ())]
);

impl platform::Driver for CmdDbDriver {
    type IdInfo = ();
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CMD_DB_MATCH_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _id_info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        let dev = pdev.as_ref();
        let Some(request) = pdev.io_request_by_index(0) else {
            dev_err!(dev, "failed to acquire memory region\n");
            return Err(EINVAL);
        };
        let region = request.iomap()?;
        let size = (&region).size();
        let mut db = Vec::new();
        db.try_reserve_exact(size).map_err(|_| ENOMEM)?;
        for offset in (0..size).step_by(4) {
            db.extend_from_slice(&(&region).read32(offset).to_le_bytes());
        }
        if !cmd_db_magic_matches(&db) {
            dev_err!(dev, "Invalid Command DB Magic\n");
            return Err(EINVAL);
        }
        cmd_db_install(Arc::from(db))?;
        Ok(())
    }
}

kernel::module_platform_driver! {
    type: CmdDbDriver,
    name: "cmd-db",
    authors: ["The Linux Foundation"],
    description: "Qualcomm Technologies, Inc. Command DB Driver",
    license: "GPL v2",
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A database with two resources of one slave and one of another.
    fn image() -> Vec<u8> {
        let mut db = vec![0u8; DATA_OFFSET + 0x200];
        db[4..8].copy_from_slice(&CMD_DB_MAGIC);
        // Slave 0: ARC, entries at data + 0, aux data at data + 0x100.
        let rsc0 = HEADER_OFFSET;
        db[rsc0..rsc0 + 2].copy_from_slice(&3u16.to_le_bytes());
        db[rsc0 + 2..rsc0 + 4].copy_from_slice(&0u16.to_le_bytes());
        db[rsc0 + 4..rsc0 + 6].copy_from_slice(&0x100u16.to_le_bytes());
        db[rsc0 + 6..rsc0 + 8].copy_from_slice(&2u16.to_le_bytes());
        // Slave 1: VRM, one entry at data + 0x40.
        let rsc1 = HEADER_OFFSET + RSC_HDR_SIZE;
        db[rsc1..rsc1 + 2].copy_from_slice(&4u16.to_le_bytes());
        db[rsc1 + 2..rsc1 + 4].copy_from_slice(&0x40u16.to_le_bytes());
        db[rsc1 + 6..rsc1 + 8].copy_from_slice(&1u16.to_le_bytes());
        let mut entry = |at: usize, id: &str, addr: u32, len: u16, offset: u16| {
            let at = DATA_OFFSET + at;
            db[at..at + id.len()].copy_from_slice(id.as_bytes());
            db[at + 16..at + 20].copy_from_slice(&addr.to_le_bytes());
            db[at + 20..at + 22].copy_from_slice(&len.to_le_bytes());
            db[at + 22..at + 24].copy_from_slice(&offset.to_le_bytes());
        };
        entry(0, "cx.lvl", 0x30000, 4, 0);
        entry(ENTRY_HEADER_SIZE, "mx.lvl", 0x30010, 0, 0);
        entry(0x40, "ldoa1", 0x40100, 0, 0);
        db[DATA_OFFSET + 0x100..DATA_OFFSET + 0x104].copy_from_slice(&[1, 2, 3, 4]);
        db
    }

    /// Install the test image, once for every test of the crate: the
    /// database is global and tests run in parallel.
    pub(crate) fn install_test_db() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| cmd_db_install(Arc::from(image())).unwrap());
    }

    #[test]
    fn resources_are_found_by_id() {
        assert!(cmd_db_install(Arc::from(vec![0u8; 64])).is_err());
        install_test_db();
        assert_eq!(cmd_db_ready(), Ok(()));
        assert_eq!(cmd_db_read_addr("cx.lvl"), 0x30000);
        assert_eq!(cmd_db_read_addr("mx.lvl"), 0x30010);
        assert_eq!(cmd_db_read_addr("ldoa1"), 0x40100);
        assert_eq!(cmd_db_read_addr("nothing"), 0);
        assert_eq!(cmd_db_read_aux_data("cx.lvl").unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(cmd_db_read_slave_id("cx.lvl"), CmdDbHwType::Arc);
        assert_eq!(cmd_db_read_slave_id("ldoa1"), CmdDbHwType::Vrm);
        assert_eq!(cmd_db_read_slave_id("nothing"), CmdDbHwType::Invalid);
        // VRM resources match whatever their low offset.
        assert!(cmd_db_match_resource_addr(0x40100, 0x40104));
        assert!(!cmd_db_match_resource_addr(0x30000, 0x30004));
    }
}
