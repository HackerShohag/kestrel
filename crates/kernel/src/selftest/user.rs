// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests that run code in user mode.
//!
//! The user program is machine code assembled by hand from this source
//! (GNU `as`, Intel syntax). The offsets of its labels are the constants
//! below.
//!
//! ```text
//! start:      mov eax, 1
//!             mov edi, 0x1234
//!             mov esi, 0x5678
//!             syscall
//!             mov rdi, rax
//!             mov eax, 2
//!             syscall
//!             movabs rax, 0x1122334455667788
//!             push rax
//!             pop rdi
//!             mov eax, 3
//!             syscall
//!             movq xmm0, rdi
//!             pxor xmm1, xmm1
//!             paddq xmm1, xmm0
//!             movq rdi, xmm1
//!             mov eax, 4
//!             syscall
//! fault:      mov rax, [0x7000000]
//! halt:       hlt
//!             mov eax, 5
//!             syscall
//! spin:       jmp spin
//!             .balign 16
//! fpu_start:  movq xmm0, rdi
//! fpu_spin:   jmp fpu_spin
//! fpu_report: movq rdi, xmm0
//!             mov eax, 6
//!             syscall
//!             jmp $
//!             .balign 16
//! touch:      mov rax, [0x7000000]
//!             jmp touch
//! ```

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::arch::user::{ReturnReason, UserContext};
use kestrel_core::cpu;
use kestrel_core::mm::PAGE_SIZE;
use kestrel_core::mm::vm::{self, UFrame, USER_END, VmError, VmPerms, VmSpace};
use kestrel_core::task::Task;

use super::wait_until;

#[rustfmt::skip]
const PROGRAM: [u8; 138] = [
    0xB8, 0x01, 0x00, 0x00, 0x00, 0xBF, 0x34, 0x12, 0x00, 0x00, 0xBE, 0x78,
    0x56, 0x00, 0x00, 0x0F, 0x05, 0x48, 0x89, 0xC7, 0xB8, 0x02, 0x00, 0x00,
    0x00, 0x0F, 0x05, 0x48, 0xB8, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22,
    0x11, 0x50, 0x5F, 0xB8, 0x03, 0x00, 0x00, 0x00, 0x0F, 0x05, 0x66, 0x48,
    0x0F, 0x6E, 0xC7, 0x66, 0x0F, 0xEF, 0xC9, 0x66, 0x0F, 0xD4, 0xC8, 0x66,
    0x48, 0x0F, 0x7E, 0xCF, 0xB8, 0x04, 0x00, 0x00, 0x00, 0x0F, 0x05, 0x48,
    0x8B, 0x04, 0x25, 0x00, 0x00, 0x00, 0x07, 0xF4, 0xB8, 0x05, 0x00, 0x00,
    0x00, 0x0F, 0x05, 0xEB, 0xFE, 0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00,
    0x66, 0x48, 0x0F, 0x6E, 0xC7, 0xEB, 0xFE, 0x66, 0x48, 0x0F, 0x7E, 0xC7,
    0xB8, 0x06, 0x00, 0x00, 0x00, 0x0F, 0x05, 0xEB, 0xFE, 0x66, 0x66, 0x2E,
    0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00, 0x48, 0x8B, 0x04, 0x25,
    0x00, 0x00, 0x00, 0x07, 0xEB, 0xF6,
];

const FAULT: u64 = 0x47;
const HALT: u64 = 0x4F;
const SPIN: u64 = 0x57;
const FPU_START: u64 = 0x60;
const FPU_REPORT: u64 = 0x67;
const TOUCH: u64 = 0x80;

/// Where the program is mapped.
const CODE: u64 = 0x40_0000;
/// Top of the one-page user stack.
const STACK_TOP: u64 = 0x80_0000;
/// The address the program reads at `fault` and `touch`.
const DATA: usize = 0x700_0000;

