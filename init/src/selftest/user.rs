// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests that run code in user mode.
//!
//! The user program is machine code, different for each architecture; it
//! lives in `arch/<architecture>/selftest/user.rs` together with the names of the
//! registers it uses. The tests here are the same for all of them.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::arch::user::{ReturnReason, UserContext};
use kestrel_core::cpu;
use kestrel_core::mm::PAGE_SIZE;
use kestrel_core::mm::vm::{self, UFrame, USER_END, VmError, VmPerms, VmSpace};
use kestrel_core::sync::SpinLock;
use kestrel_core::task::Task;

use super::wait_until;

#[cfg_attr(target_arch = "x86_64", path = "../../../arch/x86/selftest/user.rs")]
#[cfg_attr(target_arch = "aarch64", path = "../../../arch/arm64/selftest/user.rs")]
mod machine;

use machine::{
    FAULT, FPU_REPORT, FPU_START, PRIVILEGED, PRIVILEGED_LEN, PROGRAM, SPIN, TOUCH, loaded,
    reported, set_hostile_thread_base, set_input,
};

/// Where the program is mapped.
const CODE: u64 = 0x40_0000;
/// Top of the one-page user stack.
const STACK_TOP: u64 = 0x80_0000;
/// The address the program reads at `fault` and `touch`.
const DATA: usize = 0x700_0000;

fn oom() -> String {
    String::from("out of memory")
}

/// An address space with the program and a stack page.
fn address_space() -> Result<VmSpace, String> {
    let vm = VmSpace::new().ok_or_else(oom)?;
    let code = UFrame::alloc_zeroed().ok_or_else(oom)?;
    code.write_bytes(0, &PROGRAM)
        .map_err(|e| alloc::format!("{e:?}"))?;
    vm.map(CODE as usize, code, VmPerms::READ_EXECUTE)
        .map_err(|e| alloc::format!("mapping code: {e:?}"))?;
    let stack = UFrame::alloc_zeroed().ok_or_else(oom)?;
    vm.map(STACK_TOP as usize - PAGE_SIZE, stack, VmPerms::READ_WRITE)
        .map_err(|e| alloc::format!("mapping stack: {e:?}"))?;
    Ok(vm)
}

/// Interrupts every CPU every few milliseconds for as long as it lives.
///
/// The timer is tickless: a program that spins alone on a CPU is left
/// alone. Tests that need such a program to come back to the kernel use
/// this to make that happen.
struct Nudger {
    stop: Arc<AtomicBool>,
    task: Arc<Task>,
}

impl Nudger {
    fn start() -> Result<Nudger, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let task = kestrel_sched::spawn("nudger", move || {
            while !flag.load(Ordering::Relaxed) {
                for index in 0..cpu::online_count() {
                    cpu::kick(index);
                }
                // On the nudger's own CPU the end of this sleep is the
                // interrupt.
                kestrel_sched::sleep(Duration::from_millis(2));
            }
        })
        .ok_or_else(oom)?;
        Ok(Nudger { stop, task })
    }

    fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        self.task.join();
    }
}

fn context(entry: u64) -> UserContext {
    let mut context = UserContext::new();
    context.set_pc(CODE + entry);
    context.set_stack_pointer(STACK_TOP);
    context
}

/// Run until the program does something other than being interrupted.
fn run(context: &mut UserContext, vm: &VmSpace) -> ReturnReason {
    loop {
        match context.execute(vm) {
            ReturnReason::Interrupted => continue,
            reason => return reason,
        }
    }
}

