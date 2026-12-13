// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test for core groups and the core allocator.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::cpu;
use kestrel_core::task::Task;
use kestrel_core::time;
use kestrel_sched::{
    CoreGroup, core_allocator_rounds, create_group, remove_group, spawn_in, start_core_allocator,
    start_dedicated_core_allocator, stop_core_allocator,
};

use super::wait_until;

/// A member of a group that spins and reports where and how much it runs.
struct Spinner {
    task: Arc<Task>,
    loops: Arc<AtomicU64>,
    /// The CPU it was last seen on.
    cpu: Arc<AtomicUsize>,
}

fn spinners(
    group: &Arc<CoreGroup>,
    count: usize,
    stop: &Arc<AtomicBool>,
) -> Result<Vec<Spinner>, String> {
    let mut all = Vec::new();
    for _ in 0..count {
        let loops = Arc::new(AtomicU64::new(0));
        let seen = Arc::new(AtomicUsize::new(usize::MAX));
        let (stop, counter, last) = (stop.clone(), loops.clone(), seen.clone());
        let task = spawn_in(group, "member", move || {
            while !stop.load(Ordering::Relaxed) {
                counter.fetch_add(1, Ordering::Relaxed);
                last.store(cpu::current_id(), Ordering::Relaxed);
                core::hint::spin_loop();
            }
        })
        .ok_or_else(|| String::from("out of memory"))?;
        all.push(Spinner {
            task,
            loops,
            cpu: seen,
        });
    }
    Ok(all)
}

/// Whether every spinner made progress during a short pause.
fn all_progress(spinners: &[Spinner]) -> bool {
    let before: Vec<u64> = spinners
        .iter()
        .map(|spinner| spinner.loops.load(Ordering::Relaxed))
        .collect();
    wait_until(Duration::from_secs(10), || {
        spinners
            .iter()
            .zip(&before)
            .all(|(spinner, &before)| spinner.loops.load(Ordering::Relaxed) > before)
    })
}

/// How many spinners were last seen on a CPU their group does not own.
fn strays(spinners: &[Spinner], group: &CoreGroup) -> usize {
    spinners
        .iter()
        .filter(|spinner| group.cpus() & (1 << spinner.cpu.load(Ordering::Relaxed)) == 0)
        .count()
}

pub fn cores_follow_demand() -> Result<(), String> {
    let cpus = cpu::online_count();
    check!(
        start_core_allocator(Duration::from_millis(1)),
        "the core allocator did not start"
    );
    check!(
        !start_core_allocator(Duration::from_millis(1)),
        "the core allocator started twice"
    );
    let result = run(cpus);
    stop_core_allocator();
    result
}

fn run(cpus: usize) -> Result<(), String> {
    let patience = Duration::from_secs(10);
    let first = create_group(1, cpus);
    let second = create_group(1, cpus);
    check!(
        first.cpus() & second.cpus() == 0,
        "two groups were given the same CPU"
    );

    // Only the first group has work: it collects every CPU nobody owns.
    let stop_first = Arc::new(AtomicBool::new(false));
    let first_members = spinners(&first, cpus, &stop_first)?;
    let grown = wait_until(patience, || {
        first.core_count() + second.core_count() >= cpus
    });
    check!(
        grown,
        "the busy group stopped at {} of {} CPUs",
        first.core_count(),
        cpus
    );
    check!(
        first.cpus() & second.cpus() == 0,
        "the groups overlap: {:#b} and {:#b}",
        first.cpus(),
        second.cpus()
    );
    check!(
        all_progress(&first_members),
        "a member of the busy group is not running"
    );

    // The second group becomes busy and the first idle: the CPUs move.
    let stop_second = Arc::new(AtomicBool::new(false));
    let second_members = spinners(&second, cpus, &stop_second)?;
    stop_first.store(true, Ordering::Relaxed);
    for member in &first_members {
        member.task.join();
    }
    let moved = wait_until(patience, || {
        first.core_count() <= 1 && first.core_count() + second.core_count() >= cpus
    });
    check!(
        moved,
        "the idle group kept {} CPUs, the busy one has {}",
        first.core_count(),
        second.core_count()
    );
    check!(
        all_progress(&second_members),
        "a member of the second group is not running"
    );
    if second.core_count() >= 1 {
        // Give tasks that were mid-move a moment, then look where they are.
        check!(
            all_progress(&second_members),
            "a member of the second group stopped"
        );
        let outside = strays(&second_members, &second);
        check!(
            outside == 0,
            "{} tasks run on CPUs their group does not own",
            outside
        );
    }

    // A third group with a guarantee of two arrives when nothing is free.
    // It is owed its CPUs: they are taken from the group above its own
    // guarantee, running tasks and all.
    if cpus >= 4 {
        let third = create_group(2, 2);
        let stop_third = Arc::new(AtomicBool::new(false));
        let third_members = spinners(&third, 2, &stop_third)?;
        let claimed = wait_until(patience, || third.core_count() == 2);
        check!(
            claimed,
            "the group with a guarantee of 2 has {} CPUs",
            third.core_count()
        );
        check!(
            third.cpus() & second.cpus() == 0 && third.cpus() & first.cpus() == 0,
            "a claimed CPU is still owned by its previous group"
        );
        check!(
            all_progress(&third_members),
            "a member of the third group is not running"
        );
        check!(
            all_progress(&second_members),
            "a task evicted from a claimed CPU stopped running"
        );
        check!(
            all_progress(&third_members) && all_progress(&second_members),
            "a task stopped after the move"
        );
        let outside = strays(&third_members, &third) + strays(&second_members, &second);
        check!(
            outside == 0,
            "{} tasks run on CPUs their group does not own",
            outside
        );
        stop_third.store(true, Ordering::Relaxed);
        for member in &third_members {
            member.task.join();
        }
        remove_group(&third);
    }

    stop_second.store(true, Ordering::Relaxed);
    for member in &second_members {
        member.task.join();
    }
    remove_group(&first);
    remove_group(&second);
    Ok(())
}

