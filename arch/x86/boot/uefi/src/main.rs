// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Kestrel UEFI loader.
//!
//! Runs as a UEFI application, loads `\kestrel\kernel.elf` from the volume it
//! was started from, builds the boot page tables, leaves boot services and
//! jumps to the kernel with a `BootInfo` in `rdi`.
//!
//! The loader is not part of the kernel image. It is the one place outside
//! `kestrel-core` that needs `unsafe`, because it talks to firmware.

#![no_std]
#![no_main]

mod efi;
mod elf;
mod paging;
mod serial;

use core::arch::asm;
use core::ffi::c_void;
use core::fmt::Write;
use core::{ptr, slice};

use efi::*;
use kestrel_bootinfo::{
    BOOT_MAGIC, BOOT_VERSION, BootInfo, MemoryKind, MemoryRegion, PHYS_MAP_BASE,
};

const PAGE: usize = 4096;
const GIB: u64 = 1 << 30;
const BOOT_STACK_PAGES: usize = 64;

const KERNEL_PATH: &[u16] = ucs2!("\\kestrel\\kernel.elf");
const INITRD_PATH: &[u16] = ucs2!("\\kestrel\\initrd");
const CMDLINE_PATH: &[u16] = ucs2!("\\kestrel\\cmdline");

macro_rules! log {
    ($($arg:tt)*) => {{
        let _ = writeln!(serial::Serial, $($arg)*);
    }};
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    log!("kestrel-boot: PANIC: {}", info);
    loop {
        // SAFETY: stopping the CPU is always sound.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) }
    }
}

fn pages_for(bytes: usize) -> usize {
    bytes.div_ceil(PAGE)
}

/// Handles to the firmware while boot services are still available.
pub struct Firmware {
    image: Handle,
    system_table: *mut SystemTable,
    boot_services: *mut BootServices,
}

impl Firmware {
    /// Allocate zeroed pages that stay reserved for the kernel (`LoaderData`).
    pub fn alloc_pages(&self, pages: usize) -> *mut u8 {
        let mut address: u64 = 0;
        // SAFETY: boot services are active and `address` is a valid out pointer.
        let status = unsafe {
            ((*self.boot_services).allocate_pages)(
                ALLOCATE_ANY_PAGES,
                MEMORY_LOADER_DATA,
                pages,
                &mut address,
            )
        };
        if !status.is_success() {
            panic!("AllocatePages({}) failed: {:#x}", pages, status.0);
        }
        let pointer = address as *mut u8;
        // SAFETY: the firmware just handed us `pages` pages at `pointer`.
        unsafe { ptr::write_bytes(pointer, 0, pages * PAGE) };
        pointer
    }

    fn protocol<T>(&self, handle: Handle, guid: &Guid) -> *mut T {
        let mut interface: *mut c_void = ptr::null_mut();
        // SAFETY: boot services are active; `guid` and `interface` are valid.
        let status =
            unsafe { ((*self.boot_services).handle_protocol)(handle, guid, &mut interface) };
        if !status.is_success() || interface.is_null() {
            panic!("HandleProtocol failed: {:#x}", status.0);
        }
        interface.cast()
    }

    /// Root directory of the volume this loader was started from.
    fn boot_volume(&self) -> *mut File {
        let loaded: *mut LoadedImage = self.protocol(self.image, &LOADED_IMAGE_GUID);
        // SAFETY: `loaded` is the firmware's LoadedImage protocol for our image.
        let device = unsafe { (*loaded).device_handle };
        let fs: *mut SimpleFileSystem = self.protocol(device, &SIMPLE_FILE_SYSTEM_GUID);
        let mut root: *mut File = ptr::null_mut();
        // SAFETY: `fs` is a valid protocol instance and `root` a valid out pointer.
        let status = unsafe { ((*fs).open_volume)(fs, &mut root) };
        if !status.is_success() {
            panic!("OpenVolume failed: {:#x}", status.0);
        }
        root
    }

