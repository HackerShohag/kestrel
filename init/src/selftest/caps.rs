// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for capability tables.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use kestrel_cap::{CapError, CapTable, Capability, Handle, Rights};
use kestrel_core::cpu;
use kestrel_core::mm::vm::VmSpace;

/// An object that counts how many of its kind are alive.
struct Tracked {
    value: u64,
    alive: Arc<AtomicUsize>,
}

impl Tracked {
    fn new(value: u64, alive: &Arc<AtomicUsize>) -> Arc<Tracked> {
        alive.fetch_add(1, Ordering::Relaxed);
        Arc::new(Tracked {
            value,
            alive: alive.clone(),
        })
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.alive.fetch_sub(1, Ordering::Relaxed);
    }
}

pub fn rights_are_enforced() -> Result<(), String> {
    let alive = Arc::new(AtomicUsize::new(0));
    let table = CapTable::new();
    let read_write = Rights::READ | Rights::WRITE;
    let handle = table
        .insert(Capability::new(Tracked::new(7, &alive), read_write))
        .map_err(|e| alloc::format!("{e:?}"))?;

    // What the entry allows, and what it does not.
    check!(
        table.get(handle, Rights::READ).is_ok(),
        "a held right was refused"
    );
    check!(
        table.get(handle, read_write).is_ok(),
        "two held rights were refused"
    );
    let refused = table.get(handle, Rights::READ | Rights::MAP).err();
    check!(
        refused == Some(CapError::MissingRights),
        "a missing right gave {:?}",
        refused
    );
    let object = table
        .object::<Tracked>(handle, Rights::READ)
        .map_err(|e| alloc::format!("{e:?}"))?;
    check!(object.value == 7, "the wrong object came back");
    let wrong = table.object::<VmSpace>(handle, Rights::READ).err();
    check!(
        wrong == Some(CapError::WrongType),
        "a wrong type gave {:?}",
        wrong
    );

    // A copy can have fewer rights but never more.
    let read_only = table
        .duplicate(handle, Rights::READ)
        .map_err(|e| alloc::format!("{e:?}"))?;
    check!(
        table.get(read_only, Rights::READ).is_ok(),
        "the reduced copy lost its right"
    );
    check!(
        table.get(read_only, Rights::WRITE).err() == Some(CapError::MissingRights),
        "a reduced copy can still write"
    );
    let widened = table
        .duplicate(read_only, Rights::ALL)
        .map_err(|e| alloc::format!("{e:?}"))?;
    let rights = table
        .get(widened, Rights::NONE)
        .map_err(|e| alloc::format!("{e:?}"))?
        .rights();
    check!(
        rights == Rights::READ,
        "duplicating with more rights gave {:?}",
        rights
    );

    // Handles that name nothing.
    for bogus in [
        Handle::from_raw(0),
        Handle::from_raw(u64::MAX),
        Handle::from_raw(999),
    ] {
        check!(
            table.get(bogus, Rights::NONE).err() == Some(CapError::BadHandle),
            "a made-up handle was accepted"
        );
    }

    // The object lives as long as some entry names it.
    drop(object);
    check!(table.len() == 3, "the table has {} entries", table.len());
    table.remove(handle).map_err(|e| alloc::format!("{e:?}"))?;
    table.remove(widened).map_err(|e| alloc::format!("{e:?}"))?;
    check!(
        alive.load(Ordering::Relaxed) == 1,
        "the object died while an entry still names it"
    );
    drop(
        table
            .remove(read_only)
            .map_err(|e| alloc::format!("{e:?}"))?,
    );
    check!(
        alive.load(Ordering::Relaxed) == 0,
        "the object outlived its last capability"
    );
    check!(
        table.remove(read_only).err() == Some(CapError::BadHandle),
        "an entry was removed twice"
    );
    check!(table.is_empty(), "the table is not empty");
    Ok(())
}

pub fn stale_handles_are_refused() -> Result<(), String> {
    let alive = Arc::new(AtomicUsize::new(0));
    let table = CapTable::with_limit(4);
    let first = table
        .insert(Capability::new(Tracked::new(1, &alive), Rights::ALL))
        .map_err(|e| alloc::format!("{e:?}"))?;
    drop(table.remove(first));
    // The slot is reused, but the old handle must not name the new entry.
    let second = table
        .insert(Capability::new(Tracked::new(2, &alive), Rights::ALL))
        .map_err(|e| alloc::format!("{e:?}"))?;
    check!(first != second, "a reused slot got the same handle");
    check!(
        table.get(first, Rights::NONE).err() == Some(CapError::BadHandle),
        "a stale handle was accepted"
    );
    let value = table
        .object::<Tracked>(second, Rights::READ)
        .map(|object| object.value);
    check!(value == Ok(2), "the new handle gave {:?}", value);

    // The limit holds.
    for value in 3..6 {
        check!(
            table
                .insert(Capability::new(Tracked::new(value, &alive), Rights::READ))
                .is_ok(),
            "an entry within the limit was refused"
        );
    }
    let full = table
        .insert(Capability::new(Tracked::new(9, &alive), Rights::READ))
        .err();
    check!(
        full == Some(CapError::TableFull),
        "an entry beyond the limit gave {:?}",
        full
    );
    drop(table);
    check!(
        alive.load(Ordering::Relaxed) == 0,
        "{} objects outlived the table",
        alive.load(Ordering::Relaxed)
    );
    Ok(())
}

