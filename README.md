<!-- SPDX-License-Identifier: GPL-2.0-only -->

<!-- Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com> -->

# Kestrel

Kestrel is a framekernel written in Rust. All `unsafe` code is in one small crate, the trusted core, which provides mechanism only; everything else (scheduling, memory policy, isolation domains, drivers) is safe Rust on top of it. It runs on x86-64 and on AArch64, in QEMU and on a OnePlus 6 phone.

It is being built in five stages. Stages 1 and 2 (the core, and the execution model: scheduler, async executor, allocators, RCU, capabilities) are done; Stage 3 (isolation domains and recovery from faults) is done too: language domains with their own heaps, an exchange heap, supervised restart, Tier 1 (device DMA confined by the IOMMU: VT-d, SMMUv3, or the phone's MMU-500, and domain heaps kept apart by protection keys where the CPU has them) and Tier 2 (domains that are separate user-mode programs). Stage 4 (I/O stacks and the Linux ABI) is done: a VFS with an initramfs, and unmodified Linux programs, static or dynamically linked, that run with a terminal, users and permissions, threads, copy-on-write `fork`, `execve`, pipes, signals and job control, namespaces, `futex`, `epoll`, Unix and System V IPC, mounts and `/proc`. Programs can also queue I/O in rings shared with the kernel (`kq`), `/data` holds Kestrel's own log-structured file system on a RAM disk, and programs talk TCP and UDP over IPv4 and IPv6 loopback (and `ping` it) through Kestrel's own network stack. Its exit gate passes: BusyBox's shell runs unmodified from the initramfs (`cargo xtask busybox --arch x86`, then `cargo xtask run --arch x86 --cmdline rdinit=/bin/sh`), and 93.1% of the Linux Test Project's system call tests pass on x86-64 and 93.6% on AArch64 (`cargo xtask ltp --arch x86 --kvm`), above the 90% goal. Stage 5, drivers from Linux, is under way: the driver model (`kestrel-driver`: typed registers and DMA memory, PCI driver matching, MSI, MSI-X and legacy interrupts, with interrupt remapping on x86 so that a device cannot raise interrupts it was not given), and `kestrel-rfl`, the API of Linux's Rust `kernel` crate on Kestrel, on which Linux's own Rust platform driver sample runs unchanged, real-time clocks that set the wall clock, and the first OnePlus 6 drivers translated from Linux: the command DB, RPMh, its clocks and power domains, the SDM845's global clock controller with its power switches and resets, its regulators, pins and GPIOs, the PMICs with the phone's keys and clock, and its I2C buses and UARTs (the QUP serial engines), which move data by DMA through the phone's own IOMMU, an Arm MMU-500 that the core drives, with Qualcomm's firmware calls, its UFS storage with its GPT partitions, read-only except for the user data partition when the command line opens it (the same UFS driver, writable, runs QEMU's UFS disk in the self-test), its temperature sensors with thermal zones, and CPU frequency scaling with a `schedutil` governor that cools the zones (Linux's own Rust `cpufreq-dt` driver builds against `kestrel-rfl` as a check). With them the phone's first tier is complete: BusyBox's shell runs on the phone over USB, with its storage, clock, keys, temperatures and CPU frequencies, while the kernel turns off what nobody uses late in boot, as Linux does (unused clocks, power domains after their `sync_state`, regulators), and the boot loader's framebuffer keeps the display's supplies. Then came virtio, for QEMU: the virtio bus and split ring in `kestrel-rfl` and the modern PCI transport, whose devices must reach memory through the IOMMU (MSI-X on x86, the legacy pin on AArch64), and virtio-blk, from which BusyBox boots as the first process (`root=/dev/vda`), with Linux's Rust null block driver `rnull` running unchanged on `kestrel-rfl`'s block and configfs APIs, and virtio-net with a real interface in Kestrel's network stack (Ethernet, ARP, routes, addresses set by `ip=` or BusyBox's `ifconfig` and `route`), through which BusyBox's `wget` reaches the host, with TCP made fit for real links (window scaling, SACK, fast recovery, a measured round-trip time) and socket options in effect; Linux's Rust PHY drivers (Asix, QT2025) build unchanged on `kestrel-rfl`'s phylib. The virtio drivers now do what Linux's C drivers do, as QEMU sees it: `cargo xtask difftrace` runs the same workload on both kernels and compares every register access, disk request and frame, and the traces match on both architectures, with split and packed rings (indirect descriptors, ring reset, discard and write-zeroes, the network card's control queue and mergeable buffers came with it). `cargo xtask bench` times disk and TCP transfers on both kernels, and Kestrel is level with Linux on direct 1 MiB disk transfers and faster on the others, with TCP brought up to Linux's (timestamps, D-SACK, RACK-TLP, ECN, buffer autotuning, `TCP_INFO`, `tcp_tw_reuse` and its `/proc/sys/net/ipv4` settings). The virtio drivers run in supervised domains of their own: one that panics, hangs or sends its device astray is restarted, its disk's requests are made again and its network interface comes back, and the programs that use them do not notice; the self-test injects faults at every kind of point where a driver meets the kernel or its device. NVMe disks work the same way, with a driver translated from Linux's, in a domain, and BusyBox boots from one (`root=/dev/nvme0n1`). USB works on PCs as well: xHCI controllers, hubs, keyboards, mice and sticks, plugged in at any time, with the controller's driver in a domain, and BusyBox boots from a stick (`root=/dev/sdb rootwait`). Intel's gigabit network cards of the 82571 to 82574 family work through a driver translated from Linux's `e1000e`, in a domain too. The phone's USB port is driven as a USB device by safe drivers too (the DWC3 controller, its PHY and Linux's serial gadget), which carry the kernel console and a shell to the computer it is plugged into and replaced the USB driver that was in the trusted core; the same cable is a network between the two, and scripts can put the USB device together through configfs, as on Linux. [Documentation/driver-status.md](Documentation/driver-status.md) tracks every driver.

