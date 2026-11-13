//! Boot-time self-test. `cargo xtask test` boots the kernel in QEMU and
//! checks that every test here passes.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use kestrel_core::bootinfo::{KERNEL_BASE, PHYS_MAP_BASE};
use kestrel_core::mm::page_table::{PageSize, PteFlags};
use kestrel_core::mm::{PAGE_SIZE, frame, kspace};
use kestrel_core::{acpi, arch, boot, cpu, kprintln, time};

type Test = fn() -> Result<(), String>;

const TESTS: &[(&str, Test)] = &[
    ("boot info is sane", boot_info),
    ("breakpoint trap returns", breakpoint),
    ("heap: small objects", heap_small),
    ("heap: large blocks return to the frame pool", heap_large),
    ("heap: collections", heap_collections),
    ("kernel address space layout", address_space),
    ("clock and timer tick", clock),
    ("every CPU is online", cpus_online),
];

/// Run every test and return the number of failures.
pub fn run() -> usize {
    let mut failures = 0;
    for (name, test) in TESTS {
        match test() {
            Ok(()) => kprintln!("  ok    {}", name),
            Err(reason) => {
                failures += 1;
                kprintln!("  FAIL  {}: {}", name, reason);
            }
        }
    }
    failures
}

macro_rules! check {
    ($cond:expr, $($arg:tt)*) => {
        if !$cond {
            return Err(alloc::format!($($arg)*));
        }
    };
}

fn boot_info() -> Result<(), String> {
    let info = boot::boot_info();
    check!(
        info.phys_map_base == PHYS_MAP_BASE,
        "direct map at {:#x}",
        info.phys_map_base
    );
    check!(
        info.kernel_virt_base >= KERNEL_BASE,
        "kernel at {:#x}",
        info.kernel_virt_base
    );
    let regions = boot::memory_regions();
    check!(!regions.is_empty(), "empty memory map");
    for pair in regions.windows(2) {
        check!(
            pair[0].end() <= pair[1].start,
            "memory map is not sorted and disjoint at {:#x}",
            pair[1].start
        );
    }
    Ok(())
}

fn breakpoint() -> Result<(), String> {
    let before = arch::trap::breakpoint_count();
    arch::breakpoint();
    let after = arch::trap::breakpoint_count();
    check!(after == before + 1, "handler ran {} times", after - before);
    Ok(())
}

fn heap_small() -> Result<(), String> {
    let mut boxes = Vec::new();
    for i in 0..2000u64 {
        boxes.push(Box::new(i * 3));
    }
    for (i, value) in boxes.iter().enumerate() {
        check!(**value == i as u64 * 3, "box {} holds {}", i, value);
    }
    // Free every other box, allocate again, and make sure nothing overlaps.
    let mut kept = Vec::new();
    for (i, value) in boxes.into_iter().enumerate() {
        if i % 2 == 0 {
            kept.push(value);
        }
    }
    let fresh: Vec<Box<u64>> = (0..1000u64).map(|i| Box::new(u64::MAX - i)).collect();
    for (i, value) in kept.iter().enumerate() {
        check!(**value == i as u64 * 6, "kept box {} was overwritten", i);
    }
    for (i, value) in fresh.iter().enumerate() {
        check!(**value == u64::MAX - i as u64, "fresh box {} is wrong", i);
    }
    Ok(())
}

fn heap_large() -> Result<(), String> {
    let before = frame::stats().free;
    {
        let mut block: Vec<u8> = Vec::with_capacity(3 * 1024 * 1024);
        block.resize(3 * 1024 * 1024, 0xA5);
        check!(
            block.iter().all(|&b| b == 0xA5),
            "large block lost its contents"
        );
        let during = frame::stats().free;
        check!(
            before - during >= 3 * 1024 * 1024 / PAGE_SIZE,
            "only {} frames were taken",
            before - during
        );
    }
    let after = frame::stats().free;
    check!(after == before, "{} frames leaked", before - after);
    Ok(())
}

