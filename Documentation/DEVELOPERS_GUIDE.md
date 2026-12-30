<!-- SPDX-License-Identifier: GPL-2.0-only -->

<!-- Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com> -->

# Kestrel developer's guide

Kestrel is a framekernel written in Rust for x86-64 and AArch64. This guide explains what that means, how the repository is organised, how to build and test it, how the kernel boots, and the rules every change has to follow. `CHANGELOG.md`, next to this file, records what has been built so far.

## 1. What a framekernel is

A monolithic kernel runs everything in one address space, which is fast and fragile. A microkernel isolates services with hardware protection, which is robust and pays for it on every call. A framekernel keeps the single address space and uses the Rust type system as the isolation boundary:

- One small crate, **`kestrel-core`**, is the only code allowed to use `unsafe`. It provides mechanism: booting, page tables, physical frames, traps, context switching, device access handles, synchronisation. Its budget is 20,000 lines.
- Everything else (scheduling policy, allocators, file systems, the network stack, drivers, the Linux system-call layer) is written in **safe Rust** in crates marked `#![forbid(unsafe_code)]`.

If the core's safe API is sound, then no bug outside the core can corrupt memory. The whole design follows from keeping that sentence true.

Design goals taken from the architecture spec:

1. Keep the kernel off the hot path (kernel bypass where possible).
2. Pay for isolation only where trust is low (three isolation tiers).
3. No shared mutable state across cores (per-core data, message rings).
4. Asynchronous, batched, completion-based interfaces.
5. Linux compatibility as a correctness layer on top, not as the fast path.

## 2. Roadmap

Five stages. Each ends at an exit gate that is an automated test in QEMU.

| Stage | Content | Exit gate |
| --- | --- | --- |
| 1. Trusted core boots | UEFI loader, `kestrel-core` on x86-64: console, traps, memory, APIC and timer, SMP, tasks and context switch, user mode, device handles | 4 cores, preemptive kernel tasks on each, a ring-3 program makes syscalls |
| 2. Execution model | Per-core scheduler (RT, EEVDF), async executor, per-core allocators, SPSC rings, RCU, lock checking, capabilities | SMP stress tests, Miri on the pure-logic parts |
| 3. Isolation and recovery | Language domains with separate heaps, exchange heap and `RRef<T>`, interface proxies, supervisor and restart, PKS/IOMMU and address-space tiers, fault injection | every injected fault recovered without reboot |
| 4. I/O stacks and Linux ABI | `kq` rings, block layer and file systems on a RAM disk, TCP/IP on loopback, `kestrel-linux` | static BusyBox shell from an initramfs |
| 5. Drivers from Linux C | Driver API, translation pipeline with differential testing, virtio, NVMe, Intel and Mellanox NICs, AHCI, xHCI; Rust-for-Linux compatibility crate; benchmarks | BusyBox on virtio-blk and virtio-net; translated drivers match the C drivers' device traces |

Driver translation is deliberately the last stage. Until then the kernel uses only devices that need no translated driver: the serial console, a RAM disk and loopback networking.

**Stage 5 is in progress.** On 2026-12-01 its order was set to: first `kestrel-rfl` (Linux's Rust driver API on Kestrel, so that Linux's Rust drivers come over), then the OnePlus 6 drivers needed to boot and use a shell, then the virtio drivers that the exit gate needs. Which drivers exist, and for which machine, is tracked in [driver-status.md](driver-status.md).

| # | Milestone | State |
| --- | --- | --- |
| 5.1 | Driver model (`kestrel-driver`): PCI matching and probe, typed registers and DMA memory, interrupts; Linux 7.3.5 as the translation reference | done |
| 5.2 | `kestrel-rfl` foundation: devices, properties, the platform bus over the device tree, `IoMem`, interrupts, `Devres`, initialisers, locks, printing | done |
| 5.3 | RTC class, PL031 and CMOS, a real wall clock | done |
| 5.4 | Phone: full SDM845 device tree, clock framework, cmd-db, RPMh, GCC, GDSC, resets | done |
| 5.5 | Phone: regulators, power domains, pin control and GPIO | done |
| 5.6 | Phone: SPMI and the PMICs: keys, input events, RTC, restart reason | done |
| 5.7 | Phone: GENI UART and I2C | done |
| 5.8 | Phone: SMMUv2 in the core, firmware calls | done |
| 5.9 | Phone: UFS storage, read-only | done |
| 5.10 | Phone: thermal sensors, CPU frequency | done |
| 5.11 | Phone gate: a shell with storage, keys, real time, thermal and frequency scaling | done |
| 5.12 | MSI-X, virtio PCI transport and rings | done |
| 5.13 | virtio-blk, BusyBox from a disk; Linux's `rnull` | done |
| 5.14 | virtio-net, a real network interface; Linux's Rust PHY drivers | done |
| 5.15 | Differential traces against Linux's C virtio drivers | done |
| 5.16 | Translated drivers as supervised Tier 1 domains (with 5.13 to 5.15: the exit gate) | done |
| 5.17 | Phone: USB device mode in safe drivers, the kernel console on it; the USB console out of the core | done |
| 5.18 | Phone: network over the USB cable, gadgets made through configfs; DHCP and packet sockets | done |
| 5.19 | Phone: touch screen, multi-touch slots, key repeat | done |
| 5.20 | Phone: battery and charger, charging under the kernel's watch | done |
| 5.21 | NVMe disks; PCI functions reset before their driver is restarted | done |
| 5.22 | USB as a host: xHCI controllers, hubs, keyboards, mice and sticks | done |
| 5.23 | Intel's gigabit network cards (Linux's `e1000e`): the 82571 to 82574 and 82583 with copper ports | done |

**Stages 1, 2, 3 and 4 are complete.** Stage 4's milestones put the path to the exit gate first; the gate itself (4.5, BusyBox's shell) passes on both architectures in QEMU:

| # | Milestone | State |
| --- | --- | --- |
| 4.1 | VFS (`fs/`): inodes, paths, mounts, open files, Linux errno values; a RAM file system; the initramfs | done |
| 4.2 | Linux ABI core: static ELF programs in their own address space, the syscall tables of both architectures, memory and file calls | done |
| 4.3 | The console as a tty: serial input, a line discipline, `/dev/console`, termios | done |
| 4.4 | Processes: `fork`, `execve`, `wait4`, process groups, pipes, signals | done |
| 4.5 | Exit gate: BusyBox `ash` from the initramfs | done |
| 4.6 | `kq`: native submission and completion rings | done |
| 4.7 | Block layer on a RAM disk, page cache, a log-structured file system | done |
| 4.8 | TCP/IP on loopback, sockets | done |
| 4.9 | `/proc`, `/sys`, `/dev`, `futex`, `epoll`, `eventfd`, `timerfd`; the rest of the Linux ABI LTP tests; LTP at 90% | done (LTP 93.1% x86-64, 93.6% AArch64) |

Stage 3's milestones:

| # | Milestone | State |
| --- | --- | --- |
| 3.1 | Panic recovery without unwinding; domains that contain a fault | done |
| 3.2 | Per-domain heaps: a faulted domain's memory is reclaimed | done |
| 3.3 | Exchange heap and `RRef<T>`: passing owned data between domains | done |
| 3.4 | Domain interfaces: proxies that check liveness and return `DomainFault` | done |
| 3.5 | Supervisor: detect, quiesce, restart, replay; fault-injection harness | done |
| 3.6 | Tier 1: IOMMU domains per driver, protection keys where available | done |
| 3.7 | Tier 2: domains in their own address space | done |

**Two architectures.** The kernel runs on x86-64 (QEMU `q35`, UEFI) and on AArch64 (QEMU `virt`, and the OnePlus 6 phone, whose boot image runs on that phone as well). The port was done between milestones 3.1 and 3.2:

| # | Step | State |
| --- | --- | --- |
| P.1 | Everything x86-specific behind `arch/x86/kernel`; the interface is listed in `kernel/core/src/arch.rs` | done |
| P.2 | Page-table entry format per architecture | done |
| P.3 | Flattened device tree parser | done |
| P.4 | AArch64 on QEMU `virt`: boot as an arm64 `Image`, MMU, vectors, PL011, GICv3, generic timer, SMP through PSCI | done |
| P.5 | AArch64 user mode (EL0), FP/SIMD state, the whole self-test passing | done |
| P.6 | OnePlus 6: framebuffer console, device tree, Android boot image | done; the self-test passes on the phone |

The milestones of Stage 2 were:

| # | Milestone | State |
| --- | --- | --- |
| 2.1 | One-shot timer, timer queue, `sleep` and park with timeout, tickless idle | done |
| 2.2 | Blocking primitives: wait queue, mutex, condition variable, semaphore, read-write lock | done |
| 2.3 | Scheduler classes: real-time FIFO/RR, EEVDF fair share, idle; stealing only when idle | done |
| 2.4 | SPSC rings and cross-core message passing | done |
| 2.5 | Per-core `async` executor | done |
| 2.6 | RCU | done |
| 2.7 | Per-core slab and frame caches; allocator policy outside the core | done |
| 2.8 | TLB shootdown batching | done |
| 2.9 | Lock-order checker in debug builds | done |
| 2.10 | Capability tables | done |
| 2.11 | Core allocator skeleton | done |

Stage 1 milestones:

| # | Milestone | State |
| --- | --- | --- |
| 1.1 | Workspace, toolchain pin, `xtask` | done |
| 1.2 | UEFI loader and boot protocol | done |
| 1.3 | Serial console, logging, panic path | done |
| 1.4 | GDT, TSS, IDT, trap entry | done |
| 1.5 | Frame allocator, page tables, kernel address space, boot heap | done |
| 1.6 | Per-CPU area, ACPI MADT, local APIC, IOAPIC, timer, clock | done |
| 1.7 | Kernel stacks, SMP bring-up | done |
| 1.8 | Context switch, tasks, scheduler hook, preemption | done |
| 1.9 | User mode: address spaces, user frames, syscall and trap return, TLB shootdown, FPU state | done |
| 1.10 | Port-I/O and MMIO handles, interrupt lines delivered to tasks | done |

## 3. Prerequisites

- Rust stable through `rustup`. `rust-toolchain.toml` pins the channel and installs the bare-metal targets (`x86_64-unknown-none`, `x86_64-unknown-uefi`, `aarch64-unknown-none-softfloat`) and the components on first use.
- `qemu-system-x86_64`, and `qemu-system-aarch64` for the AArch64 kernel.
- OVMF firmware. Searched in the usual distribution paths (Arch: `edk2-ovmf`). Override with `KESTREL_OVMF_CODE` and `KESTREL_OVMF_VARS`.
- Optional: access to `/dev/kvm` for `--kvm`.
- Optional, for `cargo xtask bootimg` only: `cpp` (the C preprocessor, from GCC or Clang, for the `#include`s and macros of device tree sources), `dtc`, `gzip` and the Android `mkbootimg`.
- Optional, for `cargo xtask busybox` only: `curl`, `tar`, `make`, `sha256sum`, `musl-gcc` (x86-64) and `aarch64-linux-gnu-gcc` (AArch64).

No other dependency. The kernel and the loader use no external crates.

## 4. Configuring, building, running, testing

As with Linux, the kernel is configured before it is built, with the same commands. [kbuild/kconfig.md](kbuild/kconfig.md) describes the configuration in full: the targets, `menuconfig` and its keys, the options, defconfigs, and how the kernel sees options. [kbuild/kconfig-language.md](kbuild/kconfig-language.md) describes the language of the `Kconfig` files.

```
make help                    # everything there is
make q35_defconfig           # configure: PC in QEMU (x86); or virt_defconfig (arm64), oneplus-enchilada_defconfig
make menuconfig              # change options in the full-screen program
make                         # build what .config describes
make run                     # boot in QEMU, serial console on the terminal
make test                    # boot in QEMU, run the self-test, check the result
make crash                   # boot with deliberate crashes; each must end in a panic report
make test ARCH=arm64         # the QEMU board of an architecture, for this command only
make audit                   # the unsafe rules, the core's size budget, the file headers
make miri                    # the core's host tests under Miri (needs nightly + the miri component)
make check                   # host tests: the core, the console, the VFS, block, lfs, the Linux ABI, the Kconfig reader
```

Every `make` target runs `cargo xtask` with the same name (`cargo xtask menuconfig`, `cargo xtask test --arch arm64`), so either works. Building without a `.config` is an error, as it is for Linux.