const PAGE_FAULT: u8 = 14;
const GENERAL_PROTECTION: u8 = 13;
/// Page-fault error code of a user-mode read of a page that is not present.
const USER_READ_NOT_PRESENT: u64 = 0b100;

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
    context.rip = CODE + entry;
    context.rsp = STACK_TOP;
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
    check!(
        (context.rax, context.rdi, context.rsi) == (1, 0x1234, 0x5678),
        "syscall 1 arrived as rax={:#x} rdi={:#x} rsi={:#x}",
        context.rax,
        context.rdi,
        context.rsi
    );
    context.rax = 0xABCD;

    // The program passes the return value back.
    let reason = run(&mut context, &vm);
    check!(
        reason == ReturnReason::Syscall && context.rax == 2,
        "second return was {:?}",
        reason
    );
    check!(
        context.rdi == 0xABCD,
        "the return value came back as {:#x}",
        context.rdi
    );

    // Push and pop: the user stack works, and the kernel can read it.
    let reason = run(&mut context, &vm);
    check!(
        reason == ReturnReason::Syscall && context.rax == 3,
        "third return was {:?}",
        reason
    );
    check!(
        context.rdi == 0x1122_3344_5566_7788,
        "the popped value is {:#x}",
        context.rdi
    );
    check!(
        context.rsp == STACK_TOP,
        "the stack pointer is {:#x}",
        context.rsp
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
        reason == ReturnReason::Syscall && context.rax == 4,
        "fourth return was {:?}",
        reason
    );
    check!(
        context.rdi == 0x1122_3344_5566_7788,
        "the vector registers returned {:#x}",
        context.rdi
    );

    // A read of an unmapped page is reported with its address.
    let reason = run(&mut context, &vm);
    let expected = ReturnReason::Exception {
        vector: PAGE_FAULT,
        error_code: USER_READ_NOT_PRESENT,
        fault_address: DATA,
    };
    check!(reason == expected, "the unmapped read gave {:?}", reason);
    check!(
        context.rip == CODE + FAULT,
        "the fault is reported at {:#x}",
        context.rip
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
        matches!(
            reason,
            ReturnReason::Exception {
                vector: GENERAL_PROTECTION,
                ..
            }
        ),
        "`hlt` in user mode gave {:?}",
        reason
    );
    check!(
        context.rip == CODE + HALT,
        "the fault is reported at {:#x}",
        context.rip
    );
    check!(
        context.rax == 0xFEED_F00D,
        "the demand-mapped page read as {:#x}",
        context.rax
    );
    context.rip += 1;

    let reason = run(&mut context, &vm);
    check!(
        reason == ReturnReason::Syscall && context.rax == 5,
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
        context.rip == CODE + SPIN,
        "interrupted at {:#x}",
        context.rip
    );

    // Unmapping takes effect at once.
    vm.unmap(DATA)
        .map_err(|e| alloc::format!("unmapping: {e:?}"))?;
    context.rip = CODE + FAULT;
    let reason = run(&mut context, &vm);
    check!(
        reason == expected,
        "after unmapping, the read gave {:?}",
        reason
    );

    vm::leave_user_space();
    Ok(())
}

pub fn hostile_requests_are_refused() -> Result<(), String> {
    let vm = address_space()?;
    let refused = |context: &mut UserContext| {
        matches!(
            context.execute(&vm),
            ReturnReason::Exception {
                vector: GENERAL_PROTECTION,
                ..
            }
        )
    };

    // Contexts the CPU must never be asked to enter.
    let mut kernel_rip = context(0);
    kernel_rip.rip = hostile_requests_are_refused as *const () as u64;
    check!(
        refused(&mut kernel_rip),
        "a kernel instruction pointer was accepted"
    );
    let mut bad_rip = context(0);
    bad_rip.rip = 0x0000_8000_0000_0000;
    check!(
        refused(&mut bad_rip),
        "a non-canonical instruction pointer was accepted"
    );
    let mut bad_rsp = context(0);
    bad_rsp.rsp = 0x8000_0000_0000_0000;
    check!(
        refused(&mut bad_rsp),
        "a non-canonical stack pointer was accepted"
    );
    let mut bad_fs = context(0);
    bad_fs.fs_base = 0x0000_8000_0000_0000;
    check!(refused(&mut bad_fs), "a non-canonical FS base was accepted");

    // Privileged flag bits are dropped: with the I/O privilege level a
    // program could mask interrupts.
    let mut flags = context(0);
    flags.rflags = 0x3000;
    let _ = run(&mut flags, &vm);
    check!(
        flags.rflags & 0x3000 == 0,
        "IOPL survived: rflags={:#x}",
        flags.rflags
    );
    check!(flags.rflags & 0x200 != 0, "interrupts are off in user mode");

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
            context.rdi = value;
            let mut interrupts = 0;
            let ok = loop {
                match context.execute(&vm) {
                    ReturnReason::Interrupted => {
                        interrupts += 1;
                        if interrupts == INTERRUPTS {
                            context.rip = CODE + FPU_REPORT;
                        }
                    }
                    ReturnReason::Syscall => break context.rax == 6 && context.rdi == value,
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
                    ReturnReason::Exception {
                        vector: PAGE_FAULT,
                        fault_address,
                        ..
                    } => {
                        fault.store(fault_address as u64, Ordering::Relaxed);
                        break;
                    }
                    _ => break,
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
                    ReturnReason::Exception { fault_address, .. } => {
                        fault.store(fault_address as u64, Ordering::Relaxed);
                        break;
                    }
                    ReturnReason::Syscall => break,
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