pub fn syscalls_and_exceptions() -> Result<(), String> {
    let vm = address_space()?;
    let mut context = context(0);

    // System call with arguments; the kernel sets the return value.
    let reason = run(&mut context, &vm);
    check!(
        reason == ReturnReason::Syscall,
        "first return was {:?}",
        reason
    );
    let arguments = context.syscall_arguments();
    check!(
        (context.syscall_number(), arguments[0], arguments[1]) == (1, 0x1234, 0x5678),
        "syscall 1 arrived as number={:#x} arguments={:#x}, {:#x}",
        context.syscall_number(),
        arguments[0],
        arguments[1]
    );
    context.set_syscall_result(0xABCD);

    // The program passes the return value back.
    let reason = run(&mut context, &vm);
    check!(
        reason == ReturnReason::Syscall && context.syscall_number() == 2,
        "second return was {:?}",
        reason
    );
    check!(
        reported(&context) == 0xABCD,
        "the return value came back as {:#x}",
        reported(&context)
    );

    // Push and pop: the user stack works, and the kernel can read it.
    let reason = run(&mut context, &vm);
    check!(
        reason == ReturnReason::Syscall && context.syscall_number() == 3,
        "third return was {:?}",
        reason
    );
    check!(
        reported(&context) == 0x1122_3344_5566_7788,
        "the popped value is {:#x}",
        reported(&context)
    );
    check!(
        context.stack_pointer() == STACK_TOP,
        "the stack pointer is {:#x}",
        context.stack_pointer()
    );
    let mut pushed = [0u8; 8];
    vm.read_bytes(STACK_TOP as usize - 8, &mut pushed)
        .map_err(|e| alloc::format!("reading the user stack: {e:?}"))?;
    check!(
        u64::from_le_bytes(pushed) == 0x1122_3344_5566_7788,
        "the user stack holds {:#x}",
        u64::from_le_bytes(pushed)
    );

    // A round trip through the vector registers.
    let reason = run(&mut context, &vm);
    check!(
        reason == ReturnReason::Syscall && context.syscall_number() == 4,
        "fourth return was {:?}",
        reason
    );
    check!(
        reported(&context) == 0x1122_3344_5566_7788,
        "the vector registers returned {:#x}",
        reported(&context)
    );

    // A read of an unmapped page is reported with its address.
    let reason = run(&mut context, &vm);
    check!(
        machine::is_unmapped_read(reason, DATA) && reason.memory_fault() == Some(DATA),
        "the unmapped read gave {:?}",
        reason
    );
    check!(
        context.pc() == CODE + FAULT,
        "the fault is reported at {:#x}",
        context.pc()
    );

    // Map the page and resume: the same instruction now succeeds.
    let data = UFrame::alloc_zeroed().ok_or_else(oom)?;
    data.write_bytes(0, &0xFEED_F00D_u64.to_le_bytes())
        .map_err(|e| alloc::format!("{e:?}"))?;
    vm.map(DATA, data, VmPerms::READ)
        .map_err(|e| alloc::format!("mapping the data page: {e:?}"))?;

    // The privileged instruction after it faults.
    let reason = run(&mut context, &vm);
    check!(
        machine::is_privilege_fault(reason) && reason.memory_fault().is_none(),
        "a privileged instruction in user mode gave {:?}",
        reason
    );
    check!(
        context.pc() == CODE + PRIVILEGED,
        "the fault is reported at {:#x}",
        context.pc()
    );
    check!(
        loaded(&context) == 0xFEED_F00D,
        "the demand-mapped page read as {:#x}",
        loaded(&context)
    );
    context.set_pc(context.pc() + PRIVILEGED_LEN);

    let reason = run(&mut context, &vm);
    check!(
        reason == ReturnReason::Syscall && context.syscall_number() == 5,
        "fifth return was {:?}",
        reason
    );

    // An endless loop comes back to the kernel when an interrupt arrives.
    let nudger = Nudger::start()?;
    let reason = context.execute(&vm);
    nudger.stop();
    check!(
        reason == ReturnReason::Interrupted,
        "the spinning program gave {:?}",
        reason
    );
    check!(
        context.pc() == CODE + SPIN,
        "interrupted at {:#x}",
        context.pc()
    );

    // Unmapping takes effect at once.
    vm.unmap(DATA)
        .map_err(|e| alloc::format!("unmapping: {e:?}"))?;
    context.set_pc(CODE + FAULT);
    let reason = run(&mut context, &vm);
    check!(
        machine::is_unmapped_read(reason, DATA),
        "after unmapping, the read gave {:?}",
        reason
    );

    vm::leave_user_space();
    Ok(())
}

