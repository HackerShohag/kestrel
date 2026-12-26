// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tier 2: a domain in an address space of its own, at user privilege.
//!
//! A language domain (Tier 0) is as safe as the safe Rust it is written
//! in. Code that cannot be trusted that far (a driver still being
//! translated from C, experimental code, anything with `unsafe` in it)
//! runs in Tier 2 instead: as a program of its own, built separately,
//! loaded into a [`VmSpace`] and run in user mode. The MMU keeps it out of
//! the kernel's memory; any exception it takes ends it, and a restart
//! loads it afresh. A crossing costs a switch to user mode and back.
//!
//! The program serves requests through system calls:
//!
//! | Number | System call | Arguments | Returns |
//! | --- | --- | --- | --- |
//! | 1 | `RECEIVE` | the reply to the last request (4 words) | the next request (4 words) |
//! | 2 | `LOG` | address and length of a message | 0 |
//! | 3 | `EXIT` | a code | (the program ends) |
//!
//! Bulk data goes through the mailbox: a page mapped at [`MAILBOX`] in the
//! program, which the kernel fills before a request and reads after it.
//! The system call number and arguments travel in the registers the
//! architecture uses for them (`rax`, `rdi`, `rsi`, `rdx`, `r10` on
//! x86-64; `x8`, `x0` to `x3` on AArch64). Every other register keeps its
//! value across a system call.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use kestrel_core::arch::user::{ReturnReason, UserContext};
use kestrel_core::mm::vm::{self, UFrame, VmPerms, VmSpace};
use kestrel_core::mm::{PAGE_SIZE, in_kernel_heap};
use kestrel_core::recover::{AbortToken, Fault};
use kestrel_core::sync::{Mutex, SpinLock};
use kestrel_core::time;

use crate::DomainError;

/// Where the mailbox is mapped in the program.
pub const MAILBOX: usize = 0x1000_0000;
/// The top of the program's stack.
pub const STACK_TOP: usize = 0x2000_0000;
const STACK_PAGES: usize = 4;
/// The lowest address a program may be loaded at: the first pages stay
/// unmapped, so that a null pointer faults.
const LOWEST: usize = 0x1_0000;

pub const RECEIVE: u64 = 1;
pub const LOG: u64 = 2;
pub const EXIT: u64 = 3;

/// The ELF machine number of the architecture the kernel runs on.
const MACHINE: u16 = if cfg!(target_arch = "aarch64") {
    183
} else {
    62
};

/// A program, loaded and running.
struct Process {
    vm: VmSpace,
    context: UserContext,
    mailbox: UFrame,
}

fn field<const N: usize>(image: &[u8], offset: usize) -> Result<[u8; N], String> {
    image
        .get(offset..offset + N)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| String::from("the image is truncated"))
}

fn word(image: &[u8], offset: usize) -> Result<usize, String> {
    Ok(u64::from_le_bytes(field(image, offset)?) as usize)
}

