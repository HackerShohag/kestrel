// SPDX-License-Identifier: GPL-2.0-only

// Copyright 2000,2001,2002,2004 Dell Inc.

// Translated from Linux 7.3.5's block/partitions/efi.c and efi.h (by Matt
// Domsch and others), which are GPL-2.0-or-later; this translation uses
// them under version 2, as the rest of the tree is.

//! EFI GUID partition tables (GPT).
//!
//! A table is trusted only behind a protective (or hybrid) MBR, with a
//! primary header and entry array whose CRCs check out; the alternate
//! header at the end of the disk is only compared with it, unless the
//! caller forces GPT (Linux's `gpt` option), when a broken primary may be
//! replaced by the alternate. Entries with a null type or outside the
//! disk are skipped, as in Linux.

use alloc::string::String;
use alloc::vec::Vec;

use super::Partition;

const MSDOS_MBR_SIGNATURE: u16 = 0xaa55;
const EFI_PMBR_OSTYPE_EFI_GPT: u8 = 0xee;
const GPT_MBR_PROTECTIVE: u8 = 1;
const GPT_MBR_HYBRID: u8 = 2;
const GPT_HEADER_SIGNATURE: u64 = 0x5452_4150_2049_4645;
const GPT_PRIMARY_PARTITION_TABLE_LBA: u64 = 1;
/// `sizeof(gpt_header)`: the fields up to the entry array's CRC.
const GPT_HEADER_SIZE: u32 = 92;
/// `sizeof(gpt_entry)`.
const GPT_ENTRY_SIZE: u32 = 128;
/// Linux's `KMALLOC_MAX_SIZE` bound on the entry array, as a sanity
/// check against a header that asks for gigabytes.
const MAX_ENTRY_ARRAY: u64 = 4 << 20;
/// Linux's `DISK_MAX_PARTS`: entries past it are not looked at.
const DISK_MAX_PARTS: u32 = 256;

/// The type GUID of a Linux RAID member, which Linux hands to md.
pub const PARTITION_LINUX_RAID_GUID: [u8; 16] = guid(
    0xa19d880f,
    0x05fc,
    0x4d3b,
    [0xa0, 0x06, 0x74, 0x3f, 0x0f, 0x84, 0x91, 0x1e],
);

/// A GUID in its on-disk form, from its printed fields (`EFI_GUID`).
pub const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
    let a = a.to_le_bytes();
    let b = b.to_le_bytes();
    let c = c.to_le_bytes();
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6],
        d[7],
    ]
}

/// How the parser reads the disk: `count` bytes from logical block
/// `lba` on (logical blocks of `lba_size` bytes, the disk's), short or
/// `None` where the disk ends or fails.
pub trait Reader {
    fn read_lba(&mut self, lba: u64, count: usize) -> Option<Vec<u8>>;
}

/// `efi_crc32`: the little-endian Ethernet CRC, seeded with !0 and
/// inverted at the end.
pub fn efi_crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

fn le64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

/// A GPT header's fields.
#[derive(Clone, Debug)]
struct Header {
    my_lba: u64,
    alternate_lba: u64,
    first_usable_lba: u64,
    last_usable_lba: u64,
    disk_guid: [u8; 16],
    partition_entry_lba: u64,
    num_partition_entries: u32,
    sizeof_partition_entry: u32,
    partition_entry_array_crc32: u32,
}

/// `pmbr_part_valid`.
fn pmbr_part_valid(record: &[u8]) -> u8 {
    if record[4] != EFI_PMBR_OSTYPE_EFI_GPT {
        return 0;
    }
    if u64::from(le32(record, 8)) != GPT_PRIMARY_PARTITION_TABLE_LBA {
        return 0;
    }
    GPT_MBR_PROTECTIVE
}

