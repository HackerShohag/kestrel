// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for what lets whole drivers run in domains: faults inside
//! spin-lock sections, kernel services called from a domain, values lent
//! across the boundary, and DMA memory that outlives its device's space.
//! The panics in this file are deliberate.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::cpu;
use kestrel_core::dma::{self, DmaSpace};
use kestrel_core::exchange::{Loaned, View};
use kestrel_core::mm::{current_heap_id, in_kernel_heap};
use kestrel_core::recover::{AbortToken, catch, catch_abortable, outside};
use kestrel_core::sync::{SpinLock, irq};
use kestrel_core::task::{PreemptGuard, Task};
use kestrel_core::time;
use kestrel_domain::{Domain, DomainError, Life};
use kestrel_sync::Mutex;

/// Spin for ever, in a way the compiler leaves alone.
fn hang() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// Interrupts every CPU every few milliseconds while it exists, as a
/// supervisor's timers do: a CPU with one task has no tick of its own.
struct Ticker(Arc<AtomicBool>, Arc<Task>);

impl Ticker {
    fn start() -> Result<Ticker, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let seen = stop.clone();
        let task = kestrel_sched::spawn("ticker", move || {
            while !seen.load(Ordering::Acquire) {
                kestrel_sched::sleep(Duration::from_millis(3));
                (0..cpu::count()).for_each(cpu::kick);
            }
        })
        .ok_or_else(|| String::from("out of memory"))?;
        Ok(Ticker(stop, task))
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        self.1.join();
    }
}

/// Somebody spins on a domain's lock when its holder dies: only a stop gets them out.
/// Each on a CPU of its own, as the holder keeps the one it is on.
fn a_waiter_is_stopped() -> Result<(), String> {
    let domain = Domain::new("waited-for");
    let lock = domain
        .call(|| Arc::new(SpinLock::new(0u32)))
        .map_err(|error| alloc::format!("{error:?}"))?;
    let holding = Arc::new(AtomicBool::new(false));
    let die = Arc::new(AtomicBool::new(false));
    let outcomes: [Arc<Mutex<Option<String>>>; 2] =
        core::array::from_fn(|_| Arc::new(Mutex::new(None)));
    let note = |slot: &Arc<Mutex<Option<String>>>| {
        let slot = slot.clone();
        move |outcome: Result<u32, DomainError>| {
            *slot.lock() = Some(alloc::format!("{outcome:?}"));
        }
    };

    let (held, go, inside) = (holding.clone(), die.clone(), lock.clone());
    let (callee, done) = (domain.clone(), note(&outcomes[0]));
    let holder = kestrel_sched::spawn_on(0, "lock-holder", move || {
        done(callee.call(move || {
            let _value = inside.lock();
            held.store(true, Ordering::Release);
            while !go.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            panic!("with a spin lock held")
        }));
    })
    .ok_or("out of memory")?;
    let (callee, done, waiting) = (domain.clone(), note(&outcomes[1]), lock.clone());
    let waiter = kestrel_sched::spawn_on(1, "lock-waiter", move || {
        while !holding.load(Ordering::Acquire) {
            kestrel_sched::sleep(Duration::from_millis(1));
        }
        done(callee.call(move || {
            die.store(true, Ordering::Release);
            *waiting.lock()
        }));
    })
    .ok_or("out of memory")?;
    // Freeing the handle would touch the lock's heap, which is about to go.
    core::mem::forget(lock);
    holder.join();
    // The waiter spins on until somebody ends the domain's calls.
    kestrel_sched::sleep(Duration::from_millis(5));
    let still_in = outcomes[1].lock().is_none();
    domain.stop();
    waiter.join();
    let [first, second] = outcomes.map(|slot| slot.lock().take().unwrap_or_default());
    check!(
        first.contains("with a spin lock held"),
        "the panic was not recovered: {}",
        first
    );
    check!(
        still_in && second.contains("stopped from outside"),
        "the call waiting for the abandoned lock ended with {}",
        second
    );
    Ok(())
}