pub fn hostile_requests_are_refused() -> Result<(), String> {
    let vm = address_space()?;
    machine::hostile_contexts(&vm)?;

    // Mapping requests outside user space or off a page boundary.
    let frame = UFrame::alloc_zeroed().ok_or_else(oom)?;
    for vaddr in [USER_END, 0xFFFF_8000_0000_0000, 0x1234] {
        let result = vm.map(vaddr, frame.clone(), VmPerms::READ_WRITE);
        check!(
            result == Err(VmError::BadAddress),
            "mapping at {:#x} gave {:?}",
            vaddr,
            result
        );
    }
    let result = vm.map(CODE as usize, frame.clone(), VmPerms::READ);
    check!(
        result == Err(VmError::AlreadyMapped),
        "mapping twice gave {:?}",
        result
    );
    check!(
        vm.unmap(0x9000_0000).is_err(),
        "unmapping an unmapped page succeeded"
    );

    // Kernel-side writes honour page permissions and frame bounds.
    let result = vm.write_bytes(CODE as usize, &[0x90]);
    check!(
        result == Err(VmError::NotWritable),
        "writing to code gave {:?}",
        result
    );
    let result = vm.write_bytes(0x9000_0000, &[0]);
    check!(
        result == Err(VmError::NotMapped),
        "writing to a hole gave {:?}",
        result
    );
    let mut byte = [0u8; 1];
    check!(
        vm.read_bytes(CODE as usize, &mut byte) == Ok(()) && byte[0] == PROGRAM[0],
        "code reads back wrong"
    );
    check!(
        frame.write_bytes(PAGE_SIZE - 1, &[0, 0]) == Err(VmError::OutOfBounds),
        "out-of-bounds write accepted"
    );
    check!(
        frame.read_bytes(usize::MAX, &mut byte) == Err(VmError::OutOfBounds),
        "overflowing read accepted"
    );
    // A lock word: exchanged only when it holds what was expected, never
    // misaligned or past the frame, never in a read-only page.
    frame
        .write_bytes(8, &7u32.to_le_bytes())
        .map_err(|e| alloc::format!("{e:?}"))?;
    let mut word = [0u8; 4];
    let swapped = frame.compare_exchange_u32(8, 7, 9);
    let kept = frame.compare_exchange_u32(8, 7, 11);
    frame
        .read_bytes(8, &mut word)
        .map_err(|e| alloc::format!("{e:?}"))?;
    check!(
        swapped == Ok(Ok(7)) && kept == Ok(Err(9)) && u32::from_le_bytes(word) == 9,
        "compare-and-exchange gave {:?} then {:?}, left {}",
        swapped,
        kept,
        u32::from_le_bytes(word)
    );
    check!(
        frame.compare_exchange_u32(6, 0, 0) == Err(VmError::BadAddress)
            && frame.compare_exchange_u32(PAGE_SIZE - 2, 0, 0) == Err(VmError::OutOfBounds)
            && frame.compare_exchange_u32(usize::MAX - 1, 0, 0) == Err(VmError::OutOfBounds),
        "a misplaced compare-and-exchange was accepted"
    );
    check!(
        vm.compare_exchange_u32(CODE as usize, 0, 0) == Err(VmError::NotWritable),
        "compare-and-exchange in read-only code accepted"
    );

    // A write that spans two pages lands in both.
    let second = UFrame::alloc_zeroed().ok_or_else(oom)?;
    vm.map(STACK_TOP as usize, second, VmPerms::READ_WRITE)
        .map_err(|e| alloc::format!("{e:?}"))?;
    let message = *b"across the page boundary";
    let start = STACK_TOP as usize - 10;
    vm.write_bytes(start, &message)
        .map_err(|e| alloc::format!("{e:?}"))?;
    let mut back = [0u8; 24];
    vm.read_bytes(start, &mut back)
        .map_err(|e| alloc::format!("{e:?}"))?;
    check!(back == message, "the spanning write read back wrong");

    vm::leave_user_space();
    Ok(())
}

pub fn address_spaces_are_freed() -> Result<(), String> {
    // Warm up so that one-time allocations do not count as a leak.
    drop(address_space()?);
    let before = kestrel_mem::report().uncommitted_frames();
    for _ in 0..8 {
        let vm = address_space()?;
        let mut context = context(0);
        check!(
            run(&mut context, &vm) == ReturnReason::Syscall,
            "the program did not start"
        );
        // The CPU keeps the address space loaded until told otherwise.
        vm::leave_user_space();
    }
    let after = kestrel_mem::report().uncommitted_frames();
    check!(
        after == before,
        "{} frames leaked",
        before as isize - after as isize
    );
    Ok(())
}

