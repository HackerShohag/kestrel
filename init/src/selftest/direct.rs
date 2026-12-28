// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests of direct I/O: devices that read and write a program's own
//! pages. QEMU's `edu` device plays the device where the IOMMU matters;
//! what `fork` and copy-on-write do to such pages is tested without one.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use kestrel_core::dma::{self, DmaSpace};
use kestrel_core::io::IoError;
use kestrel_core::mm::PAGE_SIZE;
use kestrel_core::mm::pinned::PinnedPages;
use kestrel_core::mm::vm::{UFrame, VmPerms};
use kestrel_core::pci::PciFunction;
use kestrel_core::sync::Mutex;
use kestrel_linux::file::{FileTable, Files, MemoryDevice, open_device};
use kestrel_linux::io;
use kestrel_linux::kq::Op;
use kestrel_linux::memory::{Memory, Protection};
use kestrel_linux::process::Exit;
use kestrel_vfs::Errno;

use super::pci::{copy, edu, find_edu, no_iommu};
use super::{busybox, wait_until};

/// Where the test's program has its memory.
const START: u64 = 0x40_0000;
const PAGE: u64 = PAGE_SIZE as u64;

fn refused(what: &'static str) -> impl Fn(Errno) -> String {
    move |error| alloc::format!("{what}: {error:?}")
}

/// A program's memory: `pages` pages at [`START`] full of `byte`.
fn program(pages: u64, byte: u8) -> Result<Memory, String> {
    let mut memory = Memory::new().map_err(refused("an address space"))?;
    memory
        .add(
            START,
            START + pages * PAGE,
            Protection::of(VmPerms::READ_WRITE),
        )
        .map_err(refused("a region"))?;
    memory
        .write(START, &alloc::vec![byte; (pages * PAGE) as usize])
        .map_err(refused("filling it"))?;
    Ok(memory)
}

fn bytes(memory: &mut Memory, at: u64, len: usize) -> Result<Vec<u8>, String> {
    let mut bytes = alloc::vec![0; len];
    memory.read(at, &mut bytes).map_err(refused("reading"))?;
    Ok(bytes)
}

