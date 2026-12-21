// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Block devices, as Linux's `kernel::block`.
//!
//! [`mq`] is Linux's Rust blk-mq API on Kestrel's block layer
//! (`kestrel-blk`): a disk built with [`mq::gen_disk::GenDiskBuilder`] is
//! listed in `kestrel_blk::genhd` and gets its requests through
//! [`mq::Operations`].

pub mod mq;

/// Memory a driver lends a read's data in ([`mq::Request::lend_data`]).
pub use kestrel_blk::Memory;

/// Sectors are 512 bytes: the unit of `capacity_sectors` and of a
/// request's position, whatever the disk's logical block size.
pub const SECTOR_SHIFT: u32 = 9;

/// The size of a sector.
pub const SECTOR_SIZE: u32 = 1 << SECTOR_SHIFT;
