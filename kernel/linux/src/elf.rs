// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Reading ELF executables: what to map where, and where to start.
//! Fixed (`ET_EXEC`) or position-independent (`ET_DYN`, loaded at
//! [`PIE_BASE`], or where the caller says for an interpreter). A
//! dynamically linked program names its interpreter (`PT_INTERP`), which
//! the loader maps too and starts instead.

use alloc::vec::Vec;

use kestrel_vfs::{Errno, Result};

/// Where a position-independent executable is loaded.
pub const PIE_BASE: u64 = 0x5555_5555_4000;

/// The machine an image has to be for.
#[cfg(target_arch = "aarch64")]
pub const MACHINE: u16 = 183;
#[cfg(not(target_arch = "aarch64"))]
pub const MACHINE: u16 = 62;

/// What a loadable segment allows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Access {
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

/// A loadable segment, at its final address.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Segment {
    pub address: u64,
    pub memory_size: u64,
    pub file_offset: u64,
    pub file_size: u64,
    pub access: Access,
}

/// An executable as the loader sees it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Image {
    pub entry: u64,
    pub segments: Vec<Segment>,
    /// Where the program headers are in memory, for `AT_PHDR`, with their
    /// size and number.
    pub headers: u64,
    pub header_size: u16,
    pub header_count: u16,
    /// What was added to every address (0 for a fixed executable).
    pub bias: u64,
    /// The path of the program's interpreter (`PT_INTERP`), if it has one.
    pub interpreter: Option<Vec<u8>>,
}

fn bytes<const N: usize>(image: &[u8], at: usize) -> Result<[u8; N]> {
    image
        .get(at..at.checked_add(N).ok_or(Errno::ENOEXEC)?)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(Errno::ENOEXEC)
}

fn u16_at(image: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(image, at)?))
}

fn u32_at(image: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(image, at)?))
}

fn u64_at(image: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes(image, at)?))
}

/// Read the headers of `image`. Only addresses below `limit` may be used.
pub fn parse(image: &[u8], machine: u16, limit: u64) -> Result<Image> {
    parse_at(image, machine, limit, PIE_BASE)
}

/// [`parse`], with a position-independent image placed at `base`.
pub fn parse_at(image: &[u8], machine: u16, limit: u64, base: u64) -> Result<Image> {
    if image.get(..7) != Some(b"\x7fELF\x02\x01\x01".as_slice()) {
        return Err(Errno::ENOEXEC);
    }
    let kind = u16_at(image, 16)?;
    if u16_at(image, 18)? != machine {
        return Err(Errno::ENOEXEC);
    }
    let bias = match kind {
        2 => 0,
        3 => base,
        _ => return Err(Errno::ENOEXEC),
    };
    let entry = u64_at(image, 24)?.checked_add(bias).ok_or(Errno::ENOEXEC)?;
    let table = u64_at(image, 32)? as usize;
    let header_size = u16_at(image, 54)?;
    let header_count = u16_at(image, 56)?;
    if header_size < 56 || header_count == 0 || header_count > 64 {
        return Err(Errno::ENOEXEC);
    }
    let mut segments = Vec::new();
    let mut headers = None;
    let mut interpreter = None;
    for index in 0..usize::from(header_count) {
        let at = table + index * usize::from(header_size);
        let kind = u32_at(image, at)?;
        let flags = u32_at(image, at + 4)?;
        let file_offset = u64_at(image, at + 8)?;
        let address = u64_at(image, at + 16)?;
        let file_size = u64_at(image, at + 32)?;
        let memory_size = u64_at(image, at + 40)?;
        match kind {
            // PT_INTERP: a dynamically linked program. The path ends with
            // a NUL; one that is not a path is refused.
            3 => {
                let start = file_offset as usize;
                let path = start
                    .checked_add(file_size as usize)
                    .filter(|_| (2..=4096).contains(&file_size) && interpreter.is_none())
                    .and_then(|end| image.get(start..end))
                    .ok_or(Errno::ENOEXEC)?;
                let (last, path) = path.split_last().ok_or(Errno::ENOEXEC)?;
                if *last != 0 || path.contains(&0) {
                    return Err(Errno::ENOEXEC);
                }
                interpreter = Some(path.to_vec());
            }
            // PT_PHDR.
            6 => headers = Some(address + bias),
            1 => {
                let address = address.checked_add(bias).ok_or(Errno::ENOEXEC)?;
                let end = address.checked_add(memory_size).ok_or(Errno::ENOEXEC)?;
                let file_end = file_offset.checked_add(file_size).ok_or(Errno::ENOEXEC)?;
                if file_size > memory_size
                    || end > limit
                    || address < 0x1000
                    || file_end > image.len() as u64
                {
                    return Err(Errno::ENOEXEC);
                }
                // The file offset and the address agree within a page.
                if (address ^ file_offset) & 0xFFF != 0 {
                    return Err(Errno::ENOEXEC);
                }
                segments.push(Segment {
                    address,
                    memory_size,
                    file_offset,
                    file_size,
                    access: Access {
                        read: flags & 4 != 0,
                        write: flags & 2 != 0,
                        execute: flags & 1 != 0,
                    },
                });
            }
            _ => {}
        }
    }
    if segments.is_empty() {
        return Err(Errno::ENOEXEC);
    }
    // Without PT_PHDR: the headers are where the segment that holds the
    // start of the file puts them.
    let headers = match headers {
        Some(address) => address,
        None => segments
            .iter()
            .find(|segment| {
                segment.file_offset <= table as u64
                    && (table as u64) < segment.file_offset + segment.file_size
            })
            .map_or(0, |segment| {
                segment.address + (table as u64 - segment.file_offset)
            }),
    };
    if !segments.iter().any(|segment| {
        segment.access.execute
            && segment.address <= entry
            && entry < segment.address + segment.memory_size
    }) {
        return Err(Errno::ENOEXEC);
    }
    Ok(Image {
        entry,
        segments,
        headers,
        header_size,
        header_count,
        bias,
        interpreter,
    })
}