pub fn vector_state_survives_preemption() -> Result<(), String> {
    // Several user tasks share each CPU. Every one loads its own value into
    // a vector register, spins through a number of timer interrupts (and so
    // through switches to the others), and then reports the register.
    const PER_CPU: usize = 3;
    const INTERRUPTS: usize = 6;
    let cpus = cpu::online_count().min(2);
    let failures = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(AtomicUsize::new(0));
    let vm = address_space()?;
    let mut tasks = Vec::new();
    for index in 0..cpus * PER_CPU {
        let (vm, failures, finished) = (vm.clone(), failures.clone(), finished.clone());
        let value = 0xA5A5_0000_0000_0000 | index as u64;
        let task = kestrel_sched::spawn_on(index % cpus, "fpu", move || {
            let mut context = context(FPU_START);
            set_input(&mut context, value);
            let mut interrupts = 0;
            let ok = loop {
                match context.execute(&vm) {
                    ReturnReason::Interrupted => {
                        interrupts += 1;
                        if interrupts == INTERRUPTS {
                            context.set_pc(CODE + FPU_REPORT);
                        }
                    }
                    ReturnReason::Syscall => {
                        break context.syscall_number() == 6 && reported(&context) == value;
                    }
                    ReturnReason::Exception { .. } => break false,
                }
            };
            if !ok {
                failures.fetch_add(1, Ordering::Relaxed);
            }
            vm::leave_user_space();
            finished.fetch_add(1, Ordering::Relaxed);
        })
        .ok_or_else(oom)?;
        tasks.push(task);
    }
    // The last task left on a CPU has nobody to be preempted by and would
    // spin in user mode for ever.
    let nudger = Nudger::start()?;
    for task in &tasks {
        task.join();
    }
    nudger.stop();
    check!(
        finished.load(Ordering::Relaxed) == cpus * PER_CPU,
        "not every task finished"
    );
    check!(
        failures.load(Ordering::Relaxed) == 0,
        "{} tasks lost their vector register",
        failures.load(Ordering::Relaxed)
    );
    Ok(())
}

pub fn unmap_reaches_other_cpus() -> Result<(), String> {
    // A user task keeps reading one page in a loop. Once that page is
    // unmapped here, the reader must fault: its CPU has the translation
    // cached and only a flush request from this CPU removes it.
    let vm = address_space()?;
    let data = UFrame::alloc_zeroed().ok_or_else(oom)?;
    vm.map(DATA, data, VmPerms::READ)
        .map_err(|e| alloc::format!("{e:?}"))?;

    let interrupts = Arc::new(AtomicUsize::new(0));
    let fault = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let reader_cpu = (cpu::current_id() + 1) % cpu::online_count();
    let reader = {
        let (vm, interrupts, fault, stop) =
            (vm.clone(), interrupts.clone(), fault.clone(), stop.clone());
        kestrel_sched::spawn_on(reader_cpu, "reader", move || {
            let mut context = context(TOUCH);
            while !stop.load(Ordering::Relaxed) {
                match context.execute(&vm) {
                    ReturnReason::Interrupted => {
                        interrupts.fetch_add(1, Ordering::Relaxed);
                    }
                    reason => {
                        if let Some(address) = reason.memory_fault() {
                            fault.store(address as u64, Ordering::Relaxed);
                        }
                        break;
                    }
                }
            }
            vm::leave_user_space();
        })
        .ok_or_else(oom)?
    };

    // Let the reader run long enough to have the page cached. It only
    // reports back when it is interrupted.
    let nudger = Nudger::start()?;
    let running = wait_until(Duration::from_secs(10), || {
        interrupts.load(Ordering::Relaxed) >= 3
    });
    let early = fault.load(Ordering::Relaxed);
    let unmapped = vm.unmap(DATA);
    let faulted = wait_until(Duration::from_secs(5), || {
        fault.load(Ordering::Relaxed) != 0
    });
    stop.store(true, Ordering::Relaxed);
    reader.join();
    nudger.stop();
    check!(running, "the reader never ran");
    check!(
        early == 0,
        "the reader faulted at {:#x} while the page was mapped",
        early
    );
    check!(unmapped.is_ok(), "unmapping gave {:?}", unmapped.err());
    check!(
        faulted,
        "the reader kept using the page after it was unmapped"
    );
    check!(
        fault.load(Ordering::Relaxed) == DATA as u64,
        "the reader faulted at {:#x}",
        fault.load(Ordering::Relaxed)
    );
    vm::leave_user_space();
    Ok(())
}

