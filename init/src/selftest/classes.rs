// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for the scheduling classes.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::sync::SpinLock;
use kestrel_core::task::Task;
use kestrel_core::{cpu, time};
use kestrel_sched::{Class, DEFAULT_WEIGHT, runtime, sleep, sleep_until, spawn_with};

fn oom() -> String {
    String::from("out of memory")
}

/// A task that spins on `cpu` until `stop` is set, counting its loops.
fn spinner(
    class: Class,
    cpu: usize,
    stop: &Arc<AtomicBool>,
) -> Result<(Arc<Task>, Arc<AtomicU64>), String> {
    let loops = Arc::new(AtomicU64::new(0));
    let (stop, counter) = (stop.clone(), loops.clone());
    let task = spawn_with("spinner", class, Some(cpu), move || {
        while !stop.load(Ordering::Relaxed) {
            counter.fetch_add(1, Ordering::Relaxed);
            core::hint::spin_loop();
        }
    })
    .ok_or_else(oom)?;
    Ok((task, loops))
}

/// The CPU the tests load: the last one, away from the boot CPU.
fn busy_cpu() -> usize {
    cpu::online_count() - 1
}

pub fn real_time_runs_first() -> Result<(), String> {
    // Three fair tasks keep a CPU busy. A real-time task on the same CPU
    // wakes from short sleeps; each time it must get the CPU at once, not
    // after the fair tasks' slices.
    const WAKES: usize = 30;
    let target = busy_cpu();
    let stop = Arc::new(AtomicBool::new(false));
    let mut spinners = Vec::new();
    for _ in 0..3 {
        spinners.push(spinner(Class::NORMAL, target, &stop)?);
    }
    let late = Arc::new(AtomicUsize::new(0));
    let worst = Arc::new(AtomicU64::new(0));
    let real_time = {
        let (late, worst) = (late.clone(), worst.clone());
        let class = Class::RealTime {
            priority: 50,
            round_robin: false,
        };
        spawn_with("real-time", class, Some(target), move || {
            for _ in 0..WAKES {
                let deadline = time::now() + Duration::from_millis(2);
                sleep_until(deadline);
                let delay = time::now() - deadline;
                worst.fetch_max(delay.as_micros() as u64, Ordering::Relaxed);
                if delay > Duration::from_micros(1500) {
                    late.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
        .ok_or_else(oom)?
    };
    real_time.join();
    stop.store(true, Ordering::Relaxed);
    for (task, _) in &spinners {
        task.join();
    }
    // Waiting behind even one fair slice would make every wake-up late.
    // Some late ones are the emulator's doing: under QEMU's TCG, depending
    // on how the image happens to be laid out, a CPU can stall for about
    // 1.6 ms every 8 ms, which makes every fourth wake-up late (under KVM
    // the worst is under 0.1 ms). Fewer than half late passes.
    let late = late.load(Ordering::Relaxed);
    check!(
        late < WAKES / 2,
        "{} of {} wake-ups came more than 1.5 ms late (worst {} us)",
        late,
        WAKES,
        worst.load(Ordering::Relaxed)
    );
    Ok(())
}

pub fn real_time_priorities() -> Result<(), String> {
    // A high-priority task holds the CPU while it starts three others on
    // it. When it ends they must run in priority order, not start order.
    let target = busy_cpu();
    let order = Arc::new(SpinLock::new(Vec::new()));
    let class = |priority| Class::RealTime {
        priority,
        round_robin: false,
    };
    let starter = {
        let order = order.clone();
        spawn_with("starter", class(90), Some(target), move || {
            for priority in [10, 30, 20] {
                let order = order.clone();
                let _ = spawn_with("ranked", class(priority), Some(target), move || {
                    order.lock().push(priority);
                });
            }
        })
        .ok_or_else(oom)?
    };
    starter.join();
    let finished = super::wait_until(Duration::from_secs(10), || order.lock().len() == 3);
    check!(finished, "the real-time tasks did not all run");
    let order = order.lock().clone();
    check!(
        order == [30, 20, 10],
        "the tasks ran in the order {:?}",
        order
    );
    Ok(())
}

pub fn weights_share_the_cpu() -> Result<(), String> {
    // Three fair tasks with weights 1 : 2 : 4 compete for one CPU.
    let target = busy_cpu();
    let stop = Arc::new(AtomicBool::new(false));
    let mut spinners = Vec::new();
    for factor in [1, 2, 4] {
        let class = Class::Fair {
            weight: DEFAULT_WEIGHT * factor,
        };
        spinners.push(spinner(class, target, &stop)?);
    }
    sleep(Duration::from_millis(600));
    stop.store(true, Ordering::Relaxed);
    for (task, _) in &spinners {
        task.join();
    }
    let times: Vec<u64> = spinners
        .iter()
        .map(|(task, _)| runtime(task).as_micros() as u64)
        .collect();
    check!(
        times[0] > 10_000,
        "the lightest task ran for only {} us",
        times[0]
    );
    // Ideal ratios are 2 and 4. Start-up and the short run blur them.
    let double = times[1] * 100 / times[0];
    let quadruple = times[2] * 100 / times[0];
    check!(
        (140..=290).contains(&double) && (260..=580).contains(&quadruple),
        "run times {:?} us are not near 1 : 2 : 4",
        times
    );
    Ok(())
}

pub fn idle_class_runs_last() -> Result<(), String> {
    let target = busy_cpu();
    let stop_fair = Arc::new(AtomicBool::new(false));
    let stop_idle = Arc::new(AtomicBool::new(false));
    let (idle, idle_loops) = spinner(Class::Idle, target, &stop_idle)?;
    // Let the idle-class task show that it does run on a free CPU.
    let started = super::wait_until(Duration::from_secs(10), || {
        idle_loops.load(Ordering::Relaxed) > 0
    });
    let (fair, _) = spinner(Class::NORMAL, target, &stop_fair)?;
    sleep(Duration::from_millis(20));
    let before = runtime(&idle);
    sleep(Duration::from_millis(150));
    let while_busy = runtime(&idle) - before;

    stop_fair.store(true, Ordering::Relaxed);
    fair.join();
    let loops = idle_loops.load(Ordering::Relaxed);
    let resumed = super::wait_until(Duration::from_secs(10), || {
        idle_loops.load(Ordering::Relaxed) > loops
    });
    stop_idle.store(true, Ordering::Relaxed);
    idle.join();

    check!(started, "the idle-class task never ran on a free CPU");
    check!(
        while_busy < Duration::from_millis(5),
        "the idle-class task ran for {:?} while a fair task wanted the CPU",
        while_busy
    );
    check!(
        resumed,
        "the idle-class task did not resume when the CPU became free"
    );
    Ok(())
}