pub fn granting_needs_the_right() -> Result<(), String> {
    let alive = Arc::new(AtomicUsize::new(0));
    let (owner, other) = (CapTable::new(), CapTable::new());
    let sealed = owner
        .insert(Capability::new(
            Tracked::new(1, &alive),
            Rights::READ | Rights::WRITE,
        ))
        .map_err(|e| alloc::format!("{e:?}"))?;
    let shareable = owner
        .insert(Capability::new(
            Tracked::new(2, &alive),
            Rights::READ | Rights::WRITE | Rights::GRANT,
        ))
        .map_err(|e| alloc::format!("{e:?}"))?;

    let refused = owner.grant(sealed, &other, Rights::READ).err();
    check!(
        refused == Some(CapError::MissingRights),
        "granting without the right gave {:?}",
        refused
    );
    check!(other.is_empty(), "a refused grant left an entry behind");

    // Granted with fewer rights, and without the right to pass it on.
    let received = owner
        .grant(shareable, &other, Rights::READ)
        .map_err(|e| alloc::format!("{e:?}"))?;
    let rights = other
        .get(received, Rights::NONE)
        .map_err(|e| alloc::format!("{e:?}"))?
        .rights();
    check!(
        rights == Rights::READ,
        "the granted capability has {:?}",
        rights
    );
    let onward = other.grant(received, &owner, Rights::READ).err();
    check!(
        onward == Some(CapError::MissingRights),
        "a capability was passed on without the right"
    );
    // A handle only means something in the table that issued it.
    let foreign = other
        .object::<Tracked>(shareable, Rights::READ)
        .map(|object| object.value);
    check!(
        foreign != Ok(2),
        "another table's handle resolved to its object"
    );

    // A real kernel object behind a capability.
    let vm = VmSpace::new().ok_or_else(|| String::from("out of memory"))?;
    let handle = owner
        .insert(Capability::new(Arc::new(vm), Rights::MAP))
        .map_err(|e| alloc::format!("{e:?}"))?;
    check!(
        owner.object::<VmSpace>(handle, Rights::MAP).is_ok(),
        "the address space did not come back"
    );
    check!(
        owner.object::<VmSpace>(handle, Rights::WRITE).err() == Some(CapError::MissingRights),
        "the address space was handed out without the right"
    );
    Ok(())
}

pub fn lookups_during_changes() -> Result<(), String> {
    // Readers on every CPU look up one stable entry while a writer keeps
    // adding and removing others. Lookups take no lock; they must never
    // fail for the stable entry or succeed for a removed one.
    const ROUNDS: usize = 150;
    let alive = Arc::new(AtomicUsize::new(0));
    let table = Arc::new(CapTable::new());
    let stable = table
        .insert(Capability::new(Tracked::new(42, &alive), Rights::READ))
        .map_err(|e| alloc::format!("{e:?}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let wrong = Arc::new(AtomicUsize::new(0));
    let lookups = Arc::new(AtomicUsize::new(0));
    let mut readers = Vec::new();
    for index in 0..cpu::online_count() {
        let (table, stop, wrong, lookups) =
            (table.clone(), stop.clone(), wrong.clone(), lookups.clone());
        let task = kestrel_sched::spawn_on(index, "lookup", move || {
            while !stop.load(Ordering::Relaxed) {
                match table.object::<Tracked>(stable, Rights::READ) {
                    Ok(object) if object.value == 42 => {}
                    _ => {
                        wrong.fetch_add(1, Ordering::Relaxed);
                    }
                }
                lookups.fetch_add(1, Ordering::Relaxed);
                kestrel_core::task::yield_now();
            }
        })
        .ok_or_else(|| String::from("out of memory"))?;
        readers.push(task);
    }

    let mut stale_accepted = 0;
    for round in 0..ROUNDS {
        let handle = table
            .insert(Capability::new(
                Tracked::new(round as u64, &alive),
                Rights::READ,
            ))
            .map_err(|e| alloc::format!("{e:?}"))?;
        drop(table.remove(handle));
        if table.get(handle, Rights::NONE).is_ok() {
            stale_accepted += 1;
        }
        kestrel_core::task::yield_now();
    }
    stop.store(true, Ordering::Relaxed);
    for reader in &readers {
        reader.join();
    }
    check!(lookups.load(Ordering::Relaxed) > 0, "the readers never ran");
    check!(
        wrong.load(Ordering::Relaxed) == 0,
        "{} lookups of the stable entry went wrong",
        wrong.load(Ordering::Relaxed)
    );
    check!(
        stale_accepted == 0,
        "{} removed handles were still accepted",
        stale_accepted
    );
    check!(
        alive.load(Ordering::Relaxed) == 1,
        "{} objects are alive, expected the stable one",
        alive.load(Ordering::Relaxed)
    );
    Ok(())
}