pub fn dedicated_control_core() -> Result<(), String> {
    let cpus = cpu::online_count();
    if cpus < 3 {
        kestrel_core::kprintln!("        (needs 3 CPUs: one to control, two to hand out)");
        return Ok(());
    }
    // The previous control task ends after its current round.
    kestrel_sched::sleep(Duration::from_millis(5));
    let control = cpus - 1;
    check!(
        !start_dedicated_core_allocator(cpus, Duration::from_micros(20)),
        "a CPU that does not exist was accepted"
    );
    check!(
        start_dedicated_core_allocator(control, Duration::from_micros(20)),
        "the dedicated core allocator did not start"
    );
    let result = run_dedicated(cpus, control);
    stop_core_allocator();
    // The CPU is usable again once the control task has gone.
    kestrel_sched::sleep(Duration::from_millis(5));
    let back = kestrel_sched::spawn_on(control, "after", || {})
        .ok_or_else(|| String::from("out of memory"))?;
    check!(
        wait_until(Duration::from_secs(10), || back.is_finished()),
        "the control CPU did not come back"
    );
    result
}

fn run_dedicated(cpus: usize, control: usize) -> Result<(), String> {
    // It polls instead of sleeping: far more rounds than a timer-driven
    // task could do.
    let rounds = core_allocator_rounds();
    kestrel_sched::sleep(Duration::from_millis(20));
    let rounds = core_allocator_rounds() - rounds;
    check!(rounds >= 100, "only {} control rounds in 20 ms", rounds);

    // A group with work gets every other CPU, and gets it quickly.
    let group = create_group(1, cpus);
    let stop = Arc::new(AtomicBool::new(false));
    let members = spinners(&group, cpus - 1, &stop)?;
    let start = time::now();
    let grown = wait_until(Duration::from_secs(10), || group.core_count() == cpus - 1);
    let took = time::now() - start;
    let outcome = (|| {
        check!(
            grown,
            "the group has {} of {} CPUs",
            group.core_count(),
            cpus - 1
        );
        check!(
            took < Duration::from_millis(500),
            "handing out {} CPUs took {:?}",
            cpus - 1,
            took
        );
        check!(
            group.cpus() & (1 << control) == 0,
            "the control CPU was handed out"
        );
        check!(all_progress(&members), "a member is not running");
        check!(all_progress(&members), "a member stopped");
        let on_control = members
            .iter()
            .filter(|member| member.cpu.load(Ordering::Relaxed) == control)
            .count();
        check!(
            on_control == 0,
            "{} tasks run on the control CPU",
            on_control
        );
        Ok(())
    })();
    stop.store(true, Ordering::Relaxed);
    for member in &members {
        member.task.join();
    }
    remove_group(&group);
    outcome
}

/// Every online CPU counts its idle time (the core's [`cpu::idle_time`]),
/// which grows while the CPU has nothing to do and never beyond the time
/// that passed: what the frequency governor's load figures come from.
pub fn each_cpu_counts_its_idle_time() -> Result<(), String> {
    let cpus = cpu::online_count();
    let before: Vec<Duration> = (0..cpus)
        .map(|index| cpu::idle_time(index).ok_or(alloc::format!("CPU {index} has no idle time")))
        .collect::<Result<_, _>>()?;
    let start = time::now();
    kestrel_sched::sleep(Duration::from_millis(50));
    let passed = time::now() - start;
    let mut grew = 0;
    for (index, earlier) in before.iter().enumerate() {
        let now = cpu::idle_time(index).ok_or("an idle time went away")?;
        let idle = now
            .checked_sub(*earlier)
            .ok_or(alloc::format!("CPU {index}'s idle time went back"))?;
        if idle > passed + Duration::from_millis(5) {
            return Err(alloc::format!(
                "CPU {index} was idle {idle:?} in {passed:?}"
            ));
        }
        if idle > Duration::ZERO {
            grew += 1;
        }
    }
    // The CPU running this test sleeps too: at least one was idle.
    if grew == 0 {
        return Err(String::from("no CPU's idle time grew"));
    }
    Ok(())
}