pub fn a_fault_under_a_domains_spin_lock_is_recovered() -> Result<(), String> {
    let domain = Domain::new("locked");
    // The `Arc`, and the lock in it, are in the domain's heap.
    let lock = domain
        .call(|| Arc::new(SpinLock::new(0u32)))
        .map_err(|error| alloc::format!("{error:?}"))?;

    // The lock keeps the holder on its CPU, with interrupts on.
    let inside = lock.clone();
    let seen = domain.call(move || {
        let mut value = inside.lock();
        *value += 1;
        let first = (
            irq::enabled(),
            PreemptGuard::held(),
            inside.try_lock().is_none(),
        );
        drop(value);
        (first, PreemptGuard::held(), *inside.lock())
    });
    check!(
        matches!(seen, Ok(((true, true, true), false, 1))),
        "a lock in a domain's heap behaves differently: {:?}",
        seen
    );

    if cpu::online_count() > 1 {
        a_waiter_is_stopped()?;
    }
    let inside = lock.clone();
    let outcome = domain.call(move || -> u32 {
        let _value = inside.lock();
        panic!("with a spin lock held")
    });
    check!(
        matches!(&outcome, Err(DomainError::Fault(fault)) if fault.message().contains("spin lock")),
        "the panic was not recovered: {:?}",
        outcome
    );
    check!(
        !PreemptGuard::held() && irq::enabled(),
        "the abandoned lock still keeps the task on its CPU"
    );
    core::mem::forget(lock);
    domain.stop();
    check!(!domain.memory().alive, "the domain's heap is still there");

    // Waiting with the lock held is a bug that shows at once.
    domain.restart();
    let outcome = domain.call(|| -> u32 {
        let lock = alloc::boxed::Box::new(SpinLock::new(0u32));
        let _value = lock.lock();
        loop {
            kestrel_core::task::park();
        }
    });
    check!(
        matches!(&outcome, Err(DomainError::Fault(fault)) if fault.message().contains("tried to block")),
        "blocking with a lock held was not recovered: {:?}",
        outcome
    );

    // Hanging with the lock held: nothing else runs on this CPU, so the
    // call has to notice by itself that its time is up.
    domain.restart();
    let token = AbortToken::with_limit(Duration::from_millis(30));
    let heap = domain.call(|| Arc::new(SpinLock::new(0u32)));
    let lock = heap.map_err(|error| alloc::format!("{error:?}"))?;
    let _ticker = Ticker::start()?;
    let start = time::now();
    let outcome = catch_abortable(&token, move || {
        let _value = lock.lock();
        hang()
    });
    let took = time::now() - start;
    check!(outcome.is_err(), "a hang with a lock held came back");
    check!(
        took >= Duration::from_millis(30) && took < Duration::from_secs(5),
        "it was stopped after {:?}",
        took
    );
    check!(!token.is_requested(), "somebody else asked it to stop");
    check!(
        !PreemptGuard::held(),
        "the stopped call still keeps the task on its CPU"
    );
    Ok(())
}