/// A non-maskable interrupt that comes while a CPU runs a program finds
/// its CPU, whatever thread-pointer base the program chose: on x86-64 `GS`
/// then has the program's base, and the handler must not use it. Where
/// the architecture sends no such interrupt (`request_report` says so),
/// there is nothing to test.
pub fn an_nmi_in_user_mode_finds_its_cpu() -> Result<(), String> {
    if cpu::online_count() < 2 {
        return Ok(());
    }
    let vm = address_space()?;
    let stop = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicUsize::new(0));
    let target = (cpu::current_id() + 1) % cpu::online_count();
    let spinner = {
        let (vm, stop, entered) = (vm.clone(), stop.clone(), entered.clone());
        kestrel_sched::spawn_on(target, "nmi target", move || {
            let mut context = context(SPIN);
            set_hostile_thread_base(&mut context);
            while !stop.load(Ordering::Relaxed) {
                entered.fetch_add(1, Ordering::Relaxed);
                if !matches!(context.execute(&vm), ReturnReason::Interrupted) {
                    break;
                }
            }
            vm::leave_user_space();
        })
        .ok_or_else(oom)?
    };
    let nudger = Nudger::start()?;
    let running = wait_until(Duration::from_secs(10), || {
        entered.load(Ordering::Relaxed) >= 3
    });
    // The program spins in user mode nearly all the time, so the requests
    // find it there. Each answer prints where the CPU was; two will do.
    let before = cpu::reports_made();
    let sent = AtomicU64::new(0);
    let answered = wait_until(Duration::from_secs(5), || {
        let done = cpu::reports_made() - before;
        let so_far = sent.load(Ordering::Relaxed);
        if so_far < 2 && done == so_far && cpu::request_report(target) {
            sent.fetch_add(1, Ordering::Relaxed);
        }
        // Nothing sent at all: the architecture has no such interrupt.
        sent.load(Ordering::Relaxed) == 0 || done == 2
    });
    let sent = sent.load(Ordering::Relaxed);
    stop.store(true, Ordering::Relaxed);
    spinner.join();
    nudger.stop();
    check!(running, "the program never ran");
    check!(
        answered,
        "{} of {} requests were answered",
        cpu::reports_made() - before,
        sent
    );
    vm::leave_user_space();
    Ok(())
}

/// A CPU that switched from one address space to another may keep the
/// first one's translations, tagged (x86-64's PCIDs). A page of the first
/// space unmapped while it is away must be gone when it comes back,
/// although nobody asked that CPU to flush: the space was not loaded
/// there.
pub fn a_page_unmapped_while_away_is_gone_on_return() -> Result<(), String> {
    if cpu::online_count() < 2 {
        return Ok(());
    }
    let first = address_space()?;
    let data = UFrame::alloc_zeroed().ok_or_else(oom)?;
    first
        .map(DATA, data, VmPerms::READ)
        .map_err(|e| alloc::format!("{e:?}"))?;
    let second = address_space()?;
    // 1: the page is cached and the CPU runs the second space; 2: the
    // page is unmapped. `outcome`: the fault address, or `u64::MAX` if the
    // page could still be read.
    let phase = Arc::new(AtomicUsize::new(0));
    let outcome = Arc::new(AtomicU64::new(0));
    let target = (cpu::current_id() + 1) % cpu::online_count();
    let away = {
        let (first, second, phase, outcome) = (
            first.clone(),
            second.clone(),
            phase.clone(),
            outcome.clone(),
        );
        kestrel_sched::spawn_on(target, "away and back", move || {
            let mut reader = context(TOUCH);
            for _ in 0..3 {
                if !matches!(reader.execute(&first), ReturnReason::Interrupted) {
                    outcome.store(1, Ordering::Relaxed);
                    phase.store(3, Ordering::Release);
                    return;
                }
            }
            let mut other = context(SPIN);
            let _ = other.execute(&second);
            phase.store(1, Ordering::Release);
            while phase.load(Ordering::Acquire) != 2 {
                core::hint::spin_loop();
            }
            for _ in 0..20 {
                match reader.execute(&first) {
                    ReturnReason::Interrupted => {}
                    reason => {
                        let address = reason.memory_fault().map_or(2, |address| address as u64);
                        outcome.store(address, Ordering::Relaxed);
                        vm::leave_user_space();
                        return;
                    }
                }
            }
            outcome.store(u64::MAX, Ordering::Relaxed);
            vm::leave_user_space();
        })
        .ok_or_else(oom)?
    };
    let nudger = Nudger::start()?;
    let away_now = wait_until(Duration::from_secs(10), || {
        phase.load(Ordering::Acquire) != 0
    });
    let unmapped = first.unmap(DATA);
    phase.store(2, Ordering::Release);
    let back = wait_until(Duration::from_secs(10), || {
        outcome.load(Ordering::Relaxed) != 0
    });
    away.join();
    nudger.stop();
    check!(away_now && back, "the reader never got as far");
    check!(unmapped.is_ok(), "unmapping gave {:?}", unmapped.err());
    let outcome = outcome.load(Ordering::Relaxed);
    check!(
        outcome != u64::MAX,
        "the page was still readable after the CPU came back"
    );
    check!(
        outcome == DATA as u64,
        "the reader stopped with {:#x}",
        outcome
    );
    Ok(())
}