/// `is_pmbr_valid`: 0 if invalid, else protective or hybrid.
fn is_pmbr_valid(mbr: &[u8]) -> u8 {
    if mbr.len() < 512 || le16(mbr, 510) != MSDOS_MBR_SIGNATURE {
        return 0;
    }
    let record = |index: usize| &mbr[446 + 16 * index..446 + 16 * (index + 1)];
    if !(0..4).any(|index| pmbr_part_valid(record(index)) == GPT_MBR_PROTECTIVE) {
        return 0;
    }
    // Another type besides the protective record makes it a hybrid MBR.
    if (0..4).any(|index| {
        let os_type = record(index)[4];
        os_type != EFI_PMBR_OSTYPE_EFI_GPT && os_type != 0
    }) {
        GPT_MBR_HYBRID
    } else {
        GPT_MBR_PROTECTIVE
    }
}

/// `is_gpt_valid`: the header at `lba` and its entries, if both check
/// out against a disk whose last logical block is `last_lba`.
fn is_gpt_valid(
    reader: &mut impl Reader,
    lba: u64,
    lba_size: usize,
    last_lba: u64,
) -> Option<(Header, Vec<u8>)> {
    if lba > last_lba {
        return None;
    }
    let mut raw = reader.read_lba(lba, lba_size)?;
    if raw.len() < lba_size || lba_size < GPT_HEADER_SIZE as usize {
        return None;
    }
    if le64(&raw, 0) != GPT_HEADER_SIGNATURE {
        return None;
    }
    let header_size = le32(&raw, 12);
    if header_size as usize > lba_size || header_size < GPT_HEADER_SIZE {
        return None;
    }
    let origcrc = le32(&raw, 16);
    raw[16..20].fill(0);
    if efi_crc32(&raw[..header_size as usize]) != origcrc {
        return None;
    }
    let header = Header {
        my_lba: le64(&raw, 24),
        alternate_lba: le64(&raw, 32),
        first_usable_lba: le64(&raw, 40),
        last_usable_lba: le64(&raw, 48),
        disk_guid: raw[56..72].try_into().expect("sixteen bytes"),
        partition_entry_lba: le64(&raw, 72),
        num_partition_entries: le32(&raw, 80),
        sizeof_partition_entry: le32(&raw, 84),
        partition_entry_array_crc32: le32(&raw, 88),
    };
    if header.my_lba != lba
        || header.first_usable_lba > last_lba
        || header.last_usable_lba > last_lba
        || header.last_usable_lba < header.first_usable_lba
        || header.sizeof_partition_entry != GPT_ENTRY_SIZE
    {
        return None;
    }
    let pt_size = u64::from(header.num_partition_entries) * u64::from(GPT_ENTRY_SIZE);
    if pt_size == 0 || pt_size > MAX_ENTRY_ARRAY || header.partition_entry_lba > last_lba {
        return None;
    }
    let ptes = reader.read_lba(header.partition_entry_lba, pt_size as usize)?;
    if ptes.len() < pt_size as usize {
        return None;
    }
    if efi_crc32(&ptes) != header.partition_entry_array_crc32 {
        return None;
    }
    Some((header, ptes))
}

/// `compare_gpts`: what differs between the primary and the alternate
/// header, as Linux warns about it.
fn compare_gpts(primary: &Header, alternate: &Header, last_lba: u64) -> Vec<&'static str> {
    let mut found = Vec::new();
    let mut check = |ok: bool, what: &'static str| {
        if !ok {
            found.push(what);
        }
    };
    check(
        primary.my_lba == alternate.alternate_lba,
        "Primary header LBA != Alt. header alternate_lba",
    );
    check(
        primary.alternate_lba == alternate.my_lba,
        "Primary header alternate_lba != Alt. header my_lba",
    );
    check(
        primary.first_usable_lba == alternate.first_usable_lba,
        "first_usable_lbas don't match.",
    );
    check(
        primary.last_usable_lba == alternate.last_usable_lba,
        "last_usable_lbas don't match.",
    );
    check(
        primary.disk_guid == alternate.disk_guid,
        "disk_guids don't match.",
    );
    check(
        primary.num_partition_entries == alternate.num_partition_entries,
        "num_partition_entries don't match",
    );
    check(
        primary.sizeof_partition_entry == alternate.sizeof_partition_entry,
        "sizeof_partition_entry values don't match",
    );
    check(
        primary.partition_entry_array_crc32 == alternate.partition_entry_array_crc32,
        "partition_entry_array_crc32 values don't match",
    );
    check(
        primary.alternate_lba == last_lba,
        "Primary header thinks Alt. header is not at the end of the disk.",
    );
    check(
        alternate.my_lba == last_lba,
        "Alternate GPT header not at the end of the disk.",
    );
    found
}

