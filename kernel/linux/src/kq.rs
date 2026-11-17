// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The `kq` queue format: what a program and the kernel share.
//!
//! A queue is one region of memory, mapped into the program by `kq_setup`:
//!
//! | Offset | What | Written by |
//! | --- | --- | --- |
//! | 0 | `sq_head`: submissions the kernel has taken | kernel |
//! | 4 | `sq_tail`: submissions the program has queued | program |
//! | 8 | `cq_head`: completions the program has taken | program |
//! | 12 | `cq_tail`: completions the kernel has posted | kernel |
//! | 16 | `sq_entries`, then `cq_entries` (20) | kernel, once |
//! | 64 | `sq_entries` submissions of 64 bytes | program |
//! | after them | `cq_entries` completions of 16 bytes | kernel |
//!
//! Indices count up for ever and wrap at 2^32; slot `i` is `i % entries`.
//! The program puts submissions in the slots after `sq_tail` and then
//! moves it; `kq_enter` takes them and posts completions, in whatever
//! order operations finish, each with the `user_data` of its submission.
//!
//! The kernel never trusts the region. It keeps its own copy of the
//! indices it owns, and reads only `sq_tail`, `cq_head` and the submission
//! slots, each checked before use: a program that scribbles over the
//! region confuses only itself.

use core::time::Duration;

use kestrel_vfs::Errno;

pub const HEADER: usize = 64;
pub const SQE_SIZE: usize = 64;
pub const CQE_SIZE: usize = 16;
pub const MAX_ENTRIES: u32 = 4096;
const PAGE: usize = 4096;

pub const SQ_HEAD: usize = 0;
pub const SQ_TAIL: usize = 4;
pub const CQ_HEAD: usize = 8;
pub const CQ_TAIL: usize = 12;
pub const SQ_ENTRIES: usize = 16;
pub const CQ_ENTRIES: usize = 20;

/// `kq_enter` flag: wait until `min_complete` completions are there.
pub const ENTER_GETEVENTS: u64 = 1;

/// Operation codes.
pub const OP_NOP: u8 = 0;
pub const OP_READ: u8 = 1;
pub const OP_WRITE: u8 = 2;
pub const OP_CLOSE: u8 = 3;
pub const OP_TIMEOUT: u8 = 4;
pub const OP_FSYNC: u8 = 5;

/// `offset` of a read or write that uses (and moves) the file position.
pub const CURRENT_POSITION: u64 = u64::MAX;

/// Where the parts of a queue with `entries` submission slots are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Layout {
    pub entries: u32,
    pub cq_entries: u32,
}

impl Layout {
    /// A power of two from 1 to [`MAX_ENTRIES`]; completions get twice as
    /// many slots, so that a full submission ring can always complete.
    pub fn new(entries: u32) -> Option<Layout> {
        (entries.is_power_of_two() && entries <= MAX_ENTRIES).then_some(Layout {
            entries,
            cq_entries: 2 * entries,
        })
    }

    /// The submission slot of index `index`.
    pub fn sqe(&self, index: u32) -> usize {
        HEADER + SQE_SIZE * (index % self.entries) as usize
    }

    /// The completion slot of index `index`.
    pub fn cqe(&self, index: u32) -> usize {
        HEADER + SQE_SIZE * self.entries as usize + CQE_SIZE * (index % self.cq_entries) as usize
    }

    /// The size of the region, in whole pages.
    pub fn size(&self) -> usize {
        let bytes = HEADER + SQE_SIZE * self.entries as usize + CQE_SIZE * self.cq_entries as usize;
        bytes.div_ceil(PAGE) * PAGE
    }
}

/// How many entries lie between `head` and `tail`, or `None` if that is
/// more than the ring holds (the program wrote nonsense).
pub fn used(head: u32, tail: u32, entries: u32) -> Option<u32> {
    let used = tail.wrapping_sub(head);
    (used <= entries).then_some(used)
}

/// One submission as the program wrote it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Sqe {
    pub opcode: u8,
    pub flags: u8,
    pub fd: i32,
    pub offset: u64,
    pub address: u64,
    pub len: u32,
    pub op_flags: u32,
    pub user_data: u64,
}

fn word<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    bytes[at..at + N].try_into().expect("in bounds")
}