## Try it

You need Rust through `rustup` and QEMU (`qemu-system-x86_64` with OVMF firmware, `qemu-system-aarch64`). The toolchain and targets are pinned in `rust-toolchain.toml` and install themselves on first use.

As with Linux, configure first, then build:

```
make help                         # everything there is
make q35_defconfig                # the PC that QEMU emulates; or virt_defconfig, oneplus-enchilada_defconfig
make menuconfig                   # change options, if you like
make test                         # build, boot in QEMU, run the self-test
make run                          # boot with the console on the terminal
```

`Documentation/kbuild/kconfig.md` explains the configuration; every `make` target is also `cargo xtask <target>`.

## Where things are

The tree follows the layout of the Linux source tree.

| Directory | What is in it |
| --- | --- |
| `arch/<arch>/kernel/` | The trusted core's code for one architecture: entry, traps, interrupt controller, timer, context switch, user mode |
| `arch/<arch>/kernel/kestrel.lds` | Linker script of the kernel image |
| `arch/x86/boot/uefi/` | The UEFI loader |
| `arch/arm64/boot/dts/` | Device trees of real machines, with notes per board |
| `arch/<arch>/selftest/` | The parts of the self-test that are machine code or need a particular device |
| `arch/<arch>/configs/` | A defconfig per board |
| `Kconfig`, `*/Kconfig` | The configuration options |
| `Makefile`, `scripts/` | `make menuconfig` and the other familiar targets |
| `kernel/core/` | `kestrel-core`, the trusted core: tasks, memory mechanism, interrupts, device handles, recovery. With `arch/<arch>/kernel/`, the only kernel code with `unsafe` |
| `kernel/sched/`, `sync/`, `async/`, `cap/`, `domain/` | Scheduling policy, blocking primitives, the async executor, capabilities, isolation domains |
| `mm/` | Memory policy |
| `drivers/` | Drivers: the console on a framebuffer, real-time clocks, GPIO controllers, input devices, the driver model, and the OnePlus 6's Qualcomm drivers translated from Linux (RPMh, clocks, power domains, pins and GPIOs, regulators, the SPMI PMIC arbiter and the PMICs' power key, GPIOs, clock and restart reason, I2C, the touch screen, UARTs, the UFS host controller and its PHY, the temperature sensors, CPU frequency scaling, the boot framebuffer's resources); UFS host controllers for QEMU too |
| `init/` | The kernel image: `main` and the self-test |
| `lib/` | Shared definitions; the loader-to-kernel protocol |
| `rust/`, `samples/rust/` | `kestrel-rfl`, Linux's Rust driver API on Kestrel, and Linux's Rust driver samples that test it |
| `usr/` | Programs that run at user privilege: the self-test's Tier 2 domain, a Linux test program and the benchmark program |
| `tools/xtask/` | Build, run, test and audit tooling (`cargo xtask ...`) |
| `Documentation/` | The developer's guide, the changelog, the benchmarks, and notes per machine (`arch/arm64/`) |
| `COPYING`, `LICENSES/`, `CREDITS` | The license, its text, and who did the work |

## How fast it is

Kestrel is not tuned yet, and at most things Linux is faster. The same programs on Linux 7.3.5 and on Kestrel, on the same virtual machine (x86-64, QEMU with KVM, 4 CPUs), on 2026-12-30; 1 is as fast as Linux, 0.5 half as fast:

| What | Kestrel / Linux |
| --- | --- |
| System calls and signals | 0.29 |
| Processes | 0.30 |
| Memory | 0.83 |
| Between processes | 0.20 |
| Files in memory (tmpfs) | 0.71 |
| Four processes at once, one per CPU | 0.40 |
| Disks, direct I/O; both with an IOMMU | 1.41 |
| Disks, direct I/O; Linux without one | 0.71 |
| Network (virtio), TCP to and from the host; both with an IOMMU | 1.72 |
| Network (virtio), TCP to and from the host; Linux without one | 0.85 |
| Network (Intel 82574), TCP to and from the host; both with an IOMMU | 0.73 |
| Network (Intel 82574), TCP to and from the host; Linux without one | 0.34 |
| Start-up and memory | 1.19 |

Kestrel always confines devices with the IOMMU. Under an emulated IOMMU Linux pays more for that than Kestrel does; without one, Linux is ahead on disks and network too. `Documentation/benchmarks.md` has every test, how it was measured, and what the numbers do not say.

## Read next

- `Documentation/DEVELOPERS_GUIDE.md`: what a framekernel is, the roadmap, building and testing, the boot flow, the memory layout, and the rules every change has to follow.
- `Documentation/CHANGELOG.md`: what has been built, milestone by milestone.
- `Documentation/benchmarks.md`: Kestrel against Linux, test by test.
- `Documentation/arch/arm64/oneplus-enchilada.md`: running it on the phone.

## License

GPL-2.0-only; see `COPYING`. `CREDITS` names the people and projects whose work Kestrel is made of or builds on.
