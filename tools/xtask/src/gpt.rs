// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The disk image behind QEMU's UFS logical unit: a GPT disk with two
//! partitions, written afresh for every run so that the self-test's
//! writes never accumulate.
//!
//! Its logical blocks are 4096 bytes, as QEMU's `ufs-lu` reports them.
//! Partition 1, `kestrel-data`, holds [`MAGIC`] at its start and then
//! block `n` filled with the byte `n`; partition 2, `kestrel-scratch`, is
//! zeroed for the self-test to write.

use std::fs;
use std::path::Path;

/// The logical block size of QEMU's UFS logical units.
pub const BLOCK: usize = 4096;
/// The image's size in blocks: 8 MiB.
const BLOCKS: u64 = 2048;
/// Partition 1 and 2: first and last block.
const DATA: (u64, u64) = (16, 271);
const SCRATCH: (u64, u64) = (272, 527);
/// What partition 1 starts with.
pub const MAGIC: &[u8; 16] = b"KESTREL-UFS-TEST";

/// Linux's "Linux filesystem data" partition type,
/// 0fc63daf-8483-4772-8e79-3d69d8477de4, in its on-disk byte order.
const LINUX_DATA: [u8; 16] = [
    0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4,
];

/// The CRC-32 GPT uses (IEEE 802.3, reflected, as zlib's).
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A GUID made of `seed`, for the disk and partition identifiers: fixed,
/// so that runs are alike.
fn guid(seed: u8) -> [u8; 16] {
    let mut guid = [seed; 16];
    // Version 4, variant 1, as a random GUID would be.
    guid[7] = 0x40 | (seed & 0x0f);
    guid[8] = 0x80 | (seed & 0x3f);
    guid
}

/// The image's bytes.
pub fn image() -> Vec<u8> {
    let mut disk = vec![0u8; BLOCK * BLOCKS as usize];
    // The protective MBR: one partition of type 0xee over the disk.
    disk[446 + 4] = 0xee;
    disk[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    disk[446 + 12..446 + 16].copy_from_slice(&(BLOCKS as u32 - 1).to_le_bytes());
    disk[510] = 0x55;
    disk[511] = 0xaa;

    let mut entries = vec![0u8; 128 * 128];
    for (index, (range, name)) in [(DATA, "kestrel-data"), (SCRATCH, "kestrel-scratch")]
        .iter()
        .enumerate()
    {
        let entry = &mut entries[index * 128..(index + 1) * 128];
        entry[0..16].copy_from_slice(&LINUX_DATA);
        entry[16..32].copy_from_slice(&guid(0x21 + index as u8));
        entry[32..40].copy_from_slice(&range.0.to_le_bytes());
        entry[40..48].copy_from_slice(&range.1.to_le_bytes());
        for (unit, c) in name.encode_utf16().enumerate() {
            entry[56 + 2 * unit..58 + 2 * unit].copy_from_slice(&c.to_le_bytes());
        }
    }
    let entry_blocks = (entries.len() / BLOCK) as u64;
    let last = BLOCKS - 1;
    for (my, alternate, entries_at) in [(1, last, 2), (last, 1, last - entry_blocks)] {
        let mut header = vec![0u8; 92];
        header[0..8].copy_from_slice(b"EFI PART");
        header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[24..32].copy_from_slice(&my.to_le_bytes());
        header[32..40].copy_from_slice(&alternate.to_le_bytes());
        header[40..48].copy_from_slice(&(2 + entry_blocks).to_le_bytes());
        header[48..56].copy_from_slice(&(last - 1 - entry_blocks).to_le_bytes());
        header[56..72].copy_from_slice(&guid(0x11));
        header[72..80].copy_from_slice(&entries_at.to_le_bytes());
        header[80..84].copy_from_slice(&128u32.to_le_bytes());
        header[84..88].copy_from_slice(&128u32.to_le_bytes());
        header[88..92].copy_from_slice(&crc32(&entries).to_le_bytes());
        let crc = crc32(&header);
        header[16..20].copy_from_slice(&crc.to_le_bytes());
        let at = my as usize * BLOCK;
        disk[at..at + header.len()].copy_from_slice(&header);
        let at = entries_at as usize * BLOCK;
        disk[at..at + entries.len()].copy_from_slice(&entries);
    }

    for block in 0..=(DATA.1 - DATA.0) {
        let at = (DATA.0 + block) as usize * BLOCK;
        disk[at..at + BLOCK].fill(block as u8);
    }
    let at = DATA.0 as usize * BLOCK;
    disk[at..at + MAGIC.len()].copy_from_slice(MAGIC);
    disk
}

/// Write the image to `path`.
pub fn write(path: &Path) -> Result<(), String> {
    fs::write(path, image()).map_err(|e| format!("writing {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_crc_is_gpts() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn the_image_has_both_headers_and_the_data() {
        let disk = image();
        assert_eq!(&disk[BLOCK..BLOCK + 8], b"EFI PART");
        let backup = (BLOCKS as usize - 1) * BLOCK;
        assert_eq!(&disk[backup..backup + 8], b"EFI PART");
        // The header CRC covers the header with its CRC field zeroed.
        let mut header = disk[BLOCK..BLOCK + 92].to_vec();
        let stored = u32::from_le_bytes(header[16..20].try_into().unwrap());
        header[16..20].fill(0);
        assert_eq!(crc32(&header), stored);
        let data = DATA.0 as usize * BLOCK;
        assert_eq!(&disk[data..data + 16], MAGIC);
        assert!(
            disk[data + 3 * BLOCK..data + 4 * BLOCK]
                .iter()
                .all(|&b| b == 3)
        );
    }
}