pub fn unmap_range_is_one_flush() -> Result<(), String> {
    // 256 pages are mapped and a reader on another CPU keeps touching the
    // first. Removing them all at once must stop the reader and cost one
    // flush request per CPU running the address space, not one per page.
    const PAGES: usize = 256;
    let before_frames = kestrel_mem::report().uncommitted_frames();
    let vm = address_space()?;
    for page in 0..PAGES {
        let frame = UFrame::alloc_zeroed().ok_or_else(oom)?;
        vm.map(DATA + page * PAGE_SIZE, frame, VmPerms::READ_WRITE)
            .map_err(|e| alloc::format!("mapping page {page}: {e:?}"))?;
    }
    // A hole in the middle is skipped, not an error.
    vm.unmap(DATA + 100 * PAGE_SIZE)
        .map_err(|e| alloc::format!("{e:?}"))?;

    let interrupts = Arc::new(AtomicUsize::new(0));
    let fault = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let reader_cpu = (cpu::current_id() + 1) % cpu::online_count();
    let reader = {
        let (vm, interrupts, fault, stop) =
            (vm.clone(), interrupts.clone(), fault.clone(), stop.clone());
        kestrel_sched::spawn_on(reader_cpu, "reader", move || {
            let mut context = context(TOUCH);
            while !stop.load(Ordering::Relaxed) {
                match context.execute(&vm) {
                    ReturnReason::Interrupted => {
                        interrupts.fetch_add(1, Ordering::Relaxed);
                    }
                    reason => {
                        if let Some(address) = reason.memory_fault() {
                            fault.store(address as u64, Ordering::Relaxed);
                        }
                        break;
                    }
                }
            }
            vm::leave_user_space();
        })
        .ok_or_else(oom)?
    };
    let nudger = Nudger::start()?;
    let running = wait_until(Duration::from_secs(10), || {
        interrupts.load(Ordering::Relaxed) >= 3
    });

    let requests = vm::flush_request_count();
    let removed = vm.unmap_range(DATA, PAGES * PAGE_SIZE);
    let requests = vm::flush_request_count() - requests;
    let faulted = wait_until(Duration::from_secs(5), || {
        fault.load(Ordering::Relaxed) != 0
    });
    stop.store(true, Ordering::Relaxed);
    reader.join();
    nudger.stop();

    check!(running, "the reader never ran");
    let removed = removed.map_err(|e| alloc::format!("unmap_range: {e:?}"))?;
    check!(
        removed.len() == PAGES - 1,
        "{} frames came back",
        removed.len()
    );
    check!(
        faulted,
        "the reader kept using a page after the range was unmapped"
    );
    // Only the reader's CPU runs this address space.
    check!(
        requests <= 1,
        "{} flush requests for one unmap_range",
        requests
    );
    check!(
        vm.query(DATA).is_none() && vm.query(DATA + 255 * PAGE_SIZE).is_none(),
        "pages are still mapped"
    );
    let mut byte = [0u8; 1];
    check!(
        vm.read_bytes(DATA, &mut byte) == Err(VmError::NotMapped),
        "an unmapped page is still readable"
    );
    for (vaddr, len) in [
        (DATA + 1, PAGE_SIZE),
        (DATA, PAGE_SIZE + 1),
        (USER_END - PAGE_SIZE, 2 * PAGE_SIZE),
    ] {
        let result = vm.unmap_range(vaddr, len).err();
        check!(
            result == Some(VmError::BadAddress),
            "unmap_range({:#x}, {:#x}) gave {:?}",
            vaddr,
            len,
            result
        );
    }
    check!(
        vm.unmap_range(DATA, PAGES * PAGE_SIZE)
            .is_ok_and(|frames| frames.is_empty()),
        "an empty range returned frames"
    );

    drop(removed);
    drop(vm);
    vm::leave_user_space();
    let after_frames = kestrel_mem::report().uncommitted_frames();
    check!(
        after_frames == before_frames,
        "{} frames leaked",
        before_frames as isize - after_frames as isize
    );
    Ok(())
}

