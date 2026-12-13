// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Device numbers of disks and partitions, as Linux gives them, so that
//! programs that know Linux's numbers (and `/proc/partitions` readers)
//! find the same ones here.
//!
//! A SCSI disk (`sda`) has sixteen minors from `sd`'s majors (8, 65 to 71,
//! 128 to 135): the disk and its first fifteen partitions. Partitions past
//! fifteen, and disks of any other name, get numbers under
//! `BLOCK_EXT_MAJOR` (259), the lowest one free, as Linux's
//! `blk_alloc_ext_minor` gives them.

use alloc::collections::BTreeSet;

/// `BLOCK_EXT_MAJOR`.
pub const EXT_MAJOR: u32 = 259;
/// `SD_MINORS`: minors per SCSI disk.
const SD_MINORS: u32 = 16;
/// Linux's `MINORBITS`: minors beyond this do not fit a device number.
const MINOR_LIMIT: u32 = 1 << 20;

/// The index of a SCSI disk from its name (`sda` is 0, `sdz` 25, `sdaa`
/// 26), the inverse of Linux's `sd_format_disk_name`.
pub fn sd_index(name: &str) -> Option<u32> {
    let letters = name.strip_prefix("sd")?;
    if letters.is_empty() || !letters.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    // Bijective base 26: "a" is 1, "z" 26, "aa" 27.
    let mut value: u32 = 0;
    for letter in letters.bytes() {
        value = value
            .checked_mul(26)?
            .checked_add(u32::from(letter - b'a') + 1)?;
    }
    Some(value - 1)
}

/// The major of the SCSI disk with index `index` (Linux's `sd_major`).
fn sd_major(index: u32) -> u32 {
    match (index & 0xf0) >> 4 {
        0 => 8,
        major @ 1..=7 => 65 + major - 1,
        major => 128 + major - 8,
    }
}

/// The SCSI disk's number and how many minors follow it, if `name` is a
/// SCSI disk's (Linux's `sd_probe`: `first_minor`).
fn sd_number(name: &str) -> Option<(u32, u32)> {
    let index = sd_index(name)?;
    let minor = ((index & 0xf) << 4) | (index & 0xfff00);
    (minor < MINOR_LIMIT).then(|| (sd_major(index), minor))
}

/// Numbers handed out under [`EXT_MAJOR`].
#[derive(Default)]
pub struct Numbering {
    taken: BTreeSet<u32>,
}

impl Numbering {
    /// No extended numbers taken yet.
    pub const fn new() -> Numbering {
        Numbering {
            taken: BTreeSet::new(),
        }
    }

    /// The number of disk `disk`'s partition `partition` (0: the disk
    /// itself). `None` when the extended minors are all taken.
    pub fn assign(&mut self, disk: &str, partition: u32) -> Option<(u32, u32)> {
        if let Some((major, first)) = sd_number(disk)
            && partition < SD_MINORS
        {
            return Some((major, first + partition));
        }
        self.ext_minor().map(|minor| (EXT_MAJOR, minor))
    }

    /// The lowest free minor under [`EXT_MAJOR`], now taken.
    pub fn ext_minor(&mut self) -> Option<u32> {
        let minor = (0..MINOR_LIMIT).find(|minor| !self.taken.contains(minor))?;
        self.taken.insert(minor);
        Some(minor)
    }

    /// Give back a number [`Numbering::assign`] gave.
    pub fn release(&mut self, number: (u32, u32)) {
        if number.0 == EXT_MAJOR {
            self.taken.remove(&number.1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sd_names_number_as_linux_numbers_them() {
        assert_eq!(sd_index("sda"), Some(0));
        assert_eq!(sd_index("sdz"), Some(25));
        assert_eq!(sd_index("sdaa"), Some(26));
        assert_eq!(sd_index("sdzz"), Some(701));
        assert_eq!(sd_index("sdaaa"), Some(702));
        assert_eq!(sd_index("sd"), None);
        assert_eq!(sd_index("sdA"), None);
        assert_eq!(sd_index("mmcblk0"), None);

        let mut numbers = Numbering::default();
        assert_eq!(numbers.assign("sda", 0), Some((8, 0)));
        assert_eq!(numbers.assign("sda", 15), Some((8, 15)));
        assert_eq!(numbers.assign("sdb", 1), Some((8, 17)));
        assert_eq!(numbers.assign("sdp", 0), Some((8, 240)));
        // The seventeenth disk starts the second major.
        assert_eq!(numbers.assign("sdq", 0), Some((65, 0)));
        assert_eq!(numbers.assign("sddy", 0), Some((128, 0)));
        // Index 256 (`sdiw`) wraps the majors and uses the high minor bits.
        assert_eq!(numbers.assign("sdiw", 2), Some((8, 258)));
    }

    #[test]
    fn partitions_past_fifteen_and_other_disks_get_extended_numbers() {
        let mut numbers = Numbering::default();
        assert_eq!(numbers.assign("sde", 16), Some((EXT_MAJOR, 0)));
        assert_eq!(numbers.assign("sde", 17), Some((EXT_MAJOR, 1)));
        assert_eq!(numbers.assign("nvme0n1", 0), Some((EXT_MAJOR, 2)));
        numbers.release((EXT_MAJOR, 1));
        // The lowest free one is reused; sd numbers are not tracked.
        numbers.release((8, 64));
        assert_eq!(numbers.assign("sde", 18), Some((EXT_MAJOR, 1)));
        assert_eq!(numbers.assign("sde", 19), Some((EXT_MAJOR, 3)));
    }
}
