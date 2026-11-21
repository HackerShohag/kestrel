// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A minimal FAT32 image writer.
//!
//! QEMU can present a host directory as a FAT drive, but that emulation is
//! fragile: firmware intermittently hangs reading it. So the EFI system
//! partition is written as a real image instead. Only what the boot files
//! need is supported: 8.3 names, files and directories, no long names.

use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

const SECTOR: usize = 512;
/// One sector per cluster keeps the cluster count above the FAT32 minimum
/// for a small image.
const CLUSTER: usize = SECTOR;
const RESERVED_SECTORS: usize = 32;
const FAT_COPIES: usize = 2;
/// The image is a multiple of this, at least one: 64 MiB.
const SIZE_STEP: usize = 64 * 1024 * 1024 / SECTOR;
const END_OF_CHAIN: u32 = 0x0FFF_FFFF;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ENTRY: usize = 32;

struct Image {
    /// File allocation table, indexed by cluster number.
    fat: Vec<u32>,
    /// Contents of the data area, starting at cluster 2.
    data: Vec<u8>,
}

impl Image {
    /// Reserve a chain of `count` zero-filled clusters and return the first.
    fn allocate(&mut self, count: usize) -> u32 {
        let first = self.fat.len() as u32;
        for index in 0..count {
            let last = index + 1 == count;
            self.fat.push(if last {
                END_OF_CHAIN
            } else {
                first + index as u32 + 1
            });
        }
        self.data.resize(self.data.len() + count * CLUSTER, 0);
        first
    }

    fn write(&mut self, cluster: u32, bytes: &[u8]) {
        let offset = (cluster as usize - 2) * CLUSTER;
        self.data[offset..offset + bytes.len()].copy_from_slice(bytes);
    }
}

/// The 11-byte short name for `name`, or an error if it needs a long name.
fn short_name(name: &str) -> Result<[u8; 11], String> {
    let (base, extension) = match name.rsplit_once('.') {
        Some((base, extension)) if !base.is_empty() => (base, extension),
        _ => (name, ""),
    };
    let valid = |part: &str| {
        part.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-~".contains(&b))
    };
    if base.is_empty() || base.len() > 8 || extension.len() > 3 || !valid(base) || !valid(extension)
    {
        return Err(format!("`{name}` does not fit an 8.3 file name"));
    }
    let mut short = [b' '; 11];
    for (slot, byte) in short.iter_mut().zip(base.bytes()) {
        *slot = byte.to_ascii_uppercase();
    }
    for (slot, byte) in short[8..].iter_mut().zip(extension.bytes()) {
        *slot = byte.to_ascii_uppercase();
    }
    Ok(short)
}