Options for the targets that build, as `XTASKFLAGS="..."` with `make` or directly with `cargo xtask`: `--defconfig NAME` (configure this command only; `--arch x86|arm64` is short for the architecture's QEMU board), `--release`, `--cmdline TEXT`, and for QEMU `--smp N` (default 4), `--mem MIB` (default 512), `--kvm`, `--cpu MODEL` (for example `--cpu max,-x2apic` exercises the xAPIC code path, `--arch arm64 --cpu cortex-a72` a CPU without the newer protection features).

`run`, `test` and `crash` need a board QEMU emulates. For a real machine `make` produces its boot image.

Kestrel against Linux 7.3.5 on the same QEMU machine (both build Linux from the pinned release, `cargo xtask linux-source`, and need BusyBox for the architecture):

```
cargo xtask difftrace --arch x86 --kvm     # the virtio, NVMe, USB and e1000e drivers' traces, Kestrel's against Linux's C drivers
cargo xtask difftrace --arch arm64 --packed  # the same with packed rings on every virtio device
cargo xtask bench --arch x86 --kvm --release # speed, Kestrel against Linux; results in Documentation/benchmarks.md
```

`difftrace` boots both kernels once with the same workload from the same initramfs (disk reads of several sizes, direct reads the queue limits split, copies with direct writes of 4 KiB and 1 MiB and a flush, discards and zeroing, ARP, ping, a TCP download, receive modes and a new hardware address) and has QEMU trace what the virtio devices see. It compares each driver's session with its device (every register access from the reset before `ACKNOWLEDGE` on, the ring addresses masked, and the features offered and taken), the disk requests in the order the device took them, the frames sent before the first TCP segment and after it, the card's receive filter as QMP's `query-rx-filter` gives it, and what the workload printed. Interrupt status reads and doorbell writes are left out of the register transcripts, since their number depends on timing; what the queues carried is compared as requests and frames instead. The NVMe disk gets the same workload, and the commands of its I/O queues are compared in order, with requests that continue each other joined first, because the two drivers cut large ones differently; the requests as made and the commands of the admin queue are reported but not counted. The firmware's own accesses (OVMF's drivers, on x86) are reported but not counted. The report goes to `target/difftrace/<arch>/report.txt`, and the command fails if anything counted differs. `bench` starts both kernels in turn, five times each, and times the same programs on them: `usr/bench` (system calls, signals, processes, memory, pipes, sockets and tmpfs), then BusyBox's `dd` (direct reads and writes of 1 MiB and 4 KiB on the virtio disk and on the NVMe disk, and 256 MiB over TCP each way to a server on the host, 128 MiB through the Intel card). It also measures the time to the first program and the memory in use then. The report has medians with the lowest and highest result, and goes to `target/bench/<arch>/report.md`. `difftrace` builds Linux from `tinyconfig`, which saves memory at the cost of speed; `bench` builds it from Linux's `defconfig` and turns mitigations for speculative execution off, as Kestrel has none. `--packed` gives every virtio device packed rings in `run`, `test`, `difftrace` and `bench`. For USB it compares, for each device by its port, the controller's commands and the control requests. What Linux does and Kestrel leaves out on purpose (and the other way round) is listed with the reason in `difftrace/usb.rs`; anything else counts. For the Intel card it compares what is written to its registers and its PHY's, in order, without what depends on timing (interrupt causes and masks, throttling, ring positions), and the frames before the first TCP segment; `difftrace/nic.rs` lists what Linux does with the card and Kestrel does not, with the reason. All accesses, reads too, are reported but not counted. The workload finds the two network cards by their addresses, as Linux names them the other way round on AArch64.

The kernel understands these command-line options: `console=PORT` puts the kernel console on that serial port as well (`ttyGS0`, the USB one, or `ttyMSM0,115200n8` with Linux's settings; at most two ports, and names that are no port here are ignored), `selftest=TEXT` runs only the self-tests with `TEXT` in their name (`_` for a space, several separated by commas), for working on one area: `cargo xtask test --arch x86 --cmdline selftest=domain,exchange_heap`; `crash=panic` or `crash=stack-overflow` brings it down on purpose (that is what `make crash` uses), `reboot=SECONDS` makes it restart the machine that long after the self-test instead of stopping (`reboot=SECONDS,COMMAND` passes a command to the drivers' reboot notifiers as `reboot(2)` would: on the OnePlus 6 `bootloader` restarts into fastboot), `panic=SECONDS` restarts the machine that long after a panic instead of stopping it, `pstore.show` prints the console log of the boot before, from memory that survives a restart (`fs/pstore`), instead of running the self-test (not on the OnePlus 6 so far: its firmware's restart cuts the power to memory), and `rdinit=PATH` runs that program from the initramfs on the console instead of the self-test, as Linux's `rdinit=` does for a kernel booted from an initramfs. `root=DISK` (`/dev/vda`, or a disk's name such as `vda`) mounts that disk's log-structured file system read-write (read-only with `ro`) and runs `init=PATH` (default `/sbin/init`) from it as the first process, as Linux does; with `rootwait` the boot waits until the disk is there, which a USB stick (`root=/dev/sdb rootwait`) needs, since it is found only after the kernel has started. `usb-storage.delay_use=SECONDS` (or `Nms`), Linux's, is how long a USB disk is left alone before it is used, 1 s by default. Only a disk's name counts: Linux's other forms (`root=PARTUUID=...`, `UUID=`, `LABEL=`, device numbers) are ignored, because boot loaders add them for their own system (the OnePlus 6's adds `root=PARTUUID=... ro init=/init` for Android). Without `root=`, `init=` is ignored, as Linux ignores it with an initramfs. `ip=CLIENT:SERVER:GATEWAY:NETMASK:HOST:DEVICE:off` configures a network interface at boot, as Linux's `ip=` does in its static form (an address, the default route through the gateway, the host's name); with `ip=dhcp` (or `ip=::::HOST:DEVICE:dhcp`) the address, gateway and name servers come from a DHCP server, which the boot waits for as Linux does. BOOTP and RARP are not supported. `firmware_class.path=DIR` is where drivers' firmware is looked for first, before Linux's `/lib/firmware` paths. `driver_domains=off` runs the drivers of virtio devices, NVMe disks and xHCI controllers in the kernel proper instead of in domains of their own; `driver_faults=N` (with `CONFIG_FAULT_INJECTION`) makes every driver in a domain fail at about every Nth fault point, all the time (N well above the points a start passes, about 3000 for the Intel network card, or no start ends); `selftest.sweep=all` makes the self-test try every fault point of a driver instead of a sample (minutes instead of seconds: use `--timeout` as well), and `selftest.sweep=N` N of them for each thing the driver is made to do: a fault of the USB controller takes two seconds, since every device has to come back, so all of its points would take hours.

A shell, BusyBox's `ash`, unmodified and static:

```
cargo xtask busybox --arch x86                       # once per architecture: download, check, build under target/busybox/
cargo xtask run --arch x86 --cmdline rdinit=/bin/sh    # a shell on the serial console; leave with `exit`
cargo xtask run --arch x86 --cmdline root=/dev/vda     # BusyBox's init from the QEMU machine's virtio disk, with a shell on the console
cargo xtask run --arch x86 --cmdline "rdinit=/bin/sh ip=10.0.2.15::10.0.2.2:255.255.255.0::eth0:off"   # a shell with the network up: wget http://10.0.2.2:PORT/ reaches the host
```

`cargo xtask busybox` fetches BusyBox 1.37.0 from busybox.net, checks it against its published SHA-256 and builds it statically under `target/busybox/<arch>/` (musl on x86-64, glibc on AArch64). BusyBox is C and GPL-2.0; none of it is in the tree. Once it is built, every initramfs `xtask` makes for that architecture carries `/bin/busybox` with a link for each applet, and the self-test runs its shell.

How the pieces fit:

- `cargo xtask` is an alias (see `.cargo/config.toml`) for running the `xtask` host program.
- `build` compiles `kestrel-kernel` for `x86_64-unknown-none` and `kestrel-boot` for `x86_64-unknown-uefi`, lays out the EFI system partition in `target/esp` (`EFI/BOOT/BOOTX64.EFI` is the loader, `kestrel/kernel.elf` the kernel) and writes it as a FAT32 image, `target/esp.img`, which QEMU boots. Optional files the loader picks up: `kestrel/initrd` and `kestrel/cmdline`. File names must fit the 8.3 format; the image writer (`tools/xtask/src/fat.rs`) has no long file name support.
- `test` boots that directory with the `isa-debug-exit` device. The kernel writes `0x10` to port `0xF4` on success, which makes QEMU exit with status 33; `0x11` (status 35) on failure or panic. `xtask` requires both the line `KESTREL-SELFTEST: PASS` and status 33, within 240 seconds (`--timeout SECONDS` changes that). With BusyBox built, more boots follow, with the virtio disk, the NVMe disk and the USB stick as the root and a script on it as init, and with `CONFIG_FAULT_INJECTION` one from the virtio disk in which the disk's driver keeps failing (`driver_faults=2000`), which the script must not notice and in which the kernel must report at least one restart.
- On arm64 there is no loader. `build` compiles the kernel for `aarch64-unknown-none-softfloat` and turns the ELF file into a flat image (`tools/xtask/src/image.rs`), `target/aarch64-unknown-none-softfloat/<profile>/kestrel.img`, which starts with the header of a Linux arm64 `Image`. QEMU's `virt` machine (with `gic-version=3`) loads it with `-kernel` and passes a device tree. The kernel ends the run through semihosting, so QEMU's exit status is the kernel's code itself: 16 for success, 17 for failure.
- For the OnePlus 6, `build` packages the kernel as an Android boot image; `Documentation/arch/arm64/oneplus-enchilada.md` describes it, together with what to expect on the phone.
- OVMF under KVM sometimes hangs before it boots anything. `test` notices when the loader's first line has not appeared after 20 seconds, says so, and boots again (up to six times). Such a stall says nothing about the kernel.

Before every commit: `cargo fmt --all`, `make check`, `make audit`, and `make test ARCH=x86` and `make test ARCH=arm64`. After touching trap entry, stacks or the panic path, also `make crash` for both.

## 5. Repository layout

The tree is laid out like the Linux source tree, so that things are where a kernel developer looks for them. The unit is still the Cargo crate: each directory below holds whole crates.

```
arch/                   everything specific to one processor architecture
  Kconfig               the board choice
  x86/
    kernel/             the trusted core's x86-64 code (part of kestrel-core)
    kernel/kestrel.lds  linker script of the kernel image
    boot/uefi/          kestrel-boot: the UEFI loader
    configs/            q35_defconfig
    selftest/           the self-test's x86-64 parts (test program, devices)
  arm64/
    kernel/             the trusted core's AArch64 code (part of kestrel-core)
    kernel/kestrel.lds  linker script of the kernel image
    boot/dts/           device trees of real machines (qcom/sdm845-oneplus-enchilada.dts)
    configs/            virt_defconfig, oneplus-enchilada_defconfig
    selftest/           the self-test's AArch64 parts
kernel/
  core/                 kestrel-core: the trusted core, the only unsafe code
  sched/                kestrel-sched: scheduling policy
  sync/                 kestrel-sync: wait queues, condition variables, semaphores
  async/                kestrel-async: per-CPU executor for futures
  cap/                  kestrel-cap: capabilities
  domain/               kestrel-domain: isolation domains
  linux/                kestrel-linux: the Linux ABI
mm/                     kestrel-mem: memory policy
rust/
  kernel/               kestrel-rfl (crate name `kernel`): Linux's Rust driver API on Kestrel
  macros/               its procedural macros (fmt!, #[pin_data], #[vtable])
samples/rust/           Linux's Rust driver samples, unchanged, as tests of kestrel-rfl
drivers/
  base/                 kestrel-driver: the driver model (typed registers and DMA memory, PCI drivers)
  fbcon/                kestrel-fbcon: text console on a framebuffer
  rtc/                  kestrel-rtc: real-time clock drivers (PL031, CMOS, Qualcomm PMIC)
  gpio/                 kestrel-gpio: GPIO controllers (PL061)
  i2c/                  kestrel-i2c: I2C controllers (Qualcomm GENI)
  tty/serial/           kestrel-serial: serial (UART) drivers (Qualcomm GENI)
  input/                kestrel-input: input drivers (gpio-keys, the Qualcomm PMIC power key, RMI4 touch screens)
  spmi/                 kestrel-spmi: SPMI controllers (the Qualcomm PMIC arbiter)
  mfd/                  kestrel-mfd: multi-function devices (the Qualcomm SPMI PMICs)
  power/reset/          kestrel-power-reset: restart reasons (Qualcomm PON, reboot modes)
  power/supply/         kestrel-power-supply: batteries and chargers (TI BQ27xxx fuel gauges, Qualcomm SMB2)
  soc/qcom/             kestrel-qcom-soc: Qualcomm SoC services (command DB, RPMh)
  clk/qcom/             kestrel-qcom-clk: Qualcomm clock controllers (RPMh clocks, SDM845 GCC)
  pmdomain/qcom/        kestrel-qcom-pmdomain: Qualcomm power domains (RPMh)
  pinctrl/qcom/         kestrel-qcom-pinctrl: Qualcomm pin controllers (the SDM845 TLMM, the PMIC GPIOs)
  regulator/            kestrel-regulator: regulator drivers (fixed, Qualcomm RPMh)
  nvmem/                kestrel-nvmem: small non-volatile memories (Qualcomm QFPROM fuses, read only)
  phy/qualcomm/         kestrel-qcom-phy: Qualcomm PHYs (the SDM845's QMP UFS PHY and QUSB2 USB PHY)
  ufs/                  kestrel-ufs: UFS host controllers (the core, PCI glue for QEMU, platform glue, Qualcomm's)
  thermal/qcom/         kestrel-qcom-thermal: Qualcomm temperature sensors (TSENS v2)
  cpufreq/              kestrel-cpufreq: CPU frequency drivers (Qualcomm CPUFreq HW; Linux's Rust cpufreq-dt as a test)
  usb/dwc3/             kestrel-dwc3: the DesignWare USB3 controller as a USB device, and Qualcomm's glue around it
  usb/host/             kestrel-xhci: the xHCI USB controllers of PCs
  usb/storage/          kestrel-usb-storage: USB sticks and disks (bulk-only transport, on kernel::scsi)
  hid/usbhid/           kestrel-usbhid: USB keyboards and mice in the boot protocol
  usb/gadget/           kestrel-usb-gadget: USB gadget drivers (composite devices, serial and network functions, g_serial, g_cdc, gadgets through configfs)
  video/fbdev/          kestrel-fbdev: framebuffer drivers (simple-framebuffer's clocks, supplies and power domains)
  virtio/               kestrel-virtio: virtio transports (the modern PCI transport)
  block/                kestrel-block-drivers: block drivers (virtio-blk; Linux's Rust rnull, unchanged)
  nvme/host/            kestrel-nvme: NVMe disks on PCI Express
  net/                  kestrel-net-drivers: network drivers (virtio-net; Intel's e1000e; Linux's Rust PHY drivers, unchanged)
fs/                     kestrel-vfs: the virtual file system, a RAM file system, the initramfs
  lfs/                  kestrel-lfs: Kestrel's native log-structured file system
  pstore/               kestrel-pstore: the console's log across a restart (Linux's ramoops)
  ext2/                 kestrel-ext2: the second extended file system, read and written
block/                  kestrel-blk: the block layer, the RAM disk, the page cache, partitions, disks by name
net/                    kestrel-net: Ethernet, ARP, routes, IPv4, IPv6, TCP, UDP and ICMP, per core
init/                   kestrel-kernel: the kernel image (main, the self-test)
lib/
  bootinfo/             kestrel-bootinfo: loader-to-kernel protocol
usr/
  selftest/             a user-mode program the self-test runs as a Tier 2 domain
  bench/                a static Linux program that times system calls, for `cargo xtask bench`
  linux-test/           a static Linux program the self-test runs from the initramfs
tools/
  xtask/                build, run, test, crash, bootimg, audit, miri, configuration
scripts/config          change .config from the command line, as in Linux
Documentation/          this guide, the changelog, kbuild/ (configuration), arch/ (boards)
Kconfig, Makefile       the configuration options; make targets as in Linux
CREDITS, COPYING, LICENSES/   who wrote what; the license
Cargo.toml              workspace (edition 2024, panic = abort)
rust-toolchain.toml     toolchain pin
.cargo/config.toml      the `cargo xtask` alias; kernel code model flags
```

File systems go under `fs/` (the VFS is `fs/` itself, a file system of its own gets `fs/<name>/` when it outgrows a module); the block layer and networking will get `block/` and `net/`; translated drivers go under `drivers/`.

Two things differ from Linux and are worth knowing:

- **The trusted core is one crate spread over two places.** Its generic code is in `kernel/core/src/`; its architecture code is in `arch/<arch>/kernel/` and is pulled in from `kernel/core/src/arch.rs` with `#[path]`. All `unsafe` in the kernel is in those directories and nowhere else, and `cargo xtask audit` counts both against the core's size budget.
- **The memory mechanism is in the core** (`kernel/core/src/mm/`), because it is unsafe by nature. `mm/` at the top holds the policy on top of it.

### arch/x86/boot/uefi (the loader)

A freestanding UEFI application. It is not part of the kernel and may use `unsafe` (it talks to firmware).

| File | Role |
| --- | --- |
| `main.rs` | `efi_main`: read files, load the ELF, build page tables, exit boot services, convert the memory map, jump to the kernel |
| `efi.rs` | The minimal slice of the UEFI ABI that is used |
| `elf.rs` | Bounds-checked ELF64 parser over a byte slice |
| `paging.rs` | Initial page tables |
| `serial.rs` | COM1 output for loader messages |

### lib/bootinfo

`BootInfo` is a `#[repr(C)]` struct of `u64` fields holding physical addresses: memory map, kernel image location, ACPI RSDP or device tree blob, optional initrd and command line, boot stack. On x86-64 the loader fills it in; on AArch64 the kernel's entry code does, from the device tree. Constants: `PHYS_MAP_BASE = 0xFFFF_8000_0000_0000`, `KERNEL_BASE = 0xFFFF_FFFF_8000_0000`.

### kernel/core (kestrel-core)

| Module | Role |
| --- | --- |
| `boot` | `rust_entry`, access to `BootInfo`, memory map, command line, device tree |
| `cpu` | Per-CPU areas (`CpuLocal`), CPU counts; interrupts taken per CPU (`interrupts_taken`) and `request_report`, a non-maskable interrupt (x86-64) that makes a stuck CPU print where it is |
| `acpi` | Table discovery and the MADT, MCFG and DMAR parsers (host-testable; used on x86-64) |
| `fdt` | Flattened device tree parser, and the boot memory map built from a tree (host-testable; used on AArch64) |
| `irq` | Interrupt classification and dispatch; `IrqLine`, a device interrupt delivered to a task |
| `io` | `IoPort` (x86-64) and `IoMem`: claimed, checked access to device registers; the ranges the core reserves |
| `pci` | PCI configuration space through ECAM, enumeration, BAR sizing and placement, `PciFunction`: a claimed function, with the writes to configuration space it may make (parsers host-testable) |
| `dma` | `DmaSpace` and `DmaBuffer`: IO address spaces and the only memory devices may reach, the core's own allocations and pinned pages of programs; IO page tables; DMA faults |
| `time` | Monotonic clock (`now()`), the per-CPU timer, the `TimerHandler` hook |
| `task` | Tasks, direct context switching, park/unpark, the `Scheduler` trait, preemption, `PreemptGuard`, idle tasks; CPU time per task (`Task::cpu_time`) and `Task::kick` (interrupt the CPU a task runs on) |
| `arch` | The interface every architecture provides; the list is the module documentation of `kernel/core/src/arch.rs` |
| `arch::x86::boot` | `_start`, platform bring-up (ACPI, APICs) |
| `arch::x86::cpu` | The x86 part of the per-CPU area (`GS` base), CPU protection features, protection keys for kernel pages (PKS) |
| `arch::x86::gdt` | Per-CPU GDT and TSS, fatal-exception stacks |
| `arch::x86::idt` | IDT, shared by all CPUs |
| `arch::x86::trap` | Per-vector entry stubs, `TrapFrame`, dispatch |
| `arch::x86::context` | `context_switch` and the first stack frame of a new task; `gate_enter` and `gate_abort` for panic recovery |
| `arch::x86::user` | `UserContext`, entry to ring 3, the `syscall` and trap return paths |
| `arch::x86::fpu` | FPU/SSE/AVX enable, save and restore of user state |
| `arch::x86::intc`, `apic`, `ioapic` | Interrupt vectors; local APIC (x2APIC or xAPIC), IPIs, timer; I/O APIC routing |
| `arch::x86::timer` | Clock calibration against the PIT |
| `arch::x86::smp` | Trampoline and start-up of the other processors |
| `arch::x86::io`, `regs`, `serial` | Port I/O; control registers, MSRs, CPUID, TSC; 16550 UART |
| `arch::x86::iommu` | VT-d: remapping units from the DMAR, root and context tables, invalidation, fault records |
| `arch::arm64::boot` | The arm64 image header and entry assembly (EL2 to EL1, entry page tables, MMU on); builds `BootInfo` from the device tree; platform bring-up |
| `arch::arm64::cpu` | The per-CPU pointer (`TPIDR_EL1`), the exception stack, privileged-access-never |
| `arch::arm64::trap` | Exception vectors, `TrapFrame`, dispatch |
| `arch::arm64::context` | `context_switch`, `gate_enter`, `gate_abort` |
| `arch::arm64::user` | `UserContext`, entry to EL0 and the way back |
| `arch::arm64::fpu` | Save and restore of the vector registers |
| `arch::arm64::intc` | GIC version 3: distributor, redistributors, CPU interface |
| `arch::arm64::iommu` | The IOMMU the device tree names: SMMUv3 (stream table, context descriptors, command and event queues), or the SMMUv2 below |
| `arch::arm64::smmuv2` | Arm's MMU-500, an SMMUv2, as on the SDM845: a context bank per DMA space, stream matching for the masters the device tree lists, Qualcomm's quirks, faults read from the banks; the display the boot loader left on in an identity-mapped space of its framebuffer alone |
| `arch::arm64::scm` | Qualcomm's firmware calls (SMCCC SiP, with the calling convention probed): only named calls with checked arguments, those the core needs (the SMMU's wait-safe toggle) |
| `arch::arm64::timer` | The generic (virtual) timer |
| `arch::arm64::smp` | PSCI: starting the other processors, restarting the machine |
| `arch::arm64::regs`, `serial` | System registers; PL011 UART found through the device tree |
| `console` | Console lock, the `kprint!`, `kprintln!`, `info!`, `warn!`, `error!` macros, and `set_sink` for a second output such as a framebuffer |
| `panic` | Panic handler: hand a recoverable panic to `recover`, otherwise print and stop |
| `power` | Stop the machine and report a result to QEMU; restart the machine |
| `recover` | `catch`: run a closure on its own stack and turn a panic in it into `Err(Fault)` |
| `exchange` | The exchange heap: `RRef<T>`, owned values that move between domains and are freed with the domain that holds them; `Exchangeable`, what may cross a boundary |
| `mm::buddy` | Buddy allocator over a safe metadata array (host-testable) |
| `mm::page_table` | Four-level page-table editor, generic over how tables are reached and over the entry format (`X86_64`, `AArch64`) (host-testable) |
| `mm::frame` | The global frame pool built from the boot memory map, with a per-CPU cache of single frames |
| `mm::slab` | Slab bookkeeping: size classes, per-slab bitmaps, depots (host-testable) |
| `mm::kspace` | The kernel address space, the kernel virtual area, guarded kernel stacks |
| `mm::large`, `mm::slots` | Heap blocks larger than the frame pool's pieces, mapped page by page; the bookkeeping of their addresses (host tests) |
| `mm::vm` | User address spaces (`VmSpace`), user frames (`UFrame`), TLB shootdown; `VmSpace::protect` (change permissions in place, telling whether a frame is held elsewhere: copy-on-write) and `compare_exchange_u32` on a word of user memory (futex words) |
| `mm::pinned` | `PinnedPages`: user frames held for a device's DMA (Linux's `pin_user_pages`). See "Direct I/O" under "PCI and DMA" |
| `mm::shared` | Copies in and out of memory that devices or programs use at the same time. An aligned number of 2, 4 or 8 bytes moves with one access (Linux's `READ_ONCE` and `WRITE_ONCE`), so a device never sees half a ring index |
| `mm::heap` | The heap behind `alloc`: per-CPU object caches over slabs, whole frames for large requests, the `MemoryPolicy` hook |
| `mm::pages` | Which pages of a heap's own address ranges are mapped and in use (host-testable) |
| `mm::domain_heap` | `DomainHeap`: a heap with addresses of its own that can be thrown away whole, and with a protection key where the CPU has them; `in_kernel_heap`; which heap a task allocates from |
| `sync` | `SpinLock` (masks interrupts while held), `Once`, `IrqGuard`; blocking `Mutex` and `RwLock`; `spsc`, a lock-free single-producer single-consumer ring (host-testable); `rcu`, read-copy-update (`synchronize`, `call_rcu`, `Rcu::replace_deferred`); `lockdep`, the lock-order checker of debug builds |

The modules marked host-testable also compile for the host, so their unit tests run with plain `cargo test` and can run under Miri. Machine-facing modules are compiled only for the bare-metal target (`#[cfg(target_os = "none")]`).

### kernel/sched (kestrel-sched)

The scheduling policy, in safe Rust. It implements the core's `task::Scheduler` (which task next) and `time::TimerHandler` (when each CPU's timer fires); `init()` registers both. This is the main example of the mechanism/policy split: the core switches tasks and programs timers, this crate decides which task and when.

| Class | Rule |
| --- | --- |
| `Class::RealTime { priority, round_robin }` | Runs before all others, highest priority first; FIFO within a priority, optionally taking turns |
| `Class::Fair { weight }` | Shares the remaining time in proportion to weight (EEVDF); `Class::NORMAL` is weight 1024 |
| `Class::Idle` | Runs only when the CPU has nothing else |

- `spawn(name, f)` and `spawn_on(cpu, name, f)` start ordinary fair tasks; `spawn_with(name, class, cpu, f)` chooses class and pinning; `spawn_like(name, parent, f)` starts a task with another's class, weight and CPU affinity (new Linux threads and processes).
- `set_affinity(task, cpus)` keeps a task on a set of CPUs (it moves at once if it is elsewhere); `set_weight(task, weight)` changes a fair task's weight (nice values).
- Core groups: `create_group(guaranteed, limit)` and `spawn_in(&group, ..)` give a set of tasks CPUs of their own. `start_core_allocator(interval)` runs the control task that moves CPUs between groups as their load changes; it sleeps between rounds and shares CPU 0. `start_dedicated_core_allocator(cpu, interval)` gives it a CPU of its own on which it polls, for intervals down to microseconds.
- `sleep`, `sleep_until`, `park_timeout`, and `wake_at` for futures: a tree of timers per CPU. A timer leaves it when its sleeper is woken early; the `Alarm` that `wake_at` returns stops its timer when it is dropped.
- `runtime(task)`: CPU time used.
- `watchdog::start(interval, rounds)`: the lockup detector. Every round it interrupts every other CPU and compares their interrupt counts; a CPU whose count stood still for `rounds` rounds runs with interrupts masked and is reported (`lockups_found`), with the CPU's own report of where it is on x86-64. `CONFIG_LOCKUP_DETECTOR` starts it (500 ms, 4 rounds) when the kernel runs a program.
- Time slice: 3 ms, only enforced when a task of the same class waits. When a fair task's slice ends it competes with the waiting ones and carries on if it is still the one EEVDF would pick.
- A task's policy state (`SchedAttr`: class, pinning, lag, run time, last CPU) is stored as the task's `data`. Tasks not started through this crate (the main task) are treated as ordinary fair tasks.
- Per-CPU state is behind one spin lock per CPU. The policy never holds two of them at once.

### kernel/cap (kestrel-cap)

Capabilities, in safe Rust: how code outside the kernel will name kernel objects. A `Capability` pairs an object (`Arc<dyn Any + Send + Sync>`) with `Rights`; a `CapTable` maps `Handle`s to capabilities for one holder.

```rust
let table = CapTable::new();
let handle = table.insert(Capability::new(Arc::new(vm), Rights::MAP | Rights::GRANT))?;
let vm: Arc<VmSpace> = table.object(handle, Rights::MAP)?;       // checked: handle, rights, type
let weaker = table.duplicate(handle, Rights::MAP)?;              // rights only ever shrink
table.grant(handle, &other_table, Rights::MAP)?;                 // needs Rights::GRANT
```

A `Handle` is an index plus a use count of its slot, so a handle to a removed entry stays invalid even after the slot is reused. `Handle::from_raw` accepts any number; the table decides whether it names anything, which is what a system-call layer needs.

### kernel/domain (kestrel-domain)

Isolation domains, in safe Rust: parts of the kernel whose failure must not take the rest down. `Domain::call(action)` runs code inside a domain. If it panics, or touches memory that is not there, the call returns `Err(DomainError::Fault(fault))`, the domain is marked faulted, and later calls return `Err(DomainError::Dead)` until `restart()`.

Each incarnation of a domain has a heap of its own. What code allocates while it is inside the domain comes from that heap; a fault throws the whole heap away, without running a destructor, and a restart begins with an empty one. `memory()` reports what the heap holds; `with_memory_limit()` bounds it, and a call that needs more faults. See "Domains and their memory" under the rules.

`Domain::call_with(argument, function)` is how data crosses: argument and result have to be `Exchangeable`, which plain data and `RRef`s are and `Box` and `Vec` are not.

`Service<S>` and `domain_interface!` put an interface in front of a domain; `Supervisor` restarts what fails (`supervisor.rs`); `inject` makes a domain fail on purpose. `Life` (`life.rs`) names one incarnation of a domain, for code that is entered again and again on a domain's behalf (a driver's interrupt handlers, timers and work): see "Drivers in domains" under the rules. `Tier2` (`tier2.rs`) is a domain of the other kind: a separate program running at user privilege in an address space of its own. See "Tier 2 domains" under the rules.

### mm (kestrel-mem)

The memory policy, in safe Rust. It implements the core's `mm::MemoryPolicy`: how many free objects of each size a CPU caches, how many empty slabs the heap keeps, and how many free frames a CPU caches. `init()` registers it; `report()` returns the frame counters, and `report().uncommitted_frames()` is the figure to compare when looking for leaked frames.

### kernel/sync (kestrel-sync)

Blocking synchronisation in safe Rust, built on the core's `Mutex`, `RwLock`, `SpinLock` and `park`/`unpark`: `WaitQueue`, `Condvar` and `Semaphore`, each with a timed variant through `kestrel_sched::park_timeout`. `channel::spsc` is a blocking channel over the core's lock-free ring, for handing work from one CPU to another.

### kernel/async (kestrel-async)

