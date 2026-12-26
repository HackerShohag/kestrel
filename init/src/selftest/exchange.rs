// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for the exchange heap: values that move between domains and
//! are freed with the domain that holds them. The panics in this file are
//! deliberate.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use kestrel_core::cpu;
use kestrel_core::exchange::{self, RRef};
use kestrel_core::recover::catch;
use kestrel_core::sync::SpinLock;
use kestrel_domain::{Domain, DomainError, Life};

/// A request as a driver would get it: plain fields and a buffer.
struct Packet {
    length: u32,
    data: RRef<[u8; 2048]>,
}

kestrel_core::exchangeable!(Packet { length, data });

/// The values there are, but for the records of lives, which come and go
/// with these tests' domains.
fn live() -> usize {
    exchange::stats().live - Life::count()
}

pub fn values_live_on_the_exchange_heap() -> Result<(), String> {
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    struct Counted(u32);
    impl Drop for Counted {
        fn drop(&mut self) {
            DROPS.fetch_add(1, Ordering::Relaxed);
        }
    }

    let before = live();
    let mut number = RRef::new(41u64);
    number.with_mut(|value| *value += 1);
    check!(
        number.with(|value| *value) == 42 && number.is_live(),
        "a value on the exchange heap reads back wrong"
    );
    let mut buffer = RRef::new([0u8; 4096]);
    buffer.with_mut(|bytes| bytes[4095] = 0xEE);
    check!(
        buffer.with(|bytes| bytes[0] == 0 && bytes[4095] == 0xEE),
        "a buffer on the exchange heap reads back wrong"
    );
    check!(
        live() == before + 2,
        "{} values are counted",
        live() as i64 - before as i64
    );

    // Taking the value out and dropping the handle both free the place;
    // only a drop runs the destructor, and exactly once.
    check!(
        number.into_inner() == Some(42),
        "the value did not come out"
    );
    let counted = RRef::new(Counted(5));
    check!(counted.with(|value| value.0) == 5, "the value is wrong");
    drop(counted);
    drop(buffer);
    check!(
        DROPS.load(Ordering::Relaxed) == 1,
        "the destructor ran {} times",
        DROPS.load(Ordering::Relaxed)
    );
    check!(
        live() == before,
        "{} values were not freed",
        live() as i64 - before as i64
    );

    // Freed places are used again: after a first round, which may have
    // to fetch memory for a size not seen before, many more need none.
    drop((RRef::new(0u64), RRef::new([0u64; 300])));
    let memory = exchange::stats().slab_bytes;
    for round in 0..2000u64 {
        let small = RRef::new(round);
        let large = RRef::new([round; 300]);
        check!(
            small.with(|value| *value) == round && large.with(|values| values[299]) == round,
            "round {} read back wrong",
            round
        );
    }
    check!(
        exchange::stats().slab_bytes == memory && live() == before,
        "the exchange heap grew by {} bytes over values that were freed",
        exchange::stats().slab_bytes - memory
    );
    Ok(())
}

fn fill(mut packet: Packet) -> Packet {
    packet
        .data
        .with_mut(|data| data[..5].copy_from_slice(b"hello"));
    packet.length = 5;
    packet
}

pub fn a_value_crosses_without_being_copied() -> Result<(), String> {
    let domain = Domain::new("filler");
    let data = RRef::new([0u8; 2048]);
    let address = data.with(|bytes| bytes.as_ptr() as usize);
    let packet = domain
        .call_with(Packet { length: 0, data }, fill)
        .map_err(|error| alloc::format!("the call failed: {error:?}"))?;
    check!(
        packet.length == 5,
        "the length came back as {}",
        packet.length
    );
    check!(
        packet.data.with(|bytes| &bytes[..5] == b"hello"),
        "the domain's writes are not in the buffer"
    );
    check!(
        packet.data.with(|bytes| bytes.as_ptr() as usize) == address,
        "the buffer moved on its way through the domain"
    );

    // What came out belongs to the caller now: the domain's end is not
    // the buffer's.
    let crash = domain.call(|| panic!("after handing the packet back"));
    check!(crash.is_err(), "the call did not fault");
    check!(
        packet.data.is_live() && packet.data.with(|bytes| bytes[4] == b'o'),
        "a value handed out by a domain died with it"
    );
    Ok(())
}

