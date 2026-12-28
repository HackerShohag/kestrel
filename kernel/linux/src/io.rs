// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Carrying out operations: the one path for both a `kq` submission and a
//! POSIX `read`, `write`, `pread64`, `pwrite64` or `close`.
//!
//! A POSIX call waits as long as it has to ([`Mode::Wait`]). A queue
//! tries ([`Mode::Try`]) and, when the file would make it wait, keeps the
//! operation to try again later, so that one slow file does not hold up
//! the rest of the queue.

use kestrel_blk::Span;
use kestrel_core::mm::vm::USER_END;
use kestrel_core::sync::Mutex;
use kestrel_vfs::{Errno, FileType, Result};

use crate::file::FileTable;
use crate::kq::Op;
use crate::memory::{Memory, PAGE};

/// The most one operation moves at a time through a kernel buffer. A
/// pipe, socket or terminal moves one such piece and returns a short
/// count; a regular file or a disk goes on piece by piece.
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
    memory: &Mutex<Memory>,
    files: &FileTable,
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

/// Whether a whole transfer of `file` is done in [`MAX_TRANSFER`] pieces:
/// a regular file or a disk, for which Linux moves the whole count unless
/// the end or an error comes first. Anything else (a pipe, a socket, a
/// terminal) sees one piece and a short count, which its readers expect.
fn whole_count(file: &dyn crate::file::File) -> bool {
    matches!(
        file.metadata().kind,
        FileType::Regular | FileType::BlockDevice
    )
}

/// The part of a transfer that the device can do in place, in the
/// program's own pages: how much, or `None` if the next piece has to be
/// copied. That is right for everything unusual, also for memory the
/// program does not have, for which the copy knows what to say.
fn in_place(
    memory: &Mutex<Memory>,
    file: &dyn crate::file::File,
    write: bool,
    address: u64,
    len: usize,
    offset: Option<u64>,
) -> Option<Result<usize>> {
    // As Linux has it for direct I/O (`dma_alignment`).
    if !address.is_multiple_of(512) {
        return None;
    }
    let len = file.in_place(offset, len.min(MAX_TRANSFER));
    if len == 0 {
        return None;
    }
    let pages = memory.lock().pin(address, len, !write).ok()?;
    let span = Span::new(pages, (address % PAGE) as usize, len).ok()?;
    Some(file.transfer(write, offset, &span)?.map(|()| len))
}

fn read(
    memory: &Mutex<Memory>,
    files: &FileTable,
    fd: u64,
    address: u64,
    len: u32,
    offset: Option<u64>,
    mode: Mode,
) -> Result<u64> {
    let file = files.lock().get(fd)?;
    let whole = whole_count(&*file);
    let len = len as usize;
    let mut buffer = alloc::vec::Vec::new();
    let mut done = 0;
    while done < len {
        let at = address + done as u64;
        let from = offset.map(|offset| offset + done as u64);
        if whole && let Some(moved) = in_place(memory, &*file, false, at, len - done, from) {
            match moved {
                Ok(moved) => done += moved,
                Err(_) if done > 0 => break,
                Err(error) => return Err(error),
            }
            continue;
        }
        let most = (len - done).min(MAX_TRANSFER);
        if buffer.len() < most {
            buffer = alloc::vec![0; most];
        }
        let piece = &mut buffer[..most];
        let read = match (offset, mode) {
            (Some(at), _) => file.read_at(at + done as u64, piece),
            (None, Mode::Wait) => file.read(piece),
            (None, Mode::Try) => file.try_read(piece),
        };
        // What was moved before an error is the result.
        let read = match read {
            Ok(read) => read,
            Err(_) if done > 0 => break,
            Err(error) => return Err(error),
        };
        if let Err(error) = memory.lock().write(address + done as u64, &piece[..read]) {
            if done > 0 {
                break;
            }
            return Err(error);
        }
        done += read;
        if !whole || read < piece.len() {
            break;
        }
    }
    Ok(done as u64)
}

fn write(
    memory: &Mutex<Memory>,
    files: &FileTable,
    fd: u64,
    address: u64,
    len: u32,
    offset: Option<u64>,
    mode: Mode,
) -> Result<u64> {
    let file = files.lock().get(fd)?;
    if file.ignores_data() {
        // As Linux does, also for memory the program does not have
        // (`access_ok`).
        return match address.checked_add(u64::from(len)) {
            Some(end) if end <= USER_END as u64 => Ok(u64::from(len)),
            _ => Err(Errno::EFAULT),
        };
    }
    let whole = whole_count(&*file);
    let len = len as usize;
    let mut buffer = alloc::vec::Vec::new();
    let mut done = 0;
    while done < len {
        let at = address + done as u64;
        let from = offset.map(|offset| offset + done as u64);
        if whole && let Some(moved) = in_place(memory, &*file, true, at, len - done, from) {
            match moved {
                Ok(moved) => done += moved,
                Err(_) if done > 0 => break,
                Err(error) => return Err(error),
            }
            continue;
        }
        let most = (len - done).min(MAX_TRANSFER);
        if buffer.len() < most {
            buffer = alloc::vec![0; most];
        }
        let piece = &mut buffer[..most];
        if let Err(error) = memory.lock().read(address + done as u64, piece) {
            if done > 0 {
                break;
            }
            return Err(error);
        }
        let wrote = match (offset, mode) {
            (Some(at), _) => file.write_at(at + done as u64, piece),
            (None, Mode::Wait) => file.write(piece),
            (None, Mode::Try) => file.try_write(piece),
        };
        let wrote = match wrote {
            Ok(wrote) => wrote,
            Err(_) if done > 0 => break,
            Err(error) => return Err(error),
        };
        done += wrote;
        if !whole || wrote < piece.len() {
            break;
        }
    }
    Ok(done as u64)
}
