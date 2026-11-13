# Changelog

All notable changes to Kestrel, newest first. Entries are grouped by the
milestones of the roadmap in `DEVELOPERS_GUIDE.md`. Dates are ISO 8601.

## Unreleased

### Stage 1: trusted core boots

#### 2026-11-14: milestones 1.1 to 1.5

First bootable state. Verified in QEMU under OVMF with TCG and KVM, in debug
and release builds.

Added

- **Workspace and tooling (1.1).** Cargo workspace on stable Rust, edition 2024,
  `panic = "abort"`, no external crates. `cargo xtask build | run | test |
  audit`. The audit checks that only `kestrel-core` contains `unsafe`, that
  every unsafe block there carries a `SAFETY:` comment, and that the core stays
  under 20,000 code lines.
- **Boot protocol (1.2).** `kestrel-bootinfo`: the `BootInfo` structure and the
  memory-map format shared by the loader and the kernel.
- **UEFI loader (1.2).** `kestrel-boot`: loads `\kestrel\kernel.elf` (and an
  optional initrd and command line) from the EFI system partition, builds page
  tables with an identity map, a direct map of physical memory at
  `0xFFFF_8000_0000_0000` and the kernel image with per-segment permissions,
  exits boot services, converts the memory map, and jumps to the kernel.
- **Console and panic path (1.3).** 16550 serial console on COM1, the
  `kprint!`/`kprintln!`/`info!`/`warn!`/`error!` macros, a panic handler that
  prints and stops the machine, and result reporting through QEMU's
  `isa-debug-exit` device.
- **Descriptor tables and traps (1.4).** GDT with kernel and user segments, TSS
  with dedicated stacks for double fault, NMI and machine check, a 256-entry
  IDT, uniform entry stubs, `TrapFrame`, and a dispatcher that reports
  exceptions with a register dump.
- **Memory management (1.5).** Buddy frame allocator over a safe metadata
  array; a four-level page-table editor that is generic over table access; the
  kernel's own address space with text read-execute, read-only data read-only
  and data non-executable, write protection and global pages enabled; a boot
  heap behind `alloc`.
- **Synchronisation.** `SpinLock` that masks interrupts while held, and `Once`.
- **Kernel image.** `kestrel-kernel` with a boot-time self-test: boot
  information, breakpoint trap round trip, heap behaviour, and the kernel
  address-space layout.
- **Tests.** 14 host unit tests (buddy allocator, page tables, lock, once cell)
  and six in-kernel tests.
- **Documentation.** `DEVELOPERS_GUIDE.md` and this changelog.

Fixed

- The page-table host tests used unaligned heap boxes as stand-ins for frames,
  so the low address bits were lost in the entry mask. They now use page-aligned
  frames.
