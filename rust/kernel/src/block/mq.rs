// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Block drivers on blk-mq, as Linux's `kernel::block::mq`.
//!
//! A driver implements [`Operations`], makes a [`TagSet`] and builds a
//! [`GenDisk`](gen_disk::GenDisk) with [`GenDiskBuilder`]. The disk is
//! listed in `kestrel_blk::genhd` under its name, its partitions with it,
//! until the `GenDisk` is dropped.
//!
//! Every request reaches [`Operations::queue_rq`] as an
//! [`ARef<Request>`](crate::sync::aref::ARef), started, with a tag that no
//! other request on its hardware queue has until it ends. The driver ends
//! it with [`Request::end_ok`] or [`Request::end`], which only work on the
//! last reference, as in Linux. What Linux's Rust API leaves out, because
//! its drivers so far move no data (`rnull`), is Kestrel's, shaped like
//! Linux's C helpers: [`Request::op`] (`req_op`), [`Request::sector`]
//! (`blk_rq_pos`), [`Request::sectors`] (`blk_rq_sectors`),
//! [`Request::tag`], [`Request::hw_queue`] and the data itself, one
//! contiguous buffer: [`Request::with_data`] for a write's, and
//! [`Request::fill_data`] or [`Request::lend_data`] for a read's.
//!
//! The block layer does not trust the driver: a request whose last
//! reference goes without being ended fails with `EIO` instead of leaving
//! its submitter waiting, ending a request twice does nothing, and a
//! driver that refuses a request for now (`ENOMEM`, `EBUSY` or `EAGAIN`
//! from `queue_rq`) gets it again a moment later, as blk-mq requeues one.
//!
//! [`GenDiskBuilder`]: gen_disk::GenDiskBuilder

pub mod gen_disk;
mod operations;
mod request;
mod tag_set;

pub use operations::Operations;
pub use request::{ReqOp, Request};
pub use tag_set::TagSet;

#[cfg(test)]
mod tests;