    /// Read a whole file into freshly allocated pages. `None` if it cannot be
    /// opened or is empty.
    fn read_file(&self, root: *mut File, path: &[u16]) -> Option<&'static mut [u8]> {
        let mut file: *mut File = ptr::null_mut();
        // SAFETY: `root` is an open directory, `path` is NUL terminated, and
        // every pointer passed to the firmware below is valid for the call.
        unsafe {
            if !((*root).open)(root, &mut file, path.as_ptr(), FILE_MODE_READ, 0).is_success() {
                return None;
            }
            // Seeking to the end and asking for the position yields the size.
            let mut size: u64 = 0;
            let ok = ((*file).set_position)(file, u64::MAX).is_success()
                && ((*file).get_position)(file, &mut size).is_success()
                && ((*file).set_position)(file, 0).is_success();
            if !ok || size == 0 {
                ((*file).close)(file);
                return None;
            }
            let size = size as usize;
            let buffer = self.alloc_pages(pages_for(size));
            let mut done = 0;
            while done < size {
                let mut chunk = size - done;
                let status = ((*file).read)(file, &mut chunk, buffer.add(done));
                if !status.is_success() || chunk == 0 {
                    panic!("short read: {} of {} bytes", done, size);
                }
                done += chunk;
            }
            ((*file).close)(file);
            Some(slice::from_raw_parts_mut(buffer, size))
        }
    }

    /// Physical address of the ACPI RSDP, preferring the ACPI 2.0 table.
    fn find_rsdp(&self) -> u64 {
        // SAFETY: the system table and its configuration table array are
        // valid while boot services are active.
        let tables = unsafe {
            slice::from_raw_parts(
                (*self.system_table).configuration_table,
                (*self.system_table).number_of_table_entries,
            )
        };
        let find = |guid: &Guid| {
            tables
                .iter()
                .find(|t| t.guid == *guid)
                .map(|t| t.table as u64)
        };
        find(&ACPI_20_TABLE_GUID)
            .or_else(|| find(&ACPI_10_TABLE_GUID))
            .unwrap_or(0)
    }

    /// Fetch the firmware memory map into `buffer`. Returns the number of
    /// bytes used, the map key and the descriptor size.
    fn memory_map(&self, buffer: &mut [u8]) -> Result<(usize, usize, usize), (Status, usize)> {
        let mut size = buffer.len();
        let mut key = 0usize;
        let mut descriptor_size = 0usize;
        let mut version = 0u32;
        // SAFETY: every pointer is valid and `size` is the buffer's capacity.
        let status = unsafe {
            ((*self.boot_services).get_memory_map)(
                &mut size,
                buffer.as_mut_ptr(),
                &mut key,
                &mut descriptor_size,
                &mut version,
            )
        };
        if status.is_success() {
            Ok((size, key, descriptor_size))
        } else {
            Err((status, size))
        }
    }
}

fn descriptors(map: &[u8], descriptor_size: usize) -> impl Iterator<Item = MemoryDescriptor> + '_ {
    map.chunks_exact(descriptor_size).map(|chunk| {
        assert!(chunk.len() >= size_of::<MemoryDescriptor>());
        // SAFETY: the chunk holds one firmware descriptor, which is at least
        // as large as `MemoryDescriptor`; any bit pattern is valid for it.
        unsafe { ptr::read_unaligned(chunk.as_ptr().cast::<MemoryDescriptor>()) }
    })
}

fn classify(kind: u32) -> MemoryKind {
    match kind {
        // Boot services memory and the loader's own image are free once the
        // kernel runs.
        MEMORY_CONVENTIONAL
        | MEMORY_BOOT_SERVICES_CODE
        | MEMORY_BOOT_SERVICES_DATA
        | MEMORY_LOADER_CODE => MemoryKind::USABLE,
        MEMORY_LOADER_DATA => MemoryKind::LOADER,
        MEMORY_ACPI_RECLAIM => MemoryKind::ACPI_RECLAIMABLE,
        MEMORY_ACPI_NVS => MemoryKind::ACPI_NVS,
        MEMORY_RUNTIME_SERVICES_CODE | MEMORY_RUNTIME_SERVICES_DATA => MemoryKind::FIRMWARE,
        MEMORY_MAPPED_IO | MEMORY_MAPPED_IO_PORT_SPACE => MemoryKind::MMIO,
        MEMORY_UNUSABLE => MemoryKind::BAD,
        _ => MemoryKind::RESERVED,
    }
}

fn is_ram(kind: MemoryKind) -> bool {
    !matches!(
        kind,
        MemoryKind::RESERVED | MemoryKind::MMIO | MemoryKind::BAD
    )
}