/// Load the ELF image `image` into a new address space, with a stack and
/// the mailbox, and return the program ready to start.
fn load(image: &[u8]) -> Result<Process, String> {
    if image.get(..6) != Some(b"\x7fELF\x02\x01") {
        return Err(String::from("not a 64-bit little-endian ELF image"));
    }
    if u16::from_le_bytes(field(image, 18)?) != MACHINE {
        return Err(String::from("an image for another architecture"));
    }
    let entry = word(image, 24)?;
    let table = word(image, 32)?;
    let entry_size = u16::from_le_bytes(field(image, 54)?) as usize;
    let count = u16::from_le_bytes(field(image, 56)?) as usize;

    let mut pages: BTreeMap<usize, (UFrame, VmPerms)> = BTreeMap::new();
    for index in 0..count {
        let header = table + index * entry_size;
        if u32::from_le_bytes(field(image, header)?) != 1 {
            continue;
        }
        let flags = u32::from_le_bytes(field(image, header + 4)?);
        let (offset, address) = (word(image, header + 8)?, word(image, header + 16)?);
        let (file_size, memory_size) = (word(image, header + 32)?, word(image, header + 40)?);
        let end = address
            .checked_add(memory_size)
            .filter(|&end| address >= LOWEST && end <= MAILBOX && file_size <= memory_size)
            .ok_or("a segment lies outside the program's part of the address space")?;
        let bytes = image
            .get(offset..offset.saturating_add(file_size))
            .ok_or("a segment lies outside the image")?;
        let (execute, write) = (flags & 1 != 0, flags & 2 != 0);
        let perms = match (execute, write) {
            (true, true) => return Err(String::from("a segment is writable and executable")),
            (true, false) => VmPerms::READ_EXECUTE,
            (false, true) => VmPerms::READ_WRITE,
            (false, false) => VmPerms::READ,
        };
        let mut page = address & !(PAGE_SIZE - 1);
        while page < end {
            if let Some((_, existing)) = pages.get(&page) {
                if *existing != perms {
                    return Err(String::from("two segments share a page"));
                }
            } else {
                let frame = UFrame::alloc_zeroed().ok_or("out of memory")?;
                pages.insert(page, (frame, perms));
            }
            page += PAGE_SIZE;
        }
        // Copy what the file holds, page by page; the rest stays zero.
        let mut copied = 0;
        while copied < bytes.len() {
            let at = address + copied;
            let (page, within) = (at & !(PAGE_SIZE - 1), at % PAGE_SIZE);
            let length = (PAGE_SIZE - within).min(bytes.len() - copied);
            let (frame, _) = &pages[&page];
            frame
                .write_bytes(within, &bytes[copied..copied + length])
                .map_err(|e| alloc::format!("{e:?}"))?;
            copied += length;
        }
    }
    if !pages.contains_key(&(entry & !(PAGE_SIZE - 1))) {
        return Err(String::from("the entry point is not in the program"));
    }

    let vm = VmSpace::new().ok_or("out of memory")?;
    let map = |vm: &VmSpace, address: usize, frame: UFrame, perms: VmPerms| {
        vm.map(address, frame, perms)
            .map_err(|e| alloc::format!("mapping {address:#x}: {e:?}"))
    };
    for (page, (frame, perms)) in pages {
        map(&vm, page, frame, perms)?;
    }
    for page in 1..=STACK_PAGES {
        let frame = UFrame::alloc_zeroed().ok_or("out of memory")?;
        map(
            &vm,
            STACK_TOP - page * PAGE_SIZE,
            frame,
            VmPerms::READ_WRITE,
        )?;
    }
    let mailbox = UFrame::alloc_zeroed().ok_or("out of memory")?;
    map(&vm, MAILBOX, mailbox.clone(), VmPerms::READ_WRITE)?;

    let mut context = UserContext::new();
    context.set_pc(entry as u64);
    context.set_stack_pointer(STACK_TOP as u64);
    Ok(Process {
        vm,
        context,
        mailbox,
    })
}

/// A domain that runs as a program at user privilege.
pub struct Tier2 {
    name: String,
    image: &'static [u8],
    /// The running program. Taken by a call for its whole length.
    process: Mutex<Option<Process>>,
    alive: AtomicBool,
    generation: AtomicU64,
    faults: AtomicU64,
    last_fault: SpinLock<Option<String>>,
    /// The call running, and when it began, later by what the kernel spent
    /// on it since: what a supervisor stops.
    running: SpinLock<Option<(AbortToken, Duration)>>,
    pub(crate) supervised: AtomicBool,
}