fn hoard(count: u64) -> u64 {
    // Some values are forgotten outright, some are held in the domain's
    // own memory, some on the stack. None of them is ever dropped.
    let mut kept = Vec::new();
    for index in 0..count {
        if index % 2 == 0 {
            core::mem::forget(RRef::new([index; 16]));
        } else {
            kept.push(RRef::new([index as u8; 1000]));
        }
    }
    let _on_the_stack = RRef::new(count);
    panic!("failing with {} values held", kept.len() * 2 + 1);
}

fn crash_holding(buffer: RRef<[u8; 4096]>) -> u32 {
    panic!(
        "failing with a buffer that starts with {}",
        buffer.with(|bytes| bytes[0])
    );
}

pub fn a_domains_values_die_with_it() -> Result<(), String> {
    let domain = Domain::new("hoarder");
    let before = live();
    let reclaimed = exchange::stats().reclaimed;
    let mut memory = 0;
    for round in 0..10 {
        let crash = domain.call_with(200, hoard);
        check!(
            matches!(crash, Err(DomainError::Fault(_))),
            "round {} did not fault",
            round
        );
        check!(
            live() == before,
            "{} exchange values outlived their domain",
            live() as i64 - before as i64
        );
        // The places are reused: after the first round the heap is as
        // large as it will get.
        if round == 0 {
            memory = exchange::stats().slab_bytes;
        }
        domain.restart();
    }
    check!(
        exchange::stats().slab_bytes == memory,
        "the exchange heap grew by {} bytes over ten identical rounds",
        exchange::stats().slab_bytes - memory
    );
    check!(
        exchange::stats().reclaimed - reclaimed == 10 * 201,
        "{} values were reclaimed",
        exchange::stats().reclaimed - reclaimed
    );

    // A value handed in becomes the domain's and goes the same way.
    let crash = domain.call_with(RRef::new([7u8; 4096]), crash_holding);
    check!(
        crash.is_err_and(|error| matches!(error, DomainError::Fault(_))),
        "the call did not fault"
    );
    check!(
        live() == before,
        "a value handed to a failing domain leaked"
    );
    Ok(())
}

pub fn a_stale_handle_is_refused() -> Result<(), String> {
    // A domain leaves a handle in a place the kernel owns, without
    // anybody taking the value over.
    let slot: Arc<SpinLock<Option<RRef<u64>>>> = Arc::new(SpinLock::new(None));
    let domain = Domain::new("careless");
    let before = live();
    let smuggle = |domain: &Domain, slot: &Arc<SpinLock<Option<RRef<u64>>>>| {
        let inside = slot.clone();
        let stored = domain.call(move || {
            let handle = RRef::new(7u64);
            *inside.lock() = Some(handle);
        });
        let handle = slot.lock().take();
        stored.ok().and(handle)
    };

    let Some(handle) = smuggle(&domain, &slot) else {
        return Err(String::from("the handle did not arrive"));
    };
    check!(
        handle.with(|value| *value) == 7,
        "the value is not readable while its domain lives"
    );
    // The domain dies. The value was still its own.
    let _ = domain.call(|| panic!("the end"));
    check!(
        !handle.is_live() && handle.try_with(|value| *value).is_none(),
        "a value outlived the domain that owned it"
    );
    check!(live() == before, "the value was not freed");
    // Using the handle regardless is a fault of whoever does it, and
    // dropping it afterwards does no harm to the value that may have
    // taken its place.
    let replacement = RRef::new(99u64);
    let outcome = catch(move || handle.with(|value| *value));
    check!(
        outcome.is_err_and(|fault| fault.message().contains("stale RRef")),
        "a stale handle could be used"
    );
    check!(
        replacement.with(|value| *value) == 99,
        "a stale handle disturbed another value"
    );
    drop(replacement);

    // Taken over in time, the value survives its maker.
    domain.restart();
    let Some(mut handle) = smuggle(&domain, &slot) else {
        return Err(String::from("the second handle did not arrive"));
    };
    check!(handle.adopt(), "a live value could not be adopted");
    let _ = domain.call(|| panic!("the end, again"));
    check!(
        handle.is_live() && handle.with(|value| *value) == 7,
        "an adopted value died with the domain it came from"
    );
    drop(handle);
    check!(live() == before, "the adopted value was not freed");
    Ok(())
}