/// Convert the firmware map into sorted, merged Kestrel regions.
fn convert_memory_map(map: &[u8], descriptor_size: usize, out: &mut [MemoryRegion]) -> usize {
    let mut count = 0;
    for descriptor in descriptors(map, descriptor_size) {
        if descriptor.number_of_pages == 0 {
            continue;
        }
        let region = MemoryRegion {
            start: descriptor.physical_start,
            len: descriptor.number_of_pages * PAGE as u64,
            kind: classify(descriptor.kind),
            reserved: 0,
        };
        // Insertion sort: firmware maps are short and nearly sorted.
        let mut slot = count;
        while slot > 0 && out[slot - 1].start > region.start {
            out[slot] = out[slot - 1];
            slot -= 1;
        }
        out[slot] = region;
        count += 1;
    }
    if count == 0 {
        return 0;
    }
    let mut last = 0;
    for index in 1..count {
        let region = out[index];
        if out[last].kind == region.kind && out[last].end() == region.start {
            out[last].len += region.len;
        } else {
            last += 1;
            out[last] = region;
        }
    }
    last + 1
}

#[unsafe(no_mangle)]
pub extern "efiapi" fn efi_main(image: Handle, system_table: *mut SystemTable) -> Status {
    serial::init();
    log!("kestrel-boot: started");

    let firmware = Firmware {
        image,
        system_table,
        // SAFETY: the firmware passes a valid system table to the entry point.
        boot_services: unsafe { (*system_table).boot_services },
    };

    // Files.
    let root = firmware.boot_volume();
    let kernel_file = firmware
        .read_file(root, KERNEL_PATH)
        .expect("\\kestrel\\kernel.elf not found");
    let initrd = firmware.read_file(root, INITRD_PATH);
    let cmdline = firmware.read_file(root, CMDLINE_PATH);

    // Kernel image: one contiguous physical block covering the whole span.
    let kernel = elf::Elf::parse(kernel_file).unwrap_or_else(|e| panic!("kernel.elf: {}", e));
    let (virt_base, virt_end) = kernel.span();
    let kernel_len = (virt_end - virt_base) as usize;
    let kernel_phys = firmware.alloc_pages(kernel_len / PAGE);
    for segment in kernel.segments() {
        let bytes = kernel.file_bytes(&segment);
        let offset = (segment.vaddr - virt_base) as usize;
        // SAFETY: `offset + file_size` lies inside the block allocated above
        // because the span covers every segment; the block was zeroed, which
        // also takes care of `.bss`.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), kernel_phys.add(offset), bytes.len()) };
    }
    log!(
        "kestrel-boot: kernel {:#x}..{:#x} at phys {:#x}, entry {:#x}",
        virt_base,
        virt_end,
        kernel_phys as u64,
        kernel.entry
    );

    let rsdp = firmware.find_rsdp();
    let stack = firmware.alloc_pages(BOOT_STACK_PAGES);
    let info: *mut BootInfo = firmware.alloc_pages(1).cast();

    // Buffers for the memory map, with room for the entries that our own
    // later allocations add.
    let needed = match firmware.memory_map(&mut []) {
        Err((status, size)) if status == Status::BUFFER_TOO_SMALL => size,
        _ => panic!("GetMemoryMap did not report a size"),
    };
    let map_capacity = pages_for(needed) * PAGE + 16 * PAGE;
    // SAFETY: both buffers are fresh, zeroed, exclusively owned allocations of
    // the stated size; zero bytes are valid for `u8` and `MemoryRegion`.
    let (map_buffer, regions) = unsafe {
        (
            slice::from_raw_parts_mut(firmware.alloc_pages(map_capacity / PAGE), map_capacity),
            slice::from_raw_parts_mut(
                firmware
                    .alloc_pages(map_capacity / PAGE)
                    .cast::<MemoryRegion>(),
                map_capacity / size_of::<MemoryRegion>(),
            ),
        )
    };

    // Size of the direct map: all RAM, and at least the low 4 GiB so the
    // kernel can reach the APIC and other low MMIO before it has its own
    // mapping code running.
    let (used, _, descriptor_size) = firmware
        .memory_map(map_buffer)
        .unwrap_or_else(|(status, _)| panic!("GetMemoryMap failed: {:#x}", status.0));
    let mut top = 4 * GIB;
    for descriptor in descriptors(&map_buffer[..used], descriptor_size) {
        if is_ram(classify(descriptor.kind)) {
            top = top.max(descriptor.physical_start + descriptor.number_of_pages * PAGE as u64);
        }
    }
    let phys_map_len = top.div_ceil(GIB) * GIB;

    // Page tables.
    let tables = paging::PageTables::new(&firmware);
    tables.map_physical((phys_map_len / GIB) as usize);
    for segment in kernel.segments() {
        let mut flags = 0;
        if segment.flags & elf::PF_W != 0 {
            flags |= paging::WRITABLE;
        }
        if segment.flags & elf::PF_X == 0 {
            flags |= paging::NO_EXECUTE;
        }
        for page in 0..pages_for(segment.mem_size) as u64 {
            let virt = segment.vaddr + page * PAGE as u64;
            let phys = kernel_phys as u64 + (virt - virt_base);
            tables.map_4k(virt, phys, flags);
        }
    }

    // Leave boot services. Nothing may be allocated between fetching the map
    // and the exit call; if the key is stale the firmware asks us to retry.
    log!("kestrel-boot: leaving boot services");
    let mut attempts = 0;
    let (used, descriptor_size) = loop {
        let (used, key, descriptor_size) = firmware
            .memory_map(map_buffer)
            .unwrap_or_else(|(status, _)| panic!("GetMemoryMap failed: {:#x}", status.0));
        // SAFETY: `key` belongs to the map fetched just above.
        let status = unsafe { ((*firmware.boot_services).exit_boot_services)(image, key) };
        if status.is_success() {
            break (used, descriptor_size);
        }
        attempts += 1;
        if attempts > 4 {
            panic!("ExitBootServices failed: {:#x}", status.0);
        }
    };

    // From here on there is no firmware to call.
    let region_count = convert_memory_map(&map_buffer[..used], descriptor_size, regions);

    // SAFETY: `info` is a zeroed page reserved for the boot info.
    unsafe {
        info.write(BootInfo {
            magic: BOOT_MAGIC,
            version: BOOT_VERSION,
            phys_map_base: PHYS_MAP_BASE,
            phys_map_len,
            memory_map: regions.as_ptr() as u64,
            memory_map_count: region_count as u64,
            kernel_virt_base: virt_base,
            kernel_phys_base: kernel_phys as u64,
            kernel_len: kernel_len as u64,
            rsdp,
            initrd: initrd.as_ref().map_or(0, |d| d.as_ptr() as u64),
            initrd_len: initrd.as_ref().map_or(0, |d| d.len() as u64),
            cmdline: cmdline.as_ref().map_or(0, |d| d.as_ptr() as u64),
            cmdline_len: cmdline.as_ref().map_or(0, |d| d.len() as u64),
            boot_stack: stack as u64,
            boot_stack_len: (BOOT_STACK_PAGES * PAGE) as u64,
            dtb: 0,
            dtb_len: 0,
        });
    }

    let stack_top = PHYS_MAP_BASE + stack as u64 + (BOOT_STACK_PAGES * PAGE) as u64;
    let info_virt = PHYS_MAP_BASE + info as u64;
    log!("kestrel-boot: jumping to kernel");

    // SAFETY: interrupts go off for good, and EFER.NXE is set because the new
    // tables use the NX bit, which is a reserved bit while NXE is clear.
    unsafe {
        asm!(
            "cli",
            "rdmsr",
            "or eax, 0x800",
            "wrmsr",
            inout("ecx") 0xC000_0080u32 => _,
            out("eax") _,
            out("edx") _,
            options(nomem, nostack),
        )
    }

    // SAFETY: the new tables identity-map this code, map the kernel at its
    // link address and map the stack and boot info in the direct map. The
    // kernel entry point never returns.
    unsafe {
        asm!(
            "mov cr3, {root}",
            "mov rsp, {stack}",
            "xor ebp, ebp",
            "jmp {entry}",
            root = in(reg) tables.root as u64,
            stack = in(reg) stack_top,
            entry = in(reg) kernel.entry,
            in("rdi") info_virt,
            options(noreturn),
        )
    }
}