fn entry(name: [u8; 11], attributes: u8, cluster: u32, size: u32) -> [u8; ENTRY] {
    let mut entry = [0u8; ENTRY];
    entry[..11].copy_from_slice(&name);
    entry[11] = attributes;
    // Fixed timestamp (1 January 2026) so that images are reproducible.
    let date = ((2026u16 - 1980) << 9) | (1 << 5) | 1;
    entry[16..18].copy_from_slice(&date.to_le_bytes());
    entry[24..26].copy_from_slice(&date.to_le_bytes());
    entry[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    entry[28..32].copy_from_slice(&size.to_le_bytes());
    entry
}

fn dot_name(dots: usize) -> [u8; 11] {
    let mut name = [b' '; 11];
    name[..dots].fill(b'.');
    name
}

/// Add directory `source` to the image and return its first cluster.
/// `parent` is the cluster of the containing directory, or `None` for the
/// root, which has no `.` and `..` entries.
fn add_directory(image: &mut Image, source: &Path, parent: Option<u32>) -> Result<u32, String> {
    let mut children: Vec<_> = fs::read_dir(source)
        .map_err(|e| format!("reading {}: {e}", source.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    children.sort_by_key(|child| child.file_name());

    let own_entries = if parent.is_some() { 2 } else { 0 };
    let clusters = ((own_entries + children.len()) * ENTRY)
        .div_ceil(CLUSTER)
        .max(1);
    let cluster = image.allocate(clusters);

    let mut listing = Vec::new();
    if let Some(parent) = parent {
        listing.extend_from_slice(&entry(dot_name(1), ATTR_DIRECTORY, cluster, 0));
        // By convention `..` of a directory in the root points at cluster 0.
        let parent = if parent == 2 { 0 } else { parent };
        listing.extend_from_slice(&entry(dot_name(2), ATTR_DIRECTORY, parent, 0));
    }
    for child in children {
        let path = child.path();
        let name = short_name(&child.file_name().to_string_lossy())?;
        if path.is_dir() {
            let first = add_directory(image, &path, Some(cluster))?;
            listing.extend_from_slice(&entry(name, ATTR_DIRECTORY, first, 0));
        } else {
            let contents =
                fs::read(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
            let first = if contents.is_empty() {
                0
            } else {
                let first = image.allocate(contents.len().div_ceil(CLUSTER));
                image.write(first, &contents);
                first
            };
            listing.extend_from_slice(&entry(name, ATTR_ARCHIVE, first, contents.len() as u32));
        }
    }
    image.write(cluster, &listing);
    Ok(cluster)
}

fn boot_sector(total_sectors: usize, fat_sectors: usize) -> [u8; SECTOR] {
    let mut sector = [0u8; SECTOR];
    sector[..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    sector[3..11].copy_from_slice(b"KESTREL ");
    sector[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
    sector[13] = (CLUSTER / SECTOR) as u8;
    sector[14..16].copy_from_slice(&(RESERVED_SECTORS as u16).to_le_bytes());
    sector[16] = FAT_COPIES as u8;
    sector[21] = 0xF8; // fixed disk
    sector[24..26].copy_from_slice(&63u16.to_le_bytes());
    sector[26..28].copy_from_slice(&255u16.to_le_bytes());
    sector[32..36].copy_from_slice(&(total_sectors as u32).to_le_bytes());
    sector[36..40].copy_from_slice(&(fat_sectors as u32).to_le_bytes());
    sector[44..48].copy_from_slice(&2u32.to_le_bytes()); // root directory cluster
    sector[48..50].copy_from_slice(&1u16.to_le_bytes()); // FSInfo sector
    sector[50..52].copy_from_slice(&6u16.to_le_bytes()); // backup boot sector
    sector[64] = 0x80;
    sector[66] = 0x29;
    sector[67..71].copy_from_slice(&0x4B45_5354u32.to_le_bytes());
    sector[71..82].copy_from_slice(b"KESTREL    ");
    sector[82..90].copy_from_slice(b"FAT32   ");
    sector[510..].copy_from_slice(&[0x55, 0xAA]);
    sector
}

fn info_sector() -> [u8; SECTOR] {
    let mut sector = [0u8; SECTOR];
    sector[..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
    sector[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
    // Free count and next-free hint: unknown.
    sector[488..496].fill(0xFF);
    sector[508..].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
    sector
}

/// Write the contents of directory `source` as a FAT32 image at `target`.
pub fn write_image(source: &Path, target: &Path) -> Result<(), String> {
    let mut image = Image {
        // Entries 0 and 1 are reserved: media descriptor and end marker.
        fat: vec![0x0FFF_FFF8, END_OF_CHAIN],
        data: Vec::new(),
    };
    let root = add_directory(&mut image, source, None)?;
    assert_eq!(root, 2, "the root directory is the first allocation");

    // As many 64 MiB steps as the files take with the tables in front of
    // them (one step for a kernel and an initramfs of the usual size).
    let mut total_sectors = SIZE_STEP;
    let (fat_sectors, data_start) = loop {
        // Sized for the whole image, slightly generously.
        let fat_sectors = ((total_sectors + 2) * 4).div_ceil(SECTOR);
        let data_start = RESERVED_SECTORS + FAT_COPIES * fat_sectors;
        if data_start * SECTOR + image.data.len() <= total_sectors * SECTOR {
            break (fat_sectors, data_start);
        }
        total_sectors += SIZE_STEP;
        if total_sectors > 64 * SIZE_STEP {
            return Err(format!(
                "{} does not fit in a 4 GiB boot image",
                source.display()
            ));
        }
    };

    let io = |e: std::io::Error| format!("writing {}: {e}", target.display());
    let mut file = File::create(target).map_err(io)?;
    file.set_len((total_sectors * SECTOR) as u64).map_err(io)?;
    let mut put = |sector: usize, bytes: &[u8]| -> Result<(), String> {
        file.seek(SeekFrom::Start((sector * SECTOR) as u64))
            .map_err(io)?;
        file.write_all(bytes).map_err(io)
    };
    let boot = boot_sector(total_sectors, fat_sectors);
    put(0, &boot)?;
    put(1, &info_sector())?;
    put(6, &boot)?;
    let fat: Vec<u8> = image
        .fat
        .iter()
        .flat_map(|entry| entry.to_le_bytes())
        .collect();
    for copy in 0..FAT_COPIES {
        put(RESERVED_SECTORS + copy * fat_sectors, &fat)?;
    }
    put(data_start, &image.data)
}