/// A device reaches the pages it was given, wherever the bytes start in
/// them, as it was allowed to, and only until the mapping goes; the pages
/// last as long, whatever the program does.
pub fn a_device_moves_a_programs_pages() -> Result<(), String> {
    let error = |what: &'static str| move |error: IoError| alloc::format!("{what}: {error:?}");
    if !dma::available() {
        return no_iommu();
    }
    let mut memory = program(4, 0x11)?;
    let space = DmaSpace::new().map_err(error("a DMA space"))?;
    let len = PAGE_SIZE;
    // Across the border of two pages.
    let to = START + PAGE + 512;
    let pages = memory.pin(to, len, true).map_err(refused("pinning"))?;
    if !dma::coherent() {
        check!(
            space.map(&pages, 512, len, true).err() == Some(IoError::Unsupported),
            "a device that does not snoop the caches got a program's pages"
        );
        return Ok(());
    }
    let to_read = memory
        .pin(START, len, false)
        .map_err(refused("pinning to read"))?;
    check!(
        space.map(&to_read, 0, len, true).err() == Some(IoError::BadRange),
        "pages held for reading were mapped to be written"
    );
    check!(
        space.map(&pages, 512, 2 * len, true).err() == Some(IoError::BadRange),
        "more was mapped than is held"
    );
    let target = space
        .map(&pages, 512, len, true)
        .map_err(error("mapping the pages"))?;
    let source = space
        .map(&to_read, 0, len, false)
        .map_err(error("mapping pages to read"))?;
    // Never used by the device: QEMU's VT-d applies the permissions of a
    // translation it has cached without recording a fault.
    let untouched = space
        .map(&to_read, 0, len, false)
        .map_err(error("mapping them once more"))?;
    drop((pages, to_read));

    let Some(info) = find_edu() else {
        return Ok(());
    };
    let function = PciFunction::claim(info.address).map_err(error("claiming the device"))?;
    space
        .attach(&function)
        .map_err(error("attaching the device"))?;
    function
        .set_bus_master(true)
        .map_err(error("bus mastering"))?;
    let registers = function.bar(0).map_err(error("BAR 0"))?;
    let requester = info.address.requester_id();
    let blocked = || {
        wait_until(Duration::from_secs(1), || {
            !dma::faults_of(requester).is_empty()
        })
    };
    let _ = dma::faults_of(requester);

    // From the program's memory to the device and back to another place.
    let pattern: Vec<u8> = (0..len).map(|index| (index * 7 % 251) as u8).collect();
    memory.write(START, &pattern).map_err(refused("writing"))?;
    check!(
        copy(&registers, source.io_address(), edu::BUFFER, PAGE, false)
            && copy(&registers, edu::BUFFER, target.io_address(), PAGE, true),
        "the device did not finish copying"
    );
    check!(
        bytes(&mut memory, to, len)? == pattern,
        "the program does not see what the device wrote"
    );
    check!(
        bytes(&mut memory, START + PAGE, 512)? == [0x11; 512]
            && bytes(&mut memory, to + PAGE, 512)? == [0x11; 512],
        "the device wrote beside what it was given"
    );

    // What it may read it may not write.
    check!(
        copy(&registers, edu::BUFFER, untouched.io_address(), PAGE, true) && blocked(),
        "a write to pages mapped for reading was not reported"
    );
    // The device's buffer holds the pattern: something else must be in the
    // pages to tell whether it wrote them.
    memory
        .write(START, &alloc::vec![0x22; len])
        .map_err(refused("writing"))?;
    check!(
        copy(&registers, edu::BUFFER, untouched.io_address(), PAGE, true)
            && copy(&registers, edu::BUFFER, source.io_address(), PAGE, true),
        "the device did not finish"
    );
    check!(
        bytes(&mut memory, START, len)? == [0x22; PAGE_SIZE],
        "pages mapped for reading were written"
    );

    // The program unmaps the pages and gets others there: the device still
    // has the old ones, and nobody else does.
    memory
        .add(
            START + PAGE,
            START + 3 * PAGE,
            Protection::of(VmPerms::READ_WRITE),
        )
        .map_err(refused("mapping anew"))?;
    check!(
        copy(&registers, edu::BUFFER, target.io_address(), PAGE, true),
        "the device did not finish"
    );
    check!(
        bytes(&mut memory, to, len)? == alloc::vec![0; len],
        "the device wrote pages it was not given"
    );
    let mut old = alloc::vec![0; len];
    target.read(0, &mut old);
    check!(old == pattern, "the pages went while the device had them");

    // And after the mapping is gone it reaches nothing.
    let pages = memory.pin(to, len, true).map_err(refused("pinning"))?;
    let again = space
        .map(&pages, 512, len, true)
        .map_err(error("mapping the new pages"))?;
    drop(pages);
    let stale = again.io_address();
    drop(again);
    check!(
        copy(&registers, edu::BUFFER, stale, PAGE, true) && blocked(),
        "a write to pages no longer mapped was not reported"
    );
    check!(
        bytes(&mut memory, to, len)? == alloc::vec![0; len],
        "the device wrote pages after their mapping was gone"
    );
    Ok(())
}

