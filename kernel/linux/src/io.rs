// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Carrying out operations: the one path for both a `kq` submission and a
//! POSIX `read`, `write`, `pread64`, `pwrite64` or `close`.
//!
//! A POSIX call waits as long as it has to ([`Mode::Wait`]). A queue
//! tries ([`Mode::Try`]) and, when the file would make it wait, keeps the
//! operation to try again later, so that one slow file does not hold up
//! the rest of the queue.

use kestrel_vfs::{Errno, Result};

use kestrel_core::sync::SpinLock;

use crate::file::Files;
use crate::kq::Op;
use crate::memory::Memory;

/// The most one operation moves, as for a single `read` on Linux with a
/// large buffer: the program sees a short count and goes on.
pub const MAX_TRANSFER: usize = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Wait until the operation can be done.
    Wait,
    /// Do it if it can be done now; `None` if it would have to wait.
    Try,
}

/// Carry out `op` for the program whose memory and descriptors these are.
/// `None` only in [`Mode::Try`], when the operation would have to wait.
/// Timeouts are the queue's business and are refused here.
/// The memory and descriptors are the process's, each locked only for a
/// step: never while the operation waits.
pub fn execute(
    memory: &SpinLock<Memory>,
    files: &SpinLock<Files>,
    op: &Op,
    mode: Mode,
) -> Option<Result<u64>> {
    let result = match *op {
        Op::Nop => Ok(0),
        Op::Read {
            fd,
            address,
            len,
            offset,
        } => read(memory, files, fd, address, len, offset, mode),
        Op::Write {
            fd,
            address,
            len,
            offset,
        } => write(memory, files, fd, address, len, offset, mode),
        Op::Close { fd } => files.lock().close(fd).map(|()| 0),
        Op::Fsync { fd } => {
            let file = files.lock().get(fd);
            file.and_then(|file| file.sync()).map(|()| 0)
        }
        Op::Timeout { .. } => Err(Errno::EINVAL),
    };
    match result {
        Err(Errno::EAGAIN) if mode == Mode::Try => None,
        result => Some(result),
    }
}

fn read(
    memory: &SpinLock<Memory>,
    files: &SpinLock<Files>,
    fd: u64,
    address: u64,
    len: u32,
    offset: Option<u64>,
    mode: Mode,
) -> Result<u64> {
    let file = files.lock().get(fd)?;
    let mut buffer = alloc::vec![0; (len as usize).min(MAX_TRANSFER)];
    let read = match (offset, mode) {
        (Some(at), _) => file.read_at(at, &mut buffer)?,
        (None, Mode::Wait) => file.read(&mut buffer)?,
        (None, Mode::Try) => file.try_read(&mut buffer)?,
    };
    memory.lock().write(address, &buffer[..read])?;
    Ok(read as u64)
}

fn write(
    memory: &SpinLock<Memory>,
    files: &SpinLock<Files>,
    fd: u64,
    address: u64,
    len: u32,
    offset: Option<u64>,
    mode: Mode,
) -> Result<u64> {
    let file = files.lock().get(fd)?;
    let mut buffer = alloc::vec![0; (len as usize).min(MAX_TRANSFER)];
    memory.lock().read(address, &mut buffer)?;
    let wrote = match (offset, mode) {
        (Some(at), _) => file.write_at(at, &buffer)?,
        (None, Mode::Wait) => file.write(&buffer)?,
        (None, Mode::Try) => file.try_write(&buffer)?,
    };
    Ok(wrote as u64)
}
