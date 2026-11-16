// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for domain interfaces: services with state of their own,
//! reached through typed proxies. The panics in this file are deliberate.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use kestrel_core::cpu;
use kestrel_core::exchange::{self, RRef};
use kestrel_domain::DomainError;

/// A counter, as small as a service gets.
struct Counter {
    count: u64,
    history: Vec<u64>,
}

impl Counter {
    fn new() -> Counter {
        Counter {
            count: 0,
            history: Vec::new(),
        }
    }

    fn add(&mut self, amount: u64) -> u64 {
        self.count += amount;
        self.history.push(amount);
        self.count
    }

    fn calls(&mut self) -> u64 {
        self.history.len() as u64
    }

    fn fail_beyond(&mut self, limit: u64) -> u64 {
        if self.count > limit {
            panic!("the counter went past {limit}: {}", self.count);
        }
        self.count
    }

    /// Where the state is, to check that it lives in the domain's heap.
    fn address(&mut self) -> u64 {
        core::ptr::from_mut(self) as usize as u64
    }
}

kestrel_domain::domain_interface! {
    /// The counter, in a domain of its own.
    interface CounterService for Counter {
        fn add(amount: u64) -> u64;
        fn calls() -> u64;
        fn fail_beyond(limit: u64) -> u64;
        fn address() -> u64;
    }
}

/// A RAM disk: what a block driver's interface looks like.
struct RamDisk {
    sectors: Vec<[u8; 512]>,
}

impl RamDisk {
    fn new() -> RamDisk {
        RamDisk {
            sectors: alloc::vec![[0; 512]; 64],
        }
    }

    fn write(&mut self, sector: u64, data: RRef<[u8; 512]>) -> bool {
        let Some(place) = self.sectors.get_mut(sector as usize) else {
            return false;
        };
        data.with(|bytes| *place = *bytes);
        true
    }

    fn read(&mut self, sector: u64) -> Option<RRef<[u8; 512]>> {
        let bytes = *self.sectors.get(sector as usize)?;
        Some(RRef::new(bytes))
    }

    fn fail(&mut self) {
        panic!("the disk controller caught fire");
    }
}

kestrel_domain::domain_interface! {
    /// A block device in a domain of its own.
    interface Disk for RamDisk {
        fn write(sector: u64, data: RRef<[u8; 512]>) -> bool;
        fn read(sector: u64) -> Option<RRef<[u8; 512]>>;
        fn fail() -> ();
    }
}

const LIMIT: usize = 4 << 20;

fn started<T>(result: Result<T, DomainError>) -> Result<T, String> {
    result.map_err(|error| alloc::format!("the service did not start: {error:?}"))
}

pub fn a_service_keeps_its_state() -> Result<(), String> {
    let counter = started(CounterService::start("counter", LIMIT, Counter::new))?;
    check!(matches!(counter.add(5), Ok(5)), "the first call went wrong");
    check!(
        matches!(counter.add(7), Ok(12)),
        "the state did not carry over"
    );
    check!(matches!(counter.calls(), Ok(2)), "the history was lost");
    let address = counter.address().map_err(|e| alloc::format!("{e:?}"))?;
    check!(
        address >> 44 == 0xFFFFD,
        "the state lives at {:#x}, not in the domain's heap",
        address
    );
    check!(
        counter.domain().memory().used_bytes > 0,
        "the domain's heap holds nothing"
    );
    Ok(())
}

pub fn a_fault_ends_the_state_and_restart_rebuilds_it() -> Result<(), String> {
    let counter = started(CounterService::start("fragile", LIMIT, Counter::new))?;
    for _ in 0..10 {
        let _ = counter.add(1);
    }
    let crash = counter.fail_beyond(5);
    check!(
        matches!(&crash, Err(DomainError::Fault(fault)) if fault.message().contains("went past 5")),
        "the fault was not reported as one: {:?}",
        crash.err()
    );
    check!(
        matches!(counter.add(1), Err(DomainError::Dead)),
        "a faulted service took a call"
    );
    check!(
        !counter.domain().memory().alive,
        "the faulted incarnation's heap is still there"
    );
    let generation = counter.restart().map_err(|e| alloc::format!("{e:?}"))?;
    check!(generation == 1, "the restart is generation {}", generation);
    check!(
        matches!(counter.add(1), Ok(1)) && matches!(counter.calls(), Ok(1)),
        "the restarted service did not start from a fresh state"
    );
    Ok(())
}

pub fn an_interface_moves_buffers() -> Result<(), String> {
    let before = exchange::stats().live;
    let disk = started(Disk::start("ramdisk", LIMIT, RamDisk::new))?;
    let mut block = [0u8; 512];
    block[..5].copy_from_slice(b"hello");
    block[511] = 0xEE;
    check!(
        matches!(disk.write(3, RRef::new(block)), Ok(true)),
        "the write was refused"
    );
    check!(
        matches!(disk.write(64, RRef::new(block)), Ok(false)),
        "a write past the end was accepted"
    );
    let read = disk
        .read(3)
        .map_err(|e| alloc::format!("{e:?}"))?
        .ok_or("sector 3 is missing")?;
    check!(
        read.with(|bytes| bytes[..5] == *b"hello" && bytes[511] == 0xEE),
        "the sector came back different"
    );
    check!(
        matches!(disk.read(99), Ok(None)),
        "a read past the end returned data"
    );

    // The driver fails. What the caller got before stays the caller's.
    check!(
        matches!(disk.fail(), Err(DomainError::Fault(_))),
        "the fault was not reported"
    );
    check!(
        matches!(disk.read(3), Err(DomainError::Dead)),
        "a dead disk answered"
    );
    check!(
        read.is_live() && read.with(|bytes| bytes[0] == b'h'),
        "a buffer handed out before the fault died with the driver"
    );
    disk.restart().map_err(|e| alloc::format!("{e:?}"))?;
    let fresh = disk
        .read(3)
        .map_err(|e| alloc::format!("{e:?}"))?
        .ok_or("sector 3 is missing after the restart")?;
    check!(
        fresh.with(|bytes| bytes.iter().all(|&byte| byte == 0)),
        "the restarted disk kept the old data"
    );
    drop((read, fresh, disk));
    check!(
        exchange::stats().live == before,
        "{} exchange values were left behind",
        exchange::stats().live - before
    );
    Ok(())
}

pub fn callers_on_every_cpu_take_turns() -> Result<(), String> {
    const CALLS: u64 = 150;
    let counter = Arc::new(started(CounterService::start(
        "shared",
        LIMIT,
        Counter::new,
    ))?);
    let failed = Arc::new(AtomicUsize::new(0));
    let cpus = cpu::online_count();
    let mut tasks = Vec::new();
    for index in 0..cpus {
        let (counter, failed) = (counter.clone(), failed.clone());
        let task = kestrel_sched::spawn_on(index, "caller", move || {
            for _ in 0..CALLS {
                if counter.add(1).is_err() {
                    failed.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
        .ok_or_else(|| String::from("out of memory"))?;
        tasks.push(task);
    }
    for task in &tasks {
        task.join();
    }
    let total = counter.calls().map_err(|e| alloc::format!("{e:?}"))?;
    check!(
        failed.load(Ordering::Relaxed) == 0,
        "{} calls failed",
        failed.load(Ordering::Relaxed)
    );
    check!(
        total == CALLS * cpus as u64 && matches!(counter.add(0), Ok(n) if n == total),
        "{} calls arrived of {}",
        total,
        CALLS * cpus as u64
    );
    Ok(())
}