pub fn scattered_pages_are_one_flush() -> Result<(), String> {
    // Every other page of 64 is mapped, and a reader on another CPU keeps
    // touching the first. Unmapping them through a gather must stop the
    // reader only once it is finished, cost one flush request for all,
    // and free every frame.
    const PAGES: usize = 64;
    let before_frames = kestrel_mem::report().uncommitted_frames();
    let vm = address_space()?;
    for page in (0..PAGES).step_by(2) {
        let frame = UFrame::alloc_zeroed().ok_or_else(oom)?;
        vm.map(DATA + page * PAGE_SIZE, frame, VmPerms::READ_WRITE)
            .map_err(|e| alloc::format!("mapping page {page}: {e:?}"))?;
    }
    let interrupts = Arc::new(AtomicUsize::new(0));
    let fault = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let reader_cpu = (cpu::current_id() + 1) % cpu::online_count();
    let reader = {
        let (vm, interrupts, fault, stop) =
            (vm.clone(), interrupts.clone(), fault.clone(), stop.clone());
        kestrel_sched::spawn_on(reader_cpu, "reader", move || {
            let mut context = context(TOUCH);
            while !stop.load(Ordering::Relaxed) {
                match context.execute(&vm) {
                    ReturnReason::Interrupted => {
                        interrupts.fetch_add(1, Ordering::Relaxed);
                    }
                    reason => {
                        if let Some(address) = reason.memory_fault() {
                            fault.store(address as u64, Ordering::Relaxed);
                        }
                        break;
                    }
                }
            }
            vm::leave_user_space();
        })
        .ok_or_else(oom)?
    };
    let nudger = Nudger::start()?;
    let running = wait_until(Duration::from_secs(10), || {
        interrupts.load(Ordering::Relaxed) >= 3
    });
    let requests = vm::flush_request_count();
    let mut gather = vm.gather();
    let mut unmapped = 0;
    let mut refused = 0;
    for page in 0..PAGES {
        match gather.unmap(DATA + page * PAGE_SIZE) {
            Ok(_) => unmapped += 1,
            Err(VmError::NotMapped) => refused += 1,
            Err(error) => return Err(alloc::format!("{error:?}")),
        }
    }
    let gathered = vm::flush_request_count() - requests;
    gather.finish();
    let requests = vm::flush_request_count() - requests;
    let faulted = wait_until(Duration::from_secs(5), || {
        fault.load(Ordering::Relaxed) != 0
    });
    stop.store(true, Ordering::Relaxed);
    reader.join();
    nudger.stop();
    check!(running, "the reader never ran");
    check!(
        (unmapped, refused) == (PAGES / 2, PAGES / 2),
        "{} pages unmapped, {} refused",
        unmapped,
        refused
    );
    check!(gathered == 0, "{} flush requests before the end", gathered);
    check!(requests <= 1, "{} flush requests for the gather", requests);
    check!(faulted, "the reader kept using a page after the gather");
    drop(vm);
    vm::leave_user_space();
    let after_frames = kestrel_mem::report().uncommitted_frames();
    check!(
        after_frames == before_frames,
        "{} frames leaked",
        before_frames as isize - after_frames as isize
    );
    Ok(())
}