fn heap_collections() -> Result<(), String> {
    let mut map = BTreeMap::new();
    for i in 0..5000u32 {
        map.insert(i.wrapping_mul(2_654_435_761), i);
    }
    check!(map.len() == 5000, "map has {} entries", map.len());
    for i in 0..5000u32 {
        check!(
            map.get(&i.wrapping_mul(2_654_435_761)) == Some(&i),
            "lost key {}",
            i
        );
    }
    let text: String = (0..100).map(|i| alloc::format!("{i},")).collect();
    check!(text.len() == 290, "string has length {}", text.len());
    Ok(())
}

fn address_space() -> Result<(), String> {
    // Code is executable and read-only.
    let code = address_space as *const () as usize;
    let Some(hit) = kspace::translate(code) else {
        return Err(alloc::format!("kernel text at {code:#x} is not mapped"));
    };
    check!(
        !hit.flags.contains(PteFlags::WRITABLE),
        "kernel text is writable"
    );
    check!(
        !hit.flags.contains(PteFlags::NO_EXECUTE),
        "kernel text is not executable"
    );
    check!(
        hit.size == PageSize::Size4K,
        "kernel text uses {:?} pages",
        hit.size
    );

    // Read-only data is neither writable nor executable.
    let rodata = TESTS.as_ptr() as usize;
    let Some(hit) = kspace::translate(rodata) else {
        return Err(alloc::format!("kernel rodata at {rodata:#x} is not mapped"));
    };
    check!(
        !hit.flags.contains(PteFlags::WRITABLE),
        "kernel rodata is writable"
    );
    check!(
        hit.flags.contains(PteFlags::NO_EXECUTE),
        "kernel rodata is executable"
    );

    // The heap lives in the direct map: writable, never executable, and the
    // translation is the fixed offset.
    let value = Box::new(0u64);
    let heap = &*value as *const u64 as usize;
    let Some(hit) = kspace::translate(heap) else {
        return Err(alloc::format!("heap address {heap:#x} is not mapped"));
    };
    check!(
        hit.flags.contains(PteFlags::WRITABLE),
        "heap is not writable"
    );
    check!(
        hit.flags.contains(PteFlags::NO_EXECUTE),
        "heap is executable"
    );
    check!(
        hit.paddr as u64 == heap as u64 - PHYS_MAP_BASE,
        "heap {:#x} maps to {:#x}",
        heap,
        hit.paddr
    );

    // The loader's identity mapping of low memory is gone.
    check!(
        kspace::translate(0x20_0000).is_none(),
        "low memory is still mapped"
    );
    Ok(())
}

fn clock() -> Result<(), String> {
    let start = time::now();
    let ticks = time::ticks();
    let mut previous = start;
    // Busy-wait 100 ms; the clock must never go backwards meanwhile.
    while time::now() - start < Duration::from_millis(100) {
        let now = time::now();
        check!(now >= previous, "clock went backwards");
        previous = now;
        core::hint::spin_loop();
    }
    // 100 ms is 25 ticks per CPU at 250 Hz. Emulated timing is loose, so
    // only require a sane order of magnitude.
    let elapsed = time::ticks() - ticks;
    check!(elapsed >= 5, "only {} timer ticks in 100 ms", elapsed);
    check!(elapsed <= 1000, "{} timer ticks in 100 ms", elapsed);
    Ok(())
}

fn cpus_online() -> Result<(), String> {
    let listed = acpi::madt().cpus.len();
    check!(listed >= 1, "the firmware lists no CPU");
    check!(
        cpu::online_count() == listed,
        "{} of {} CPUs are online",
        cpu::online_count(),
        listed
    );
    check!(
        cpu::current_id() == 0,
        "the self-test runs on CPU {}",
        cpu::current_id()
    );
    Ok(())
}