pub fn kernel_work_inside_a_domain_is_finished() -> Result<(), String> {
    let _ticker = Ticker::start()?;
    let domain = Domain::new("caller");
    let steps = Arc::new(AtomicUsize::new(0));
    let progress = steps.clone();
    let heaps = domain.call(move || {
        let own = current_heap_id();
        let there = outside(|| {
            let nested = outside(current_heap_id);
            progress.fetch_add(1, Ordering::AcqRel);
            (current_heap_id(), nested)
        });
        (own, there, current_heap_id())
    });
    let Ok((Some(own), (None, None), Some(back))) = heaps else {
        return Err(alloc::format!("the heaps were {heaps:?}"));
    };
    check!(own == back, "the call came back to another heap");

    // Stopped while in the kernel's code: that is finished first, and the
    // call ends when it comes back. The time does not count as the call's.
    let token = AbortToken::with_limit(Duration::from_millis(20));
    let stopper = token.clone();
    let (progress, after) = (steps.clone(), Arc::new(AtomicBool::new(false)));
    let came_back = after.clone();
    let counted = token.clone();
    let measured = Arc::new(SpinLock::new(Duration::ZERO));
    let measure = measured.clone();
    let outcome = catch_abortable(&token, move || {
        outside(|| {
            kestrel_sched::sleep(Duration::from_millis(60));
            *measure.lock() = counted.running_for();
            stopper.abort();
            kestrel_sched::sleep(Duration::from_millis(5));
            // A call into a domain from here can still be stopped.
            let inner = AbortToken::with_limit(Duration::from_millis(5));
            if catch_abortable(&inner, || hang()).is_err() {
                progress.fetch_add(1, Ordering::AcqRel);
            }
        });
        came_back.store(true, Ordering::Release);
    });
    check!(outcome.is_err(), "the stopped call went on");
    check!(
        steps.load(Ordering::Acquire) == 2,
        "the kernel's part of the call was cut short"
    );
    check!(
        !after.load(Ordering::Acquire),
        "the call went on after the kernel's part"
    );
    let counted = *measured.lock();
    check!(
        counted < Duration::from_millis(20),
        "60 ms in the kernel counted as {:?} of the call",
        counted
    );

    // The same call without a stop runs to its end: the time outside is not
    // held against its limit.
    let token = AbortToken::with_limit(Duration::from_millis(20));
    let outcome = catch_abortable(&token, || {
        outside(|| kestrel_sched::sleep(Duration::from_millis(60)));
        7
    });
    check!(
        matches!(outcome, Ok(7)),
        "a call was stopped for time it spent in the kernel: {:?}",
        outcome
    );
    Ok(())
}

/// A stop that is asked for just as a call begins or ends: the call has a
/// gate then, but is not on its own stack yet, or not any more. The one that
/// is stopped here does nothing but make calls, so it is often there.
pub fn a_stop_as_a_call_begins_or_ends() -> Result<(), String> {
    for turn in 0..500u64 {
        let token = AbortToken::new();
        let stopper = token.clone();
        let inside = Arc::new(AtomicBool::new(false));
        let ready = inside.clone();
        let task = kestrel_sched::spawn("stopper", move || {
            while !ready.load(Ordering::Acquire) {
                kestrel_core::task::yield_now();
            }
            let start = time::now();
            while time::now() - start < Duration::from_nanos(turn * 137 % 20_000) {
                core::hint::spin_loop();
            }
            stopper.abort();
        })
        .ok_or("out of memory")?;
        let outcome = catch_abortable(&token, move || {
            inside.store(true, Ordering::Release);
            // Ends only if the request is not lost on the way either.
            loop {
                let _ = catch(|| ());
            }
        });
        task.join();
        let outcome: Result<(), _> = outcome;
        check!(outcome.is_err(), "turn {}: the call went on", turn);
    }
    Ok(())
}

/// Values that were dropped without being whole.
static TORN: AtomicUsize = AtomicUsize::new(0);

/// The only field of [`Bulky`] with values to spare, so an `Option` of it
/// is told from `None` by this one, which is the first to be written.
#[derive(Clone, Copy)]
#[repr(u8)]
enum Here {
    Yes = 1,
}

/// A value that takes a while to move.
#[repr(C)]
struct Bulky {
    here: Here,
    rest: [u64; 511],
}

impl Bulky {
    fn new() -> Self {
        Self {
            here: Here::Yes,
            rest: [0x5EED; 511],
        }
    }
}

