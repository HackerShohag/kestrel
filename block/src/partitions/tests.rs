// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of partition tables: GPT images built here, read through
//! the block layer, damaged in the ways Linux guards against.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use super::efi::{self, efi_crc32, guid};
use super::{PartitionDevice, guid_to_string, scan};
use crate::memory::MemoryDisk;
use crate::{BLOCK_SIZE, Device, Disk};
use kestrel_vfs::Errno;

const LINUX_DATA: [u8; 16] = guid(
    0x0fc63daf,
    0x8483,
    0x4772,
    [0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4],
);

/// One partition to put in an image: its first and last logical block,
/// and its name.
pub(crate) struct Entry {
    pub first: u64,
    pub last: u64,
    pub name: &'static str,
}

/// A GPT disk of `lbas` logical blocks of `lba` bytes, with 128 entries
/// after each header, as `sgdisk` makes them.
pub(crate) fn image(lba: usize, lbas: u64, entries: &[Entry]) -> Vec<u8> {
    let mut disk = vec![0u8; lba * lbas as usize];
    // Protective MBR: one record of type 0xee from LBA 1.
    disk[446 + 4] = 0xee;
    disk[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    disk[446 + 12..446 + 16].copy_from_slice(&((lbas - 1).min(0xffff_ffff) as u32).to_le_bytes());
    disk[510] = 0x55;
    disk[511] = 0xaa;
    let mut array = vec![0u8; 128 * 128];
    for (index, entry) in entries.iter().enumerate() {
        let at = index * 128;
        array[at..at + 16].copy_from_slice(&LINUX_DATA);
        array[at + 16] = index as u8 + 1;
        array[at + 32..at + 40].copy_from_slice(&entry.first.to_le_bytes());
        array[at + 40..at + 48].copy_from_slice(&entry.last.to_le_bytes());
        for (unit, c) in entry.name.encode_utf16().enumerate() {
            array[at + 56 + 2 * unit..at + 58 + 2 * unit].copy_from_slice(&c.to_le_bytes());
        }
    }
    let array_lbas = (array.len() / lba) as u64;
    let last = lbas - 1;
    let mut header = |my: u64, alternate: u64, entries_at: u64| {
        let mut h = vec![0u8; 92];
        h[0..8].copy_from_slice(&0x5452_4150_2049_4645u64.to_le_bytes());
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&my.to_le_bytes());
        h[32..40].copy_from_slice(&alternate.to_le_bytes());
        h[40..48].copy_from_slice(&(2 + array_lbas).to_le_bytes());
        h[48..56].copy_from_slice(&(last - 1 - array_lbas).to_le_bytes());
        h[56..72].fill(0x42);
        h[72..80].copy_from_slice(&entries_at.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&efi_crc32(&array).to_le_bytes());
        let crc = efi_crc32(&h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        let at = my as usize * lba;
        disk[at..at + 92].copy_from_slice(&h);
        let at = entries_at as usize * lba;
        disk[at..at + array.len()].copy_from_slice(&array);
    };
    header(1, last, 2);
    header(last, 1, last - array_lbas);
    disk
}

fn disk_of(image: Vec<u8>, sector: usize) -> Arc<dyn Device> {
    let mut disk = MemoryDisk::from_image(image);
    Arc::get_mut(&mut disk).unwrap().sector = sector;
    disk
}

pub(crate) const TWO: [Entry; 2] = [
    Entry {
        first: 8,
        last: 15,
        name: "boot",
    },
    Entry {
        first: 16,
        last: 47,
        name: "data\u{1}x",
    },
];

#[test]
fn the_crc_is_efis() {
    assert_eq!(efi_crc32(b"123456789"), 0xcbf4_3926);
}

#[test]
fn a_gpt_disk_lists_its_partitions() {
    let disk = disk_of(image(BLOCK_SIZE, 64, &TWO), BLOCK_SIZE);
    let table = scan(&disk, false).unwrap();
    assert!(table.warnings.is_empty(), "{:?}", table.warnings);
    let names: Vec<_> = table
        .partitions
        .iter()
        .map(|p| (p.number, p.start, p.len, p.name.as_str()))
        .collect();
    assert_eq!(names, [(1, 8, 8, "boot"), (2, 16, 32, "data!x")]);
    assert_eq!(
        guid_to_string(&table.partitions[0].type_guid),
        "0fc63daf-8483-4772-8e79-3d69d8477de4"
    );

    // A partition is a window on its disk.
    let part = Arc::new(PartitionDevice::new(disk.clone(), table.partitions[1].clone()).unwrap());
    assert_eq!(part.blocks(), 32);
    let window = Disk::new(part);
    window.write(0, vec![7; BLOCK_SIZE]).unwrap();
    assert_eq!(
        Disk::new(disk.clone()).read(16, 1).unwrap(),
        vec![7; BLOCK_SIZE]
    );
    assert_eq!(window.read(32, 1), Err(Errno::EIO), "past its end");
}

#[test]
fn damaged_tables_are_refused_or_repaired_as_in_linux() {
    let good = image(BLOCK_SIZE, 64, &TWO);

    // No protective MBR: not a GPT disk, unless GPT is forced.
    let mut no_mbr = good.clone();
    no_mbr[510] = 0;
    assert!(
        scan(&disk_of(no_mbr.clone(), BLOCK_SIZE), false)
            .unwrap()
            .partitions
            .is_empty()
    );
    assert_eq!(
        scan(&disk_of(no_mbr, BLOCK_SIZE), true)
            .unwrap()
            .partitions
            .len(),
        2
    );

    // A broken primary header: the alternate is used only when forced.
    let mut primary = good.clone();
    primary[BLOCK_SIZE + 40] ^= 1;
    assert!(
        scan(&disk_of(primary.clone(), BLOCK_SIZE), false)
            .unwrap()
            .partitions
            .is_empty()
    );
    let forced = scan(&disk_of(primary, BLOCK_SIZE), true).unwrap();
    assert_eq!(forced.partitions.len(), 2);
    assert!(
        forced
            .warnings
            .contains(&"Primary GPT is invalid, using alternate GPT.".into())
    );

    // A broken alternate: the primary is used, with a warning.
    let mut alternate = good.clone();
    let last = good.len() - BLOCK_SIZE;
    alternate[last + 16] ^= 1;
    let table = scan(&disk_of(alternate, BLOCK_SIZE), false).unwrap();
    assert_eq!(table.partitions.len(), 2);
    assert_eq!(
        table.warnings,
        ["Alternate GPT is invalid, using primary GPT."]
    );

    // A damaged entry array fails its CRC.
    let mut entries = good.clone();
    entries[2 * BLOCK_SIZE + 33] ^= 1;
    assert!(
        scan(&disk_of(entries, BLOCK_SIZE), false)
            .unwrap()
            .partitions
            .is_empty()
    );

    // An entry past the disk's end is skipped (its CRC is right).
    let past = image(
        BLOCK_SIZE,
        64,
        &[
            Entry {
                first: 8,
                last: 15,
                name: "ok",
            },
            Entry {
                first: 40,
                last: 70,
                name: "past",
            },
        ],
    );
    let table = scan(&disk_of(past, BLOCK_SIZE), false).unwrap();
    assert_eq!(table.partitions.len(), 1);
}

#[test]
fn small_sectors_count_in_sectors() {
    // A disk of 512-byte sectors: partitions on whole blocks are kept,
    // one at an odd sector is skipped.
    let entries = [
        Entry {
            first: 64,
            last: 127,
            name: "aligned",
        },
        Entry {
            first: 129,
            last: 199,
            name: "odd",
        },
    ];
    let disk = disk_of(image(512, 512, &entries), 512);
    let table = scan(&disk, false).unwrap();
    assert_eq!(table.partitions.len(), 1, "{:?}", table.warnings);
    assert_eq!(table.warnings.len(), 1);
    let part = PartitionDevice::new(disk, table.partitions[0].clone()).unwrap();
    assert_eq!(part.blocks(), 8);
}

#[test]
fn a_read_only_disk_refuses_writes() {
    let memory = MemoryDisk::new(4);
    memory
        .read_only
        .store(true, core::sync::atomic::Ordering::Relaxed);
    let disk = Disk::new(memory.clone());
    assert!(disk.read_only());
    assert_eq!(disk.write(0, vec![1; BLOCK_SIZE]), Err(Errno::EROFS));
    assert_eq!(disk.flush(), Ok(()));
    assert_eq!(disk.read(0, 1).unwrap(), vec![0; BLOCK_SIZE]);
    assert_eq!(memory.writes.load(core::sync::atomic::Ordering::Relaxed), 0);
    let _ = efi::PARTITION_LINUX_RAID_GUID;
}

#[test]
fn a_read_only_disk_takes_writes_only_in_its_window() {
    let memory = MemoryDisk::from_image(image(BLOCK_SIZE, 64, &TWO));
    let table = scan(&(memory.clone() as Arc<dyn Device>), false).unwrap();
    memory
        .read_only
        .store(true, core::sync::atomic::Ordering::Relaxed);
    // The window is the second partition, blocks 16..48.
    *memory.window.lock() = Some((16, 48));
    let whole = Disk::new(memory.clone());
    let boot = Disk::new(Arc::new(
        PartitionDevice::new(memory.clone(), table.partitions[0].clone()).unwrap(),
    ));
    let data = Disk::new(Arc::new(
        PartitionDevice::new(memory.clone(), table.partitions[1].clone()).unwrap(),
    ));
    assert!(whole.read_only() && boot.read_only() && !data.read_only());

    data.write(30, vec![5; 2 * BLOCK_SIZE]).unwrap();
    data.flush().unwrap();
    assert_eq!(whole.read(47, 1).unwrap(), vec![5; BLOCK_SIZE]);
    // The whole disk takes writes inside the window too, and nowhere else.
    whole.write(16, vec![6; BLOCK_SIZE]).unwrap();
    assert_eq!(data.read(0, 1).unwrap(), vec![6; BLOCK_SIZE]);
    assert_eq!(whole.write(15, vec![1; 2 * BLOCK_SIZE]), Err(Errno::EROFS));
    assert_eq!(whole.write(47, vec![1; 2 * BLOCK_SIZE]), Err(Errno::EROFS));
    assert_eq!(whole.write(0, vec![1; BLOCK_SIZE]), Err(Errno::EROFS));
    assert_eq!(boot.write(0, vec![1; BLOCK_SIZE]), Err(Errno::EROFS));
    assert_eq!(
        data.write(32, vec![1; BLOCK_SIZE]),
        Err(Errno::EIO),
        "past its end"
    );
    assert_eq!(memory.writes.load(core::sync::atomic::Ordering::Relaxed), 2);

    // A window that covers only part of a partition leaves it read-only.
    *memory.window.lock() = Some((16, 47));
    assert!(data.read_only());
    assert_eq!(data.write(0, vec![1; BLOCK_SIZE]), Ok(()));
    assert_eq!(data.write(31, vec![1; BLOCK_SIZE]), Err(Errno::EROFS));
}
