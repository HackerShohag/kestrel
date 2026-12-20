// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for System V IPC as the Linux ABI keeps it: what
//! `SEM_UNDO` takes back when a process ends.

use alloc::string::String;
use alloc::vec;

use kestrel_linux::credentials::Ids;
use kestrel_linux::ipc::{IPC_PRIVATE, SEM_UNDO, SEMVMX, SemAnswer, SemControl, SemOp, Space};
use kestrel_vfs::{Errno, Result};

fn op(op: i16, flags: i16) -> [SemOp; 1] {
    [SemOp {
        number: 0,
        op,
        flags,
    }]
}

/// A namespace with one semaphore, set to `value` by process 1.
fn semaphore(value: i32) -> Result<(Space, i32)> {
    let space = Space::new();
    let id = space.semget(IPC_PRIVATE, 1, 0o600, &Ids::root(), 0)?;
    space.semctl(id, SemControl::SetValue(0, value), &Ids::root(), 1, 0)?;
    Ok((space, id))
}

fn semop(space: &Space, id: i32, pid: u32, ops: &[SemOp]) -> Result<()> {
    space.semop(id, ops, None, &Ids::root(), pid, 0)
}

fn number(space: &Space, id: i32, control: SemControl) -> Result<u64> {
    match space.semctl(id, control, &Ids::root(), 1, 0)? {
        SemAnswer::Number(number) => Ok(number),
        _ => Err(Errno::EINVAL),
    }
}

fn value(space: &Space, id: i32) -> Result<u64> {
    number(space, id, SemControl::GetValue(0))
}

fn failed(error: Errno) -> String {
    alloc::format!("{error:?}")
}

pub fn undo_takes_back_one_sum() -> core::result::Result<(), String> {
    let (space, id) = semaphore(10).map_err(failed)?;
    // Process 10 raises then lowers: its sum is zero. Process 20 then
    // takes the value below what 10 raised it by. Taking back +4 and -4
    // one by one would stop the -4 at zero and give 20 back 2 (LTP's
    // semctl06 saw values grow); one sum leaves the value alone.
    semop(&space, id, 10, &op(4, SEM_UNDO)).map_err(failed)?;
    semop(&space, id, 10, &op(-4, SEM_UNDO)).map_err(failed)?;
    semop(&space, id, 20, &op(-8, 0)).map_err(failed)?;
    space.undo(id, 10);
    let left = value(&space, id).map_err(failed)?;
    check!(left == 2, "a zero sum changed the value to {left}, not 2");

    // A sum that is not zero comes back once, in the ending process's name.
    space
        .semctl(id, SemControl::SetValue(0, 3), &Ids::root(), 1, 0)
        .map_err(failed)?;
    semop(&space, id, 10, &op(-2, SEM_UNDO)).map_err(failed)?;
    semop(&space, id, 10, &op(-1, SEM_UNDO)).map_err(failed)?;
    // Waiting for zero makes 20 the last to operate.
    semop(&space, id, 20, &op(0, 0)).map_err(failed)?;
    space.undo(id, 10);
    let back = value(&space, id).map_err(failed)?;
    check!(back == 3, "the sum -3 gave back {back}, not 3");
    let pid = number(&space, id, SemControl::GetPid(0)).map_err(failed)?;
    check!(pid == 10, "the value was taken back by {pid}, not 10");
    space.undo(id, 10);
    let again = value(&space, id).map_err(failed)?;
    check!(again == 3, "a second end gave back again: {again}");

    // Taking back what is no longer there stops at zero.
    semop(&space, id, 10, &op(2, SEM_UNDO)).map_err(failed)?;
    semop(&space, id, 20, &op(-5, 0)).map_err(failed)?;
    space.undo(id, 10);
    let floor = value(&space, id).map_err(failed)?;
    check!(floor == 0, "taking back past zero left {floor}");

    // SETVAL and SETALL clear what processes would take back.
    semop(&space, id, 10, &op(3, SEM_UNDO)).map_err(failed)?;
    space
        .semctl(id, SemControl::SetValue(0, 7), &Ids::root(), 1, 0)
        .map_err(failed)?;
    space.undo(id, 10);
    let set = value(&space, id).map_err(failed)?;
    check!(set == 7, "SETVAL did not clear the sum: {set}");
    semop(&space, id, 10, &op(-3, SEM_UNDO)).map_err(failed)?;
    space
        .semctl(id, SemControl::SetAll(vec![6]), &Ids::root(), 1, 0)
        .map_err(failed)?;
    space.undo(id, 10);
    let all = value(&space, id).map_err(failed)?;
    check!(all == 6, "SETALL did not clear the sum: {all}");

    // A sum past Linux's range is ERANGE, and the operation does nothing.
    let (space, id) = semaphore(SEMVMX).map_err(failed)?;
    semop(&space, id, 10, &op(-(SEMVMX as i16), SEM_UNDO)).map_err(failed)?;
    semop(&space, id, 20, &op(1, 0)).map_err(failed)?;
    let refused = semop(&space, id, 10, &op(-1, SEM_UNDO));
    check!(
        refused == Err(Errno::ERANGE),
        "a sum past the range was {refused:?}, not ERANGE"
    );
    let kept = value(&space, id).map_err(failed)?;
    check!(
        kept == 1,
        "the refused operation changed the value to {kept}"
    );
    space.undo(id, 10);
    let full = value(&space, id).map_err(failed)?;
    check!(full == SEMVMX as u64, "the sum came back as {full}");
    Ok(())
}