impl Sqe {
    pub fn from_bytes(bytes: &[u8; SQE_SIZE]) -> Sqe {
        Sqe {
            opcode: bytes[0],
            flags: bytes[1],
            fd: i32::from_le_bytes(word(bytes, 4)),
            offset: u64::from_le_bytes(word(bytes, 8)),
            address: u64::from_le_bytes(word(bytes, 16)),
            len: u32::from_le_bytes(word(bytes, 24)),
            op_flags: u32::from_le_bytes(word(bytes, 28)),
            user_data: u64::from_le_bytes(word(bytes, 32)),
        }
    }

    pub fn to_bytes(&self) -> [u8; SQE_SIZE] {
        let mut out = [0; SQE_SIZE];
        out[0] = self.opcode;
        out[1] = self.flags;
        out[4..8].copy_from_slice(&self.fd.to_le_bytes());
        out[8..16].copy_from_slice(&self.offset.to_le_bytes());
        out[16..24].copy_from_slice(&self.address.to_le_bytes());
        out[24..28].copy_from_slice(&self.len.to_le_bytes());
        out[28..32].copy_from_slice(&self.op_flags.to_le_bytes());
        out[32..40].copy_from_slice(&self.user_data.to_le_bytes());
        out
    }

    /// What the submission asks for. Flags are reserved: any set is
    /// `EINVAL`, so that they can be given a meaning later.
    pub fn op(&self) -> Result<Op, Errno> {
        if self.flags != 0 || self.op_flags != 0 {
            return Err(Errno::EINVAL);
        }
        let fd = u64::try_from(self.fd).map_err(|_| Errno::EBADF);
        let offset = (self.offset != CURRENT_POSITION).then_some(self.offset);
        Ok(match self.opcode {
            OP_NOP => Op::Nop,
            OP_READ => Op::Read {
                fd: fd?,
                address: self.address,
                len: self.len,
                offset,
            },
            OP_WRITE => Op::Write {
                fd: fd?,
                address: self.address,
                len: self.len,
                offset,
            },
            OP_CLOSE => Op::Close { fd: fd? },
            OP_TIMEOUT => Op::Timeout {
                timespec: self.address,
            },
            OP_FSYNC => Op::Fsync { fd: fd? },
            _ => return Err(Errno::EINVAL),
        })
    }
}

/// An operation: what a submission asks for, and what a POSIX call is
/// turned into.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    Nop,
    /// `len` bytes into the program's memory at `address`; at `offset`, or
    /// at the file position when `None`.
    Read {
        fd: u64,
        address: u64,
        len: u32,
        offset: Option<u64>,
    },
    Write {
        fd: u64,
        address: u64,
        len: u32,
        offset: Option<u64>,
    },
    Close {
        fd: u64,
    },
    /// Make the file's data durable.
    Fsync {
        fd: u64,
    },
    /// Complete with `ETIME` once the `struct timespec` at `timespec` has
    /// passed.
    Timeout {
        timespec: u64,
    },
}

/// One completion.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cqe {
    pub user_data: u64,
    /// What the operation returned: a count, or a negative error number.
    pub result: i32,
    pub flags: u32,
}

impl Cqe {
    pub fn new(user_data: u64, result: Result<u64, Errno>) -> Cqe {
        let result = match result {
            Ok(value) => i32::try_from(value).unwrap_or(i32::MAX),
            Err(error) => -i32::from(error.0),
        };
        Cqe {
            user_data,
            result,
            flags: 0,
        }
    }

    pub fn to_bytes(&self) -> [u8; CQE_SIZE] {
        let mut out = [0; CQE_SIZE];
        out[..8].copy_from_slice(&self.user_data.to_le_bytes());
        out[8..12].copy_from_slice(&self.result.to_le_bytes());
        out[12..].copy_from_slice(&self.flags.to_le_bytes());
        out
    }
}

/// What `kq_setup` writes back: the queue's sizes and where it is mapped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Params {
    pub entries: u32,
    pub cq_entries: u32,
    pub address: u64,
    pub size: u64,
}

impl Params {
    pub const SIZE: usize = 24;

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0; Self::SIZE];
        out[..4].copy_from_slice(&self.entries.to_le_bytes());
        out[4..8].copy_from_slice(&self.cq_entries.to_le_bytes());
        out[8..16].copy_from_slice(&self.address.to_le_bytes());
        out[16..].copy_from_slice(&self.size.to_le_bytes());
        out
    }
}

