// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A file's bytes in memory, sparse: a page exists once something was
//! written to it, holes read as zeros. A file can be as large as Linux
//! allows one to be while taking memory only for what it holds.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::collections::btree_map::Entry;
use alloc::vec::Vec;

use crate::errno::{Errno, Result};

const PAGE: usize = 4096;

/// The largest size a file may have: Linux's `MAX_LFS_FILESIZE`.
pub const MAX_SIZE: u64 = i64::MAX as u64;

#[derive(Default)]
pub struct Sparse {
    size: u64,
    pages: BTreeMap<u64, Box<[u8]>>,
}

fn zeroed_page() -> Result<Box<[u8]>> {
    let mut page = Vec::new();
    page.try_reserve_exact(PAGE).map_err(|_| Errno::ENOSPC)?;
    page.resize(PAGE, 0);
    Ok(page.into_boxed_slice())
}

impl Sparse {
    pub fn len(&self) -> u64 {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Read at `offset`, up to the end of the file.
    pub fn read_at(&self, offset: u64, buffer: &mut [u8]) -> usize {
        if offset >= self.size {
            return 0;
        }
        let len = (buffer.len() as u64).min(self.size - offset) as usize;
        let mut done = 0;
        while done < len {
            let at = offset + done as u64;
            let (page, within) = (at / PAGE as u64, (at % PAGE as u64) as usize);
            let chunk = (PAGE - within).min(len - done);
            match self.pages.get(&page) {
                Some(bytes) => {
                    buffer[done..done + chunk].copy_from_slice(&bytes[within..within + chunk]);
                }
                None => buffer[done..done + chunk].fill(0),
            }
            done += chunk;
        }
        len
    }

    /// Write `bytes` at `offset`, growing the file to reach its end.
    /// `EFBIG` past [`MAX_SIZE`], `ENOSPC` when memory runs out (what was
    /// written up to then stays).
    pub fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<usize> {
        if offset
            .checked_add(bytes.len() as u64)
            .is_none_or(|end| end > MAX_SIZE)
        {
            return Err(Errno::EFBIG);
        }
        let mut done = 0;
        while done < bytes.len() {
            let at = offset + done as u64;
            let (page, within) = (at / PAGE as u64, (at % PAGE as u64) as usize);
            let chunk = (PAGE - within).min(bytes.len() - done);
            let target = match self.pages.entry(page) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => match zeroed_page() {
                    Ok(fresh) => entry.insert(fresh),
                    Err(error) if done == 0 => return Err(error),
                    Err(_) => break,
                },
            };
            target[within..within + chunk].copy_from_slice(&bytes[done..done + chunk]);
            done += chunk;
        }
        self.size = self.size.max(offset + done as u64);
        Ok(done)
    }

    /// Make the file `len` bytes long: what lies past it goes, and a later
    /// growth reads as zeros there.
    pub fn truncate(&mut self, len: u64) -> Result<()> {
        if len > MAX_SIZE {
            return Err(Errno::EFBIG);
        }
        if len < self.size {
            let first_gone = len.div_ceil(PAGE as u64);
            self.pages.retain(|&page, _| page < first_gone);
            // The part of the last page past the end, for when it grows.
            let within = (len % PAGE as u64) as usize;
            if within != 0
                && let Some(page) = self.pages.get_mut(&(len / PAGE as u64))
            {
                page[within..].fill(0);
            }
        }
        self.size = len;
        Ok(())
    }

    /// How many bytes of pages a write of `len` bytes at `offset` would
    /// add (pages it reaches that do not exist yet).
    pub fn growth(&self, offset: u64, len: usize) -> u64 {
        if len == 0 {
            return 0;
        }
        let Some(end) = offset.checked_add(len as u64) else {
            return u64::MAX;
        };
        let (first, last) = (offset / PAGE as u64, (end - 1) / PAGE as u64);
        let present = self.pages.range(first..=last).count() as u64;
        (last - first + 1 - present) * PAGE as u64
    }

    /// The bytes of memory the file takes.
    pub fn allocated(&self) -> u64 {
        (self.pages.len() * PAGE) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holes_read_as_zeros_and_take_no_memory() {
        let mut file = Sparse::default();
        let far = 4_400_000_000u64;
        assert_eq!(file.write_at(far, b"large_file").unwrap(), 10);
        assert_eq!(file.len(), far + 10);
        assert_eq!(file.allocated(), 4096);
        let mut buffer = [0xFFu8; 16];
        assert_eq!(file.read_at(1000, &mut buffer), 16);
        assert_eq!(buffer, [0; 16]);
        let mut back = [0u8; 20];
        assert_eq!(file.read_at(far, &mut back), 10);
        assert_eq!(&back[..10], b"large_file");
        // Across a page boundary.
        file.write_at(4090, &[7; 12]).unwrap();
        let mut across = [0u8; 12];
        file.read_at(4090, &mut across);
        assert_eq!(across, [7; 12]);
        assert_eq!(file.allocated(), 3 * 4096);
        assert_eq!(file.growth(4090, 12), 0);
        assert_eq!(file.growth(4090, 8192), 4096);
        assert_eq!(file.growth(1 << 20, 1), 4096);
    }

    #[test]
    fn truncation_drops_and_zeroes() {
        let mut file = Sparse::default();
        file.write_at(0, &[1; 10_000]).unwrap();
        file.truncate(5000).unwrap();
        assert_eq!(file.len(), 5000);
        assert_eq!(file.allocated(), 2 * 4096);
        // Growing again shows zeros past the old cut, not the old bytes.
        file.truncate(9000).unwrap();
        let mut tail = [9u8; 100];
        file.read_at(5000, &mut tail);
        assert_eq!(tail, [0; 100]);
        let mut head = [0u8; 10];
        file.read_at(4990, &mut head);
        assert_eq!(head, [1; 10]);
        file.truncate(0).unwrap();
        assert_eq!((file.len(), file.allocated()), (0, 0));
    }

    #[test]
    fn the_limit_is_linuxs() {
        let mut file = Sparse::default();
        assert_eq!(file.write_at(MAX_SIZE, b"x"), Err(Errno::EFBIG));
        assert_eq!(file.write_at(u64::MAX, b"x"), Err(Errno::EFBIG));
        assert_eq!(file.truncate(MAX_SIZE + 1), Err(Errno::EFBIG));
        assert!(file.truncate(MAX_SIZE).is_ok());
        assert_eq!(file.write_at(MAX_SIZE - 1, b"y"), Ok(1));
    }
}