/// A number of 2, 4 or 8 bytes that is written to memory shared with a device
/// or a program is there whole or not at all, and is read as it was at one
/// moment: a ring's index of which the device sees one byte sends it off to
/// entries that nobody filled in.
pub fn numbers_are_never_seen_half_written() -> Result<(), String> {
    if kestrel_core::cpu::online_count() < 2 {
        kestrel_core::kprintln!("        (one CPU; not exercised)");
        return Ok(());
    }
    type Access = Arc<dyn Fn(&mut [u8]) + Send + Sync>;
    let frame = UFrame::alloc_zeroed().ok_or("out of memory")?;
    let (reads, writes) = (frame.clone(), frame.clone());
    let program_reads: Access = Arc::new(move |bytes| reads.read_bytes(64, bytes).unwrap());
    let program_writes: Access = Arc::new(move |bytes| writes.write_bytes(64, bytes).unwrap());
    let mut ways = alloc::vec![(
        "a program's memory",
        program_writes.clone(),
        program_reads.clone()
    )];
    // The same page as memory for DMA: a device, unlike another CPU, does
    // not wait for the lock of the handle.
    let space = DmaSpace::new().ok();
    if let Some(space) = &space
        && let Ok(buffer) = space.map(
            &PinnedPages::new(alloc::vec![frame.clone()], true),
            0,
            PAGE_SIZE,
            true,
        )
    {
        let buffer = Arc::new(buffer);
        let other = buffer.clone();
        ways.push((
            "a write for a device",
            Arc::new(move |bytes| buffer.write(64, bytes)),
            program_reads,
        ));
        ways.push((
            "a read of what a device writes",
            program_writes,
            Arc::new(move |bytes| other.read(64, bytes)),
        ));
    }
    for (what, write, read) in ways {
        for size in [2, 4, 8] {
            let stop = Arc::new(AtomicBool::new(false));
            let (write, stopped) = (write.clone(), stop.clone());
            write(&mut [0; 8]);
            let writer = kestrel_sched::spawn_on(1, "writer", move || {
                while !stopped.load(Ordering::Relaxed) {
                    write(&mut [0xFF; 8][..size]);
                    write(&mut [0; 8][..size]);
                }
            })
            .ok_or("out of memory")?;
            let (read, stopped) = (read.clone(), stop.clone());
            let torn = Arc::new(AtomicU64::new(0));
            let found = torn.clone();
            let reader = kestrel_sched::spawn_on(0, "reader", move || {
                while !stopped.load(Ordering::Relaxed) {
                    let mut bytes = [0; 8];
                    read(&mut bytes[..size]);
                    if bytes[..size].iter().any(|&byte| byte != bytes[0]) {
                        found.store(u64::from_ne_bytes(bytes), Ordering::Relaxed);
                    }
                }
            });
            if reader.is_some() {
                kestrel_sched::sleep(Duration::from_millis(30));
            }
            stop.store(true, Ordering::Relaxed);
            writer.join();
            reader.ok_or("out of memory")?.join();
            let torn = torn.load(Ordering::Relaxed);
            check!(torn == 0, "{what}: {size} bytes were seen as {torn:#x}");
        }
    }
    Ok(())
}

/// The program gets what a device writes to its pages, whatever happens to
/// its address space meanwhile, and a child of `fork` does not.
pub fn fork_leaves_a_devices_pages_alone() -> Result<(), String> {
    let mut memory = program(2, 1)?;
    // Shared copy-on-write from an earlier `fork` when the I/O starts.
    let mut elder = memory.duplicate().map_err(refused("a fork"))?;
    let pages = memory
        .pin(START, 2 * PAGE_SIZE, true)
        .map_err(refused("pinning"))?;
    let mut child = memory
        .duplicate()
        .map_err(refused("a fork during the I/O"))?;
    // The program writes beside what the device writes: with a copy of the
    // page it would miss the rest.
    memory
        .write(START + 100, &[2])
        .map_err(refused("writing"))?;
    child
        .write(START + 200, &[3])
        .map_err(refused("the child writing"))?;
    pages.write(0, &[9; 50]);
    check!(
        bytes(&mut memory, START, 50)? == [9; 50] && bytes(&mut memory, START + 100, 1)? == [2],
        "the program missed what the device wrote after a fork"
    );
    // The same when the page was read-only for a while.
    memory
        .protect(START, PAGE, Protection::from_bits(1))
        .map_err(refused("mprotect"))?;
    memory
        .protect(START, PAGE, Protection::from_bits(3))
        .map_err(refused("mprotect back"))?;
    memory
        .write(START + 101, &[4])
        .map_err(refused("writing"))?;
    // A debugger's way in.
    memory
        .fill(START + 102, &[5])
        .map_err(refused("filling in"))?;
    pages.write(PAGE_SIZE - 10, &[8; 20]);
    check!(
        bytes(&mut memory, START + PAGE - 10, 20)? == [8; 20]
            && bytes(&mut memory, START + 100, 3)? == [2, 4, 5],
        "the program missed what the device wrote after mprotect"
    );
    check!(
        bytes(&mut child, START, 100)? == [1; 100]
            && bytes(&mut child, START + PAGE - 10, 20)? == [1; 20]
            && bytes(&mut elder, START, 2 * PAGE_SIZE)? == alloc::vec![1; 2 * PAGE_SIZE],
        "a child sees what a device wrote for its parent"
    );
    drop(pages);

    // Afterwards the pages are like any others.
    let mut late = memory.duplicate().map_err(refused("a fork after it"))?;
    memory.write(START, &[6]).map_err(refused("writing"))?;
    check!(
        bytes(&mut late, START, 1)? == [9] && bytes(&mut memory, START, 1)? == [6],
        "copy-on-write does not work after the I/O"
    );

    // Only what the program may write itself, and only what is there.
    check!(
        memory.pin(START + PAGE, 2 * PAGE_SIZE, true).err() == Some(Errno::EFAULT),
        "memory the program does not have was pinned"
    );
    memory
        .protect(START, PAGE, Protection::from_bits(1))
        .map_err(refused("mprotect"))?;
    check!(
        memory.pin(START, 10, true).err() == Some(Errno::EFAULT)
            && memory.pin(START, 10, false).is_ok(),
        "read-only memory was pinned for a device to write, or not for one to read"
    );
    // Memory never touched has pages by the time a device gets it.
    let mut fresh = Memory::new().map_err(refused("an address space"))?;
    fresh
        .add(START, START + 3 * PAGE, Protection::of(VmPerms::READ_WRITE))
        .map_err(refused("a region"))?;
    let pages = fresh
        .pin(START + 512, PAGE_SIZE, true)
        .map_err(refused("pinning fresh memory"))?;
    pages.write(512, &[7; PAGE_SIZE]);
    check!(
        pages.len() == 2 * PAGE_SIZE
            && bytes(&mut fresh, START + 512, PAGE_SIZE)? == [7; PAGE_SIZE],
        "fresh memory missed what a device wrote"
    );
    Ok(())
}