impl Drop for Bulky {
    fn drop(&mut self) {
        if self.here as u8 != 1 || self.rest.iter().any(|&word| word != 0x5EED) {
            TORN.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A stop while a call takes what it was given or leaves its result: what is
/// half there then must not be dropped as if it were whole.
pub fn a_stop_while_a_call_hands_over_values() -> Result<(), String> {
    for turn in 0..500u64 {
        let token = AbortToken::new();
        let stopper = token.clone();
        let inside = Arc::new(AtomicBool::new(false));
        let ready = inside.clone();
        let task = kestrel_sched::spawn("stopper", move || {
            while !ready.load(Ordering::Acquire) {
                kestrel_core::task::yield_now();
            }
            let start = time::now();
            while time::now() - start < Duration::from_nanos(turn * 137 % 50_000) {
                core::hint::spin_loop();
            }
            stopper.abort();
        })
        .ok_or("out of memory")?;
        let outcome: Result<(), _> = catch_abortable(&token, move || {
            inside.store(true, Ordering::Release);
            loop {
                let given = Bulky::new();
                let _ = catch(move || given);
            }
        });
        task.join();
        check!(outcome.is_err(), "turn {}: the call went on", turn);
        let torn = TORN.load(Ordering::Relaxed);
        check!(
            torn == 0,
            "turn {}: {} half-written values dropped",
            turn,
            torn
        );
    }
    Ok(())
}

/// A stop at any moment of looking at values, one inside the other. What
/// the stopped call was looking at has to be let go: a pin that is lost
/// keeps its value for ever.
pub fn a_stop_while_looking_at_values() -> Result<(), String> {
    let mut stopped_looking = 0;
    for turn in 0..400u64 {
        let new = |value: u64| Loaned::try_new(value).map_err(|_| "no memory for a value");
        let (outer, inner) = (new(1)?, new(2)?);
        let (first, second) = (outer.view(), inner.view());
        let token = AbortToken::new();
        let stopper = token.clone();
        let looks = Arc::new(AtomicUsize::new(0));
        let looked = looks.clone();
        let task = kestrel_sched::spawn("stopper", move || {
            while looked.load(Ordering::Acquire) == 0 {
                kestrel_core::task::yield_now();
            }
            let start = time::now();
            while time::now() - start < Duration::from_nanos(turn * 137 % 20_000) {
                core::hint::spin_loop();
            }
            stopper.abort();
        })
        .ok_or("out of memory")?;
        let counter = looks.clone();
        let outcome: Result<(), _> = catch_abortable(&token, move || {
            loop {
                let sum = first.try_with(|one| second.try_with(|two| one + two));
                assert!(sum == Some(Some(3)), "saw {sum:?}");
                counter.fetch_add(1, Ordering::Release);
            }
        });
        task.join();
        let Err(fault) = outcome else {
            return Err("the call went on".into());
        };
        check!(
            fault.message().contains("stopped from outside"),
            "turn {}: {}",
            turn,
            fault
        );
        stopped_looking += usize::from(looks.load(Ordering::Acquire) > 0);
        let left = (outer.into_inner(), inner.into_inner());
        check!(
            left == (Some(1), Some(2)),
            "turn {}: still in use after the stop: {:?}",
            turn,
            left
        );
    }
    check!(stopped_looking > 0, "no call was stopped while looking");
    Ok(())
}

/// What the hooks of a life saw, in order.
type Seen = Arc<SpinLock<Vec<&'static str>>>;

pub fn a_life_ends_with_its_last_call() -> Result<(), String> {
    let domain = Domain::new("mortal");
    let life = domain.life();
    let inside = domain.call(|| (Life::current(), outside(Life::current)));
    check!(
        matches!(&inside, Ok((Some(now), None)) if *now == life),
        "the current life is {:?}",
        inside
    );
    check!(Life::current().is_none(), "the kernel is in a life");

    // An object of the kernel's that the domain uses goes when the domain
    // lets go of it, or with the life.
    let drops = Arc::new(AtomicUsize::new(0));
    let (first, second) = (Counted(drops.clone()), Counted(drops.clone()));
    let kept = domain.call(move || {
        let life = Life::current()?;
        let dropped = life.keep((first, 1))?;
        let lost = life.keep((second, 2))?;
        let seen = (dropped.with(|value| value.1), lost.with(|value| value.1));
        drop(dropped);
        core::mem::forget(lost);
        Some(seen)
    });
    check!(
        matches!(kept, Ok(Some((Some(1), Some(2))))),
        "kept objects are wrong: {:?}",
        kept
    );
    check!(
        drops.load(Ordering::Acquire) == 1,
        "{} of two kept objects went",
        drops.load(Ordering::Acquire)
    );

    // Over at the fault, ended when the last hold goes. Until then what is
    // in the heap can be looked at, by the hooks too.
    let value = domain
        .call(|| Arc::new(41u32))
        .map_err(|error| alloc::format!("{error:?}"))?;
    let seen: Seen = Arc::new(SpinLock::new(Vec::new()));
    let (over, end, last) = (seen.clone(), seen.clone(), seen.clone());
    let here = life.clone();
    life.on_over(move || over.lock().push("over"));
    let pointed = value.clone();
    life.on_end(move || {
        let intact = *pointed == 41 && here.is_over() && !here.has_ended();
        end.lock()
            .push(if intact { "end" } else { "end, too late" });
        core::mem::forget(pointed);
    });
    let hold = life.hold();
    check!(hold.is_some(), "a living domain cannot be held");
    let fault = life.call(|| panic!("the end of a life"));
    check!(
        matches!(fault, Err(DomainError::Fault(_))) && life.is_over() && !domain.is_alive(),
        "the fault did not end the life"
    );
    check!(
        !life.has_ended() && *seen.lock() == ["over"] && *value == 41,
        "the life ended with a hold on it"
    );
    check!(life.hold().is_none(), "a life that is over can be held");
    core::mem::forget(value);
    drop(hold);
    check!(
        life.has_ended() && *seen.lock() == ["over", "end"],
        "after the last hold the hooks saw {:?}",
        *seen.lock()
    );
    check!(
        drops.load(Ordering::Acquire) == 2,
        "the life kept an object after its end"
    );

    // Another life does not bring this one back, and what a refused call
    // held is left alone: it may lead into the heap that is gone.
    domain.restart();
    check!(
        domain.life() != life && domain.is_alive(),
        "the restart gave the old life"
    );
    let held = Counted(drops.clone());
    let refused = life.call(move || drop(held));
    check!(
        matches!(refused, Err(DomainError::Dead)) && drops.load(Ordering::Acquire) == 2,
        "a call into an old life: {:?}",
        refused
    );
    // Too late to wait for: at once.
    life.on_over(move || last.lock().push("late"));
    check!(seen.lock().len() == 3, "a late hook did not run");
    check!(
        life.keep(1u8).is_none(),
        "a life that has ended kept something"
    );
    // The domain's end is its life's.
    let life = domain.life();
    drop(domain);
    check!(life.has_ended(), "a life outlived its domain");
    Ok(())
}

/// Counts its drops.
struct Counted(Arc<AtomicUsize>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

pub fn a_loan_ends_with_its_owner() -> Result<(), String> {
    let drops = Arc::new(AtomicUsize::new(0));
    let live = kestrel_core::exchange::stats().live;
    let lend = || {
        Loaned::try_new((Counted(drops.clone()), 42u64))
            .map_err(|_| String::from("no memory for a loan"))
    };

    let loan = lend()?;
    let view = loan.view();
    check!(
        view.try_with(|value| value.1) == Some(42),
        "the view is wrong"
    );
    drop(loan);
    check!(
        drops.load(Ordering::Acquire) == 1 && view.try_with(|_| ()).is_none(),
        "a view outlived the loan"
    );

    // Ended while somebody looks: the value stays until they are done, and
    // nobody new gets to see it.
    let loan = lend()?;
    let view = loan.view();
    let during = view.try_with(|value| {
        drop(loan);
        (
            drops.load(Ordering::Acquire),
            view.try_with(|_| ()).is_none(),
            value.1,
        )
    });
    check!(
        during == Some((1, true, 42)) && drops.load(Ordering::Acquire) == 2,
        "a loan that ended under a reader: {:?}, {} drops",
        during,
        drops.load(Ordering::Acquire)
    );

    // The reader is a call that faults: the gate lets go for it.
    let loan = lend()?;
    let view = loan.view();
    let outcome = catch(move || {
        view.try_with(|_| panic!("while looking at a loan"));
    });
    check!(outcome.is_err(), "the reader did not fault");
    drop(loan);
    check!(
        drops.load(Ordering::Acquire) == 3,
        "a dead reader kept the value"
    );

    // Forgotten: gone, without its destructor.
    let loan = lend()?;
    let view: View<_> = loan.view();
    loan.forget();
    check!(
        drops.load(Ordering::Acquire) == 3 && view.try_with(|_| ()).is_none(),
        "a forgotten loan is still there, or was dropped"
    );

    // What a domain lends dies with it, without a destructor.
    let domain = Domain::new("lender");
    let counter = drops.clone();
    let view = domain
        .call(move || {
            let loan = Loaned::try_new(Counted(counter)).ok()?;
            let view = loan.view();
            core::mem::forget(loan);
            Some(view)
        })
        .ok()
        .flatten()
        .ok_or("no loan")?;
    check!(view.try_with(|_| ()).is_some(), "the loan is not there");
    domain.stop();
    check!(
        view.try_with(|_| ()).is_none() && drops.load(Ordering::Acquire) == 3,
        "a loan outlived the domain that made it"
    );
    check!(
        kestrel_core::exchange::stats().live == live,
        "loans were leaked"
    );
    Ok(())
}

/// The space a domain made is gone when the domain is, whoever has the handle:
/// they are told so when they allocate from it, or use a buffer.
fn dma_ends_with_its_domain() -> Result<(), String> {
    let error = |error| alloc::format!("{error:?}");
    let domain = Domain::new("dma-lender");
    let space = domain
        .call(DmaSpace::new)
        .map_err(|error| alloc::format!("{error:?}"))?
        .map_err(error)?;
    let buffer = space.allocate(4096, true).map_err(error)?;
    let mut bytes = [1; 2048];
    check!(
        buffer.try_read(0, &mut bytes).is_ok() && bytes == [0; 2048],
        "a new buffer does not read as zeros"
    );
    domain.stop();
    let gone = Some(kestrel_core::io::IoError::Gone);
    check!(
        space.allocate(4096, true).err() == gone,
        "a space that is gone gives memory"
    );
    for len in [4, bytes.len()] {
        check!(
            buffer.try_read(0, &mut bytes[..len]).err() == gone
                && buffer.try_write(0, &bytes[..len]).err() == gone,
            "{} bytes of a buffer that is gone",
            len
        );
    }
    Ok(())
}

pub fn a_dma_lease_outlives_its_space() -> Result<(), String> {
    if !dma::available() {
        kestrel_core::kprintln!("        (not exercised: no IOMMU)");
        return Ok(());
    }
    const LEN: usize = 10_000;
    let error = |error| alloc::format!("{error:?}");
    let domain = Domain::new("dma-lender");
    let pattern: Arc<Vec<u8>> = Arc::new((0..LEN).map(|i| (i * 7 / 3) as u8).collect());
    let bytes = pattern.clone();
    let made = domain
        .call(move || {
            let space = DmaSpace::new()?;
            let buffer = space.allocate(LEN, true)?;
            buffer.write(0, &bytes);
            let before = buffer.is_leased();
            let lease = in_kernel_heap(|| buffer.lease());
            let during = buffer.is_leased();
            Ok((
                alloc::boxed::Box::new((space, buffer)),
                lease,
                before,
                during,
            ))
        })
        .map_err(|error| alloc::format!("{error:?}"))?
        .map_err(error)?;
    let (kept, lease, before, during) = made;
    let lease = lease.ok_or("no lease")?;
    check!(
        !before && during,
        "is_leased says {} then {}",
        before,
        during
    );

    // A copy that starts inside a page and runs over its end, before and
    // after the space is gone.
    let mut out = alloc::vec![0; 5000];
    lease.read(3000, &mut out);
    check!(out == pattern[3000..8000], "the lease reads something else");
    // Its heap goes with the domain.
    core::mem::forget(kept);
    domain.stop();
    out.fill(0);
    lease.read(3000, &mut out);
    check!(
        out == pattern[3000..8000] && lease.len() == LEN,
        "the memory changed when the space went"
    );
    drop(lease);
    dma_ends_with_its_domain()?;

    // A buffer used after its space is a fault of the call, not the end of
    // the kernel: small and large copies alike.
    for len in [4usize, 4096] {
        let space = DmaSpace::new().map_err(error)?;
        let buffer = space.allocate(LEN, true).map_err(error)?;
        drop(space);
        let outcome = catch(move || buffer.write(0, &alloc::vec![0; len]));
        check!(
            outcome.is_err_and(|fault| fault.message().contains("freed with its space")),
            "{} bytes went into a buffer that is gone",
            len
        );
    }
    Ok(())
}