/// A `struct timespec`, refused when out of range.
pub fn timespec(bytes: &[u8; 16]) -> Result<Duration, Errno> {
    let seconds = i64::from_le_bytes(word(bytes, 0));
    let nanoseconds = i64::from_le_bytes(word(bytes, 8));
    if seconds < 0 || !(0..1_000_000_000).contains(&nanoseconds) {
        return Err(Errno::EINVAL);
    }
    Ok(Duration::new(seconds as u64, nanoseconds as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_are_whole_pages_and_slots_stay_inside() {
        assert_eq!(Layout::new(0), None);
        assert_eq!(Layout::new(3), None);
        assert_eq!(Layout::new(8192), None);
        let small = Layout::new(8).unwrap();
        assert_eq!(small.cq_entries, 16);
        assert_eq!(small.size(), 4096);
        assert_eq!(small.sqe(0), 64);
        assert_eq!(small.sqe(9), 64 + 64);
        assert_eq!(small.cqe(0), 64 + 8 * 64);
        assert_eq!(small.cqe(17), 64 + 8 * 64 + 16);
        let large = Layout::new(MAX_ENTRIES).unwrap();
        assert!(large.cqe(u32::MAX) + CQE_SIZE <= large.size());
        assert!(large.sqe(u32::MAX) + SQE_SIZE <= large.cqe(0));
        // No slot straddles a page.
        for index in 0..2 * MAX_ENTRIES {
            assert_eq!(
                large.cqe(index) / 4096,
                (large.cqe(index) + CQE_SIZE - 1) / 4096
            );
            assert_eq!(
                large.sqe(index) / 4096,
                (large.sqe(index) + SQE_SIZE - 1) / 4096
            );
        }
    }

    #[test]
    fn indices_wrap_and_nonsense_is_caught() {
        assert_eq!(used(5, 5, 8), Some(0));
        assert_eq!(used(u32::MAX - 1, 2, 8), Some(4));
        assert_eq!(used(0, 9, 8), None);
        // A tail behind the head is nonsense too.
        assert_eq!(used(5, 4, 8), None);
    }

    #[test]
    fn submissions_decode() {
        let read = Sqe {
            opcode: OP_READ,
            fd: 3,
            offset: CURRENT_POSITION,
            address: 0x1000,
            len: 10,
            user_data: 77,
            ..Sqe::default()
        };
        assert_eq!(Sqe::from_bytes(&read.to_bytes()), read);
        assert_eq!(
            read.op(),
            Ok(Op::Read {
                fd: 3,
                address: 0x1000,
                len: 10,
                offset: None
            })
        );
        let at = Sqe { offset: 5, ..read };
        assert!(matches!(
            at.op(),
            Ok(Op::Read {
                offset: Some(5),
                ..
            })
        ));
        assert_eq!(Sqe { fd: -1, ..read }.op(), Err(Errno::EBADF));
        assert_eq!(Sqe { flags: 1, ..read }.op(), Err(Errno::EINVAL));
        assert_eq!(
            Sqe {
                opcode: 200,
                ..read
            }
            .op(),
            Err(Errno::EINVAL)
        );
        assert_eq!(Sqe::default().op(), Ok(Op::Nop));
        let fsync = Sqe {
            opcode: OP_FSYNC,
            ..read
        };
        assert_eq!(fsync.op(), Ok(Op::Fsync { fd: 3 }));
    }

    #[test]
    fn completions_and_times_encode() {
        let done = Cqe::new(9, Ok(12)).to_bytes();
        assert_eq!(&done[..8], &9u64.to_le_bytes());
        assert_eq!(&done[8..12], &12i32.to_le_bytes());
        let failed = Cqe::new(1, Err(Errno::EBADF));
        assert_eq!(failed.result, -9);
        let mut time = [0u8; 16];
        time[..8].copy_from_slice(&2i64.to_le_bytes());
        time[8..].copy_from_slice(&5i64.to_le_bytes());
        assert_eq!(timespec(&time), Ok(Duration::new(2, 5)));
        time[8..].copy_from_slice(&1_000_000_000i64.to_le_bytes());
        assert_eq!(timespec(&time), Err(Errno::EINVAL));
    }
}