/// The last 1 MiB of the disk, which `xtask` leaves free, is written and
/// read back 1 MiB at a time. The second read starts in the middle of a
/// block, so it is copied.
const SCRIPT: &str = "cd /tmp && head -c 1048576 /bin/busybox > d1 && \
                      dd if=d1 of=/dev/vda bs=1048576 seek=64 conv=notrunc 2>/dev/null && sync && \
                      dd if=/dev/vda of=d2 bs=1048576 skip=64 2>/dev/null && cmp d1 d2 && echo same; \
                      tail -c +513 d1 > d3; \
                      dd if=/dev/vda bs=1048064 count=1 skip=67109376 iflag=skip_bytes 2>/dev/null \
                      | cmp - d3 && echo same; rm d1 d2 d3; exit 5";

/// A mapping whose pages are in two tables of the IOMMU's, which each hold
/// 512: the device reaches the pages at both ends, and none once it is gone.
pub fn a_mapping_spans_two_tables() -> Result<(), String> {
    let error = |what: &'static str| move |error: IoError| alloc::format!("{what}: {error:?}");
    if !dma::available() {
        return no_iommu();
    }
    if !dma::coherent() {
        return Ok(());
    }
    let Some(info) = find_edu() else {
        return Ok(());
    };
    const PAGES: u64 = (dma::MAX_BUFFER / PAGE_SIZE) as u64;
    const TABLE: u64 = 512 * PAGE;
    let mut memory = program(PAGES, 0x11)?;
    let space = DmaSpace::new().map_err(error("a DMA space"))?;
    let pages = memory
        .pin(START, dma::MAX_BUFFER, true)
        .map_err(refused("pinning"))?;
    // The same pages at one IO address after the other, up to one that has
    // the border inside.
    let mut mappings = Vec::new();
    let across = loop {
        let mapping = space
            .map(&pages, 0, dma::MAX_BUFFER, true)
            .map_err(error("mapping the pages"))?;
        let first = mapping.io_address();
        if first / TABLE != (first + dma::MAX_BUFFER as u64 - 1) / TABLE {
            break mapping;
        }
        check!(mappings.len() < 8, "no mapping crosses into another table");
        mappings.push(mapping);
    };
    let function = PciFunction::claim(info.address).map_err(error("claiming the device"))?;
    space
        .attach(&function)
        .map_err(error("attaching the device"))?;
    function
        .set_bus_master(true)
        .map_err(error("bus mastering"))?;
    let registers = function.bar(0).map_err(error("BAR 0"))?;
    let requester = info.address.requester_id();
    let _ = dma::faults_of(requester);

    let first = across.io_address();
    let border = (first / TABLE + 1) * TABLE - first;
    let places = [0, border - PAGE, border, (PAGES - 1) * PAGE];
    for (turn, at) in places.into_iter().enumerate() {
        let byte = 0x40 + turn as u8;
        memory
            .write(START + at, &alloc::vec![byte; PAGE_SIZE])
            .map_err(refused("writing"))?;
        // To the device and back to the next page of the four.
        let to = places[(turn + 1) % places.len()];
        check!(
            copy(&registers, first + at, edu::BUFFER, PAGE, false)
                && copy(&registers, edu::BUFFER, first + to, PAGE, true),
            "the device did not finish copying"
        );
        check!(
            bytes(&mut memory, START + to, PAGE_SIZE)? == alloc::vec![byte; PAGE_SIZE],
            "page {} did not get to page {}",
            at / PAGE,
            to / PAGE
        );
    }
    check!(
        dma::faults_of(requester).is_empty(),
        "the device was kept from pages it was given"
    );
    drop(across);
    for at in places {
        check!(
            copy(&registers, first + at, edu::BUFFER, PAGE, false)
                && wait_until(Duration::from_secs(1), || {
                    !dma::faults_of(requester).is_empty()
                }),
            "page {} is still mapped",
            at / PAGE
        );
    }
    Ok(())
}