pub fn lock_waiter_answers_flushes() -> Result<(), String> {
    // Another CPU has the address space loaded and waits for a spin lock
    // this task holds, with interrupts masked as spin locks have them.
    // Unmapping a page now asks that CPU to flush and waits for it; the
    // waiter has to answer from its spin loop, or both CPUs stop for good
    // (LTP's fcntl34 found this: `Memory`'s lock held across `munmap`).
    if cpu::online_count() < 2 {
        kestrel_core::kprintln!("        (one CPU; not exercised)");
        return Ok(());
    }
    let vm = address_space()?;
    let data = UFrame::alloc_zeroed().ok_or_else(oom)?;
    vm.map(DATA, data, VmPerms::READ)
        .map_err(|e| alloc::format!("{e:?}"))?;
    let lock = Arc::new(SpinLock::new(()));
    // 1: the address space is loaded on the waiter's CPU; 2: the waiter is
    // about to take the lock; 3: it got it.
    let stage = Arc::new(AtomicUsize::new(0));
    let waiter_cpu = (cpu::current_id() + 1) % cpu::online_count();
    let nudger = Nudger::start()?;
    let waiter = {
        let (vm, lock, stage) = (vm.clone(), lock.clone(), stage.clone());
        kestrel_sched::spawn_on(waiter_cpu, "lock waiter", move || {
            let mut context = context(TOUCH);
            // Back from user mode the space stays loaded on this CPU.
            while !matches!(context.execute(&vm), ReturnReason::Interrupted) {}
            stage.store(1, Ordering::SeqCst);
            while stage.load(Ordering::SeqCst) != 2 {
                core::hint::spin_loop();
            }
            drop(lock.lock());
            stage.store(3, Ordering::SeqCst);
            vm::leave_user_space();
        })
        .ok_or_else(oom)?
    };
    let loaded = wait_until(Duration::from_secs(10), || {
        stage.load(Ordering::SeqCst) == 1
    });
    nudger.stop();
    let unmapped = if loaded {
        let guard = lock.lock();
        stage.store(2, Ordering::SeqCst);
        // Give the waiter time to reach its spin loop.
        let until = kestrel_core::time::now() + Duration::from_millis(5);
        while kestrel_core::time::now() < until {
            core::hint::spin_loop();
        }
        let unmapped = vm.unmap(DATA);
        drop(guard);
        unmapped.map(|_| ())
    } else {
        stage.store(2, Ordering::SeqCst);
        Ok(())
    };
    waiter.join();
    check!(loaded, "the waiter never ran its program");
    unmapped.map_err(|e| alloc::format!("unmap: {e:?}"))?;
    check!(
        stage.load(Ordering::SeqCst) == 3,
        "the waiter never got the lock"
    );
    Ok(())
}

pub fn last_handle_frees_the_address_space() -> Result<(), String> {
    // A task runs a program on another CPU and ends without leaving user
    // space, so that CPU still has the address space loaded. Dropping the
    // last handle must take it off that CPU and free everything at once.
    let before = kestrel_mem::report().uncommitted_frames();
    let vm = address_space()?;
    let ran = Arc::new(AtomicBool::new(false));
    let other_cpu = (cpu::current_id() + 1) % cpu::online_count();
    let visitor = {
        let (vm, ran) = (vm.clone(), ran.clone());
        kestrel_sched::spawn_on(other_cpu, "visitor", move || {
            let mut context = context(0);
            ran.store(
                run(&mut context, &vm) == ReturnReason::Syscall,
                Ordering::Release,
            );
        })
        .ok_or_else(oom)?
    };
    visitor.join();
    check!(ran.load(Ordering::Acquire), "the program did not run");
    let held = kestrel_mem::report().uncommitted_frames();
    check!(held < before, "the address space uses no frames");

    drop(visitor);
    drop(vm);
    let after = kestrel_mem::report().uncommitted_frames();
    check!(
        after == before,
        "{} frames are still held after the last handle was dropped",
        before as isize - after as isize
    );
    Ok(())
}
