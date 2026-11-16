// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test for protection keys: a domain cannot read another live
//! domain's heap. The read below is deliberate.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;

use kestrel_core::mm::in_kernel_heap;
use kestrel_domain::{Domain, DomainError};

pub fn domains_are_kept_out_of_each_other() -> Result<(), String> {
    let owner = Domain::new("key owner");
    let intruder = Domain::new("key intruder");
    let (mine, theirs) = (owner.protection_key(), intruder.protection_key());
    if mine == 0 {
        kestrel_core::kprintln!("        (no protection keys on this CPU; not exercised)");
        return Ok(());
    }
    check!(mine != theirs, "two domains in a row share key {}", mine);

    // The owner allocates a block in its heap and hands it out, staying
    // alive; the kernel holds the only reference.
    let block = owner
        .call(|| Box::new([0x0B5E_55ED_u64; 64]))
        .map_err(|error| alloc::format!("the owner failed: {error:?}"))?;
    let block = in_kernel_heap(|| Arc::new(block));

    let inside = block.clone();
    check!(
        matches!(owner.call(move || inside[7]), Ok(0x0B5E_55ED)),
        "the owner cannot read its own block"
    );
    check!(block[7] == 0x0B5E_55ED, "the kernel cannot read the block");

    // The intruder reads it: a fault of the intruder's, not a value.
    let inside = block.clone();
    let read = intruder.call(move || inside[7]);
    check!(
        matches!(read, Err(DomainError::Fault(_))),
        "a domain read another's heap: {:?}",
        read.map(|value| alloc::format!("{value:#x}"))
    );
    check!(
        owner.is_alive(),
        "the owner suffered for the intruder's read"
    );

    // Dropping the reference from inside another domain is not reading it:
    // the allocator may free into the owner's heap.
    let inside = block.clone();
    drop(block);
    let other = Domain::new("key bystander");
    check!(
        matches!(other.call(move || drop(inside)), Ok(())),
        "freeing into another domain's heap faulted"
    );
    check!(
        matches!(owner.call(|| Box::new(5u8)).map(|value| *value), Ok(5)),
        "the owner's heap broke"
    );
    Ok(())
}
