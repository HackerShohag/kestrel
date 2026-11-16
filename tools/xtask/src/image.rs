// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Turns the AArch64 kernel from an ELF file into the flat image boot
//! loaders expect: the loadable segments, byte for byte, at their offsets
//! from the lowest address. The image starts with the header the kernel's
//! entry code provides, which says how much memory the kernel needs beyond
//! the end of the file.

use std::fs;
use std::path::Path;

const PT_LOAD: u32 = 1;
/// "ARM\x64", at offset 56 of a bootable image.
const IMAGE_MAGIC: &[u8] = b"ARM\x64";

fn field<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], String> {
    bytes
        .get(offset..offset + N)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| "the kernel ELF file is truncated".to_string())
}

fn u16_at(bytes: &[u8], offset: usize) -> Result<usize, String> {
    Ok(u16::from_le_bytes(field(bytes, offset)?) as usize)
}

fn u64_at(bytes: &[u8], offset: usize) -> Result<usize, String> {
    Ok(u64::from_le_bytes(field(bytes, offset)?) as usize)
}

/// The flat image of the 64-bit little-endian ELF file `elf`.
pub fn flatten(elf: &[u8]) -> Result<Vec<u8>, String> {
    if elf.get(..6) != Some(b"\x7fELF\x02\x01") {
        return Err("the kernel is not a 64-bit little-endian ELF file".into());
    }
    let (table, entry_size, count) = (u64_at(elf, 0x20)?, u16_at(elf, 0x36)?, u16_at(elf, 0x38)?);
    let mut segments = Vec::new();
    for index in 0..count {
        let header = table + index * entry_size;
        if u32::from_le_bytes(field(elf, header)?) != PT_LOAD {
            continue;
        }
        let (offset, address, size) = (
            u64_at(elf, header + 8)?,
            u64_at(elf, header + 16)?,
            u64_at(elf, header + 32)?,
        );
        let bytes = elf
            .get(offset..offset + size)
            .ok_or("a segment of the kernel lies outside the ELF file")?;
        segments.push((address, bytes));
    }
    let base = segments
        .iter()
        .map(|(address, _)| *address)
        .min()
        .ok_or("the kernel has no loadable segments")?;
    let mut image = Vec::new();
    for (address, bytes) in segments {
        let start = address - base;
        if image.len() < start + bytes.len() {
            image.resize(start + bytes.len(), 0);
        }
        image[start..start + bytes.len()].copy_from_slice(bytes);
    }
    if image.get(56..60) != Some(IMAGE_MAGIC) {
        return Err("the kernel does not start with an arm64 image header".into());
    }
    Ok(image)
}

/// Write the flat image of the ELF file at `elf` to `image`.
pub fn write(elf: &Path, image: &Path) -> Result<(), String> {
    let bytes = fs::read(elf).map_err(|e| format!("reading {}: {e}", elf.display()))?;
    fs::write(image, flatten(&bytes)?).map_err(|e| format!("writing {}: {e}", image.display()))
}
