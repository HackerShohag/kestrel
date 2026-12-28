// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for the per-CPU heap and frame caches.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use kestrel_core::cpu;
use kestrel_core::sync::SpinLock;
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

const MIB: usize = 1 << 20;

/// `len` bytes in one block, all `seed` but for a number in every page.
fn stamped(len: usize, seed: u8) -> Option<Vec<u8>> {
    let mut block = Vec::new();
    block.try_reserve_exact(len).ok()?;
    block.resize(len, seed);
    for (number, page) in block.chunks_mut(4096).enumerate() {
        page[..4].copy_from_slice(&(number as u32).to_le_bytes());
    }
    Some(block)
}

fn still_stamped(block: &[u8], seed: u8) -> bool {
    block.chunks(4096).enumerate().all(|(number, page)| {
        page[..4] == (number as u32).to_le_bytes() && page[4..].iter().all(|byte| *byte == seed)
    })
}

pub fn blocks_larger_than_any_piece() -> Result<(), String> {
    let before = kestrel_mem::report();
    // Not a whole number of large pages, and not of pages.
    let len = 40 * MIB + 5 * 4096 + 7;
    let block = stamped(len, 0x5a).ok_or("no block of 40 MiB")?;
    let held = kestrel_mem::report().mapped_frames - before.mapped_frames;
    check!(held >= len.div_ceil(4096), "{held} frames in the block");
    check!(
        still_stamped(&block, 0x5a),
        "the block holds something else"
    );
    drop(block);

    // As a queue grows that nobody reads from, and stopped the kernel.
    let mut queue = Vec::new();
    for number in 0..(24 * MIB / 8) as u64 {
        queue.push(number);
    }
    check!(
        queue.iter().copied().eq(0..queue.len() as u64),
        "numbers were lost as the queue grew"
    );
    drop(queue);
    // What cannot be is refused.
    check!(stamped(1 << 45, 0).is_none(), "a block of 32 TiB");

    // On all CPUs at once, each checking that its blocks are its own.
    let bad = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for index in 0..cpu::online_count().min(4) {
        let bad = bad.clone();
        let task = kestrel_sched::spawn_on(index, "large blocks", move || {
            for round in 0..6 {
                let seed = (index * 16 + round) as u8;
                let (one, two) = (stamped(9 * MIB, seed), stamped(17 * MIB, !seed));
                let good = |block: &Option<Vec<u8>>, seed| {
                    block
                        .as_ref()
                        .is_some_and(|block| still_stamped(block, seed))
                };
                if !good(&one, seed) || !good(&two, !seed) {
                    bad.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
        .ok_or("out of memory")?;
        tasks.push(task);
    }
    for task in &tasks {
        task.join();
    }
    let bad = bad.load(Ordering::Relaxed);
    check!(bad == 0, "{bad} rounds without their blocks");

    let after = kestrel_mem::report();
    check!(
        after.mapped_frames == before.mapped_frames,
        "{} frames left in blocks",
        after.mapped_frames
    );
    let lost = before
        .uncommitted_frames()
        .saturating_sub(after.uncommitted_frames());
    // Page tables stay for the next block.
    check!(lost < 512, "{lost} frames are gone");
    Ok(())
}

pub fn large_blocks_with_a_lock_held() -> Result<(), String> {
    // More often than there are addresses for blocks of this size, so that
    // they have to come back.
    // Several live at a time: with a translation left from before, what is
    // written to one block would land in another.
    const LEN: usize = 9 * MIB / 4;
    const STEP: usize = MIB / 4;
    let places = SpinLock::new([const { Vec::<u32>::new() }; 5]);
    let good = |block: &[u32], round: u32| block.iter().step_by(STEP).all(|word| *word == round);
    for round in 0..1500u32 {
        let mut block = Vec::new();
        if block.try_reserve_exact(LEN).is_err() {
            return Err(alloc::format!("no block in round {round}"));
        }
        // Only the first pages of the block are ever written.
        block.resize(STEP * (round as usize % 3) + 1, 0);
        block
            .iter_mut()
            .step_by(STEP)
            .for_each(|word| *word = round);
        let mut places = places.lock();
        let index = round as usize % places.len();
        let old = round.wrapping_sub(places.len() as u32);
        check!(
            good(&places[index], old),
            "the block of round {old} changed"
        );
        // The old block is freed in here, where no CPU can be waited for.
        places[index] = block;
    }
    Ok(())
}

pub fn an_address_used_again() -> Result<(), String> {
    const LEN: usize = 9 * MIB;
    let block = |seed: u8| {
        let mut block = Vec::new();
        block.try_reserve_exact(LEN).ok()?;
        block.resize(LEN, seed);
        Some(block)
    };
    // The next block gets the frames of the first, at another address...
    let first = block(1).ok_or("no block")?;
    let address = first.as_ptr();
    drop(first);
    let second = block(2).ok_or("no second block")?;
    check!(
        second.as_ptr() != address,
        "an address was used again at once"
    );
    // ... and a later one the address, with other frames. This CPU still
    // remembers the first ones there, unless it was told to forget.
    for _ in 0..1000 {
        let mut again: Vec<u8> = Vec::new();
        again.try_reserve_exact(LEN).map_err(|_| "no block")?;
        if again.as_ptr() == address {
            again.resize(LEN, 3);
            check!(
                second.iter().all(|byte| *byte == 2),
                "a write to one block landed in another"
            );
            check!(again.iter().all(|byte| *byte == 3), "a write was lost");
            return Ok(());
        }
    }
    Err("the address of a block did not come back".into())
}

pub fn blocks_from_memory_in_pieces() -> Result<(), String> {
    let mapped = || kestrel_mem::report().mapped_frames;
    let before = mapped();
    let take = |len: usize| {
        let mut block = Vec::<u8>::new();
        block.try_reserve_exact(len).ok().map(|()| block)
    };
    // The rest of the kernel goes on meanwhile, on a phone with drivers that
    // are just starting. So before the large pieces are taken, lay aside
    // plenty of small ones: every second MiB of some memory, whose other
    // half keeps them apart. A mapped block leaves a sixty-fourth of memory
    // alone, so there has to be more than that.
    let aside = kestrel_mem::report().total_frames * 4096 / 64 + 24 * MIB;
    let mut apart: Vec<_> = (0..aside.div_ceil(MIB) * 2)
        .map_while(|_| take(MIB))
        .collect();
    check!(
        apart.len() * MIB >= aside * 2,
        "too little memory to begin with"
    );
    // Then all pieces that a block of more than 1 MiB would fit in, without
    // touching them.
    let mut taken = Vec::new();
    for len in [8 * MIB, 4 * MIB, 2 * MIB] {
        loop {
            let pieces = mapped();
            let Some(block) = take(len) else {
                break;
            };
            if mapped() > pieces {
                break;
            }
            taken.push(block);
        }
    }
    // Give back those whose other half is in use here, for else the two would
    // make a larger piece.
    let number = |block: &Vec<u8>| block.as_ptr() as usize / MIB;
    let mut odd: Vec<usize> = apart.iter().map(number).filter(|n| n % 2 == 1).collect();
    odd.sort_unstable();
    apart.retain(|block| odd.binary_search(&(number(block) + 1)).is_err());
    let block = stamped(MIB + 9, 0xa5);
    let pieces = mapped() - before;
    drop((taken, apart));
    let block = block.ok_or("no block of 1 MiB from smaller ones")?;
    check!(pieces > 0, "the block needed no pieces");
    check!(
        still_stamped(&block, 0xa5),
        "the block holds something else"
    );
    drop(block);
    check!(mapped() == before, "{} frames left in blocks", mapped());
    Ok(())
}
