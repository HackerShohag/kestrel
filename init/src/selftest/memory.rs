// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for the per-CPU heap and frame caches.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use kestrel_core::cpu;
use kestrel_sync::channel;

/// Sizes that hit every size class and the whole-frame path.
const SIZES: [usize; 10] = [1, 16, 24, 40, 100, 200, 500, 1000, 2000, 9000];

pub fn policy_registers() -> Result<(), String> {
    check!(
        kestrel_mem::init(),
        "another memory policy was already registered"
    );
    check!(!kestrel_mem::init(), "the memory policy registered twice");
    let report = kestrel_mem::report();
    check!(
        report.free_frames <= report.total_frames && report.heap_frames < report.total_frames,
        "the counters make no sense: {:?}",
        report
    );
    Ok(())
}

/// What a block of `len` bytes created by `producer` as its `sequence`-th
/// must contain.
fn pattern(producer: usize, sequence: usize, len: usize) -> u8 {
    (producer * 31 + sequence * 7 + len) as u8
}

/// Every CPU allocates blocks of all sizes, fills them and hands them to
/// the next CPU, which checks and frees them. Returns the number of blocks
/// that arrived damaged.
fn storm(blocks: usize) -> Result<usize, String> {
    let cpus = cpu::online_count();
    let damaged = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for producer in 0..cpus {
        let (mut sender, mut receiver) = channel::spsc::<Box<[u8]>>(32);
        let make = kestrel_sched::spawn_on(producer, "allocator", move || {
            for sequence in 0..blocks {
                let len = SIZES[sequence % SIZES.len()];
                let mut block = alloc::vec![0u8; len].into_boxed_slice();
                block.fill(pattern(producer, sequence, len));
                if sender.send(block).is_err() {
                    return;
                }
            }
        });
        let damaged = damaged.clone();
        let check = kestrel_sched::spawn_on((producer + 1) % cpus, "freer", move || {
            let mut sequence = 0;
            while let Some(block) = receiver.recv() {
                let expected = pattern(producer, sequence, block.len());
                if block.len() != SIZES[sequence % SIZES.len()]
                    || block.iter().any(|&byte| byte != expected)
                {
                    damaged.fetch_add(1, Ordering::Relaxed);
                }
                sequence += 1;
            }
            if sequence != blocks {
                damaged.fetch_add(1, Ordering::Relaxed);
            }
        });
        tasks.extend([make, check].into_iter().flatten());
    }
    check!(tasks.len() == 2 * cpus, "out of memory starting the tasks");
    for task in &tasks {
        task.join();
    }
    Ok(damaged.load(Ordering::Relaxed))
}

pub fn allocation_storm() -> Result<(), String> {
    const BLOCKS: usize = 3000;
    // The first round also fills the caches and the stack cache.
    let damaged = storm(BLOCKS)?;
    check!(
        damaged == 0,
        "{} blocks arrived damaged or went missing",
        damaged
    );
    drop(Vec::<u8>::with_capacity(64));

    let before = kestrel_mem::report();
    let damaged = storm(BLOCKS)?;
    let after = kestrel_mem::report();
    check!(
        damaged == 0,
        "{} blocks arrived damaged or went missing in the second round",
        damaged
    );
    // Frames are free, in the heap, or in use. A repeat of the same work
    // must not move any into "in use" for good.
    check!(
        after.uncommitted_frames() == before.uncommitted_frames(),
        "{} frames leaked ({:?} then {:?})",
        before.uncommitted_frames() as isize - after.uncommitted_frames() as isize,
        before,
        after
    );
    // Nor may the heap keep growing. It does not shrink to the same size
    // every time: where freed objects end up (which CPU's cache, which
    // slab) differs from run to run, and every CPU's caches can keep a few
    // slabs partly used. So the allowance grows with the number of CPUs.
    let allowance = 16 + 8 * cpu::online_count();
    check!(
        after.heap_frames <= before.heap_frames + allowance,
        "the heap grew from {} to {} frames repeating the same work",
        before.heap_frames,
        after.heap_frames
    );
    Ok(())
}

pub fn frames_are_recycled() -> Result<(), String> {
    use kestrel_core::mm::vm::UFrame;
    // Take and return single frames many times over. With the per-CPU
    // cache in front of the pool this must neither lose nor invent frames.
    let before = kestrel_mem::report().uncommitted_frames();
    for round in 0..50 {
        let frames: Vec<UFrame> = (0..100).map_while(|_| UFrame::alloc_zeroed()).collect();
        check!(frames.len() == 100, "out of frames in round {}", round);
        let mut addresses: Vec<usize> = frames.iter().map(UFrame::paddr).collect();
        addresses.sort_unstable();
        addresses.dedup();
        check!(
            addresses.len() == 100,
            "a frame was handed out twice in round {}",
            round
        );
        let during = kestrel_mem::report().uncommitted_frames();
        check!(
            before - during >= 100,
            "100 frames in use but only {} are accounted for",
            before - during
        );
    }
    let after = kestrel_mem::report().uncommitted_frames();
    check!(
        after == before,
        "{} frames leaked",
        before as isize - after as isize
    );
    Ok(())
}
