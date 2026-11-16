// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Minimal ELF64 reader for the kernel image. It works on a byte slice with
//! checked indexing, so a malformed file ends in a panic, never in a wild read.

pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;

const PT_LOAD: u32 = 1;
const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 0x3E;

#[derive(Clone, Copy)]
pub struct Segment {
    pub flags: u32,
    pub offset: usize,
    pub vaddr: u64,
    pub file_size: usize,
    pub mem_size: usize,
}

pub struct Elf<'a> {
    data: &'a [u8],
    pub entry: u64,
    ph_offset: usize,
    ph_size: usize,
    ph_count: usize,
}

fn u16_at(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap())
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn u64_at(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

impl<'a> Elf<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, &'static str> {
        if data.len() < 64 || data[0..4] != [0x7F, b'E', b'L', b'F'] {
            return Err("not an ELF file");
        }
        if data[4] != 2 || data[5] != 1 {
            return Err("not a little-endian ELF64 file");
        }
        if u16_at(data, 16) != ET_EXEC {
            return Err("kernel must be a fixed-address executable (ET_EXEC)");
        }
        if u16_at(data, 18) != EM_X86_64 {
            return Err("kernel is not built for x86-64");
        }
        let elf = Elf {
            data,
            entry: u64_at(data, 24),
            ph_offset: u64_at(data, 32) as usize,
            ph_size: u16_at(data, 54) as usize,
            ph_count: u16_at(data, 56) as usize,
        };
        if elf.ph_size < 56 || elf.ph_offset + elf.ph_size * elf.ph_count > data.len() {
            return Err("bad program header table");
        }
        for segment in elf.segments() {
            if segment.file_size > segment.mem_size
                || segment.offset + segment.file_size > data.len()
            {
                return Err("segment exceeds the file");
            }
            if segment.vaddr & 0xFFF != 0 {
                return Err("segment is not page aligned");
            }
        }
        Ok(elf)
    }

    /// The loadable segments, in file order.
    pub fn segments(&self) -> impl Iterator<Item = Segment> + '_ {
        (0..self.ph_count).filter_map(move |index| {
            let base = self.ph_offset + index * self.ph_size;
            if u32_at(self.data, base) != PT_LOAD {
                return None;
            }
            let segment = Segment {
                flags: u32_at(self.data, base + 4),
                offset: u64_at(self.data, base + 8) as usize,
                vaddr: u64_at(self.data, base + 16),
                file_size: u64_at(self.data, base + 32) as usize,
                mem_size: u64_at(self.data, base + 40) as usize,
            };
            (segment.mem_size != 0).then_some(segment)
        })
    }

    /// Bytes of a segment that come from the file.
    pub fn file_bytes(&self, segment: &Segment) -> &'a [u8] {
        &self.data[segment.offset..segment.offset + segment.file_size]
    }

    /// Lowest and one-past-highest virtual address of the image, page aligned.
    pub fn span(&self) -> (u64, u64) {
        let mut low = u64::MAX;
        let mut high = 0;
        for segment in self.segments() {
            low = low.min(segment.vaddr);
            high = high.max(segment.vaddr + segment.mem_size as u64);
        }
        (low & !0xFFF, (high + 0xFFF) & !0xFFF)
    }
}