/// What is written to `/dev/null` and `/dev/zero` is not looked at: any
/// address a program could have will do, as on Linux.
pub fn nobody_reads_what_dev_null_gets() -> Result<(), String> {
    let memory = Mutex::new(program(1, 0x11)?);
    let nowhere = START + 64 * PAGE;
    for (minor, unread, full) in [(3, true, false), (5, true, false), (7, false, true)] {
        let file = open_device((1, minor), 2).map_err(refused("opening the device"))?;
        let files = FileTable::new(Files::default());
        let fd = files
            .lock()
            .add(file, false)
            .map_err(refused("a descriptor"))? as u64;
        let write = |address, len| {
            let op = Op::Write {
                fd,
                address,
                len,
                offset: None,
            };
            io::execute(&memory, &files, &op, io::Mode::Wait)
        };
        let whole = if full { Err(Errno::ENOSPC) } else { Ok(PAGE) };
        let seen = write(START, PAGE as u32);
        check!(seen == Some(whole), "minor {}: {:?}", minor, seen);
        let expected = if unread {
            Ok(4 * PAGE)
        } else {
            Err(Errno::EFAULT)
        };
        let seen = write(nowhere, 4 * PAGE as u32);
        check!(
            seen == Some(expected),
            "minor {}, no memory: {:?}",
            minor,
            seen
        );
        let seen = write(u64::MAX - PAGE, PAGE as u32);
        check!(
            seen == Some(Err(Errno::EFAULT)),
            "minor {}, the kernel's addresses: {:?}",
            minor,
            seen
        );
    }
    Ok(())
}

/// A program's large reads and writes of a disk go to and from its own
/// pages, and move the right bytes.
pub fn a_program_reads_and_writes_a_disk_in_place() -> Result<(), String> {
    if kestrel_blk::genhd::find("vda").is_none() {
        kestrel_core::kprintln!("        (no virtio disk on this machine; not exercised)");
        return Ok(());
    }
    if !busybox::present() {
        return Ok(());
    }
    let before = kestrel_linux::blockdev::moved_in_place();
    let arguments: [&[u8]; 3] = [b"sh", b"-c", SCRIPT.as_bytes()];
    let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
    if exit != Exit::Code(5) || text != "same\nsame\n" {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("the script ended with {exit:?}"));
    }
    let moved = kestrel_linux::blockdev::moved_in_place() - before;
    let expected = if dma::coherent() { 2 << 20 } else { 0 };
    check!(
        moved == expected,
        "{moved} bytes were moved in place, not {expected}"
    );
    Ok(())
}