/// What the scan found, and what it would warn about.
#[derive(Debug, Default)]
pub struct Found {
    /// The partitions, numbered from 1 by their entry.
    pub partitions: Vec<Partition>,
    /// Linux's warnings: header discrepancies, or which header was used.
    pub warnings: Vec<&'static str>,
}

/// `find_valid_gpt`.
fn find_valid_gpt(
    reader: &mut impl Reader,
    lba_size: usize,
    last_lba: u64,
    force_gpt: bool,
    warnings: &mut Vec<&'static str>,
) -> Option<(Header, Vec<u8>)> {
    if !force_gpt {
        let mbr = reader.read_lba(0, 512)?;
        if is_pmbr_valid(&mbr) == 0 {
            return None;
        }
    }
    let primary = is_gpt_valid(reader, GPT_PRIMARY_PARTITION_TABLE_LBA, lba_size, last_lba);
    let mut alternate = primary
        .as_ref()
        .and_then(|(header, _)| is_gpt_valid(reader, header.alternate_lba, lba_size, last_lba));
    if alternate.is_none() && force_gpt {
        alternate = is_gpt_valid(reader, last_lba, lba_size, last_lba);
    }
    if let (Some((primary, _)), Some((alternate, _))) = (&primary, &alternate) {
        let differences = compare_gpts(primary, alternate, last_lba);
        if !differences.is_empty() {
            warnings.extend(differences);
            warnings.push("Use GNU Parted to correct GPT errors.");
        }
    }
    match (primary, alternate) {
        (Some(primary), alternate) => {
            if alternate.is_none() {
                warnings.push("Alternate GPT is invalid, using primary GPT.");
            }
            Some(primary)
        }
        (None, Some(alternate)) => {
            warnings.push("Primary GPT is invalid, using alternate GPT.");
            Some(alternate)
        }
        (None, None) => None,
    }
}

/// `utf16_le_to_7bit`: a name of 36 UTF-16 units, naively to ASCII, with
/// '!' for what is not printable; it ends at the first zero.
fn utf16_le_to_7bit(raw: &[u8]) -> String {
    raw.as_chunks::<2>()
        .0
        .iter()
        .map(|&unit| (u16::from_le_bytes(unit) & 0x7f) as u8)
        .take_while(|&c| c != 0)
        .map(|c| {
            if (0x20..0x7f).contains(&c) {
                c as char
            } else {
                '!'
            }
        })
        .collect()
}

/// `efi_partition`: the partitions of a disk of `total_lbas` logical
/// blocks of `lba_size` bytes, or `None` if it has no valid GPT. Starts
/// and lengths are in logical blocks.
pub fn efi_partition(
    reader: &mut impl Reader,
    lba_size: usize,
    total_lbas: u64,
    force_gpt: bool,
) -> Option<Found> {
    let last_lba = total_lbas.checked_sub(1)?;
    let mut found = Found::default();
    let (header, ptes) =
        find_valid_gpt(reader, lba_size, last_lba, force_gpt, &mut found.warnings)?;
    for index in 0..header.num_partition_entries.min(DISK_MAX_PARTS - 1) {
        let entry = &ptes[index as usize * 128..(index as usize + 1) * 128];
        let type_guid: [u8; 16] = entry[0..16].try_into().expect("sixteen bytes");
        let start = le64(entry, 32);
        let end = le64(entry, 40);
        // `is_pte_valid`, and an end before the start, which would make
        // the length wrap.
        if type_guid == [0; 16] || start > last_lba || end > last_lba || end < start {
            continue;
        }
        found.partitions.push(Partition {
            number: index + 1,
            start,
            len: end - start + 1,
            type_guid,
            uuid: entry[16..32].try_into().expect("sixteen bytes"),
            attributes: le64(entry, 48),
            name: utf16_le_to_7bit(&entry[56..128]),
        });
    }
    Some(found)
}