fn crash_while_looking(mut buffer: RRef<[u8; 512]>) -> u32 {
    buffer.with_mut(|bytes| {
        bytes[0] = 1;
        panic!("failing in the middle of an update");
    })
}

pub fn a_value_in_use_is_not_pulled_away() -> Result<(), String> {
    let before = live();
    // A fault while the domain is looking at a value: the look is over,
    // and the value goes with the domain.
    let domain = Domain::new("interrupted");
    let crash = domain.call_with(RRef::new([0u8; 512]), crash_while_looking);
    check!(crash.is_err(), "the call did not fault");
    check!(
        live() == before,
        "a value that was being changed when its domain failed leaked"
    );

    // The other way round: the kernel is looking at a value that still
    // belongs to a domain when that domain dies. The value stays until
    // the kernel has finished, and goes then.
    domain.restart();
    let slot: Arc<SpinLock<Option<RRef<[u64; 8]>>>> = Arc::new(SpinLock::new(None));
    let inside = slot.clone();
    let stored = domain.call(move || {
        let handle = RRef::new([5u64; 8]);
        *inside.lock() = Some(handle);
    });
    let handle = slot.lock().take();
    let (Ok(()), Some(handle)) = (stored, handle) else {
        return Err(String::from("the handle did not arrive"));
    };
    let victim = domain.clone();
    let seen = handle.with(|values| {
        let first = values[0];
        let _ = victim.call(|| panic!("while somebody is looking"));
        // Still there, although its owner is gone.
        first + values[7]
    });
    check!(seen == 10, "the value changed under a reader: {}", seen);
    check!(
        !handle.is_live() && live() == before,
        "a value whose owner died while it was in use was not freed afterwards"
    );
    Ok(())
}

pub fn exchange_values_from_every_cpu() -> Result<(), String> {
    // Every CPU makes, changes, passes on and frees values at once.
    const ROUNDS: usize = 1500;
    let before = live();
    let wrong = Arc::new(AtomicUsize::new(0));
    let shared: Arc<SpinLock<Vec<RRef<[usize; 24]>>>> = Arc::new(SpinLock::new(Vec::new()));
    let mut tasks = Vec::new();
    for index in 0..cpu::online_count() {
        let (wrong, shared) = (wrong.clone(), shared.clone());
        let task = kestrel_sched::spawn_on(index, "exchanger", move || {
            for round in 0..ROUNDS {
                let mut value = RRef::new([index; 24]);
                value.with_mut(|values| values[23] = round);
                // Take one that some CPU left, leave ours.
                let other = {
                    let mut pool = shared.lock();
                    let other = pool.pop();
                    pool.push(value);
                    other
                };
                if let Some(other) = other {
                    let intact = other.with(|values| {
                        values[..23].iter().all(|&entry| entry == values[0]) && values[23] < ROUNDS
                    });
                    if !intact {
                        wrong.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        })
        .ok_or_else(|| String::from("out of memory"))?;
        tasks.push(task);
    }
    for task in &tasks {
        task.join();
    }
    check!(
        wrong.load(Ordering::Relaxed) == 0,
        "{} values arrived damaged",
        wrong.load(Ordering::Relaxed)
    );
    shared.lock().clear();
    check!(
        live() == before,
        "{} values were lost",
        live() as i64 - before as i64
    );
    Ok(())
}