impl Tier2 {
    /// Load `image` (a static ELF executable built for the kernel's
    /// architecture and linked for user addresses below [`MAILBOX`]) and
    /// run it until it is ready for its first request.
    pub fn start(name: &str, image: &'static [u8]) -> Result<Arc<Tier2>, DomainError> {
        let domain = in_kernel_heap(|| {
            Arc::new(Tier2 {
                name: String::from(name),
                image,
                process: Mutex::new(None),
                alive: AtomicBool::new(false),
                generation: AtomicU64::new(0),
                faults: AtomicU64::new(0),
                last_fault: SpinLock::new(None),
                running: SpinLock::new(None),
                supervised: AtomicBool::new(false),
            })
        });
        domain.launch(&mut domain.process.lock())?;
        Ok(domain)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn fault_count(&self) -> u64 {
        self.faults.load(Ordering::Acquire)
    }

    pub fn last_fault(&self) -> Option<String> {
        self.last_fault.lock().clone()
    }

    /// Load the program and run it until its first `RECEIVE`.
    fn launch(&self, slot: &mut Option<Process>) -> Result<(), DomainError> {
        let mut process = load(self.image).map_err(|error| self.failed(&error))?;
        self.run(&mut process)
            .map_err(|error| self.failed(&error))?;
        *slot = Some(process);
        self.alive.store(true, Ordering::Release);
        Ok(())
    }

    /// Record a fault and make the error for it.
    fn failed(&self, message: &str) -> DomainError {
        self.alive.store(false, Ordering::Release);
        self.faults.fetch_add(1, Ordering::AcqRel);
        let message = in_kernel_heap(|| alloc::format!("{}: {message}", self.name));
        let fault = Fault::new(&message);
        *self.last_fault.lock() = Some(message);
        DomainError::Fault(fault)
    }

    /// Send the request `words`, with `data` in the mailbox, and return the
    /// reply and the mailbox's first `data.len()` bytes afterwards. A
    /// program that takes an exception, exits or is stopped is gone; it
    /// answers `Dead` until restarted. More than a page of data is
    /// `Refused`.
    pub fn call(&self, words: [u64; 4], data: &[u8]) -> Result<([u64; 4], Vec<u8>), DomainError> {
        // The caller's mistake, not the program's: it stays as it is.
        if data.len() > PAGE_SIZE {
            return Err(DomainError::Refused("more data than the mailbox holds"));
        }
        let mut slot = self.process.lock();
        let mut process = slot.take().ok_or(DomainError::Dead)?;
        let _ = process.mailbox.write_bytes(0, data);
        // The request replaces the first four argument registers; the
        // others keep what the program had in them, as for any system
        // call.
        let mut arguments = process.context.syscall_arguments();
        arguments[..4].copy_from_slice(&words);
        process.context.set_syscall_arguments(arguments);
        match self.run(&mut process) {
            Ok(reply) => {
                let mut back = alloc::vec![0; data.len()];
                let _ = process.mailbox.read_bytes(0, &mut back);
                *slot = Some(process);
                Ok((reply, back))
            }
            // The program's address space goes with `process`.
            Err(error) => Err(self.failed(&error)),
        }
    }

    /// Run the program until it asks for the next request, and return the
    /// reply it gave with that.
    fn run(&self, process: &mut Process) -> Result<[u64; 4], String> {
        let token = AbortToken::new();
        let counted = |started| {
            in_kernel_heap(|| *self.running.lock() = Some((token.clone(), started)));
        };
        let mut started = time::now();
        counted(started);
        let outcome = loop {
            match process.context.execute(&process.vm) {
                ReturnReason::Syscall => {
                    let arguments = process.context.syscall_arguments();
                    match process.context.syscall_number() {
                        RECEIVE => {
                            break Ok([arguments[0], arguments[1], arguments[2], arguments[3]]);
                        }
                        LOG => {
                            // The kernel's time, not the program's: a
                            // console may take longer than its deadline.
                            let since = time::now();
                            *self.running.lock() = None;
                            let length = (arguments[1] as usize).min(256);
                            let mut text = alloc::vec![0; length];
                            let shown =
                                match process.vm.read_bytes(arguments[0] as usize, &mut text) {
                                    Ok(()) => String::from_utf8_lossy(&text).into_owned(),
                                    Err(_) => String::from("(a message at a bad address)"),
                                };
                            kestrel_core::info!("[{}] {}", self.name, shown);
                            process.context.set_syscall_result(0);
                            started += time::now().saturating_sub(since);
                            counted(started);
                        }
                        EXIT => {
                            break Err(alloc::format!(
                                "the program exited with code {:#x}",
                                arguments[0]
                            ));
                        }
                        _ => process.context.set_syscall_result(u64::MAX),
                    }
                }
                ReturnReason::Interrupted => {
                    if token.is_requested() {
                        break Err(String::from(
                            "stopped from outside: it ran past its deadline",
                        ));
                    }
                }
                exception => {
                    break Err(alloc::format!(
                        "{exception:?} at {:#x}",
                        process.context.pc()
                    ));
                }
            }
        };
        *self.running.lock() = None;
        // The CPU lets go of the program's address space, so that it is
        // freed as soon as the program is.
        vm::leave_user_space();
        outcome
    }

    /// Load the program afresh. What the old one held is gone.
    pub fn restart(&self) -> Result<u64, DomainError> {
        let mut slot = self.process.lock();
        *slot = None;
        self.launch(&mut slot)?;
        Ok(self.generation.fetch_add(1, Ordering::AcqRel) + 1)
    }

    /// Stop the call that has been running for longer than `deadline`.
    /// Returns how many were stopped (0 or 1).
    pub fn stop_overdue(&self, deadline: Duration) -> usize {
        let running = self.running.lock().clone();
        match running {
            Some((token, started))
                if time::now().saturating_sub(started) > deadline && !token.is_requested() =>
            {
                token.abort();
                1
            }
            _ => 0,
        }
    }
}