Futures, in safe Rust. `init()` starts one executor per CPU (a kernel task pinned to that CPU, real-time at priority 98, since drivers' interrupt handlers run there: a future must be brief between two waits). `spawn(future)` queues a future on the calling CPU's executor and returns a `JoinHandle`; `block_on(future)` runs one on the calling task. Async forms of waiting: `yield_now`, `sleep`, `sleep_until`, `interrupt(&line)`.

Rules for code inside a future:

- Do not block the worker: no `Mutex::lock`, `kestrel_sched::sleep`, `IrqLine::wait`, `Task::join` or `block_on`. Use the async forms.
- A waker may be called from interrupt context. Wakers from this crate only take spin locks and unpark a task, which is fine there.

### drivers/base (kestrel-driver)

The driver model every driver is written against, in safe code on top of the core's handles. No driver writes a raw register offset or a raw byte of DMA memory.

```rust
registers! {
    struct EduRegisters {
        0x00 => ro identification: u32,
        0x08 => rw factorial: u32,
        0x60 => wo interrupt_raise: u32,
    }
}
dma_layout! {
    struct Descriptor { address: u64, len: u32, flags: u16, next: u16 }
}

struct EduDriver;
impl PciDriver for EduDriver {
    fn name(&self) -> &'static str { "edu" }
    fn matches(&self) -> &'static [PciMatch] { &[PciMatch::Device { vendor: 0x1234, device: 0x11E8 }] }
    fn probe(&self, function: PciFunction) -> Result<pci::Device, String> {
        let registers = EduRegisters::new(function.bar(0)?)?;   // checked against the BAR's size once
        let interrupt = pci::interrupt(&function)?;             // MSI if safe here, else the pin
        Ok(Arc::new(Edu { registers, interrupt, function }))
    }
}
pci::probe(&[&EDU_DRIVER]);                                     // claims matching functions
```

| Module | Role |
| --- | --- |
| `registers` | `registers!`: a register block with offsets, widths and access (`ro`, `wo`, `rw`), checked against the range when made; `reg().read()`, `.write(v)`, `.modify(f)`; a write to a read-only register does not compile (host tests) |
| `dma` | `dma_layout!`: structures as a device lays them out (in order, little-endian, unpadded); `DmaArray`, an array of them in a DMA buffer (host tests) |
| `pci` | `PciDriver`, `PciMatch`, `probe` (claim every matching function nobody holds; the first driver whose probe succeeds keeps it), `bound`, `bound_device` (lend the driver's device out), `unbind`; `interrupt` (MSI, else INTx) and `next_interrupt` (a future) |

The self-test's edu driver (`init/src/selftest/driver.rs`) is a complete example.

### rust/kernel (kestrel-rfl)

The API of Linux's Rust `kernel` crate (Linux 7.3.5), implemented on Kestrel, in safe code. Its crate name is `kernel`, so a driver says `use kernel::prelude::*` as it does in Linux. Linux's Rust drivers build against it with small patches, and drivers translated from C are written against it too, so that every driver looks like a Linux Rust driver. [driver-status.md](driver-status.md) lists which drivers exist.

What it has so far: errors with Linux's numbers (`EINVAL`, `EPROBE_DEFER`, ...); `KBox`, `KVec` and the allocation flags; `CStr` (Rust's, written `c"..."`), `CString`, and `fmt!`, which every printing macro uses; `pr_info!` and the rest, `dev_info!` and the rest; initialisers (`PinInit`, `Init`, `pin_init!`, `try_pin_init!`, `#[pin_data]`, `#[pinned_drop]`); `Arc`, `ARef`, `Mutex`, `SpinLock`, `new_mutex!`; devices in their contexts (`Device<Normal>`, `Device<Bound>`, `Device<Core>`); device tree properties (`FwNode`: `property_read`, `children`, `property_get_reference_args`, ...); OF and ACPI ID tables; platform devices and drivers (`platform::Driver`, `module_platform_driver!`); I2C client drivers (`i2c::Driver`, `module_i2c_driver!`, `i2c_device_table!`, `I2cClient`, `I2cAdapter::get`, `I2cBoardInfo`, `i2c::Registration`); `Devres`; mapped registers (`IoMem`, the `Io` trait, `read_poll_timeout`); interrupt handlers (`irq::Registration`, `ThreadedRegistration`); DMA memory (`kernel::dma`: `Coherent<T>` and `Coherent<[T]>`, `CoherentHandle`, `DmaMask`, `Attrs`, `DataDirection`, and the `dma::Device` mask setters, on platform devices behind an IOMMU) with `kernel::transmute` (`FromBytes`, `AsBytes`); PCI drivers (`kernel::pci`: `pci::Driver`, `pci_device_table!`, `pci::Device` with its BARs, `enable_device_mem`, `set_master`, interrupt vectors and configuration-space reads, on the core's `PciFunction`; DMA through the function's IOMMU space); clocks (`Clk`, and `clk::bulk_get_all`, `bulk_prepare_enable` and `bulk_disable_unprepare` for all of a device's clocks); `Delta`, `Instant`, `fsleep`, `udelay`.

A platform driver:

```rust
use kernel::{device::Core, io::Io, of, platform, prelude::*};

struct MyDriver;

kernel::of_device_table!(TABLE, <MyDriver as platform::Driver>::IdInfo, [(of::DeviceId::new(c"vendor,device"), ())]);

impl platform::Driver for MyDriver {
    type IdInfo = ();
    type Data<'bound> = kernel::io::mem::IoMem<'bound, 0x1000>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&TABLE);

    fn probe<'bound>(pdev: &'bound platform::Device<Core<'_>>, _info: Option<&'bound ()>) -> impl PinInit<Self::Data<'bound>, Error> + 'bound {
        let regs = pdev.io_request_by_index(0).ok_or(ENODEV)?.iomap_sized::<0x1000>()?;
        dev_info!(pdev.as_ref(), "version {:#x}\n", (&regs).read32(0));
        Ok(regs)
    }
}

kernel::module_platform_driver! { type: MyDriver, name: "my_driver", authors: ["..."], description: "...", license: "GPL v2", }
```

How the platform bus works: `platform::Bus::populate(tree)` makes a device for every enabled node with a `compatible` string at the top of the device tree, in bus nodes (`simple-bus` and the like), under `/firmware` and under `/reserved-memory`, as Linux does. Each gets Linux's name (`9010000.pl031`), its register ranges from `reg` translated through the buses' `ranges`, and its interrupts from `interrupts` or `interrupts-extended`. `ThisModule::init()` (the `THIS_MODULE` that `module_platform_driver!` defines) registers a driver; the bus offers it every unbound device its table matches. Before the probe the bus selects the device's pins, gives the clocks in `assigned-clocks` the rates in `assigned-clock-rates` and attaches the power domain; a provider that is missing defers the probe. A probe that fails with `EPROBE_DEFER` is tried again whenever another device gets bound. `Bus::unbind`, `Bus::unregister` and `Bus::reprobe` undo and redo bindings. The kernel's bus is `platform::BUS`; tests make their own.

As in Linux, `populate` also makes a device of the `simple-framebuffer` under `/chosen`, and none of OPP tables (`operating-points-v2`, Linux's `of_skipped_node_table`).

Late in boot the kernel turns off what nobody uses, as Linux does (`init/src/drivers.rs`, `late_cleanup`), in this order:

- `kernel::driver::sync_state`, Linux's fw_devlink `sync_state` in its default strict mode: a provider registers a hook with `sync_state::set(node, hook)` (genpd providers get `pm_domain::of_genpd_sync_state` on their own), and it runs once every device whose node, or a node inside it, refers to the provider (by `clocks`, `power-domains`, `*-supply`, `required-opps`, `interconnects` and the other properties fw_devlink follows) has a driver bound, and the kernel has called `sync_state::resume()` after its drivers started. A node with no device of its own counts as the nearest device above it; the provider's own device does not count. `sync_state::pending()` and `resume()` say what each provider still waits for (`sync_state() pending due to ...`).
- `clk::disable_unused`, Linux's `clk_disable_unused`: clocks that are on, that no consumer enabled and that are not `CLK_IGNORE_UNUSED`, leaves first. `clk_ignore_unused` on the command line lists them instead.
- `pm_domain::power_off_unused`, Linux's `genpd_power_off_unused`: domains on with no users. A domain that was on when its provider registered it stays on until the provider's `sync_state` (genpd's `stay_on`). `pd_ignore_unused` keeps them all.
- `regulator::late_cleanup`, Linux's `regulator_init_complete`, 30 s later from a task of its own: regulators that are on, that no consumer enabled, that are not always on and whose constraints let their status change (all regulators of a device tree). A regulator that cannot say whether it is on (an RPMh one nobody voted for) is left alone. `regulator_ignore_unused` keeps them all.

Where it differs from Linux, always on the side of safety, because Kestrel allows `unsafe` only in its core:

- Functions that are `unsafe` in Linux are safe here (requesting an interrupt, for example); a driver drops the `unsafe` block around the call.
- Initialisers build a value and pin it afterwards, instead of writing it into pinned memory. Kestrel's locks do not need to be pinned, so the difference shows only for types that are `!Unpin`, which cannot be boxed through these helpers.
- A device in a narrower context contains the one in the wider context (`Device<Bound>` holds a `Device<Normal>`), so the dereference between contexts is a field borrow, not a cast.
- A bound driver's data may borrow from its device (`Data<'bound>`). Linux keeps it in the C structure and erases the lifetime; here binding starts a future that owns the device, runs `probe`, keeps the data on its own stack while it waits to be unbound, then runs `unbind` and drops the data (`rust/kernel/src/driver.rs`). The bus polls the future once to bind and once to unbind.
- Interrupt handlers run in a task (on an async executor, or a kernel task of their own, FIFO 50 as on Linux, for threaded ones), never in the core's interrupt context, and they own what they use (`'static`); a handler that needs the registers holds an `Arc` of a `Devres`. Dropping the registration stops the handler and waits for a running call.
- A `Devres` stops giving access when its driver is unbound; the value inside is dropped with the `Devres`, not at unbinding. The core keeps every device handle sound on its own, so this is a matter of correctness, not of memory safety.
- An access outside a register mapping panics; Linux rejects constant offsets while compiling.
- DMA memory is reached by copying (`read`, `write`, `read_slice`, `write_slice` and the like on `Coherent`), not by references (`as_ref`, `io_project!`): a device may change it at any moment. An allocation is a buffer of the core's on the device's DMA space, within its coherent mask; without an IOMMU it fails with `ENODEV`.
- ACPI ID tables are accepted but match nothing: Kestrel has no ACPI namespace yet.
- The procedural macros (`rust/macros`) are written without `syn`, since Kestrel takes no outside crates; they cover the forms drivers use.

Kestrel's own additions, for what Linux's Rust crate has no API for yet, each shaped like Linux's C API so that translated drivers keep their structure: clock providers (`kernel::clk::provider`: `ClkOps` is `clk_ops`, `register`, `add_hw_provider` with `OneCell`, fixed clocks from the device tree; Linux's Rust crate has only the consumer side, `Clk`, which is here too), `kernel::regmap` (`Regmap` over memory-mapped registers or any `RegmapBus`: `read`, `write`, `update_bits`, `read_poll_timeout`), `kernel::reset` (`ResetOps` is `reset_control_ops`; consumers get lines with `ResetControl::get`), `kernel::pm_domain` (`GenericPmDomain` with subdomains, user counts and performance votes; providers by `#power-domain-cells`; the platform bus attaches a device with a single `power-domains` entry before its probe and defers the probe while the provider is missing), `kernel::sync::{Completion, WaitQueue}`, `kernel::rtc` (a real-time clock class shaped like Linux's C one: `RtcOps` is `rtc_class_ops`, `Registration` makes `rtc0`, `rtc1` and so on, `update_irq` reports alarms), `kernel::io::port` (I/O ports of PCs: `pdev.ioport_by_index(0)?`, `inb`, `outb`), ISA interrupts (`irq::Source::Isa`), devices the device tree does not describe (`Bus::add_device`, bound to the driver of the same name), Linux's `driver_override` (`Bus::set_driver_override`: only the named driver binds the device, by name), a bound device's DMA context to keep and share with devices that have none of their own (`dma::DmaDevice`, for a QUP wrapper's serial engines), regulator providers (`kernel::regulator::driver`: `RegulatorOps` is `regulator_ops`, `RegulatorDesc` with linear ranges, `of_get_regulator_init_data`, `register` with Linux's machine constraints, supplies and enable GPIOs; consumers use Linux's Rust `Regulator`), interrupt domains (`kernel::irq::domain`: `IrqChip` is `irq_chip`, `add_linear` registers a controller behind the GIC, whose interrupts get virtual numbers, with level and edge flows as Linux's `handle_level_irq` and `handle_edge_irq`; the platform bus maps such interrupts from the device tree and defers a probe while the controller is missing), pin control (`kernel::pinctrl`: `PinctrlOps` is `pinctrl_ops`, `pinmux_ops` and `pinconf_ops` in one, the generic device tree parser and `pinconf_generic` packing, pin ownership as Linux's, hogs; the platform bus selects a device's `init` or `default` state before probe and its `default` state after, and releases its pins at unbind) and GPIO (`kernel::gpio`: `GpioChipOps` is `gpio_chip`'s operations, `add` with `gpio-reserved-ranges` and `gpio-ranges`; consumers get a `consumer::GpioDesc` with Linux's polarity rules and quirks; a chip may read its own specifiers, `of_xlate`), SPMI (`kernel::spmi`: `ControllerOps` is `spmi_controller`'s operations, devices by USID from the device tree, register access and a regmap over it), the I2C adapter side (`kernel::i2c`: `Algorithm` is `i2c_algorithm`, `AdapterRegistration::add` is `i2c_add_adapter` with `of_i2c_register_devices`, numbered by the `i2cN` aliases, clients named `10-0055` and matched by `compatible` or by their type; `I2cAdapter::transfer` is `i2c_transfer` with `I2cMsg` for `struct i2c_msg`; `master_send`, `master_recv` and the `smbus_*` calls, emulated over I2C messages with packet error checking as Linux's `i2c_smbus_xfer_emulated`; `client_busy` for `/dev/i2c-N`), serial ports (`kernel::serial`, shaped like Linux's serial core: `UartOps` is `uart_ops`, `UartDriver` is `uart_driver`, `add_one_port` is `uart_add_one_port`; a driver takes bytes to send with `UartPort::fifo_out` and hands received ones to `push_rx`, whose receiver only queues them, as Linux defers its flip buffer pushes; the core holds no lock across a call into the driver), input (`kernel::input`: `InputDev` is `input_dev` before registration, with keys, switches, absolute axes and their `struct input_absinfo`, fingers in slots (`mt`, Linux's `input-mt.c`) and autorepeat (one task for all devices); `InputDevice::event` filters as Linux's `input_handle_event` does, drops what changes nothing, and passes frames up to `SYN_REPORT` to every `Handler`, such as `kestrel-linux`'s evdev) reboot notifiers (`kernel::reboot`: `register_reboot_notifier`, `kernel_restart(cmd)`), generic PHYs (`kernel::phy`: `PhyOps` is `phy_ops`, `add_provider` is `of_phy_provider_register` for providers with `#phy-cells = <0>`; consumers get a `Phy` by `phy-names` with `Phy::get` and call `init`, `power_on`, `set_mode`, `calibrate`, counted as Linux counts them, so that the provider sees only the first `init` and `power_on` and the last `exit` and `power_off`; a missing provider defers the probe) and SCSI (`kernel::scsi`, shaped like Linux's midlayer: `HostTemplate` is `scsi_host_template` with `queuecommand`, `eh_abort_handler`, `eh_host_reset_handler` and, for hosts without a working interrupt, `mq_poll`; `Command` is `scsi_cmnd`, completed with `done`; `Host::scan` finds the logical units and binds `scsi::sd`, translated in part from Linux's `sd.c`, which lists the disks as `sda` and so on in `kestrel_blk::genhd`; `ScsiDevice::execute_cmd` is `scsi_execute_cmd`, with a timeout that aborts and then resets the host, and keeps the command's tag busy if neither works; a read-only host (`HostConfig::read_only`) fails every command but the ones that read with `EROFS` before the driver sees it, except writes inside a unit's write windows, `ScsiDevice::allow_writes`). Virtio (`kernel::virtio`, shaped like Linux's C API in `virtio.h` and `virtio_config.h`, whose bus is `drivers/virtio/virtio.c`): a transport registers each device it finds with `Registration::add` and its `ConfigOps` (`virtio_config_ops`); drivers implement `virtio::Driver` with a `virtio_device_table!` and their feature bits (`FEATURES`, Linux's `feature_table`), and bind as `virtio_dev_probe` binds them: `DRIVER`, the features both sides offer plus the transport features the ring and the transport take, `FEATURES_OK` read back, `probe`, then `DRIVER_OK` unless the driver made the device ready itself; configuration reads retry while the generation counter moves (`cread8` to `cread64`, `cread_bytes`), configuration changes reach `Driver::config_changed` while reporting is on. Kestrel only takes virtio 1.0 devices that reach memory through the IOMMU: one without `VIRTIO_F_VERSION_1` or `VIRTIO_F_ACCESS_PLATFORM` gets no driver. The bus, not the driver, resets the device when the driver is unbound, after its `unbind` and before its data is dropped, then deletes the queues. `kernel::virtio::ring` is the split ring, translated from Linux's `virtio_ring.c`: `vring_create_virtqueue`, `add_sgs`, `kick` (with `kick_prepare` and `notify`, and event index suppression), `get_buf`, `disable_cb`, `enable_cb`, `enable_cb_delayed`, `detach_unused_buf` and the transport's `interrupt` (`vring_interrupt`); a queue breaks itself when the device names a descriptor that starts no chain. Buffers are `Sg` ranges of the device's DMA allocations (`Device::dma`), checked to lie inside them: Kestrel has no streaming mappings, so a buffer freed while the device holds it only faults at the IOMMU. `dma::dma_wmb` and `dma_rmb` order a driver's writes and reads of shared memory. PCI functions' capabilities are found with `find_capability` and `find_next_capability`. Interrupts can also be requested for any node (`IrqRequest::of_irq_get`, `of_irq_get_byname`) or for a virtual number a GPIO gave (`IrqRequest::from_virq`).

Since 5.17, for USB on the phone: `kernel::nvmem`, small non-volatile memories such as fuses (`NvmemOps` with `reg_read`, `register` for a provider's node, whose children are its cells; a consumer gets a cell with `NvmemCell::get` and reads it with `read` or `read_variable_le_u32`). There is no way to write. `kernel::usb::gadget` is the USB device side: the driver of a device controller makes a `Gadget` (`GadgetOps` is `usb_gadget_ops`) with its endpoints (`Ep`, `EpOps`) and adds it with `add_gadget`; a gadget driver (`GadgetDriver`) registered with `register_driver` is bound to a free controller, now or when one comes. A `Request` is owned: `Ep::queue` hands it to the controller and completion hands it back, so its buffer is never shared with the hardware. `kernel::usb::ch9` has the descriptors and requests of chapter 9 of the USB specification. `usb::gadget::fake` is a controller with a host plugged into it for host tests.

Since 5.18, for gadgets made by user space: configfs groups can have default groups (`DefaultGroup`, `Group::with_groups`), which come and go with them, and take links to groups of another type (`LinkOperations` with `allow_link` and `drop_link`; `links:` in `configfs_attrs!`). A linked group cannot be removed. `NetDeviceOps` has `open` and `stop`, called when the interface goes up and down.

Since 5.10, for thermal management and frequency scaling: Linux's Rust `kernel::cpu` (CPU numbers and each CPU's device, its node found by hardware id under `/cpus`; `cpu::register` makes them, with or without a device tree), `kernel::cpumask` (a mask is one word: at most 64 CPUs), `kernel::opp` (operating performance points from `operating-points-v2` tables or added by drivers, shared tables (`opp-shared`), `opp-supported-hw`, `Config` with clock, regulator and property names; `Table::set_rate` is `dev_pm_opp_set_rate`, which runs the clock at the requested rate as the clock rounds it under the lowest OPP at or above it, sets the OPP's supplies and votes the performance state its `required-opps` names (the required OPP's `opp-level`) in the power domain the bus attached the device to; rate 0 drops the vote) and `kernel::cpufreq` (drivers, policies and frequency tables with Linux's Rust API; the `performance`, `powersave`, `userspace` and `schedutil` governors, `schedutil` fed by each CPU's idle time from the core; a policy whose CPU node has `#cooling-cells` is a cooling device; `/sys/devices/system/cpu/cpufreq/policyN`). Kestrel's own: `kernel::sysfs` (the tree mounted at `/sys`: directories, attribute files asked on each read and write, links) and `kernel::thermal` (shaped like Linux's thermal core: zones from the device tree's `thermal-zones` with trips and hysteresis, a hardware window per zone (`set_trips`), passive polling, the `step_wise` governor, cooling devices bound by `cooling-maps`; a critical trip restarts the machine into its boot loader, where Linux powers off, so that a phone on `fastboot boot` comes back ready for the next image; `/sys/class/thermal`). `pm_domain::set_performance_state` is `dev_pm_genpd_set_performance_state` for a device the bus attached.

Since 5.13, for block drivers and for Linux's `rnull`: Linux's Rust `kernel::block::mq` (`Operations` with `queue_rq`, `commit_rqs`, `complete` and `poll`; `TagSet::new(hw_queues, tags, 1)`; `GenDiskBuilder` with capacity, block sizes, `rotational` and, Kestrel's, `read_only` and `write_cache`; `GenDisk`, a `kestrel-blk` device listed in `genhd` under its name until it is dropped). A request reaches `queue_rq` with a tag of its hardware queue; `Request::end_ok`, `end` and `complete` end it, only from its last reference. Kestrel adds what Linux's C helpers give and its Rust API lacks so far: `op` (`ReqOp::Read`, `Write`, `Flush`), `sector`, `sectors`, `bytes`, `tag`, `hw_queue` and the data, `with_data`. A request dropped unended fails with `EIO`, ending twice does nothing, and `ENOMEM`, `EBUSY` or `EAGAIN` from `queue_rq` requeue the request after a millisecond. Linux's `module!` declares a module whose `Module` or `InPlaceModule` value lives until it ends (`ThisModule::start` and `exit` for tests). `kernel::configfs` has Linux's Rust API (`Subsystem`, `Group`, `AttributeOperations`, `GroupOperations` with `make_group` and `drop_item`, `configfs_attrs!`) on a small file system of its own, mounted at `/sys/kernel/config`: an attribute's `show` fills a page, each write (up to a page less a byte) goes to `store`, `mkdir` asks `make_group` and `rmdir` of a group without groups calls `drop_item`, none with a lock of the tree held. And `Box` in the prelude (it is `KBox`), `kernel::str::{kstrtobool, kstrtobool_bytes, Formatter}`, `TryFrom<&CStr>` for `CString`, `kernel::page::PAGE_SIZE`; `new_mutex!` evaluates its value where it is written, as Linux's does.

Since 5.14, for network drivers: Kestrel's `kernel::net` (Linux's Rust crate has no network-device API yet): `NetDeviceOps` with `open`, `stop` and `start_xmit`, `register_netdev`, which names the device `eth%d` in `kestrel-net`, and `NetDevice` for the carrier, received frames and the transmit queue's stop and wake; `Napi` and `NapiScheduler` poll receive work outside the interrupt, with a budget, as Linux's NAPI does. Linux's Rust `kernel::net::phy`: `Driver` with `#[vtable]`, `Device`, `DeviceId`, `reg`'s `C22`, `C45` and `Mmd`, `Registration` and `module_phy_driver!`, on a translation in part of Linux's phylib (the generic Clause 22 and Clause 45 code, indirect MMD access, the link capabilities and the state machine). Kestrel's `kernel::net::phy::mdio` is the bus side: a `MiiBus` is scanned for PHYs as `mdiobus_register` does, and `connect` gives a MAC driver its PHY (the generic driver if none claims it) and calls it back on each link change; the state machine runs when the MAC driver calls `poll`. `kernel::net::phy::fake` simulates buses and Clause 22 and Clause 45 PHYs for tests. Linux's Rust `kernel::firmware` (`Firmware::request` and `request_nowarn`): a file comes from the firmware built into the kernel, then through the loader `init` installs, which reads `/lib/firmware` as Linux does; names that are absolute or contain `..` are refused. And `kernel::sizes`, and `kernel::uapi` with the constants of Linux's `mii.h`, `mdio.h` and `ethtool.h`.

Since 5.15, for the virtio drivers to do all that Linux's do: the packed ring and indirect descriptors in `kernel::virtio::ring`, `Device::virtqueue_reset`, `Device::config_changed` (Linux's `virtio_config_changed`), `Binding::on_shutdown` and `driver::bus::device_shutdown` (Linux's `device_shutdown`, called by `kernel_restart`, `kernel_halt` and `kernel_power_off`), `kernel::workqueue::system()` with `Queue::try_spawn` and `Work` (C's `work_struct`: `schedule`, `disable`, `disable_sync` and `enable` are `schedule_work`, `disable_work`, `disable_work_sync` and `enable_work`; since 5.20 `schedule_after` is `schedule_delayed_work`), `NetDeviceOps::set_rx_mode`, `set_mac_address` and the VLAN filter operations with `NetDevice::notify_peers`, Linux's queue limits in `GenDiskBuilder` (`max_hw_sectors`, `max_segments`, `max_segment_size`, `max_hw_discard_sectors`, `discard_granularity`, `max_write_zeroes_sectors`), discard and write-zeroes requests (`ReqOp::Discard`, `ReqOp::WriteZeroes`, `Request::nounmap`), `kernel::dma::max_mapping_size` and `virtio::Device::max_dma_size`. Kestrel's alone: `Request::lend_data`, which hands a read's data back in a driver's DMA memory (a `Coherent<[u8]>`) instead of a copy, since Kestrel's devices cannot reach the reader's pages.

Host tests of drivers: `kernel::testing::FdtBuilder` builds a device tree; `kernel::io::fake` makes a range of simulated registers or I/O ports (memory, or a model function that answers accesses); `kernel::irq::fake::raise(irq)` runs a handler; `kernel::print::take_log()` returns what was printed; `kernel::pci::fake` makes PCI functions with configuration space, BARs and interrupts; `kernel::dma::fake` gives devices DMA memory; `kernel::virtio::fake` puts a simulated virtio device on the bus, behind a simulated PCI function, whose queues a test's function serves; the clock moves only when something sleeps. `samples/rust` uses all of it to run Linux's `rust_driver_platform.rs`, `rust_driver_i2c.rs`, `rust_i2c_client.rs` and `rust_configfs.rs`.

### drivers/rtc (kestrel-rtc)

Real-time clock drivers translated from Linux 7.3.5 onto `kestrel-rfl`, one module per Linux file: `rtc_pl031` (QEMU `virt`), `rtc_cmos` with `mc146818_lib` (PCs). `MODULES` lists them for the kernel to start. At boot (`init/src/drivers.rs`) the kernel makes the platform devices of its device tree, registers the CMOS clock on x86 by hand (ports 0x70 and 0x71, interrupt 8, as Linux's `add_rtc_cmos`), starts the modules, sets the wall clock from `rtc0` and makes `/dev/rtcN`. Programs reach the clocks through `/dev/rtcN` (`kestrel-linux`'s `rtcdev`: `RTC_RD_TIME`, `RTC_SET_TIME`, the alarm requests, and `read` for alarm events), so BusyBox's `hwclock` works.

### drivers/gpio (kestrel-gpio) and drivers/input (kestrel-input)

`kestrel-gpio` has `gpio_pl061`, QEMU `virt`'s GPIO controller, whose lines' interrupts are a domain of its own. `kestrel-input` has `gpio_keys` (buttons, switches and axes on GPIO lines: `virt`'s power button on the PL061, the phone's volume keys on PMIC GPIOs, and its alert slider and hall sensor on TLMM lines) and `pm8941_pwrkey` (the phone's power key, in the PMIC's power-on block; the same driver handles the RESIN input, which the OnePlus 6 leaves unused), and `rmi4` (Synaptics touch screens on I2C: `driver` finds the chip's functions and has its interrupt, `f01` is device control, `f12` touch, `sensor_2d` the axes; `replacement` is for the controllers of replacement screens, which are no RMI4 chips but answer what the phone's own driver asks). Its host tests have a simulated chip of either kind. Each input device gets `/dev/input/eventN` (`kestrel-linux`'s `evdev`) if it is there when the drivers have started. With `CONFIG_INPUT_EVBUG` the kernel prints every event on the console (`evbug`, after the handler Linux had until 6.5), which is how keys are checked on a phone with no shell. The self-test has `cargo xtask test` press `virt`'s power button and reads the press from the device's evdev client.

### drivers/soc/qcom, drivers/clk/qcom, drivers/pmdomain/qcom, drivers/pinctrl/qcom, drivers/regulator, drivers/spmi, drivers/mfd, drivers/power/reset, drivers/i2c

The Qualcomm drivers of the OnePlus 6, translated from Linux 7.3.5 onto `kestrel-rfl`, one module per Linux file, each crate with a `MODULES` list that `init/src/drivers.rs` starts:

- `kestrel-qcom-soc`: `cmd_db` (the command DB the always-on processor keeps in reserved memory: resource names to addresses), `rpmh_rsc` and `rpmh` (requests to the resource power manager through the application processor's RSC), and `qcom_geni_se` (the QUP wrapper's driver, which shares its AHB clocks with the serial engines below it, and `GeniSe`, the helpers the engines' protocol drivers use: setup, FIFO packing, clock levels, commands, and the engine's own DMA (SE DMA: `tx_dma_prep` and `rx_dma_prep` copy through a buffer on the wrapper's DMA context, a `GeniDma`; GPI DMA is refused); every register access is refused with `EIO` unless the engine's clocks are on, since an unclocked access hangs the SoC; an engine with an OPP table sets its rate through it, which votes for the CX level the rate needs, as Linux's do). `testing` has a simulated RSC and command DB, and a simulated QUP (`testing::qup`: clocks, wrapper and one engine, counting unclocked accesses) for host tests.
- `kestrel-qcom-clk`: `clk_rpmh` (the crystal and other clocks RPMh controls), Qualcomm's common clock code (`common`, `clk_branch`, `clk_rcg2`, `clk_alpha_pll`, `gdsc`, `reset`) and `gcc_sdm845`, the global clock controller: clocks, power switches (GDSCs, as power domains inside CX) and block resets of nearly every peripheral. Controllers are described by static tables, as in Linux; `qcom_cc_really_probe` registers a runtime clock per entry, skipping those in the node's `protected-clocks`. The GCC's tables were converted from Linux's by a script and checked against them.
- `kestrel-qcom-pmdomain`: `rpmhpd`, the RPMh power domains (CX, MX and the rest), held at their highest level until their `sync_state`, which drops each to what its consumers vote for, as Linux's does.
- `kestrel-qcom-pinctrl`: `pinctrl_spmi_gpio` (the PMICs' GPIOs: the volume keys' lines) and `pinctrl_msm`, the Qualcomm TLMM (mux, bias, drive strength, GPIO lines and their interrupts through one summary interrupt), and `pinctrl_sdm845`, the SDM845's tables, generated from Linux's file. Lines the device tree reserves for the secure world (`gpio-reserved-ranges`) are refused as pins, GPIOs and interrupts, since touching them faults the bus. Started first, as most devices have a pin state to select before their probe.
- `kestrel-spmi`: `spmi_pmic_arb`, the PMIC arbiter (versions 2, 3 and 5): SPMI register access and the PMICs' interrupts, as an interrupt domain.
- `kestrel-mfd`: `qcom_spmi_pmic`, which reads each PMIC's revision and makes devices of its functions.
- `kestrel-power-reset`: `qcom_pon`, which writes the reason of a restart where the boot loader reads it (`bootloader` restarts into fastboot), with the reboot-mode library.
- `kestrel-rtc` also has `rtc_pm8xxx`, the PMIC's clock, which keeps time with the phone switched off.
- `kestrel-i2c` (`drivers/i2c`, the controllers of Linux's `drivers/i2c/busses`; the I2C core is `kernel::i2c`): `i2c_qcom_geni`, the I2C controller of a GENI serial engine, in FIFO mode, and by DMA for messages of 32 bytes or more where an IOMMU confines the wrapper, as Linux does. Its interrupt handler fills and drains a copy of the current message, never the caller's buffer. Each controller registers an adapter and a client per child node; the engine's clocks stay on while it is bound.
- `kestrel-serial` (`drivers/tty/serial`, the UART drivers of Linux's `drivers/tty/serial`; the serial core is `kernel::serial`, the terminals `kestrel-linux::serialtty`): `qcom_geni_serial`, the UART of a GENI serial engine: `qcom,geni-debug-uart` in FIFO mode (`ttyMSM0`, which must be alias `serial0`) and `qcom,geni-uart` by DMA where the wrapper is behind an IOMMU, else in FIFO mode (`ttyHSn`, from its `serialN` alias or the first line after the highest). The engine's interrupts are masked at probe and its clocks are on only while the port is open. No earlycon on it. `console` is Kestrel's own: the kernel console on a port of `kernel::serial` (`console=ttyGS0` or `console=ttyMSM0,115200n8`, set up by `init/src/serial_console.rs`). Printing puts the text in a ring without a lock, from any context, and a task carries it to the port whenever there is one with somebody at the other end, so the port may come late or go; the ring keeps the last 64 KiB. What arrives is typed on the console's terminal. A panic's message does not get out, because no task runs then.
- `kestrel-regulator` (`drivers/regulator`, not Qualcomm-specific): `fixed` (rails of one voltage, switched by a GPIO or not at all) and `qcom_rpmh_regulator` (the LDOs, SMPSes and BOB of the PM8998, PMI8998 and PM8005, voted through RPMh).

### drivers/ufs (kestrel-ufs) and drivers/phy/qualcomm (kestrel-qcom-phy)

UFS storage, translated from Linux 7.3.5 onto `kestrel-rfl` in part:

- `ufshcd` is the host controller core (Linux's `drivers/ufs/core/ufshcd.c`): enabling the controller, UIC commands (`dme_get`, `dme_set`), link startup, NOP OUT, query requests, the device's initialisation flag, UTP transfer requests with one PRD entry and a DMA buffer per slot, completion by doorbell, QUERY TASK and ABORT TASK for a command that times out and, if that fails, a host reset that brings the controller, the device and the link back (`ufshcd_reset_and_restore`), and a SCSI host (`Hba::add_scsi_host`) whose commands go to slots 1 and up (slot 0 is for device management). A glue driver describes its controller with `VariantOps`: hooks around enabling and link startup, `init`, `exit`, `device_reset`, and `writable`, which is `false` unless the glue says otherwise. On a host that is not writable the SCSI host is read-only, and query requests are limited to reads and setting fDeviceInit (`query_allowed`).
- `ufshcd_pci` is the PCI glue, for QEMU's UFS (`1b36:0013`, the one writable host). Its interrupt pin is not routed on x86 (no ACPI `_PRT`), so there the host is polled (`HostConfig::polled`).
- `ufshcd_pltfrm` is the platform glue: registers, the `vdd-hba`, `vcc`, `vccq` and `vccq2` supplies at their `-max-microamp` loads, every clock the node names, the interrupt. It gets everything before it powers anything, so a probe that is deferred changes nothing. The clocks run at the rates the boot loader left.
- `ufs_qcom` is Qualcomm's controller (Linux's `drivers/ufs/host/ufs-qcom.c`, version 3 controllers only, the SDM845's): the PHY's reset, a bit in the host's own registers, offered as a reset controller; the PHY's power-up sequence before the controller is enabled; the UniPro core clock's cycles before link startup; the device reset GPIO. Its hosts are read-only.
- `kestrel-qcom-phy` has `phy_qcom_qmp_ufs`, the QMP UFS PHY (`drivers/phy/qualcomm/phy-qcom-qmp-ufs.c`) with the SDM845's tables: supplies, clocks, the reset the host offers, then the SerDes, lane and PCS tables and a wait for the PCS to be ready, through `kernel::phy`. `phy_qcom_qusb2` is the high-speed USB PHY (`phy-qcom-qusb2.c`): the SDM845's table with the overrides the board's device tree gives, the calibration fuse, and the PLL's lock. What both share (register access, supplies, clocks) is in `common`.

`init/src/drivers.rs` starts both after the other drivers, then offers the PCI functions to `kernel::pci`'s drivers (`pci::BUS.populate()`), which is when QEMU's controller binds.

The host tests (`cargo test -p kestrel-ufs -p kestrel-qcom-phy`) run the drivers against a simulated UFSHCI with a device behind it, and a simulated PHY, on the fake I/O, DMA and interrupts of `kestrel-rfl`. `cargo xtask test` gives both QEMU machines a UFS controller with a GPT disk (`tools/xtask/src/gpt.rs`): `kestrel-data` holds a known pattern, `kestrel-scratch` is written and read back by the self-test. On the phone the self-test checks that every logical unit is read-only, reads it and finds its partitions. One partition of a read-only host may still be written: `scsi::sd::allow_partition_writes(label)` opens the partition with that GPT label (exactly one, on an `sd` disk) for writes, the unit gets a write window (`ScsiDevice::allow_writes`) through which the midlayer passes WRITE(10)/(16) commands that lie wholly inside it and SYNCHRONIZE CACHE (`allowed_in_windows`), and the disk tells the block layer which ranges it takes (`Device::writable`). `init` opens what `rw_partitions=NAME,...` names, and only `userdata`, which the phone's boot loader recreates (`fastboot -w`); with it the phone's self-test writes three blocks of `userdata`, reads them back through the partition and the whole disk and restores them.

### drivers/usb/dwc3 (kestrel-dwc3)

The DesignWare USB3 controller (DWC_usb3, release 2.50a and later) as a USB device at high or full speed, translated from Linux's `drivers/usb/dwc3` onto `kernel::usb::gadget`, one module per Linux file:

- `dwc3` (`core.c`): the registers, starting and stopping the controller and its PHY, and the driver for `snps,dwc3`.
- `gadget` (`gadget.c`): endpoints, requests and events. Every endpoint but endpoint zero has a ring of transfer blocks in DMA memory, started when the endpoint is enabled; a request adds blocks and tells the controller to look again. The data of a request is copied to and from DMA memory made with the request, because the controller reaches nothing else. The state is behind one lock, let go around every call into the gadget driver (`Locked::unlocked`). When the controller and the driver no longer agree on the events, a work item starts the controller again.
- `ep0` (`ep0.c`): control transfers. The driver answers the requests about the controller's own state (address, halts, test modes) and leaves the others to the gadget driver.
- `dwc3_qcom` (`dwc3-qcom-legacy.c`): Qualcomm's glue, `qcom,dwc3`: clocks, reset, the USB 2 PHY's clock in place of a SuperSpeed PHY's, and telling the controller that there is a cable. The controller is its child device.

There is no DWC3 device in QEMU; on the OnePlus 6 the driver carries the kernel console. `cargo test -p kestrel-dwc3` runs the driver on a simulated controller with a host at the other end of the cable (`src/tests/sim.rs`), which fails a test when the driver does what the databook forbids; the serial gadget enumerates and moves data over it.

### drivers/usb/gadget (kestrel-usb-gadget)

What a machine is to the USB host it is plugged into, translated from Linux's `drivers/usb/gadget` onto `kernel::usb::gadget`:

- `composite` (`composite.c`): devices put together from functions: descriptors, strings, configurations and the standard control requests. A function answers its control requests with `Setup::Reply` or `Setup::Receive`.
- `f_acm` (`function/f_acm.c`): the CDC-ACM serial function, which Linux, Windows and macOS drive without a driver of their own.
- `u_serial` (`function/u_serial.c`): what serial functions share: the ports `ttyGS0` and up, serial ports of `kernel::serial`. The host is made to wait while nobody reads.
- `f_ncm` (`function/f_ncm.c`): a network interface as a CDC NCM function. Transfers carry up to 32 frames; frames gather while two transfers are on their way.
- `u_ether` (`function/u_ether.c`): the interface `usb0` behind it, a network device of `kernel::net` that is there with or without a host.
- `serial` (`legacy/serial.c`): `g_serial`, a device that is one or more serial ports (0525:a4a7).
- `cdc2` (`legacy/cdc2.c`): `g_cdc`, a network interface and a serial port in one device (1d6b:0104), with NCM where Linux has ECM.
- `configfs` (`configfs.c`): gadgets that user space makes in `/sys/kernel/config/usb_gadget`, from `ncm` and `acm` functions. The files are read when a controller's name is written to `UDC`; changing them later changes the next device. The interface or port belongs to the function's directory, so one can be in several configurations.

`CONFIG_USB_CONFIGFS` turns the last on. Of `g_serial` and `g_cdc` at most one is there from boot, by a choice in the configuration (`CONFIG_USB_G_SERIAL`, `CONFIG_USB_CDC_COMPOSITE` or neither); it holds the controller, so a board whose user space makes the gadget needs neither. The controllers are in `/sys/class/udc`.

`cargo test -p kestrel-usb-gadget` runs them against the simulated controller of `kernel::usb::gadget::fake`.

### drivers/virtio (kestrel-virtio)

The virtio PCI transport, translated from Linux's `drivers/virtio/virtio_pci_modern_dev.c` (`virtio_pci_modern_dev.rs`: the vendor capabilities and the common, notification, interrupt status and device-specific structures they point at, each a `Window` into a mapped BAR that does nothing outside itself and reads 0 once the driver is unbound), `virtio_pci_common.c` (`virtio_pci_common.rs`: the PCI driver, which binds Red Hat/Qumranet functions 0x1000 to 0x107f, leaves legacy devices alone, and registers each function on `kernel::virtio::BUS`, and the interrupt handlers) and the configuration operations of `virtio_pci_modern.c` (`virtio_pci_modern.rs`: features, status, reset, queue setup and teardown). The interrupt vectors are requested when the function is bound, not when a driver asks for queues as in Linux: a handler lives as long as the PCI binding, the queues as long as the virtio driver's, and the handlers find the queues through a table that `find_vqs` fills and `del_vqs` empties. With MSI-X the configuration vector is 0 and queue `n`'s is `n + 1` if the function has the vectors, else the queues share vector 1 (Linux's fallbacks); without MSI-X the legacy pin and the interrupt status register serve everything, which is what AArch64's `virt` machine uses, since it has no ITS. A reset waits at most a second for the device, and the capability search ends on a looping list (Linux would wait and search for ever).

The ring (`kernel::virtio`'s `Virtqueue`, from Linux's `virtio_ring.c`) has both formats: split, and packed (`VIRTIO_F_RING_PACKED`, with its wrap counters, buffer IDs and event suppression) where the device offers it. A chain of more than one buffer goes through an indirect table (`VIRTIO_RING_F_INDIRECT_DESC`) when the ring has a descriptor for its head, falling back on direct descriptors when there is no memory for a table; tables are kept for reuse. With `VIRTIO_F_RING_RESET` one queue can be reset alone (`Device::virtqueue_reset`: the driver gets back what the device did not use and the ring starts over). Small configuration fields are read in one access, without the generation counter, as Linux's `virtio_cread8/16/32` are; all four feature words are read and written, as Linux 7.3.5's 128 feature bits have it. Configuration changes reach a driver through `config_changed` only once it allows them, as Linux holds them back during probe. Before the machine restarts, halts or powers off, `driver::bus::device_shutdown` runs every bound device's shutdown, newest first; the virtio bus's breaks the queues, waits for running callbacks and resets the device, so that nothing touches memory once the IOMMU is reset.

QEMU's virtio devices bypass the IOMMU unless they are started with `iommu_platform=on`, and then they offer `VIRTIO_F_ACCESS_PLATFORM`; `cargo xtask` starts `virtio-rng-pci,disable-legacy=on,iommu_platform=on` on both machines, and the self-test drives it with a small entropy driver of its own (`init/src/selftest/virtio.rs`), through MSI-X on x86 and the pin on AArch64. The host tests (`cargo test -p kestrel-virtio`; `kernel::virtio`'s own are in `kestrel-rfl`) bind simulated functions laid out as QEMU's, whose register model walks the rings through the IOMMU's view of DMA memory and interrupts through MSI-X or the pin.

### drivers/block (kestrel-block-drivers)

Block drivers from Linux's `drivers/block`, on `kernel::block::mq`, started by `init/src/drivers.rs` after the virtio transport:

- `virtio_blk` (translated in part from Linux's `virtio_blk.c`): virtio's block device. It takes the features Linux's driver takes from QEMU's disks and reads the configuration where Linux reads it: the capacity, `blk_size`, the topology, `size_max`, `seg_max`, the read-only bit, the cache mode (before the device is ready), the discard and write-zeroes limits. It takes a queue per CPU up to the device's `num_queues` (`VIRTIO_BLK_F_MQ`), builds its disk with Linux's queue limits (`virtblk_read_limits`; the block layer splits requests to them, so a 1 MiB read reaches QEMU as the 2032 and 16 sectors Linux sends, in place or not), and sends each request as a header, its data in segments the device accepts and a status byte, mapped to an error as Linux maps it; a discard or write-zeroes request carries one range instead of data. With indirect descriptors every request takes one ring entry, so the queue is as deep as the ring. A request of 64 KiB or more whose data is in a program's pages is mapped for the device where it is (`Request::map_data`). Any other moves through a buffer in the device's DMA memory, since `kestrel-blk`'s buffers are not the device's to see; finished requests' buffers are kept, mapped, for the next ones of the same size (8 MiB a disk at most), a read's buffer is lent to the reader with the data in it (`Request::lend_data`), and the status byte is set invalid before the device gets a kept buffer, so a device that writes none fails the request. Completions are taken from the queue under its lock and ended outside it. Disks are `vda`, `vdb` and so on (Linux's `virtblk_name_format`); an index is used again once its disk is gone. Zoned devices, `GET_ID`, resizing and polled queues are left out.
- `rnull` (Linux's `drivers/block/rnull/rnull.rs` and `configfs.rs`, unchanged): Linux's Rust null block driver. `mkdir /sys/kernel/config/rnull/NAME` makes a device; `blocksize`, `size` (MiB), `rotational` and `irqmode` (0: end in `queue_rq`, 1: through `complete`) set it up while it is off, and `power` turns it on (a disk called `NAME` that completes every request without touching its data) and off.

`cargo test -p kestrel-block-drivers` drives virtio-blk against `kernel::virtio::fake`, on split and packed rings (reads, writes and flushes, discards and write-zeroes, the device's error statuses, a queue per CPU, the segment limit, indirect tables, a read-only device, removal, names) and rnull through configfs. In QEMU, `cargo xtask` gives both machines `virtio-blk-pci,disable-legacy=on,iommu_platform=on` with the disk image `target/disk-<arch>.img` (see `tools/xtask`); the self-test mounts it and runs its BusyBox in a `chroot` (`init/src/selftest/virtio_blk.rs`), and makes, uses and removes an rnull disk from BusyBox's shell (`init/src/selftest/busybox.rs`).

### drivers/nvme/host (kestrel-nvme)

NVMe disks on PCI Express, translated in part from Linux's `drivers/nvme/host/pci.c` and `core.c`, on `kernel::block::mq`, started by `init/src/drivers.rs`. The driver runs in a domain of its own like the virtio drivers (`ISOLATED`).

- `spec`: registers, commands and what a controller says about itself. `queue`: a submission queue with its completion queue and their doorbells, in registers or, for an emulated controller that offers it, in memory (shadow doorbells). `admin`: the admin queue, one caller waiting for each command, and the events the controller tells of by itself. `io`: the disks' requests. `ctrl`: identifying the controller and its namespaces, their limits, and the disks (`nvme0n1`, the second number being the namespace's). `pci`: probe, interrupts and queues.
- Queues: one per CPU, up to what the controller and its interrupts allow, of 1024 entries at most. With MSI-X every queue has a vector; with one interrupt (the legacy pin on AArch64) one handler looks at all queues.
- Data of up to two pages is given by address, more as one scatter gather entry, or as a list of pages to a controller without those. Requests of 64 KiB or more use a program's own pages, others the driver's buffer pool, as virtio-blk's do.
- A command that fails is tried again up to five times unless the controller says not to. A command that does not end is the supervisor's business: it restarts the driver after 30 s, and the block layer makes the unfinished requests again. Linux aborts the command and resets the controller instead.
- Unlike Linux, which asks for no more than 128 KiB at a time from a disk behind an IOMMU, requests are as large as the controller and a mapping allow.

`cargo test -p kestrel-nvme` drives it against a simulated controller. In QEMU both machines have a `nvme` device with the image `target/nvme-<arch>.img`, the same contents as the virtio disk; the self-test runs BusyBox from it, and `cargo xtask test` boots from it.

### USB as a host: drivers/usb/host, drivers/usb/storage, drivers/hid/usbhid

The core is `kernel::usb` in `rust/kernel` and runs in the kernel proper; the controller's driver runs in a domain of its own.

- `kernel::usb::hcd`: what a controller's driver provides (`HostOps`: ports, slots, endpoints, transfers) and `Hcd`, the core's side of it. The core asks through `Hcd::ask`, and the answer must be `Copy`: memory the driver allocates is its domain's, and is gone when the driver is stopped. Transfers are numbers the core knows; when a driver goes, those it had end with an error.
- `hub`: root ports and plugged hubs, in one work queue for all controllers, translated in part from Linux's `hub.c`: settling, reset, addresses in Windows' order and then the standard's, power cycles for what does not answer, translators for slow devices behind fast hubs. `config`: descriptors, checked. `device` and `driver`: what drivers use. Linux's Rust `usb::Driver` with `probe` and `disconnect` is there, with synchronous transfers and a reusable one for interrupt endpoints as Kestrel's additions. `fake` is a controller with one port for the tests of drivers.
- `kestrel-xhci` (Linux's `drivers/usb/host/xhci*.c`): the controller is taken over from the firmware, reset and started; one command at a time, with abort when it does not answer; a ring for each endpoint; control, bulk and interrupt transfers. When it fails, it is restarted, and every device is found again: to its users that is as if it was unplugged and plugged in.
- `kestrel-usb-storage` (Linux's `drivers/usb/storage`): the bulk-only transport under `kernel::scsi`'s disk driver, with the care Linux takes with every USB disk (READ CAPACITY(10) first, 192 bytes of mode pages, a read before them, the last sectors one at a time).
- `kestrel-usbhid` (Linux's `usbkbd.c` and `usbmouse.c`): the boot protocol, which every keyboard and nearly every mouse knows.

Input devices and disks that come and go get and lose their nodes in `/dev/input` and `/dev` at once, as with devtmpfs.

`cargo test -p kestrel-xhci -p kestrel-usbhid -p kestrel-usb-storage` and `cargo test -p kestrel-rfl usb` run them against simulated controllers and devices. In QEMU both machines have a `qemu-xhci` with a keyboard behind a hub, a mouse, and a stick with the image `target/usb-<arch>.img`. The self-test asks `cargo xtask test` for what a person would do with a line `KESTREL-MONITOR N` (press a key, plug a mouse in, pull it out), which is answered on QEMU's monitor.

### drivers/net (kestrel-net-drivers)

Network drivers from Linux's `drivers/net`, started by `init/src/drivers.rs` with the other virtio drivers:

- `virtio_net` (translated in part from Linux's `virtio_net.c`): virtio's network device on `kernel::net`. It takes what Linux's driver takes from QEMU's card: the control queue with receive modes, VLAN filters, MAC address setting, announcements and guest offload control, and mergeable receive buffers. One receive and one send queue; receive buffers are mergeable ones sized from the average frame (a frame may span several), read by NAPI with a budget of 64; a frame goes out behind a zeroed header, and the send queue stops when fewer than two descriptors are free and wakes on the device's interrupt. Buffers are a page each and used again: the card is given as much of each as Linux's driver gives, and up to a queue's worth of send buffers are kept, so frames cost no DMA mapping or IOMMU flush. Control commands go one at a time, the driver spinning for the answer; the receive mode is set from a work item (`rx_mode_work`), and a configuration change is handled in one too, which makes the announcement the device asks for (gratuitous ARP) and acknowledges it. The MAC address and the link status come from the configuration. Offloads themselves, multiple queues and the device's MTU are left out.
- `e1000e` (translated in part from Linux's `drivers/net/ethernet/intel/e1000e`): Intel's 82571, 82572, 82573, 82574 and 82583 with copper ports; QEMU's `e1000e` is an 82574. The files are split like Linux's: `nvm` (the card's settings and address, only ever read), `phy`, `mac` (reset, address filters, link and flow control), `ring`, `netdev` and `pci`. The 82574 has three MSI-X vectors (receive, transmit, the rest); the others use MSI, and any card the shared pin if messages do not arrive, as on AArch64. Both rings have 256 descriptors, each with a buffer of its own that stays mapped, and frames are copied; interrupts are throttled by what the traffic looks like, as in Linux. `Adapter` has two locks that matter: `hw` may sleep and is held by whoever reconfigures the card, and `up` is the opposite of Linux's `__E1000_DOWN`: interrupts are turned on only with it held and true. Linux's watchdog timer is a work item: it follows the link, collects the counters and resets a card whose transmitter hangs. After a fault the stack opens the interface from inside `register_netdev`, before the driver has its `NetDevice`; `attach` starts the watchdog again for that case.
- `phy::ax88796b_rust` and `phy::qt2025` (Linux's `drivers/net/phy/ax88796b_rust.rs` and `qt2025.rs`, unchanged): Linux's Rust PHY drivers for Asix's AX88772A, AX88772C and AX88796B and for AMCC's QT2025, on `kernel::net::phy`. No machine Kestrel runs on has an MDIO bus yet.

`cargo test -p kestrel-net-drivers` drives virtio-net against `kernel::virtio::fake` through `kestrel-net`'s stack, on split and packed rings (ARP, datagrams both ways, more frames than buffers, frames over several mergeable buffers, a short frame, the link going down and up, a full send queue, control commands, buffers used again, removal), and the PHY drivers on simulated PHYs (`kernel::net::phy::fake`): matching by identifier, Asix's soft reset and its status read when the partner's `LPA` is zero, the reset on a lost link, suspend; QT2025's firmware in its program memory, its 10G status, and the revisions, firmware sizes and dead micro-controllers it refuses. In QEMU, `cargo xtask` gives both machines `virtio-net-pci,disable-legacy=on,iommu_platform=on` on QEMU's user network (the host is 10.0.2.2), and `cargo xtask test` runs an HTTP server on the host (`tools/xtask/src/http.rs`) and boots with `ip=` and `selftest.http=10.0.2.2:PORT`: the self-test's BusyBox checks the interface and the route, fetches a line and 1 MiB, and sends the 1 MiB back for the server to compare (`init/src/selftest/virtio_net.rs`). Both machines have an Intel card as well, `eth1`, on a user network of its own (10.0.3.0/24, the host is 10.0.3.2), so that an address says which card a frame went through; `init/src/selftest/e1000e.rs` configures it with BusyBox and does the same transfers. On the host, `tests/e1000e.rs` plays the card: registers, NVM, PHY and rings, as each of the variants. `init/src/selftest/phy.rs` runs the Asix driver on a simulated PHY in the kernel and reads a firmware file from `/lib/firmware`.

### drivers/power/supply (kestrel-power-supply)

Translated in part from Linux 7.3.5 onto `kestrel-rfl`'s `kernel::power_supply` (Kestrel's own API with the shape of Linux's class: `PowerSupplyOps` says which properties a supply has and what each reads; `Registration` makes `/sys/class/power_supply/NAME`):

- `bq27xxx_battery`: TI's fuel gauges with the BQ27421's registers; the OnePlus 6 has a BQ27411.
- `qcom_smbx`: the charger in the PMI8998 and PM660. At start it logs the limits the boot loader set.
- `qcom_smbx::charging`: whether the battery is charged, looked at every 5 s. It gets up to 500 mA only while the fuel gauge answers with 10 to 45 °C and a sane voltage, the device tree's `monitored-battery` takes that current and the boot loader's voltage, and the charger reports no trouble; anything else sets the current to 0 mA, as do unbinding and a restart. The charger's watchdog is armed before there is a current and petted only after a look, so charging also stops, after 24 s, when the kernel hangs. After that the charger stays off until something enables it again, which this driver does not do (Android's does).

The gauge is reached through a type that can only read (`Gauge`). Keep it so: Linux writes the device tree's battery data into it, which Kestrel must not. The charger's `Registers` writes five registers, each through a method of its own: the charging current (0 or 500 mA), the input limit (1500 mA on a wall charger, otherwise the boot loader's value), the watchdog's two settings and its petting. How a lithium battery is charged is decided there: do not write more, or other values, without the machine's owner agreeing to them. The charger's own temperature protection cannot be relied on: on the OnePlus 6 it is on, but always sees 25 °C. `cargo test -p kestrel-power-supply` runs both on simulated chips and fails if anything else is written.

### drivers/thermal/qcom (kestrel-qcom-thermal) and drivers/cpufreq (kestrel-cpufreq)

Translated from Linux 7.3.5 onto `kestrel-rfl`, started by `init/src/drivers.rs` after the RTCs:

- `tsens` (Linux's `drivers/thermal/qcom/tsens.c` and `tsens-v2.c`): the SDM845's two temperature sensor controllers, a thermal zone for each sensor the device tree's `thermal-zones` names, thresholds that follow the zone's trips, and the "uplow" interrupt that updates the zones. It reads SROT and writes only the TM thresholds and interrupt masks; it leaves the watchdog as the firmware set it, so the critical interrupt is requested only when the watchdog's bark is masked. Versions before 2 are left out.
- `qcom_cpufreq_hw` (Linux's `drivers/cpufreq/qcom-cpufreq-hw.c`): the OSM hardware of the SDM845. It reads each frequency domain's lookup table into a policy (the silver cluster runs from 300 to 1766.4 MHz, the gold one from 825.6 to 2803.2 MHz on the phone), checks the device tree's OPP table against it, switches by writing the row's index to the performance state register (the only register it writes), and offers each domain's frequency as a clock. The LMh throttling interrupt, interconnect votes and the energy model are left out.
- `rcpufreq_dt`: Linux's own Rust `drivers/cpufreq/rcpufreq_dt.rs`, built against `kestrel-rfl` without its three `unsafe` blocks, which Kestrel's API does not need. It is not started (no machine of ours uses `cpufreq-dt`); a host test scales CPUs through their OPPs with it.

The self-test reads every sensor of the phone, runs a software cpufreq driver through `/sys` from BusyBox and under `schedutil`, and times a loop on each of the phone's clusters at their lowest and highest frequency.

### samples/rust (kestrel-samples)

Linux's Rust driver samples, unchanged apart from their header (and kept out of rustfmt so that they stay identical), built against `kestrel-rfl` as tests of it. `rust_driver_platform.rs` binds to a test device tree and prints exactly what it prints on Linux. `rust_configfs.rs` is driven through configfs as a shell would drive it.

### drivers/fbcon (kestrel-fbcon)

The kernel console on a `simple-framebuffer`: the display a boot loader left on, described in the device tree. `font.rs` is a 5 by 9 bitmap font kept as readable art; `text.rs` lays text out on any `Surface` (wrapping to the top at the bottom of the screen instead of scrolling) and has host tests; `simplefb.rs` claims the framebuffer's memory with `IoMem` and registers the console with `console::set_sink`. The core replays what was printed before, so the screen shows the boot from its first line.

`kestrel-fbdev` (`drivers/video/fbdev`) has the other half of Linux's `simplefb.c`, translated in part onto `kestrel-rfl`: a platform driver for the same node that holds its clocks, its `*-supply` regulators and its power domains on while it is bound, so that the late cleanups below do not turn the display off under the console. Linux's populate makes `/chosen`'s framebuffer a platform device for it.

### fs (kestrel-vfs)

The virtual file system, in safe Rust and tested on the host (`cargo test -p kestrel-vfs`).

| Module | Role |
| --- | --- |
| `inode` | `Inode`, what a file system implements; `FileType`, `Metadata`, `DirEntry` |
| `vfs` | `Vfs` (the tree: root and mounts with their flags), `Location`, path resolution, `OpenFile` and `OpenOptions`; renaming and exchanging names (`rename_as`, `exchange_as`) |
| `ramfs` | A file system in memory: files, directories, symbolic and hard links, device nodes |
| `cpio` | The initramfs format (cpio "newc"): reading members, unpacking into a directory |
| `errno` | `Errno`, with Linux's numbers |

```rust
let vfs = Vfs::new(ramfs::new());
let root = vfs.root();
vfs.make_node(&root, "/etc", FileType::Directory, 0o755, (0, 0))?;
let file = vfs.open(&root, "/etc/hostname", OpenOptions { write: true, create: true, permissions: 0o644, ..Default::default() })?;
file.write(b"kestrel\n")?;
let usr = vfs.resolve(&root, "/usr/bin/..", true)?;      // a Location: where `..` leads from here
```

- A `Location` is an inode and the location it was reached from. That is what `..` uses, also out of a mounted file system, so there is no cache of names: every lookup asks the file system.
- Symbolic links are followed up to 40 times per resolution (`ELOOP` after). A mount on a mount point stacks, as in Linux.
- `OpenOptions` is the VFS's own: the Linux ABI translates `O_*` flags, whose bits differ between x86-64 and AArch64.
- No two inode locks are held at once (the RAM file system marks a directory it is removing first, under its own lock). Keep it that way in new file systems: the lock checker treats all inodes of a file system as one lock class.

At boot, `init/src/rootfs.rs` makes a RAM file system the root and unpacks the initramfs into it (`boot::initrd()`: the file `\kestrel\initrd` next to the kernel on x86-64, the device tree's `linux,initrd-start` elsewhere). `cargo xtask` builds a small initramfs for every run (`target/initramfs.cpio`); `--initrd FILE` boots with another.

### block (kestrel-blk)

The block layer, in safe Rust; host tests with a device in memory (`cargo test -p kestrel-blk`).

| Module | Role |
| --- | --- |
| `lib.rs` | `Device` (a driver: its size, its queues, `submit`, the most blocks a request may hold, what it takes of discards and write-zeroes), `Request` (owns its buffer), `Completion`, `Data` (a result: pieces in order, each in the heap or in `Memory` a driver lends until the last holder lets go), and `Disk`: what file systems use. `Disk` checks every request against the device, splits it to the device's limit as Linux splits bios (first into bios of at most 256 pages, then each on its own; the pieces end together, failing with the first that fails), and puts it on the queue of the CPU that makes it. `Disk::read_data` hands back the result as it is, without a copy; `Disk::transfer` moves a `Span` of pinned pages in place, for drivers that take it (`max_blocks_in_place`, `submit_in_place`), and copies what a driver handed back instead; `issue_discard` and `issue_zeroout` cut a range as Linux's `blkdev_issue_discard` and `blkdev_issue_zeroout` do (zeroing by writing zeros where the device has no write-zeroes) |
| `ramdisk` | `RamDisk`: a frame from the frame pool per block, taken on first write; a queue per CPU |
| `cache` | `Cache`: the page cache. Write-back, in shards with a lock each; drops the least recently used block (writing it out if dirty); `sync` writes dirty blocks in block order and flushes the device |
| `partitions` | `scan`: a disk's partition table, as Linux's `check_partition` reads it; `PartitionDevice`: a partition as a device of its own, a window on the disk. One format so far, GPT (`partitions/efi.rs`, translated from Linux's `block/partitions/efi.c`: the protective MBR, the primary and the alternate header, their CRCs and the entries' CRC). A partition that does not start and end on a whole block is skipped with a warning |
| `shell` | `Shell`: the disk the rest of the kernel holds, whose driver (`Backend`) may fail and come back: keeps each request until it is finished and gives it to the driver again after a restart. See "Drivers in domains" |
| `genhd` | The kernel's disks by name, as Linux's `add_disk`: `add_disk(name, device)` lists the disk (`sda`) and its partitions (`sda1`; `mmcblk0p1` after a name that ends in a digit) until the returned `DiskHandle` is dropped; `disks()` and `find(name)` look them up; `set_listener` names a function called after each change, outside the list's lock (init's keeps `/dev` in line, as devtmpfs does) |

A driver gets requests already checked: the block range lies inside the device and buffers are whole 4 KiB blocks. A device that says it is read-only (`Device::read_only`, Linux's `set_disk_ro`) never gets a write: `Disk` refuses it with `EROFS`, and a flush does nothing. A read-only device may still take writes in some ranges (`Device::writable`, which defaults to `!read_only`): `Disk` refuses every write outside them, and a partition (`PartitionDevice`) is writable only if its disk takes writes everywhere in it. Devices whose own blocks are not 4 KiB say so in `logical_block_size`. It completes each request's `Completion` with the buffer, from any context. A new driver implements `Device`; one with hardware queues reports them in `queues()`; a driver in `kestrel-rfl`'s style uses `kernel::block::mq` instead. The cache and the file systems hold the core's sleeping `Mutex` across a request, since a driver's request may wait for an interrupt (in host builds `Mutex` is a spin lock, which host devices that finish at once never hold for long).

### net (kestrel-net)

The network stack, in safe Rust; host tests (`cargo test -p kestrel-net`) run TCP over a link that loses, reorders and delays segments, and the stack over loopback and a simulated Ethernet segment.

| Module | Role |
| --- | --- |
| `ether` | Ethernet II frames (MAC addresses, the 1500-byte MTU; frames as long as their contents, as Linux's `eth_header` builds them, the device padding them) and ARP messages for IPv4 over Ethernet |
| `iface` | Interfaces on a driver's `Link` (a frame out, the MAC address, the MTU, the carrier): up, and running when the link has a carrier; IPv4 addresses, the first the primary; counters. Routes by longest prefix (the connected route of each address, and those added), an ARP cache per interface (a neighbour asked for holds up to three packets, is asked again every second and is given up after three tries), IPv4 fragmentation to the MTU, and the frames in: ARP answered and learnt, IPv4 for the host's own addresses and broadcast handed to the stack. The receive filter as Linux keeps it (promiscuous and all-multicast reception, the multicast groups, all hosts' group while up), told to the link on every change; a new hardware address, after which the neighbours are forgotten; gratuitous ARP when a driver's device has moved |
| `device` | The registry of network devices: a driver registers a `Link` under a name template (`eth%d`); the device joins the stack `set_home` names (`kestrel-linux`'s initial one), and the driver hands it frames through its `Registration` or a `Receiver` |
| `ipconfig` | Linux's `ip=`: `parse` reads it as `net/ipv4/ipconfig.c` does, `apply` gives an interface its address, brings it up and adds the default route |
| `dhcp` | The DHCP client for `ip=dhcp`: `Attempt::poll` sends what is due and takes the answers, with ipconfig.c's times (2 s at first, 7/4 as long each time, six tries). It has no lease to renew: the address is kept, as on Linux |
| `packet` | Packet sockets (`AF_PACKET`): whole frames, raw or without their header, before the stack sees what arrives and as it leaves; loopback too, with a header of zeros. While there are none, a frame costs one load of a counter |
| `bytes` | The queue TCP keeps its data in: 64 KiB pieces, because a single buffer of some megabytes would need a larger block than the page allocator has |
| `wire` | IPv4, IPv6, TCP and UDP headers, TCP's options (segment size, window scale, SACK-permitted, SACK blocks), the Internet checksum and the pseudo-headers. Addresses are 16 bytes everywhere, IPv4 ones mapped (`::ffff:a.b.c.d`); a `Packet` between two mapped addresses is IPv4 on the wire, any other IPv6. Damaged and truncated packets, and IPv6 ones with extension headers, are dropped here; an IPv4 `Fragment` goes to `reassembly` |
| `reassembly` | IPv4 reassembly with Linux's rules: 30 seconds from the first piece, a piece inside one held is a duplicate, any other overlap drops the packet, at most 65535 bytes, 4 MiB held in all; ICMP "reassembly time exceeded" when time runs out on a packet whose first piece came |
| `tcp` | `Tcb`: one TCP connection as a state machine. Segments and calls go in, segments come out; `now` is passed in. Handshake, windows scaled when both ends offer it (shift 7), timestamps (RFC 7323: PAWS, and round trips timed by the echo), the round-trip time and the timeout from it (RFC 6298, Karn, Linux's 200 ms floor and 120 s ceiling, 15 retries and 6 for the handshake), slow start and congestion avoidance, fast retransmit with NewReno recovery or, with SACK, recovery by the scoreboard (RFC 6675's pipe and its rescue retransmission), RACK-TLP (RFC 8985: losses found by time, transmissions ordered by a counter, a tail loss probe before the timer), D-SACK (RFC 2883) and undoing a window cut it shows was needless, ECN (RFC 3168, as Linux's `tcp_ecn`), receive and send buffers that grow with the flow as Linux's `tcp_rcv_space_adjust` and `tcp_sndbuf_expand` grow them, out-of-order segments kept and reported in SACK blocks, delayed acknowledgements (40 ms or once more than a full segment came, 16 quick ones at first and after a quiet spell), Nagle (Minshall's, as Linux's), the cork (held at most until the probe timer), the receiver's silly window avoidance, persist probes and keepalive probes that take no sequence number, `TCP_USER_TIMEOUT`, `FIN` and `TIME_WAIT` (a minute, a second on loopback; `time_wait_successor` says when a new connection may take its quad), resets. `Options` holds what socket options set. `info()` is the snapshot `TCP_INFO` reports, in Linux's units; also `retransmissions()`, `rtt()` |
| `raw` | ICMP echo (the stack answers requests), raw sockets (a copy of every packet of their protocol, IPv4 ones with the header; `IP_HDRINCL`; ICMP type filters) and ping sockets (echo requests under an identifier the stack hands out like a port; they use the UDP code with a table of their own) |
| `lib.rs` | `Stack`: loopback, the connection tables (sharded by address and port, a lock each), listeners, ports (each TCP port with its claims: who uses it, with `SO_REUSEADDR` or not, listening or not, picked by `connect` or not), the ephemeral range (`set_local_port_range`), UDP, `run_timers`. Once no ephemeral port is free, `connect` shares one another connection picked when the quad with the new peer is unused, as Linux's `__inet_hash_connect` does, or takes a quad over from a connection in `TIME_WAIT` as `tcp_tw_reuse` allows (Linux's `tcp_twsk_unique`: timestamps, and the port bound by hand or a second in `TIME_WAIT`); a port bound by hand is never shared. `Socket`: what a program holds, with its `Family` and `Kind` (stream, datagram, ping, raw) and its options; every operation returns at once |

- Built per core, as the spec asks: CPUs working on different connections share no table, and each connection has its own lock (never two held at once). A packet is carried to completion on the CPU that sends it: loopback hands it to the receiving side, whose replies go through the same loop.
- The stack needs three things from the kernel (`Hooks`): the time, a call when a socket may have become ready, with that socket's key (0 is any), and a call when the timers have to run earlier than `Stack::timers_due` last said.
- In `kestrel-linux`, `socket.rs` makes sockets files and does the waiting: a blocking call tries, and on `EAGAIN` waits for a change of that socket or a signal. A task runs `Stack::run_timers` at `Stack::timers_due`, and sleeps until then. That time only ever moves forward when the timers run: most TCP timers are cancelled by an acknowledgement long before, and following each one would wake the task for every packet.
- Dual stack, as on Linux: an IPv6 socket bound to `::` takes IPv4 traffic as well (`Accepts` says what a listener or UDP port takes), unless it is IPv6-only; `IPV6_ADDRFORM` turns a socket with an IPv4 peer into an IPv4 one.
- `MSG_MORE`: a TCP send keeps back a short last segment (`Tcb::send`'s `more`), a UDP socket gathers the parts in `Socket.pending` and sends one datagram. `MSG_PEEK` (`recv`'s `peek`) leaves what it reads.
- Socket options: `Socket::options` and `set_options` carry `tcp::Options` (`SO_RCVBUF` and `SO_SNDBUF`, doubled within Linux's bounds by `tcp::buffer_size`, which also stop the buffer growing on its own; `SO_KEEPALIVE` and the `TCP_KEEP*` times; `SO_LINGER`; `TCP_NODELAY`, `TCP_CORK`, `TCP_MAXSEG`, `TCP_USER_TIMEOUT`; and what `/proc/sys/net/ipv4` sets: timestamps, ECN, `tcp_tw_reuse`, buffer sizes and their growth) to the connection, to the listener for the connections it accepts (they start with its options, as on Linux), or to a UDP port's receive buffer, which holds datagrams by size (each counts 256 bytes more). `SO_REUSEADDR` decides who shares a port as Linux's `inet_bind_conflict` does; an accepted connection holds a claim on its listener's port, so one in `TIME_WAIT` keeps a new server without `SO_REUSEADDR` off it. `kestrel-linux` checks the values as Linux does (`tcp_option` in `process.rs`).
- Loopback (127.0.0.0/8 and `::1`) and Ethernet interfaces. An address of the host counts only while its interface is up. IPv6 over Ethernet (neighbour discovery) is not there yet: IPv6 stays on loopback, and IPv6 fragments are not reassembled.
- `kestrel-linux`'s `netdev` answers the interface `ioctl`s for every interface (`SIOCGIFCONF` lists them; an address set alone gets its class's prefix, as on Linux), `SIOCADDRT` and `SIOCDELRT` add and remove routes (`struct rtentry`), and `procfs` has `/proc/net/dev`, `/proc/net/route`, `/proc/net/arp` and `/proc/net/dev_mcast`, which BusyBox's `ifconfig`, `route` and `arp` read. `SIOCSIFFLAGS` with `IFF_PROMISC` and `IFF_ALLMULTI`, `SIOCSIFHWADDR`, `SIOCADDMULTI` and `SIOCDELMULTI` reach the interface's receive filter and the driver. `AF_PACKET` (for `udhcpc`) and rtnetlink (for most of `ip`) are not there yet.
- `cargo test -p kestrel-net` also runs two hosts on a simulated Ethernet segment (`link_tests.rs`): ARP, TCP and UDP between them, routes through a gateway, fragmentation, a neighbour that never answers, a link that goes down.

### fs/lfs (kestrel-lfs)

Kestrel's native file system, log-structured, in safe Rust; host tests (`cargo test -p kestrel-lfs`) mount it on a disk in memory, crash it, tear its checkpoints and fill it.

- Format (`format.rs`): block 0 is the superblock; blocks 1 and 2 are checkpoints written in turn; the log starts at block 4, in segments of 64 blocks. An inode is one block (480 direct addresses, an indirect and a double-indirect block: files up to about 1 GiB). The inode map (512 inode addresses per block) is in the log; a checkpoint names its blocks. A checkpoint also names the segment usage table (live blocks per segment, 1024 segments per block, through one block of addresses: at most 512 Ki segments, 128 GiB) and lists up to 23 inodes that were open with no name left. Superblock, checkpoints and inodes end in a checksum.
- Writing: changes collect in memory. A commit appends file blocks, then indirect blocks and inodes, then the inode map, then the usage table (placed before it is filled in, so that it counts its own blocks), syncs the page cache, then writes the next checkpoint and syncs again. It happens on `sync`, when 1024 changed blocks are waiting (`DIRTY_LIMIT`), and when space runs short.
- `fsync` makes a partial commit instead: a header (`format::Roll`), then every changed file block, indirect block and inode, and one sync; no inode map, no checkpoint. The header carries the checkpoint's sequence number and key (chosen anew with every checkpoint), its own number and a checksum of the blocks after it. Too many inodes for one header (240), too little space, or a full commit that stopped half-way: a full commit instead.
- Crashes: mounting takes the newest valid checkpoint, then rolls the partial commits after it forward: each is looked for where the log went on after the one before (the log always moves to the lowest free segment, so replaying finds the same places), applied if its header and blocks are whole, and the first that is not ends it; then a checkpoint is written. A full commit after partial ones first writes an end marker, so that its own blocks, file data among them, are never where the next header would be. A segment emptied since the last checkpoint is reused only after the next one, so the blocks a checkpoint reaches are never overwritten.
- Space: each segment's live blocks are counted as blocks are written and released, and the count goes to disk with every checkpoint. When free segments are down to `RESERVE` (2), the cleaner takes the segments with the fewest live blocks and moves those blocks into the next commit, which empties them. A write that cannot fit forces the cleaner, then fails with `ENOSPC`.
- Memory: mounting reads the usage table, the root and the listed orphans, not every inode. An inode is read when a name leads to it (`State::ensure`) and dropped after a commit once nothing holds it and nothing about it waits to be written (`State::evict`; the root stays). The cleaner reads every inode, since only inodes say which file a block belongs to. Orphans are removed by the first commit after mounting; when a checkpoint had more than it could list, mounting reads every inode to find them. A checkpoint from before the table (0 where it is named) is mounted by reading and counting every inode, and the next checkpoint writes a table.
- All state is behind one lock in `Lfs`, so no operation holds two inodes' locks. `LfsInode` is the VFS's view of an inode: there is one per inode, and an inode without names goes once nobody holds it.

At boot `init/src/rootfs.rs` formats a 32 MiB RAM disk and mounts it at `/data` (`rootfs::data()` gives the `Lfs`).

### fs/pstore (kestrel-pstore)

The console's log in memory that survives a restart, translated in part from Linux's ramoops: `ram` binds to a `ramoops` node in the device tree's reserved memory, takes the log of the boot before from its console zone and sends this boot's there (a console sink); `ram_core` is the zone, a ring with a header and, with `ecc-size`, Reed-Solomon parity (`reed_solomon`), in Linux's format, so either kernel can read the other's. `pstore.show` on the command line prints the old log. Only the console zone is used: no dumps of panics, no ftrace or pmsg zones, no file system. On the OnePlus 6 the log does not survive, because its firmware's restart cuts the power to memory.

### fs/ext2 (kestrel-ext2)

The second extended file system, read and written, in safe Rust: what `mke2fs` makes and Linux mounts as `ext2`. Host tests (`cargo test -p kestrel-ext2`) make images with the crate's own `format::make`, use them, mount them again and check the bitmaps against the counts; `KESTREL_EXT2_IMAGE=PATH` saves the image the big test leaves, and `KESTREL_EXT2_FOREIGN=PATH` changes an image someone else made, for `e2fsck -fn PATH` to judge.

```rust
let root = kestrel_ext2::mount(disk)?;            // an Arc<Disk>; EINVAL if it is not ext2
let file = root.create("f", FileType::Regular, 0o644, (0, 0))?;
file.write_at(0, b"hello")?;                        // on the disk when this returns
```

- Format (`format.rs`): revision 0 and 1, 1, 2 and 4 KiB blocks, `filetype`, `sparse_super`, `large_file`. An unknown incompatible feature (extents, 64-bit, a journal to replay) refuses the mount; an unknown read-only-compatible one makes it read-only; compatible ones (`dir_index`, `resize_inode`, `ext_attr`) are ignored safely: htree directories read as plain ones and lose `INDEX_FL` when changed, reserved descriptor blocks are marked used in the bitmaps.
- All metadata is behind one lock in `Ext2`. Every change goes through the block cache and is synced before the call returns (`Ext2::commit`), so whoever reads the device next sees it; only the primary superblock and descriptors are updated, as Linux does between checks.
- `Ext2Inode` is the VFS's view of an inode, one per inode while there are handles; one that loses its last name while open is freed by the next operation after its last handle goes. A deletion time is always larger than the inode count (ext3 keeps the orphan list in `i_dtime`).
- Parsing never trusts the image: a pointer outside the file system or a directory entry that does not fit its block is `EIO`.
- No `fallocate` (`can_allocate` is false), as Linux's ext2. No inode flags (`chattr`) yet.

The Linux layer mounts it with `mount -t ext2 DEVICE` or `fsopen("ext2")` and a `source`: `blockdev::disk` gives the disk of a block device node, `/dev/ram0` or a bound loop device (`loopdev::Loop::disk`).

### kernel/linux (kestrel-linux)

Runs unmodified static Linux programs, in safe Rust. A `Process` is one thread; what a process's threads share (memory, descriptors, working directory, signal actions, umask) is its `Group`. The first thread runs on the task that calls `Process::run`; `fork` and `clone` spawn a task for each new thread.

| Module | Role |
| --- | --- |
| `elf` | Executables, fixed or position independent, and the interpreter a dynamically linked one names (host tests) |
| `stack` | The stack a program starts with: argc, argv, envp, the auxiliary vector (host tests) |
| `abi` | What differs between x86-64 and AArch64: system call numbers, `struct stat`, `O_*` flags (host tests) |
| `memory` | Regions of a process's address space; pages put behind them when first touched; `brk`, `mmap`, `munmap`, `mprotect`, `mremap`, `msync`, locking and advice. `fork` shares private pages copy-on-write; shared mappings keep their frames and write back to their file |
| `file` | `File`, what a descriptor refers to: VFS files, `/dev/console`, `/dev/null`, `/dev/zero`, a capture buffer; the descriptor table |
| `process` | `Process::start` (load) and `run`; `fork`, `execve`, signal delivery; the system calls |
| `family` | The process table: `Shared` (what other processes see of one: parent, children, group, session, pending and blocked signals), `wait`, `kill`, `signal_group` |
| `signal` | Signal numbers, default actions, `struct sigaction` (host tests) |
| `pipe` | Pipes: a 64 KiB buffer between a reading and a writing end |
| `poll` | `poll`, `ppoll` and the waits of `select` and `epoll`. Files report their `readiness` and announce changes with `poll::notify`, or `poll::notify_on` under their `File::wait_key`, which wakes only the waits on them (and those on something without a key, such as an epoll instance). A new kind of file that can make a program wait needs a key: without one, whoever polls it is woken by every packet and every typed byte |
| `kq` | The format of `kq` queues: header, submissions, completions, operations (host tests) |
| `ring` | `kq` queues: `kq_setup`, `kq_enter`, operations kept while their file would make them wait |
| `futex` | `futex`: waiters keyed by their process's memory and the word's address, or by the frame for a shared mapping |
| `locks` | Record locks: `fcntl`'s POSIX and open file description locks, with deadlock detection |
| `aio` | Asynchronous I/O contexts (`io_setup` and the rest): requests are carried out at `io_submit` and their completions wait for `io_getevents` |
| `namespace` | Namespaces: a `Set` per process (on `Shared`), one `Namespace` of each kind, changed by `unshare`, `clone`'s `CLONE_NEW*` and `setns`; `/proc/<pid>/ns/*` and the namespace files (`NsFile`, `NS_GET_*`). What each kind keeps: UTS the names; IPC an `ipc::Space`; mount a `VfsRef` (the boot tree or a `Vfs::copy`); PID a local↔kernel number map (the first is the identity; `Process::local_id` and `global_id` translate at the system call boundary, `info_seen_in` for `si_pid`); user uid/gid maps (IDs translated where they cross, no privilege granted); network a `kestrel_net::Stack` whose loopback starts down; time clock offsets; cgroup nothing |
| `lease` | File leases (`F_SETLEASE`) by inode and open file description, and breaking them: a conflicting `open` or `truncate` signals the holder and waits until it lowers the lease, at most 45 s |
| `alarm` | `alarm` and `setitimer(ITIMER_REAL)`, kept by one kernel task |
| `socket` | `kestrel-net`'s sockets as files, and the waiting the network stack leaves to its caller |
| `packet` | `AF_PACKET` sockets as files: `struct sockaddr_ll`, `SOCK_RAW`, `SOCK_DGRAM` and the old `SOCK_PACKET`, memberships, statistics |
| `netdev` | The interfaces as socket `ioctl`s show them (`struct ifreq`, `SIOCGIFCONF`) (host tests) |
| `tcpinfo` | `TCP_INFO`: Linux 7.3.5's 280-byte `struct tcp_info` from the stack's snapshot; fields Kestrel does not keep (the delivery rate, accurate ECN) are zero (host tests) |
| `netsysctl` | `/proc/sys/net/ipv4`'s TCP settings (`tcp_timestamps`, `tcp_ecn`, `tcp_tw_reuse`, `tcp_moderate_rcvbuf`, `tcp_rmem`, `tcp_wmem`): their values, the ranges Linux takes, and the options a new TCP socket starts with (host tests) |
| `procfs` | `/proc`: a directory per process, `self`, `mounts`, `meminfo` and the rest, made when read |
| `events` | `eventfd`, `timerfd`, `epoll` |
| `unix` | Unix domain sockets: streams, sequenced packets and datagrams, `socketpair`, passing files (`SCM_RIGHTS`) |
| `credentials` | User and group IDs and how the `set*id` calls change them |
| `limits` | Resource limits |
| `ipc` | System V shared memory, semaphores and message queues; a set keeps what `SEM_UNDO` takes back, one sum per process and semaphore |
| `mqueue` | POSIX message queues |
| `pagecache` | One page store per file (or anonymous shared mapping): the frames every shared mapping of it uses |
| `posixtimer` | POSIX timers (`timer_create`), kept by one kernel task |
| `cpuwatch` | Kicks threads with CPU-time timers or limits every 10 ms, so a busy loop is charged and signalled |
| `pidfd` | Process file descriptors |
| `mountapi` | The mount API's descriptors: file system contexts and mounts not attached yet |
| `blockdev` | Block device files over `kestrel-blk` disks: every disk and partition `genhd` lists (`sync_disks`; the kernel makes `/dev/sda`, `/dev/sda1` and so on at boot), `/proc/partitions`, the size `ioctl`s, `BLKROGET`, `BLKSSZGET`, `BLKDISCARD`, `BLKZEROOUT` and `fallocate`'s hole punching and zeroing, checked in Linux's order; a read-only disk does not open for writing (`EACCES`). Reads and writes move the whole count, as Linux does for disks and regular files. Whole blocks to or from an address on a 512-byte boundary, 512 KiB of them or more, go to and from the program's own pages without a copy (`io::in_place`), with `O_DIRECT` or without, as disks have no page cache here; below that, having the IOMMU forget the mapping costs more than the copies |
| `blocknum` | Linux's device numbers for disks: `sd`'s majors (8, 65 to 71, 128 to 135) with sixteen minors per disk, and major 259 for later partitions and other disks, the lowest free minor, shared with loop partitions |
| `loopdev` | Loop devices: `/dev/loop-control`, `/dev/loopN` reading and writing a file, their `ioctl`s and `/sys/block/loopN` |
| `kconfig` | `/proc/config.gz`: which Linux options Kestrel's ABI has (host tests) |
| `io` | `io::execute`: carrying out an operation, for a queue (`Mode::Try`) or a POSIX call (`Mode::Wait`) |
| `tty` | The line discipline and `struct termios`: canonical editing, echo, end-of-file, signal characters, raw mode (host tests) |
| `console` | The console's terminal: fed from the serial console's input (`kestrel_core::console::input`), read by `/dev/console` |
| `evdev` | `/dev/input/eventN`: a queue of `struct input_event` per open file, whole frames per read, `SYN_DROPPED` on overflow, writes that inject events, and Linux's ioctls (`EVIOCGBIT`, `EVIOCGKEY`, `EVIOCGABS`, `EVIOCSABS`, `EVIOCGRAB`, `EVIOCSCLOCKID`, `EVIOCGMTSLOTS`, `EVIOCGREP`, ...) |
| `rtcdev` | `/dev/rtcN`: the real-time clocks' ioctls and alarm events |
| `serialtty` | The serial ports of `kernel::serial` as terminals (`/dev/ttyMSM0` and the like, major 253, the minor is the port's number): through the console's line discipline, which now takes a `TerminalDevice` for its echo and settings; received bytes reach it from a task of the terminal's own; `ONLCR` on output; the first open starts the port and the last close shuts it down. Input nobody reads makes the port pause (`UartPort::set_throttled`, for ports whose sender can wait), and the last close waits until the output is sent, for 30 s at most. Nodes are made at boot for the ports there are then |
| `i2cdev` | `/dev/i2c-N` (major 89, minor = adapter number), for `i2c-tools`: an address per open file (`I2C_SLAVE`, `EBUSY` where a driver is bound, `I2C_SLAVE_FORCE`), `I2C_TENBIT`, `I2C_PEC`, `I2C_FUNCS`, `I2C_RDWR`, `I2C_SMBUS`, `read` and `write`, with Linux's limits; the rules are host-tested against a simulated bus, the file is machine only. Nodes are made at boot for the adapters there are then |

```rust
let output = Arc::new(Capture::default());
let mut files = Files::default();
files.add(Arc::new(Null), false)?;                // standard input
files.add(output.clone(), false)?;                 // standard output
files.add(output.clone(), false)?;                 // standard error
let program = Program { path: "/usr/test/linux", arguments: &[b"linux"], environment: &[b"HOME=/"], files };
let mut process = Process::start(rootfs::root(), rootfs::root().root(), program)?;
let exit = process.run();                          // Exit::Code(n) or Exit::Signal(n)
```

- A new system call: add it to `abi::Call`, give it its number in both tables in `abi.rs` (AArch64 uses the generic table, which has only the `*at` forms), and handle it in `Process::dispatch`. Unknown numbers return `ENOSYS` and are logged.
- User memory is reached only through `Memory::read`, `write` and `read_string`, which map pages on demand and turn a bad address into `EFAULT`.
- A CPU exception the memory cannot resolve ends the process with the signal Linux would send (`SIGSEGV`, `SIGILL`, `SIGBUS`, `SIGFPE`, `SIGTRAP`).
- Signals are taken at the top of `Process::run`'s loop, before each return to user mode. A handler gets a frame below the red zone (or on its alternate stack): a `siginfo`, then a `ucontext` with the interrupted registers and mask in Linux's layout. On x86-64 the return address is pushed; on AArch64 it goes in `x30`. `rt_sigreturn` takes the registers and the mask from the frame, as Linux does (C libraries change them there); the core checks the registers before running them, so a forged frame can only hurt the program itself. Without `SA_RESTORER`, the handler returns to a page at `STACK_TOP` that holds `rt_sigreturn`.
- A wait a program makes has to end with `EINTR` when a signal comes: check `family::interrupted()` in the wait's condition (`Shared::send` unparks the process's task). When the handler has `SA_RESTART` and the call is one Linux restarts (`restart_kind` in `process.rs`), the call is rewound instead of failing: the program counter goes back over the system call instruction and the call is made again after the handler returns.
- Locks: never hold two processes' `state` locks at once, and do not take `TABLE` while holding one. The lock checker treats all processes as one lock class.
- The parts of a `Group` each have a lock, held for one step and never across a wait or a call on a file: a thread blocked in `read` holds nothing the others need. `self.memory()` and `self.files()` lock for one statement, so two of them in one statement, or one in a `match` scrutinee whose arms lock again, deadlock; bind the result first.
- Threads: `family::Thread` has the thread's identifier, pending signals, blocked mask and task; signals to the process go to any thread that does not block them. `exit` ends a thread, `exit_group` and fatal signals all of them. A thread is dropped before it says it ended, and the last one announces the process's end once nothing holds the group: a parent woken by `wait4` finds the memory freed and the descriptors closed, as on Linux.
- `/proc` sees a process's files, working directory and memory through `family::Inspect`, which `Group` implements; the process table holds it weakly.
- `poll`, `epoll` and blocking reads of timers wait on `poll::notify` and on the earliest `File::deadline` of their files.
- `fork` shares private pages read-only on both sides; the first write fault gives the writer the frame if nobody else holds it, or a copy (`Memory::own`). Regions whose frames the kernel holds too (`kq` queues) are copied at once. `CLONE_VM` without `CLONE_THREAD` (vfork, posix_spawn) gets such a copy too, where Linux would share the memory.
- POSIX `read`, `write`, `pread64`, `pwrite64` and `close` are `kq` operations carried out with `Mode::Wait`: a new operation goes into `kq::Op` and `io::execute`, and both paths have it. A file that can make a reader or writer wait implements `try_read`/`try_write` (returning `EAGAIN`) as well as `readiness`.

#### `kq` queues

Kestrel's own I/O interface, the spec's "kernel rings" path: a program queues operations in memory it shares with the kernel, and one call submits a whole batch. Two system calls, with the same numbers on every architecture:

- `kq_setup(entries, params)` (1000): a queue with `entries` submission slots (a power of two up to 4096) and twice as many completion slots. Returns a descriptor (closed on `execve`) and writes `params`: `u32 entries`, `u32 cq_entries`, `u64 address` of the region mapped into the program, `u64 size`.
- `kq_enter(fd, to_submit, min_complete, flags)` (1001): take up to `to_submit` queued submissions and carry them out; with flag 1 (`GETEVENTS`), then wait until `min_complete` completions are there (or nothing is in flight). Returns how many submissions were taken. `EBUSY` when the completion ring has no room, `EINVAL` when the ring's indices make no sense, `EBADF` for another process's queue.

| Offset | Field | Written by |
| --- | --- | --- |
| 0 | `u32 sq_head` | kernel |
| 4 | `u32 sq_tail` | program |
| 8 | `u32 cq_head` | program |
| 12 | `u32 cq_tail` | kernel |
| 16, 20 | `u32 sq_entries`, `u32 cq_entries` | kernel |
| 64 | submissions, 64 bytes each: `u8 opcode`, `u8 flags` (0), 2 bytes unused, `i32 fd`, `u64 offset`, `u64 address`, `u32 len`, `u32 op_flags` (0), `u64 user_data` | program |
| 64 + 64 × `sq_entries` | completions, 16 bytes each: `u64 user_data`, `i32 result` (a count or a negative error number), `u32 flags` | kernel |

Indices count up and wrap at 2^32; slot `i` is `i % entries`. Operations: 0 nop, 1 read and 2 write (`len` bytes at `address`; at `offset`, or at the file position when `offset` is `u64::MAX`), 3 close, 4 timeout (completes with `-ETIME` after the `struct timespec` at `address`). Completions come in the order operations finish: a read from an empty pipe is kept and tried again, and holds up nothing else. `usr/linux-test` (`rings`) uses all of it.

The kernel reads the region only through its own handles to the frames, keeps its own copies of `sq_head` and `cq_tail`, and checks `sq_tail`, `cq_head` and every submission before use, so a program that writes nonsense into its queue confuses only itself. Operations run in the calling process, inside `kq_enter`. A kernel task polling the ring (no call at all while it is busy) needs atomic access to shared frames from safe code, which the core does not offer yet; zero-copy buffers through the exchange heap come with the storage and network stacks.
- The wall clock is set from `rtc0` at boot (the PL031 on QEMU `virt`, the CMOS clock on PCs); a machine without a clock Kestrel drives (the OnePlus 6 until its PMIC driver) starts at a fixed date.
- The console is a terminal: `kestrel_linux::console::start_input()` (called by `init`) feeds what is typed on the serial port through the line discipline; `/dev/console` reads lines from it and `TCGETS`/`TCSETS` change its settings. The signal characters (^C and ^\\) send their signals to the terminal's foreground group, set with `TIOCSPGRP`; ^Z is recognised, but stopping waits for job control.

### init

The composition root. `main.rs` declares the entry with `kestrel_core::kernel_main!(main)`, deals with what the boot loader left running (`board.rs`), starts the framebuffer console if there is a framebuffer, prints a banner and the memory report, mounts the root file system, runs `selftest.rs` (or the `rdinit=` program), and reports the result. No `unsafe`.

The `rdinit=` program runs on the main task with `/dev/console` as its three descriptors and as its controlling terminal (the console's foreground group is the program's). Without `rdinit=`, `root=` (`/dev/vda`, or a name in `genhd`) boots from a disk, as Linux's `prepare_namespace` does: once the drivers are started, `rootfs::mount_root` mounts the disk's log-structured file system on `/root` (read-only with `ro`), mounts `/dev`, `/proc`, `/sys` and `/data` again below it, and `init=` (default `/sbin/init`) starts with `/root` as its root (`Process::start_in`). A session leader can take the console with `TIOCSCTTY`, as BusyBox's `init` does for its shells. Disks that come later (rnull's) get their `/dev` nodes from `rootfs::sync_block_devices`, which `genhd` calls after each change. Before it starts, `main` registers the scheduling and memory policies, which the self-test otherwise registers as two of its tests, and starts terminal input. Terminal input starts only once there is a scheduling policy: before that the core runs tasks from a stand-in queue and moves the running task to whichever CPU asks, which the self-test notices.

The self-test is the same on every architecture. What differs lives in `arch/<arch>/selftest/user.rs` (the machine code of the user test program and the names of its registers) and `arch/<arch>/selftest/device.rs` (the devices at hand: the interval timer and the HPET on a PC, the PL031 clock on QEMU's `virt`).

### usr/selftest

A freestanding program, `selftest-domain`, that the self-test runs as a Tier 2 domain. It is not part of the kernel image: `cargo xtask build` builds it for the kernel's target first and embeds the ELF file in the kernel (`KESTREL_TIER2_IMAGE`). It answers requests (add, checksum the mailbox, log, count) and misbehaves on request (write to address 0, read kernel memory, run a privileged instruction, spin, exit), so that the tests can check that each is contained. Its linker script `user.lds` places it at `0x400000`. It may use `unsafe`, because nothing trusts it.

### usr/bench

A no_std Rust program that uses Linux system calls only and times them: `cargo xtask bench` puts it in the initramfs as `/usr/test/bench` and runs it on Linux and on Kestrel. Each test runs as many operations as take 20 ms, 11 times, and prints the median, the lowest and the highest in picoseconds per operation. The first test is arithmetic that no kernel is involved in: if it differs, the comparison is worth nothing. To add a test, add it to `TESTS` there and, with a label, to `GROUPS` in `tools/xtask/src/bench.rs`. It runs on the host too: `target/x86_64-unknown-none/release/bench pipe` runs the tests with `pipe` in their name.

### usr/linux-test

A no_std Rust program that uses Linux system calls only, so it runs on Linux as well (where it passes everything that does not depend on Kestrel's initramfs). `xtask` builds it for the kernel's target and puts it in the initramfs as `/usr/test/linux`; the self-test runs it and requires `linux-test: all passed`. Its checks are listed in its source; to add one, add it there.

### tools/xtask

| File | Role |
| --- | --- |
| `main.rs` | Commands, QEMU invocations, the boot test and its retries |
| `kconfig.rs` | Reading `Kconfig` files and `.config` files; also used by `init/build.rs` |
| `config.rs` | The boards and the configuration targets |
| `menuconfig.rs` | The full-screen configuration program |
| `audit.rs` | The unsafe rules, the core's size budget, license headers |
| `fat.rs` | FAT32 image writer for the EFI system partition |
| `image.rs` | ELF to flat arm64 `Image` |
| `board.rs` | Boot images for real machines: completing a board's device tree so that the boot loader's overlay merges into it, checking the tree with the kernel's own parser, packaging |
| `busybox.rs` | Downloading, checking and building BusyBox for the initramfs |
| `ltp.rs` | Building LTP's system call tests, running them in QEMU with a hang watchdog, the pass rate |
| `linux.rs` | `linux-source`: downloading and unpacking the Linux release drivers are translated from; building it for `difftrace` and `bench` (`Flavor`: a fragment on top of `tinyconfig` for traces and of `defconfig` for benchmarks, on x86 from an EFI system partition with its command line and initramfs built in) |
| `difftrace.rs` | `difftrace`: both kernels booted with QEMU's trace events, the transcripts cut into driver sessions, requests and frames, and the comparison (host tests in `difftrace/`) |
| `bench.rs` | `bench`: the same timed tests on both kernels, and the report; `KESTREL_BENCH_ONLY=TEXT` runs only the tests with TEXT in their name, `KESTREL_BENCH_BOOTS=N` starts each kernel N times instead of 5, `KESTREL_BENCH_ROUNDS=N` runs each `dd` N times per start instead of 3, `KESTREL_BENCH_LINUX=tinyconfig` takes the Linux of `difftrace`, and `KESTREL_BENCH_LINUX_CMDLINE=WORDS` adds to Linux's command line (`intel_iommu=off`) |
| `http.rs` | The HTTP server on the host for the self-test, `difftrace` and `bench` (`/stream/N` sends N bytes, `PUT /sink` takes them) |
| `cpio.rs` | Writing the initramfs (cpio "newc") |
| `disk.rs` | The QEMU machines' virtio disk (`target/disk-<arch>.img`, 64 MiB, made afresh for each boot): Kestrel's log-structured file system, made with `kestrel-lfs` itself, holding a small root file system with BusyBox, an `inittab`, the marker `/etc/kestrel-disk` and `/etc/kestrel-root-test`, the script `cargo xtask test` runs as init in its second boot (`root=/dev/vda`) |

## 6. Boot flow

On x86-64:

1. Firmware starts `BOOTX64.EFI`.
2. The loader reads `\kestrel\kernel.elf`, copies its segments into one contiguous block of physical memory, finds the ACPI RSDP, allocates a boot stack, and builds page tables:
   - identity mapping of low memory (needed only until the jump),
   - the direct map: all physical memory (at least 4 GiB) at `PHYS_MAP_BASE` with 2 MiB pages, not executable,
   - the kernel image at its link address with per-segment permissions.
3. The loader calls `ExitBootServices`, converts the UEFI memory map into sorted `MemoryRegion`s (boot-services memory becomes usable), fills `BootInfo`, enables `EFER.NXE`, loads CR3 and jumps to `_start` with `rdi` pointing at `BootInfo` in the direct map.
4. `rust_entry` (in `kestrel-core`), on the boot CPU with interrupts masked: console, `BootInfo` validation, IDT and the boot CPU's GDT/TSS and per-CPU area, frame pool, kernel address space (the loader's identity mapping disappears here), CPU protection features (protection keys among them), ACPI tables, local APIC and I/O APIC, PCI enumeration (every function stops mastering the bus), the IOMMU (translation on, nothing mapped), clock calibration, periodic tick.
5. The other processors are started one at a time. Each is woken with INIT and STARTUP interrupts, runs the trampoline copied to physical `0x8000` (real mode to long mode on temporary page tables), then enters `ap_entry` on its own guarded kernel stack, switches to the kernel address space, installs its own tables and per-CPU area, enables its local APIC and tick, and reports online.
6. The boot CPU creates its idle task and a main task and switches to the main task for good; the loader's stack is not used again. The main task enables interrupts and runs the kernel's `main` on a guarded stack. The other CPUs are already running their idle tasks.

On AArch64 there is no loader of our own; steps 1 to 3 are replaced by:

1. A boot loader (QEMU's `-kernel`, or a phone's) loads the flat image at a 2 MiB boundary plus `0x80000` and jumps to its first byte with the MMU off and the address of a device tree in `x0`.
2. The entry assembly (`arch/arm64/kernel/boot.rs`) drops from EL2 to EL1 if it was entered in EL2, clears `.bss`, and builds entry page tables: the image at its link address, a direct map of the low 512 GiB, and an identity mapping needed only while the MMU comes on. It turns the MMU on and jumps to the link address.
3. `early_entry` finds the console in the device tree, builds the memory map from the tree (`fdt::memory_map`: RAM minus reserved memory minus the image, the tree and an initial RAM disk), fills a `BootInfo`, and calls `rust_entry`.

From there the flow is the one above, with the device tree in place of ACPI (it also gives the PCI host bridge and the SMMU), the GIC in place of the APICs, the clock rate read from a register instead of measured, and the other processors started by a PSCI call to the firmware: each enters `secondary_start`, goes through the same entry tables to the kernel's own, and continues in `secondary_entry`.

## 7. Memory layout

| Virtual range | Content |
| --- | --- |
| `0x0000_0000_0000_0000` to `0x0000_7FFF_FFFF_EFFF` | User space (per `VmSpace`). A Tier 2 program: code and data from `0x40_0000`, the mailbox at `0x1000_0000`, the stack below `0x2000_0000` |
| `0xFFFF_8000_0000_0000` + physical address | Direct map of physical memory |
| `0xFFFF_C000_0000_0000` to `0xFFFF_C07F_FFFF_FFFF` | Kernel virtual area: stacks (each with a guard page below) and device memory |
| `0xFFFF_D000_0000_0000` to `0xFFFF_D3FF_FFFF_FFFF` | Domain heaps. An address here is handed out once and never again |
| `0xFFFF_E000_0000_0000` to `0xFFFF_E2FF_FFFF_FFFF` | Heap blocks mapped page by page (`mm::large`) |
| `0xFFFF_FFFF_8010_0000` onwards | Kernel image: text (R-X), rodata (R--), data and bss (RW-) |

On AArch64 the kernel image starts at `0xFFFF_FFFF_8008_0000`, and the two halves of the address space have separate tables (`TTBR0_EL1` for user space, `TTBR1_EL1` for the kernel), so a user address space carries no kernel entries. The direct map there covers RAM only: device registers lie between the RAM ranges and are reached through mappings in the kernel virtual area. Reserved memory is not mapped either, which is why a driver can claim a framebuffer in reserved memory as a device.

On x86-64, physical memory below 1 MiB is never given to the frame pool. Pages `0x8000` to `0xBFFF` hold the processor start-up trampoline and its temporary page tables.

Interrupt vectors on x86-64:

| Vectors | Use |
| --- | --- |
| 0 to 31 | CPU exceptions |
| 32 to 47 | Legacy PICs (remapped here, fully masked) |
| 48 to 239 | Device interrupts |
| `0xF0` | Local APIC timer |
| `0xF1` | Reschedule (wakes a halted CPU) |
| `0xF2` | TLB flush |
| `0xF3` | Halt |
| `0xFF` | APIC spurious |

On AArch64 interrupts are identified by their number in the GIC: 0, 1 and 2 are the software interrupts for reschedule, TLB flush and halt; 27 is the virtual timer; 32 and up are device lines (`IrqLine::spi(n)` is number `32 + n`).

The frame pool is a buddy allocator (orders 0 to 11, 4 KiB to 8 MiB). Its metadata array is carved out of the first usable region that fits it. Single frames go through a per-CPU cache in front of the pool.

The heap serves requests up to 2 KiB from slabs: a slab is one frame cut into equal objects of one of eight size classes, with a header that records which objects are handed out. Each class has a depot (all its slabs, behind a spin lock), and each CPU has a small cache of free objects per class in its per-CPU area. The usual allocation or free touches only that cache, with interrupts masked and without a lock. Larger requests take whole frames from the pool.

Where the pool has no piece large enough (more than 8 MiB, or less when memory is in small pieces), the heap maps single pages and 2 MiB pages side by side at an address of their own, as Linux's `kvmalloc` does (`mm::large`). So a `Vec` can grow as long as there is memory. Such a block may be allocated and freed with a spin lock held. Its frames go back at once, and its address is used again only after every CPU has flushed its translations, which is done by the next caller who may wait. The block is not contiguous in physical memory, which matters to nobody: devices get their memory from `dma`.

## 8. Rules

### Unsafe code

- `unsafe` appears only in the trusted core: `kernel/core` and `arch/<arch>/kernel`. Every other kernel crate must have `#![forbid(unsafe_code)]` in its crate root.
- In the core, every `unsafe { }` block and `unsafe impl` has a `// SAFETY:` comment starting within the 12 lines above it. Every `unsafe fn` documents its contract in a `# Safety` section.
- `cargo xtask audit` checks all of this textually, plus the 20,000-line budget (comment and blank lines are not counted) and the license header of every file (section 11).

### Soundness of the core API

The core must stay sound no matter what safe code does with its API. When you add a safe function to the core, ask what the most hostile safe caller could do with it. Acceptable outcomes are a panic, a deadlock or a resource leak. Memory corruption, a data race or running one task on two CPUs is not.

### Starting a CPU

A processor that has just been started has no per-CPU area yet. Until `cpu::init_ap` has installed it, that processor must not allocate, take a lock or print: all three reach the per-CPU area. Whatever it needs before that point (its exception stacks, its idle task's stack) is prepared by the boot CPU in `cpu::allocate` and `task::prepare_idle`.

### Per-CPU data

`cpu::local(&IrqGuard)` is the only way to reach the calling CPU's `CpuLocal`. The guard proves interrupts are masked, so the caller cannot be preempted and moved to another CPU while it holds the reference. Fields that other CPUs read or write are atomics.

### Tasks and scheduling

- A task is in one of four states: runnable, running, parked, exited.
- The core switches directly from one task to the next. What has to happen to the task that was left (requeue, park, exit) is recorded in the per-CPU area and carried out by the next context in `finish_switch`, after the old context is saved. Never make a task runnable before that point.
- `park` and `unpark` use a token, like `std::thread::park`: an `unpark` that comes first makes the next `park` return at once. `park` can also return spuriously, so callers loop on their condition.
- The policy is untrusted for memory safety. `pick` accepts a task only if it wins the runnable-to-running exchange.
- Scheduler methods run with interrupts masked and possibly in interrupt context; they must not block.
- `enqueue` is told why a task became runnable. A preempted real-time task keeps its place at the head of its priority; a fair task that yields is treated as having used its slice.
- `pick_next` is told whether the current task carries on if nothing is picked. A task that yields only makes room for its own class or a higher one.
- `must_leave` lets the policy take a preempted task off a CPU even when nothing else waits there. The core allocator uses it when a CPU moves to another group.
- The timer is tickless once the policy has registered. A CPU's timer fires only for the earliest sleeper queued on that CPU and for the end of a time slice that another task is waiting for. A task alone on its CPU, in kernel or user mode, is not interrupted. Code that needs a periodic event has to ask for one (`sleep` in a loop).
- The policy's `fired` is called on timer interrupts and on reschedule interrupts (`cpu::kick`), with interrupts masked. It returns the next deadline for that CPU. A timer is always queued on the CPU that the sleeping task was running on, so no CPU ever has to program another CPU's timer.
- Code that runs with interrupts enabled can be preempted at any instruction and resume on another CPU. Anything that must be atomic with respect to that masks interrupts (spin locks do).

### User mode

Safe code runs a user program with a loop:

```rust
let vm = VmSpace::new()?;            // map code and stack with vm.map(..)
let mut context = UserContext::new();
context.rip = entry; context.rsp = stack_top;
loop {
    match context.execute(&vm) {
        ReturnReason::Syscall => { /* number in rax, arguments in rdi, rsi, rdx, r10, r8, r9 */ }
        ReturnReason::Exception { vector, error_code, fault_address } => { /* e.g. map a page and retry */ }
        ReturnReason::Interrupted => { /* an interrupt was handled; just continue */ }
    }
}
```

The example uses the x86-64 register names. `UserContext` and the fields of `ReturnReason::Exception` are the architecture's own, but what every architecture has is also reachable by name: `pc`/`set_pc`, `stack_pointer`/`set_stack_pointer`, `syscall_number`, `syscall_arguments`, `set_syscall_result`, and `ReturnReason::memory_fault()`, which gives the faulting address when the exception was a bad memory access.

- On x86-64 `execute` validates the context first. A kernel or non-canonical `rip`, `rsp` or segment base is reported as a general-protection exception without entering user mode; `rflags` is masked to the bits a program may own. On AArch64 no register value can harm the kernel (a bad program counter is an exception in EL0 like any other); only the processor state is reduced to the condition flags.
- User memory is untyped. The core never forms a Rust reference to it; it copies bytes through the direct map with an opaque copy in assembly.
- A frame mapped into a `VmSpace` is kept alive by that space. `unmap` returns the frame only after every CPU with the space loaded has flushed the page. It may be called with a spin lock held (kestrel-linux holds a process's `Memory` lock across `munmap`): a CPU that waits for that lock has interrupts masked, so it answers flush requests from its spin loop (`vm::serve_flush_while_spinning`); an address space it has to give up there is freed later, at its next flush interrupt or address-space switch.
- To remove many pages use `unmap_range`: it costs one round of flush requests to the other CPUs for the whole range, where `unmap` in a loop costs one round per page. For scattered pages use `vm.gather()`: its `unmap` takes each mapping away at once and keeps the frame, and `finish` (or dropping the `Gather`) flushes once for all and only then lets the frames go.
- On x86-64 a program returns to user mode with `sysretq` when its `rcx` and `r11` hold its `rip` and `rflags` (after a system call), with `iretq` otherwise. Where the CPU has FSGSBASE the FS and GS bases are read back when the program leaves user mode (it may set them itself with `wrfsbase`; `user::hwcap2` tells it so) and written on entry only when they differ from what the CPU holds; without it they are written on every entry. NMI, double fault and machine check run on their own stacks (IST) and never trust `GS`, which may hold the program's base: they load their CPU's area from the word above the top of their stack and restore `GS` afterwards.
- Translations are tagged by address space: PCIDs on x86-64 when CPUID reports them, ASIDs (8 bits, from TTBR0) on AArch64. Each CPU has eight tags and remembers, per tag, which space it belongs to and the flush generation its translations are current with; `flush` bumps the space's generation before it reads which CPUs have the space loaded, and `activate` announces the CPU before it reads the generation, so a CPU that was away when a flush happened drops the tag's translations as it switches back. Without PCIDs every switch drops the user translations. The self-test "a page unmapped while a CPU was away is gone on its return" guards the rule. The PCID path has not run yet: the development machine's CPU and QEMU's emulation have no PCIDs.
- A CPU keeps the last user address space loaded until another one is activated, `vm::leave_user_space()` is called, or the last `VmSpace` handle is dropped. Dropping the last handle takes the space off every CPU and frees it; like `unmap`, that waits for other CPUs, and freeing a whole space takes a while, so better not with a spin lock held.
- The user program used by the self-test is machine code in a byte array, one per architecture; its source is in the comment at the top of `arch/<arch>/selftest/user.rs`. To change it, assemble (GNU `as` with `.intel_syntax noprefix` for x86-64, `clang --target=aarch64-none-elf -c` for AArch64), dump the bytes with `objcopy -O binary`, and update the label offsets from `nm`.

### Devices

A driver in safe code needs three things, all from the core:

```rust
let ports = IoPort::claim(0x40, 4)?;          // or IoMem::claim(paddr, len)?
let line = IrqLine::isa(0)?;                  // legacy interrupt line 0
ports.write8(3, 0x34);                        // program the device
loop {
    let interrupts = line.wait();             // sleeps until the device interrupts
    // service the device
}
```

On AArch64 there are no ports; a device's registers are claimed with `IoMem` at the address its device tree node gives (`boot::device_tree()`), and its interrupt with `IrqLine::spi(number, level_triggered)`.

- Claims are exclusive and released on drop. The core refuses ranges it uses itself and ranges that could break the memory model; see `RESERVED_PORTS` and `is_device_memory` in `kernel/core/src/io.rs`.
- Register accessors panic on an out-of-range or misaligned offset, like slice indexing.
- The interrupt handler proper stays in the core and is tiny: count, wake the waiting task, acknowledge. Driver logic never runs in interrupt context.
- A range of registers is mapped the first time it is claimed and stays mapped; the next claim gets the same address. What ends with a claim is the right to use it, which every access checks.
- PCI devices are claimed as functions (`PciFunction`) and their registers through them; DMA needs an IOMMU and a `DmaSpace`. See "PCI and DMA". Configuration space is never reachable through `IoPort` or `IoMem`.

### PCI and DMA

```rust
let info = pci::find(0x1234, 0x11E8).ok_or("no device")?;   // vendor, device
let function = PciFunction::claim(info.address)?;
let registers = function.bar(0)?;                           // an IoMem
let space = DmaSpace::new()?;                               // NoIommu without an IOMMU
let buffer = space.allocate(4096, true)?;                   // zeroed, writable by the device
space.attach(&function)?;
function.set_bus_master(true)?;                             // only allowed inside a space
registers.write64(DMA_ADDRESS, buffer.io_address());        // tell the device where
buffer.read(0, &mut bytes);                                 // what it wrote
```

- The core enumerates PCI at boot (ACPI MCFG on x86, a `pci-host-ecam-generic` node in the device tree on AArch64), sizes the BARs, and assigns them from the host bridge's windows where no firmware did (QEMU `virt`). Every function stops mastering the bus.
- `PciFunction::reset` resets the function alone (the function-level reset of PCI Express) and puts its configuration back; it is refused while the function has interrupts or a DMA space. The supervisor of the driver domains uses it between two lives of a driver.
- `PciFunction` reads all of configuration space. It writes only the command and status registers of the header, and nothing inside MSI, MSI-X, ATS, PRI, PASID, SR-IOV or resizable-BAR capabilities (`Reserved`). The command register's bus-master bit is the core's: it follows `set_bus_master`, whatever is written. A BAR is claimed through its function; `IoMem::claim` refuses BAR ranges and configuration space.
- A device reaches memory only through the IOMMU (VT-d on x86, SMMUv3 on AArch64, Arm's MMU-500 on the OnePlus 6), which the core switches on at boot with nothing mapped. What it may reach are the `DmaBuffer`s of the `DmaSpace` it is attached to: memory the core allocated for that alone or pinned pages of a program ("Direct I/O" below), at IO addresses from 1 MiB up, with an unmapped page after each buffer. A request for anything else is blocked and shows up in `dma::faults()`.
- Devices that are not PCI functions (the phone's) are DMA masters by their device tree node: `DmaMaster::claim(path)` takes the streams its `iommus` property lists, once, and refuses streams another master or the core holds; `DmaSpace::attach_master` points them at a space. Every stream the device tree lists is blocked from boot until then. `dma::masters()` lists the attached ones.
- Where the IOMMU and the devices do not snoop the caches (the phone: no `dma-coherent`), buffers are pages the core maps write-combining and keeps for reuse, zeroed through that mapping; `dma::coherent()` says which. The display the boot loader left on keeps working in an identity-mapped space of its framebuffer.
- Without an IOMMU (a QEMU machine without one, or the phone booted with `nosmmu`) there is no DMA: `DmaSpace::new` and `set_bus_master(true)` return `NoIommu`.
- Spaces and buffers live in a table of the core's; the handles are names. Dropping a buffer unmaps and flushes before its memory is freed. Dropping a space, or the end of the domain that made it, stops its devices mastering the bus, detaches them and flushes first. A function claimed in a domain is revoked with it, like any claim. A handle that outlives what it names panics on use.
- `DmaBuffer::read` and `write` copy; there is no reference into memory a device may change at any moment.
- Direct I/O: `DmaSpace::map` makes a `DmaBuffer` of a program's own pages (`PinnedPages`), so that a disk reads and writes them without a copy. User memory holds no Rust object and the kernel only ever copies in and out of it, so a device that writes it can do no more than another thread of the program. The buffer holds the frames: whatever the program does with its address space, they are freed only after the pages are unmapped from the device and the IOMMU has forgotten them. A device reaches whole pages, also what the program keeps beside the bytes it asked for, as on Linux. `Unsupported` where devices do not snoop the caches (the phone), where data is copied as before.
- Copy-on-write leaves pages alone that a device writes, as Linux's does with `FOLL_PIN`: pins for writing are counted on the frame, `fork` copies such a page for the child at once (`UFrame::is_pinned`), and `VmSpace::protect` does not take a pin for a second holder. Otherwise the program could be left with a copy that misses what the device writes after it. `Memory::pin` in `kestrel-linux` makes the pages the program's own before it pins them, under the memory lock that `fork` takes too.
- A space keeps its free IO address ranges (`mm::iova`): a buffer's range, guard page included, goes back once the buffer is unmapped and the IOMMU flushed, so no device reaches addresses another buffer gets, and a space lasts however much it allocates over its life.
- Interrupts: `IrqLine::msi(&function)` (one MSI, edge-triggered; the function has to master the bus for its messages) and `IrqLine::intx(&function)` (the legacy pin, level-triggered). Functions whose pins arrive on the same interrupt share it: each line gets every interrupt, asks its device whether it was the one, and the pin stays masked until all have looked. On x86 MSI goes through VT-d interrupt remapping: the message names a remapping entry that accepts that function's requests only. Interrupt remapping is on whenever DMA is: a device write to the interrupt window is otherwise an interrupt with any vector. The pin's routing is known on AArch64 (the host bridge's `interrupt-map`) and not on x86 (ACPI `_PRT`, which needs AML); MSI on AArch64 needs the GIC's ITS, not driven yet. So x86 drivers use MSI and AArch64 drivers the pin; `kestrel_driver::pci::interrupt` picks.
- Vectors 17, 21, 29 and 30 are exceptions with an error code that the kernel never lets happen (`CR0.AM` and CET are off); a device that sends one as an interrupt (QEMU's VT-d does not block compatibility-format interrupts) gets an unexpected interrupt, counted in `irq::unexpected_count`, not an exception handler reading a missing error code.
- Ordering: `IoMem` writes come after every earlier memory write is visible to devices, and reads before later memory reads (Linux's `writel` and `readl`), so a doorbell finds the descriptors written before it. Within DMA memory use `dma::write_barrier()` between writing a descriptor and publishing its index, and `dma::read_barrier()` between reading an index and the descriptors it covers.
- Not done yet: MSI-X (5.2), memory reserved by firmware for devices (RMRR), page-granular remapping of buffers into user space.

### Choosing a lock

| Lock | Waiting | Use for | Not allowed |
| --- | --- | --- | --- |
| `SpinLock` | spins, interrupts masked | short sections, anything shared with interrupt handlers | blocking while held |
| `Mutex`, `RwLock` | blocks the task | long sections, sections that block (a disk request, a copy from user memory) | interrupt context; while holding a `SpinLock` |
| `WaitQueue`, `Condvar`, `Semaphore` | blocks the task | waiting for a condition | same as `Mutex` |

For data that is read constantly and replaced rarely (configuration, routing tables, lists of registered handlers) use `sync::rcu::Rcu<T>`:

```rust
let guard = RcuGuard::new();          // readers: no lock, no shared write
let table = cell.read(&guard);        // &T, valid while `guard` lives
// ...
cell.replace(new_table);              // writers: publish, wait a grace period, free the old value
```

Inside an `RcuGuard` (or any `PreemptGuard`) the task must not block: no `Mutex`, no `sleep`, no `join`. Doing so is a kernel panic, because other code's memory safety depends on a guarded task staying on its CPU. Keep such sections short; interrupts still arrive, but other tasks wait for the CPU.

To pass work between two tasks or CPUs prefer `kestrel_sync::channel::spsc` over a shared queue behind a lock: as long as neither side has to wait, a transfer takes no lock.

Debug builds check lock order. If you see

```
*** KERNEL PANIC: lock checker: the lock created at A is taken while the one
created at B is held, but they have also been taken in the opposite order
```

then two code paths take the same two kinds of lock in opposite orders, which can deadlock even though it did not this time. Fix the order; do not silence the checker. A lock's class is the source line of its `new` call, so locks created by one line (an array of per-CPU locks, one lock per object) share a class: two spin locks of one class must never be held together.

Every blocking wait can wake up spuriously. Wait in a loop on the condition (`Condvar::wait_while`, `WaitQueue::wait_until` do that for you). A waiter that stops waiting without having been woken must take itself off the wait list, or a later wake-up is wasted on it; the existing primitives show the pattern.

### Panics and recovery

The kernel is built with `panic = "abort"`; nothing unwinds. A panic is recovered only inside `recover::catch` (which `Domain::call` uses), and only if interrupts were enabled when it happened. Recovery abandons the frames of the panicking code: no destructor in them ever runs. The same goes for the closure and the result of an abandoned call, either of which may be half moved. A memory fault in kernel mode is treated like a panic at the faulting instruction, under the same conditions.

Consequences to design for:

- Code that may be abandoned must own what it uses (`catch` requires `'static`). Share state with it through locks or atomics only. A lock held at the time of the fault stays locked, which is what keeps half-updated data from being seen; plan for that lock never coming back.
- Objects on the kernel heap that the abandoned call owned are leaked. Its stack is not: it is unmapped and freed, and its addresses are never used again.
- Never rely on a destructor for anything but releasing resources that are safe to leak. In particular, a core type must not depend on a value pinned on a stack being dropped before that stack goes away.
- A panic in a spin-lock section, under an `IrqGuard` or in an interrupt handler is fatal by design: abandoning those would leave the core's own state inconsistent. So is a memory fault there, and a kernel stack overflow anywhere.

### Domains and their memory

A domain's heap (`mm::DomainHeap`) owns addresses, not just memory. Its pages are mapped in an area where an address is used once and never again, and destroying the heap unmaps them on every CPU before the frames are freed. A pointer that outlives the heap leads nowhere: using it is a kernel fault, never an access to memory that now belongs to somebody else. That is what makes it sound to throw a heap away while safe code elsewhere may still hold pointers into it, and it is the only reason it is.

Which heap an allocation comes from:

- A task inside `Domain::call` (or `DomainHeap::run`) allocates from that domain's heap.
- With interrupts masked, every allocation comes from the kernel heap. That covers interrupt handlers and everything done under a spin lock, which is where most structures shared by the whole kernel grow.
- `mm::in_kernel_heap(|| ..)` forces the kernel heap. The core uses it for tasks, address spaces and user frame records, so that a kernel object outlives the domain that asked for it.
- A block is freed into the heap its address lies in, whoever frees it. A free into a heap that is gone does nothing.

What to do about it:

- What a domain hands out must not point into its heap if it is to be used after the domain's next fault or restart. Use `Domain::call_with`, whose bounds enforce that, and put buffers on the exchange heap (below).
- A structure the whole kernel shares must not grow in a domain's heap. If it grows under a spin lock it cannot; otherwise wrap the growth, or the service's entry point, in `in_kernel_heap`.
- A domain's own state belongs in values the domain owns, not in statics: a static still points into the old heap after a restart.
- A task spawned from inside a domain is a kernel object, but the closure it runs was allocated by the domain. Such a task must end before the domain does.
- `DomainHeap::destroy` and `KStack::retire` wait for other CPUs to flush. Do not call them with a spin lock held.

Protection keys (x86-64 with PKS; QEMU's TCG has it, this kind of host under KVM may not): every domain heap's pages carry one of fifteen keys, and a task inside a domain has every other heap's key closed. A read or write from one live domain into another's heap faults inside the gate and becomes the first domain's fault. The kernel outside domains has every key open; the allocator opens a heap's key while it works in that heap, so freeing into another domain's heap is fine. Every fifteenth heap shares a key, and the direct map has none, so this catches mistakes in domain code, not in the core. `Domain::protection_key()` is 0 where there are no keys.

### Services and their interfaces

A service is a domain with state of its own, reached through entry points: a driver, a file system, a protocol stack. Write the state as an ordinary type with methods, and let `domain_interface!` write the proxy:

```rust
struct RamDisk { sectors: Vec<[u8; 512]> }

impl RamDisk {
    fn new() -> RamDisk { RamDisk { sectors: vec![[0; 512]; 64] } }
    fn read(&mut self, sector: u64) -> Option<RRef<[u8; 512]>> { /* ... */ }
}

kestrel_domain::domain_interface! {
    /// A block device in a domain of its own.
    pub interface Disk for RamDisk {
        fn read(sector: u64) -> Option<RRef<[u8; 512]>>;
    }
}

let disk = Disk::start("ramdisk", 4 << 20, RamDisk::new)?;   // init runs inside the domain
let block = disk.read(3)?;                                    // Result<_, DomainError>
disk.restart()?;                                              // after a fault: a new state from new()
```

- `init` (here `RamDisk::new`) runs inside the domain, so the state lives in the domain's heap and goes with it.
- Each entry point moves the state into a domain call and back. If the call faults, the state is gone and nobody sees it half-updated; the service answers `Err(DomainError::Dead)` until `restart()`, which makes a new incarnation and a new state.
- Calls are made one at a time; concurrent callers wait their turn.
- Arguments and results must be `Exchangeable`. `RRef`s in them change owner on the way in and out, so a buffer handed out before a fault stays usable after it.
- `Service<S>` is what the macro uses, for code that wants to call `service.call(argument, entry)` directly.

### Supervision

A `Supervisor` (`kestrel_domain::supervisor`) is a task that looks at the services it watches every so often and keeps them running:

```rust
let disk = Service::start("ramdisk", 4 << 20, RamDisk::new)?;
let supervisor = Supervisor::start(Duration::from_millis(10)).unwrap();
supervisor.watch(&disk, Policy {
    deadline: Some(Duration::from_millis(100)),   // a call that runs longer is a hang
    max_restarts: 10,                              // at most this many restarts...
    window: Duration::from_secs(60),               // ...within this time, then it stays down
});

// A caller that still holds its request makes it again after a fault:
let block = disk.call_replaying(|| (7, RRef::new([0; 512])), RamDisk::read_into, 3)?;
```

1. **Detect.** A panic or a memory fault ends a call by itself. A call running past its deadline is stopped from outside: `Domain::stop_overdue` aborts it, which turns it into a fault. `Domain::stop` stops every call of an incarnation.
2. **Quiesce.** A faulted incarnation refuses new calls. When the last call has left, its heap goes, and with it the exchange values it owned, its device claims (`IoMem`, `IoPort`) and its interrupt lines. A device handle that got out of the domain is revoked and panics on its next use.
3. **Restart.** The supervisor makes a new incarnation from the service's `init`, unless the service failed more than `max_restarts` times within `window`; then it stays down and the supervisor reports it.
4. **Replay.** `Service::call_replaying` builds the request again and makes it once the service is back.

How a call is stopped: domain calls run under `recover::catch_abortable`. `AbortToken::abort` marks the call, wakes its task if it waits, and makes every CPU take an interrupt. The call ends with a fault at the next interrupt that finds it running with interrupts enabled and no preemption guard held, or when it wakes from a wait, or comes back from user mode. Stopping a call at an arbitrary instruction is only sound because the closure is `Send` and `'static`: whatever it shares with the rest of the kernel is atomic or behind a lock, and spin-lock sections run with interrupts masked. That is why `Domain::call` requires `Send`.

What is not stopped: a call that spins with interrupts masked (it holds a spin lock; that is a kernel bug) or waits in a way that is not one of the kernel's waits. A task spawned from inside a domain is not part of the domain: it must end before the domain does.

Each service restarts in a task of its own, so one that hangs in its `init` does not keep the supervisor from the others.

### Drivers in domains

The driver of a PCI function whose `pci::Driver::ISOLATED` is true (the virtio transport, and so every virtio driver on PCI) runs in a domain of its own, a Tier 1 one: language isolation for its code, the IOMMU for its device. `kernel::isolation` in `kestrel-rfl` is where the two sides meet, and its module comments have the rules in full.

- **What lives where.** The driver, its bus binding, its queues and its handlers are made by calls inside the domain, live in its heap and go with it. What the rest of the kernel sees stays outside: the place in the bus's list, the task that waits for an interrupt, the disk (`kestrel_blk::shell`), the network interface.
- **Into the driver.** Kernel code enters through the `Life` the driver's code was made in. A life is *over* at the first fault or stop: no call gets in any more. It has *ended* when the last call has left and the heap is gone, and with it the device's registers, interrupts and DMA memory. A handler from before a restart therefore never runs after it. Never enter a domain with a kernel spin lock held: the driver may block, and a fault there could not be recovered. The lock checker panics on it.
- **Out of the driver.** The driver's side calls kernel services through `isolation::outside`, which works on the kernel's heap and is finished even when the driver is being stopped. What `outside` returns is lost if the driver fails right then, so a kernel object that has to be given back is put into the life inside the call (`Owned::make`), and the life gives it back when the driver cannot.
- **Restart.** The supervisor (`isolation::domains`) stops a domain in which a call runs for more than 5 seconds, whose device the IOMMU blocked, or whose disk has not finished a request for 30 seconds. It waits until the life has ended and offers the function to its driver again, whose probe resets the device. After 10 restarts within a minute the driver stays down.
- **Shutdown.** `pci::Driver::shutdown` runs in the domain before the machine goes off or restarts, for a device that has to be told (an NVMe disk writes back its cache). The driver stays bound.
- **Disks.** `kestrel_blk::shell::Shell` is the disk that is listed, mounted and open. It keeps each request with its data until the driver has finished it, and gives the unfinished ones to the driver once more when it is back, the oldest first. Whoever made a request sees it take longer, and nothing else. The memory of a transfer in place is lent to the driver by name only, so the pins do not go with a driver that fails. A request with which the driver fails five times fails with `EIO`.
- **Network interfaces.** An interface keeps its name, addresses and routes, and loses its carrier while the driver is away. Frames in flight are lost, as on a cable; TCP sends them again.

Known limit: when a driver gives its device a wrong address and the device reports the request as done all the same, the IOMMU has kept the access out of memory, but the request was acknowledged before the supervisor sees the blocked access at its next look (every 100 ms). When the driver reports an error, the IOMMU is asked first, and the request is made again.

Fault injection: `kestrel_domain::inject::fire(kind, &stale)` makes a domain fail in one of the ways real bugs fail: `Panic`, `Hang`, `Block`, `WildPointer` (a read through a pointer into a dead domain's heap) and `OutOfMemory`. The self-test's exit-gate test injects them at random into a supervised service and requires every one to be recovered.

Real drivers contain no such calls. With `CONFIG_FAULT_INJECTION` (on in debug builds) every call of a driver in a domain to the kernel or its device, through `outside`, a register, PCI configuration space or DMA memory, is a *point* (`inject::point`). The points are numbered, so a test can count those of an operation and make the driver fail at each in turn (`inject::arm`). `inject::slip` does the same for mistakes only the device notices: a wrong address in a descriptor, a request never passed on. A new way for drivers to reach the kernel or the device needs a point as well.

### Tier 2 domains

A Tier 2 domain is a program of its own: an ELF file that runs at user privilege in an address space nobody else uses. It cannot touch kernel memory or run privileged instructions, whatever it does, so it can be written in any language and with `unsafe` code. The price is a switch of address space and privilege on every call, and data that is copied, not moved.

```rust
let domain = Tier2::start("checksum", IMAGE)?;          // IMAGE: the ELF file, as bytes
let (reply, data) = domain.call([2, 100, 0, 0], &bytes)?;  // four words and up to a page
supervisor.watch(&domain, Policy { deadline: Some(Duration::from_millis(20)), ..Policy::default() });
```

The program's side is a loop of system calls:

| Number | Name | Arguments | Returns |
| --- | --- | --- | --- |
| 1 | `RECEIVE` | the four words of the reply to the previous request | the four words of the next request |
| 2 | `LOG` | address and length of a message | 0 |
| 3 | `EXIT` | a code | (the program ends) |

The number goes in `rax` (x86-64) or `x8` (AArch64), the arguments in `rdi`, `rsi`, `rdx`, `r10` or `x0` to `x3`, and the result comes back in the same four registers. All other registers keep their values. An unknown number returns `u64::MAX`. Bulk data goes through the mailbox, one page at `0x1000_0000`: the kernel copies the caller's data in before the request and as many bytes back out after the reply. More than a page is refused (`DomainError::Refused`) without disturbing the program. The stack ends at `0x2000_0000`; the program's segments must lie between `0x10000` and the mailbox and may not be both writable and executable.

Whatever goes wrong in the program (an exception, a privileged instruction, `EXIT`, running past a supervisor's deadline) ends the call with `DomainError::Fault`, and the domain answers `Dead` until `restart()`, which loads the program again from its image into a new address space. The old address space, with all its frames, is freed. `Supervisor::watch` takes a `Tier2` as well as a `Service`.

Calls to one Tier 2 domain are serialised: the program serves one request at a time.

### Passing data between domains

```rust
struct Request { sector: u64, buffer: RRef<[u8; 4096]> }
kestrel_core::exchangeable!(Request { sector, buffer });

fn read(mut request: Request) -> Request {          // runs inside the domain
    request.buffer.with_mut(|bytes| bytes[0] = 1);
    request
}

let request = Request { sector: 7, buffer: RRef::new([0; 4096]) };
let done = driver.call_with(request, read)?;        // nothing was copied
done.buffer.with(|bytes| assert_eq!(bytes[0], 1));
```

- An `RRef<T>` (`kestrel_core::exchange`) is an owned handle to a value on the exchange heap. Moving the handle moves the value without copying it. Dropping the handle frees the value.
- The value is reached inside a closure: `with` to read, `with_mut` to change. There is no way to get a reference that outlives the closure, on purpose.
- Every value has an owner: the domain that made it or last adopted it, or the kernel. When a domain's heap is destroyed, the values it owns are freed. `call_with` adopts the argument inside the domain and the result outside, so a value always belongs to whoever holds it.
- A handle that reached somebody without adoption (through a closure's captures, a static, a channel) goes stale when its owner dies: `try_with` returns `None`, `with` panics. Call `adopt()` on arrival, or `Exchangeable::adopt` for a value with handles inside.
- `Exchangeable` is implemented for numbers, arrays, tuples, `Option` and `RRef`; the `exchangeable!` macro implements it for a struct. Do not implement it for a type that owns heap memory.
- The exchange heap keeps the memory it has taken and reuses it. Values can be up to 4 MiB and need at most 16-byte alignment.
- Do not use an `RRef` in an interrupt handler.

### Mechanism and policy

If a piece of code makes a decision (which task runs next, which frame to hand out, when to flush), it is policy and belongs in a safe crate. The core offers the operation and validates its arguments.

### Architectures

- Code that depends on the processor or the machine lives in `arch/<arch>/kernel/` and nowhere else. The generic core calls it through the names listed in `kernel/core/src/arch.rs`, which every architecture provides. The few things that exist on one architecture only (`IoPort` and `IrqLine::isa` on x86-64, `IrqLine::spi` on AArch64) are compiled for it alone.
- Safe crates do not ask which architecture they run on, with two exceptions in the self-test: the machine code of the user test program and the devices used by the device tests.
- Before the MMU is on (the AArch64 entry code), use position-independent instructions only and read no data another processor may have written: caches are off and its writes may not have reached memory.
- Kernel pages are mapped global, so the flushes that follow a change to a user address space leave them cached. After removing a kernel mapping, call `vm::flush_kernel()` before the frame is given to anybody else.
- On AArch64 a page-table change is followed by `arch::publish_tables()` before the mapping is used, and code written into a frame by `arch::sync_instruction_cache()` before it is executed. `mm::kspace` and `mm::vm` do both; new code that edits tables has to as well. On x86-64 the two functions are empty.
- Machines are described to the kernel by firmware tables: ACPI on x86-64, a device tree on AArch64. A new machine is a new device tree (see `arch/arm64/boot/dts/`), not new kernel code, as long as its interrupt controller, timer and console are ones the core knows. What a boot loader leaves running and has to be undone goes into `init/src/board.rs`.

### Dependencies

No external crates in the kernel or the loader, and no C code. `xtask` uses the host build of `kestrel-core` to check device trees with the kernel's own parser; it has no other dependency.

### Translating a Linux driver

Drivers from Linux are rewritten in safe Rust against `kestrel-rfl` (Linux's Rust driver API; PCI drivers of milestone 5.1 use `kestrel-driver`), from one pinned release, the latest stable one when it was pinned: Linux 7.3.5, which `cargo xtask linux-source` downloads (checked against kernel.org's SHA-256) and unpacks under `target/linux/`. No C enters the tree; the C file is read next to the rewrite, and differential traces under QEMU check that both drive the device the same way.

A translated file is a derived work of the C it comes from. It starts with the SPDX line of that file (GPL-2.0-only, or the file's own GPL-2.0-compatible terms), then the copyright lines of the C file, then a line saying which file of Linux 7.3.5 it is translated from. The authors get an entry in `CREDITS`. It never carries only the name of whoever translated it.

### Style

- `cargo fmt --all` before committing.
- Comments explain why and state invariants.
- Text inside `global_asm!` carries no comments; explain the assembly in Rust comments above it.
- One logical change per commit, imperative subject line, a body that says why.

## 9. Testing

| Kind | Where | Runs with |
| --- | --- | --- |
| Host unit tests | `#[cfg(test)]` modules in `kernel/core`, `drivers/base`, `drivers/fbcon`, `fs`, `fs/lfs`, `fs/ext2`, `block`, `net` and `kernel/linux` | `cargo test -p kestrel-core`, `-p kestrel-driver`, `-p kestrel-fbcon`, `-p kestrel-vfs`, `-p kestrel-lfs`, `-p kestrel-ext2`, `-p kestrel-blk`, `-p kestrel-net`, `-p kestrel-linux` (all: `make check`) |
| In-kernel self-test | `init/src/selftest.rs` and `init/src/selftest/` | `make test ARCH=x86`, `make test ARCH=arm64` (or `cargo xtask test --arch ...`) |
| Deliberate crashes | `crash()` in `init/src/main.rs` | `cargo xtask crash --arch x86`, `cargo xtask crash --arch arm64` |
| Board device tree | `check()` in `tools/xtask/src/board.rs` | `cargo xtask bootimg` |
| Rule audit | `tools/xtask/src/audit.rs` | `cargo xtask audit` |
| Undefined-behaviour check | the host unit tests, interpreted by Miri | `cargo xtask miri` |

Adding an in-kernel test: write a `fn name() -> Result<(), String>` in `selftest.rs` (the `check!` macro returns an error with a formatted message) and add it to the `TESTS` table. A test must pass on both architectures; if it needs machine code or a particular device, put that part into the per-architecture files next to `user.rs` and `device.rs`.

`cargo xtask test` also types: it puts `typist` on the kernel command line and answers every `KESTREL-TYPE N` line the self-test prints by typing number N of a fixed list of inputs (`TYPED` in `tools/xtask/src/main.rs`) into the serial console. A test that needs input prints the marker and reads; without `typist` it says it was not exercised. It answers `KESTREL-POWERDOWN` likewise, with `system_powerdown` on a QEMU monitor socket of the run's own (`target/qemu-monitor-PID.sock`): on `virt` that presses the power button.

**LTP.** The Linux Test Project's system call tests measure how much of Linux's behaviour Kestrel has, as a pass rate:

```
cargo xtask ltp --arch x86 --kvm          # builds LTP once (C, under target/ltp/), runs it, reports
KESTREL_LTP_ONLY='fcntl* mknod*' cargo xtask ltp --arch x86   # a subset, by shell patterns
KESTREL_LTP_TRACE=1 ...                   # with linux.trace: every system call of the tests
KESTREL_LTP_DEBUG=1 ...                   # 40 s into each test, where every thread is
```

A machine that hangs can be asked where every CPU is. `KESTREL_QEMU_ARGS` adds arguments to every QEMU `xtask` starts; with a monitor socket, `info registers -a` gives each CPU's program counter and flags (`IF` clear in `RFL` means interrupts masked), and `addr2line -f -i -e target/x86_64-unknown-none/debug/kestrel ADDRESS` names the code, inlined frames included:

```
KESTREL_QEMU_ARGS="-monitor unix:/tmp/mon.sock,server,nowait" KESTREL_LTP_ONLY='fcntl3[46]*' cargo xtask ltp --arch x86 --kvm
```

`cargo xtask ltp` downloads LTP 20240930 (checked against its SHA-256), builds every system call suite but those `EXCLUDED` in `tools/xtask/src/ltp.rs` statically (musl on x86-64, glibc on AArch64), and runs the entries of LTP's own `runtest/syscalls` list in batches, each a boot with the tests in the initramfs and a runner script as `rdinit`. Exit status 0 is a pass, 32 (`TCONF`) means not applicable here, anything else a failure. When the console stays quiet for five minutes the test that was running is recorded as having hung the machine (a failure, listed apart), and a new boot goes on after it. The results, with the end of each failing test's output, are in `target/ltp/<arch>/results.txt`; the whole console in `console.txt`.

The Stage 4 exit gate is "busybox: a shell script runs" (fork, exec, pipes, signals and jobs through BusyBox's `ash`) and "busybox: the shell reads the terminal" (an interactive shell reading a typed line). Both need `cargo xtask busybox` first; without BusyBox they say "not exercised".

The machines `xtask` boots are QEMU's `q35` with `intel-iommu` and `virt` with `iommu=smmuv3`, each with an `edu` device: a PCI test device with a DMA engine, which the PCI, DMA and Tier 1 tests drive. Tests that need something a machine lacks (the device, an IOMMU, protection keys, the Tier 2 program) say "not exercised" and pass. The Stage 3 exit gate is three tests: "supervision: every injected fault is recovered" (language domains), "tier 1: every injected fault is recovered" (a driver with a device and DMA) and the Tier 2 tests.

The Stage 5 exit gate is `cargo xtask difftrace` (the virtio, NVMe, USB and e1000e drivers do what Linux's do) and the "driver domains" tests: the two disks', the two network cards' and the USB controller's drivers fail in every way there is while they are used, then at one fault point after the other, probe included, and nobody may notice. `selftest.sweep=all` tries every point: `cargo xtask test --arch x86 --kvm --timeout 900 --cmdline "selftest=driver_domains selftest.sweep=all"`. After changing how drivers reach the kernel or the device, run that.

`cargo xtask crash` is the test for what cannot be tested from inside: the guard page below every kernel stack and the stacks that fatal exceptions run on. It boots the kernel once per kind of crash and requires a panic report and the failure status. A kernel that hangs, resets or carries on fails it.

Miri interprets the host tests and reports undefined behaviour in the unsafe code they exercise: out-of-bounds and use-after-free accesses, invalid values, data races, and violations of Rust's aliasing rules. It takes a few minutes. Run it after changing any `unsafe` code that has host tests. Install once with `rustup toolchain install nightly --component miri`; the kernel itself keeps building with the pinned stable toolchain.

Test harnesses that hand out addresses of host memory must keep the memory as raw pointers from `Box::into_raw`, not as boxes they later borrow: a pointer rebuilt from an address may only do what the original pointer could.

Writing host tests for code that edits page tables: use page-aligned stand-ins for frames (`#[repr(align(4096))]`), because entries keep only the page-aligned part of an address.

## 10. Debugging

- Everything the kernel prints goes to the serial port (COM1, or the PL011 on AArch64); `cargo xtask run` shows it. With a framebuffer console it goes to the screen as well.
- `linux.trace` on the command line logs every system call of every Linux program, with its arguments before the call and its result after, as `strace` would: `cargo xtask run --cmdline "rdinit=/bin/sh linux.trace"`. A call that never returns shows where a program waits.
- A kernel panic prints `*** KERNEL PANIC: ...`, including the register dump for CPU exceptions, and stops QEMU with the failure status.
- To attach GDB, run QEMU by hand with `-s -S` added to the command line that `xtask` uses (see `qemu()` in `tools/xtask/src/main.rs`) and connect with `target remote :1234`; the kernel ELF with symbols is `target/x86_64-unknown-none/debug/kestrel`.
- `-d int,cpu_reset -no-reboot` on the QEMU command line logs every interrupt and is the quickest way to find a triple fault.
- `llvm-objdump -d target/x86_64-unknown-none/debug/kestrel` to read the code at a faulting `rip`.
- For AArch64 the same applies with `qemu-system-aarch64` (see `qemu_aarch64()`) and `target/aarch64-unknown-none-softfloat/debug/kestrel`. To look at what the framebuffer console draws without a phone: dump the `virt` machine's device tree (`-machine virt,gic-version=3,dumpdtb=virt.dtb`), add a reserved-memory node and a `simple-framebuffer` node over a piece of RAM, boot with `-dtb`, and save that memory from the QEMU monitor with `pmemsave`.

A CPU that hangs with interrupts masked is reported by the lockup detector (`CONFIG_LOCKUP_DETECTOR`): `lockup detector: CPU 3 has taken no interrupt for 2s`, and on x86-64 the CPU itself then prints `CPU 3 answers no interrupts; it is at ADDRESS` with its registers. `addr2line -e target/x86_64-unknown-none/debug/kestrel ADDRESS` gives the line.

## 11. License

Kestrel is licensed under the GNU General Public License, version 2 only (`GPL-2.0-only`). `COPYING` says so; the full text is in `LICENSES/preferred/GPL-2.0`. The architecture spec recommends this for the whole kernel because drivers translated from Linux are derivative works of GPLv2 code, and the project owner has confirmed it.

Files start the way files in Linux do (Linux's `Documentation/process/license-rules.rst`): the SPDX license identifier on the first line, in the comment style of the file type, then the copyright. A Rust file you write:

```
// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Your Name <you@example.org>

//! What this module is for.
```

| File type | First line |
| --- | --- |
| `.rs`, `.dts`, `.dtsi` | `// SPDX-License-Identifier: GPL-2.0-only` |
| `.toml`, `.gitignore`, `.overlay-labels` | `# SPDX-License-Identifier: GPL-2.0-only` |
| `.lds` | `/* SPDX-License-Identifier: GPL-2.0-only */`, then the copyright in a `/* */` block |
| `.md` | `<!-- SPDX-License-Identifier: GPL-2.0-only -->` |

Credit goes to whoever did the work:

- A file you wrote carries your copyright line.
- A file derived from somebody else's work (a device tree written from Linux's, a list taken from a vendor's sources) carries *their* copyright lines, says what it is derived from and who wrote that, and gets an entry in `CREDITS`. Do not put your own name on it in their place.
- Generated files (`Cargo.lock`) and the license texts carry no header.

`cargo xtask audit` checks every file git tracks: the first line, and a copyright line within the first 25 lines (`Copyright (C) YEAR ...`, or `Copyright YEAR ...` where the Linux file it comes from writes it that way).

## 12. Not implemented yet

What is known to be missing, and what it waits for. Each item is done when its prerequisite arrives.

- Processes: in a PID namespace, orphans are not reparented to its first process, signals from inside reach that process even without a handler, and `/proc` shows the kernel's numbers; a user namespace grants no privilege (an unprivileged creator gets nothing more inside, where Linux gives it capabilities over the namespaces it owns); mounts do not propagate between mount namespaces; `pivot_root` moves only the caller to the new root; a time namespace's offsets do not apply to POSIX timers; PI futexes; `SIGTTIN`/`SIGTTOU` from the terminal; `restart_block` for interrupted sleeps.
- Files: ext4 (Stage 5; ext2 is there), inode flags other than immutable and append-only (and those on lfs), partition tables other than GPT on disks, and other than MBR primaries on loop devices, `O_DIRECT` on files of a file system (disks have it), most of `/sys`, `renameat2`'s `RENAME_WHITEOUT` (and `RENAME_EXCHANGE` on lfs), moving an attached mount, inotify and fanotify, pseudo-terminals, `io_uring` (Linux's asynchronous I/O, `io_setup` and the rest, is there).
- USB gadgets: Microsoft's OS descriptors and WebUSB, strings of a user's own (`strings/0x409/NAME`), the `console` file of `acm`, and the functions other than `ncm` and `acm`.
- Network: when two CPUs send on one TCP connection at once, segments may overtake each other on the way to the card (the packets are made under the connection's lock and handed over after it). Network cards other than virtio's and Intel's 82571 to 82574 family (of `e1000e`, the PC chipsets' I217 to I219 are missing, and fibre ports, checksums and segmentation by the card, jumbo frames, time stamps and Wake-on-LAN), packet sockets with mapped rings, fanout or filters, a sender's own broadcasts back to its machine's sockets, multicast (group membership, so LTP's accept02 fails), IPv6 extension headers and control messages (`IPV6_HOPLIMIT` and the like). TCP lacks accurate ECN (AccECN). Sockets bound to different addresses cannot share a port. Socket options other than those described under `net` are accepted without effect.
- Waiting: files other than pipes and Unix connections (eventfd, timers, TCP sockets, the terminal) still wake every wait that is not on keyed files.
- LTP (93.1% of the system call tests pass on x86-64, 93.6% on AArch64): what is left is mostly what this list names, plus tests that depend on C library behaviour (musl's `sigaction` does not hand back `sa_restorer`, its `sigtimedwait` retries `EINTR`, its `clone` refuses `CLONE_THREAD`). fcntl17 fails now and then: a timing-dependent failure not yet understood. sysinfo03 fails when its batch has just booted: it sets a time namespace's boot clock 10 s back, which Kestrel refuses, as Linux does, while the machine has been up for less than 10 s. `target/ltp/<arch>/results.txt` lists each failure with its test's output.
- Kernel: the PCID path (x86-64) is untested, since neither the development machine's CPU nor QEMU's emulation has PCIDs (ASIDs on AArch64 run under QEMU). On AArch64 the lockup detector can say which CPU is stuck but not where (no NMI).
- `kq`: a kernel task polling the ring, zero-copy buffers through the exchange heap, linked submissions, network operations, Linux's `io_uring` interface.
- Storage: segment summaries for lfs (its cleaner reads every inode to find a segment's live blocks), block device files opened exclusively, ext4 (and so `root=` only for lfs). virtio-blk lacks zoned devices, `GET_ID`, resizing and polled queues. NVMe lacks resizing a disk in use, metadata and protection information, zoned namespaces, controller and host memory buffers, power states, polled queues, character devices, temperature sensors, multipath and fabrics. USB as a host lacks isochronous transfers, streams and UAS, speeds above 5 Gbit/s, power management, the phone's port as a host, `usbfs`, HID beyond the boot protocol (and the LEDs of keyboards), the reset of a device that does not recover, and Linux's list of USB disks with quirks. A PCI function without a function-level reset of PCI Express is not reset before its driver is restarted, only by the driver's probe. configfs has groups, default groups, attributes and links, not items without groups or binary attributes.
- Clocks and power: on the phone, the RPMh power domains and the GCC's domains wait for their `sync_state`, which needs drivers for every device that names them (the modem, the RNG, the display and others have none yet), so they stay on, as they would on Linux with those drivers missing; RPMh's sleep and wake votes are not flushed (the CPUs never power down); a device with more than one power domain is not attached to them by the bus; the SDM845 GCC's LPASS clocks are left out.
- Input and the PMICs: `/dev/input` nodes for input devices registered after boot (they need a device file system or hot-plug events), force feedback, RMI4's other functions (firmware update, diagnosis, buttons) and its suspend, gpio-keys' wake-up and timers (debouncing sleeps in the handler's task); the PMIC GPIOs as an interrupt controller for `interrupts` properties (a hierarchical domain under the arbiter's); the PMIC clock's offset from nvmem or UEFI (without it the clock cannot be set, as in Linux); the reboot mode in sysfs.
- I2C and serial ports: the QUP engines have no GPI DMA (no GPI driver; their own DMA works), keep an I2C engine's clocks on while it is bound (no runtime PM), and vote for no interconnect bandwidth (no interconnect framework); I2C clients get no interrupts yet; there is no early console on a UART, no device shutdown hooks, and no `TIOCMGET`/`TIOCMSET` for programs on serial terminals; a Bluetooth chip on a UART (`serdev`) is not probed; `/dev/i2c-N` is tested on the host only, since QEMU's machines have no I2C controller Kestrel drives.
- Thermal and frequency scaling: the only cooling devices are cpufreq policies; Qualcomm's LMh throttling is not read (its driver works through firmware calls Kestrel does not make), so a policy reports the frequency it asked for; no energy model, interconnect votes for CPU bandwidth or software boost; TSENS versions before 2, hwmon and suspend are left out.
- UFS: on the phone only `userdata` can be written, and only when the command line opens it (`rw_partitions=userdata`); the link stays at gear 1 in PWM mode, the slowest, where link startup leaves it: no power mode change, device reference clock or TX equalisation yet. Left out as well: inline crypto, clock scaling and gating, runtime PM and suspend, auto-hibern8, interconnect votes, multi-queue mode; a slot has one PRD entry, so a request over 128 KiB becomes several commands.
- Virtio: the virtio-mmio and legacy PCI transports, administration queues, notification data, SR-IOV, interrupt affinity, virtio-net's offloads, multiple queues and MTU, and the rest of Linux's virtio drivers; the entropy driver is the self-test's, not `/dev/hwrng`.
- Drivers in domains: only the PCI drivers (virtio and NVMe) are; the phone's drivers (UFS among them) run in the kernel proper. Conventional PCI functions have no function-level reset, so only their driver's probe resets them. A wrong DMA address that the device does not report is noticed at the supervisor's next look, after the request was acknowledged.
- Hardware: real network cards, and the rest of the OnePlus 6's USB: host mode, SuperSpeed and more gadget functions.
