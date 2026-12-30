<!-- SPDX-License-Identifier: GPL-2.0-only -->

<!-- Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com> -->

# Changelog

All notable changes to Kestrel, newest first. Entries are grouped by the milestones of the roadmap in `DEVELOPERS_GUIDE.md`. Dates are ISO 8601.

## Unreleased

### Project

#### 2026-12-14: a release name

- The `Makefile` names the release, as Linux's does: "Jumpy Cat", the first one, for version 0.1.0. Like Linux's, the name is used nowhere.

### Phone

#### 2026-12-14: the USB console's name and serial number

- The OnePlus 6's USB serial console names itself after the machine: manufacturer "Kestrel", the device tree's model as its product, and the phone's own serial number. Before, it said "Kestrel console" with serial number "0001" on every phone.
- Nothing of it is fixed in the code: the serial number is the boot loader's `androidboot.serialno` and the product is the model in the device tree the kernel is given, as Linux reads them. A string the kernel does not find is left out. With OnePlus's overlay in the phone's `dtbo` partition, the boot loader overwrites the model, and the product reads "Qualcomm Technologies, Inc. SDM845 v2.1 MTP PVT".

### Project

#### 2026-11-14: license

- The license is confirmed as `GPL-2.0-only`. `LICENSE` holds the full text.
- Every source file, manifest, linker script and Markdown document carries an SPDX identifier and a copyright line; the crates name their author.
- `cargo xtask audit` now fails when a `.rs`, `.toml` or `.ld` file lacks the header.

### Project

#### 2026-11-16: Linux's configuration tools

- `make menuconfig`: a full-screen program that looks and works like Linux's, with menus, `[*]` options, choices, text input, help screens, search, Save, Load and the question on leaving. No library is needed: `stty` and ANSI escape codes.
- Linux's other configuration targets, with Linux's behaviour: `config` (line by line), `oldconfig`, `olddefconfig`, `listnewconfig`, `defconfig` (by `ARCH`), `savedefconfig`, `allnoconfig`, `allyesconfig`, `alldefconfig`, and `scripts/config`.
- A `Makefile` at the root, so that all of it, and building, works as `make TARGET`; `make help` lists the targets.
- The `Kconfig` language gained what these need: `menu`, `choice`, `comment`, `select`, conditional defaults and expressions with `!`, `&&` and `||`. The options are now in Linux's menus (General setup, Platform selection, Device Drivers, Kernel hacking), and the board is a choice: `CONFIG_BOARD_Q35`, `CONFIG_BOARD_VIRT`, `CONFIG_BOARD_ONEPLUS_ENCHILADA`. `.config` is written with menu titles, as Linux writes it.
- `Documentation/kbuild/kconfig.md` and `kconfig-language.md` describe it all.
- Markdown files keep each paragraph on one line, so they read well at any width.
- The build with the configuration system passed the self-test on the OnePlus 6.

#### 2026-11-16: configuring the kernel, as in Linux

- The kernel is configured before it is built: `cargo xtask <board>_defconfig` writes `.config` at the root of the tree; `menuconfig`, `config` and `savedefconfig` change and save it. Building without a configuration is an error.
- Options are declared in `Kconfig` files (a subset of Linux's language): `CONFIG_BOARD`, `CONFIG_CMDLINE`, `CONFIG_LOCALVERSION`, `CONFIG_DEBUG_KERNEL`, `CONFIG_SELFTEST`, `CONFIG_FB_CONSOLE`, `CONFIG_QCOM_WDT`, and the architecture symbols `CONFIG_X86` and `CONFIG_ARM64` that follow from the board.
- Boards have defconfigs in `arch/<arch>/configs/`: `q35`, `virt`, `oneplus-enchilada`.
- The kernel image's build script makes bool options cfgs (`#[cfg(CONFIG_SELFTEST)]`) and string options compile-time environment variables, as Linux does for Rust code. The self-test, the framebuffer console and the watchdog quirk are compiled in only when configured.
- `cargo xtask build` builds what `.config` describes, a boot image for real machines included; `bootimg` stays as a synonym for real machines. `--defconfig NAME`, or `--arch x86|arm64` for the QEMU boards, configures a single command without touching `.config`.

#### 2026-11-16: the exchange heap build on the phone

The build with milestone 3.3 also passes the whole self-test on the OnePlus 6, exchange heap tests included (photo of the screen from the owner).

#### 2026-11-16: license headers and credits as in Linux

- Every file starts the way Linux files do: the SPDX identifier on the first line in the comment style of its type, then the copyright (`Documentation/DEVELOPERS_GUIDE.md`, section 11).
- Files derived from other people's work credit them instead of carrying the author's name: the OnePlus 6 device tree (derived from Linux's device trees by Caleb Connolly and others, Copyright The Linux Foundation) and the list of overlay labels (from OnePlus's kernel sources).
- `CREDITS` names who did the work, in the format of Linux's.
- `LICENSE` became `COPYING` and `LICENSES/preferred/GPL-2.0`, as in Linux. The license text is now the verbatim FSF text; the copy before lacked its last paragraph.
- `cargo xtask audit` checks the header of every file git tracks, Markdown, device trees and linker scripts included.

#### 2026-11-16: architecture directories named as in Linux

| Was | Is |
| --- | --- |
| `arch/aarch64/` | `arch/arm64/` |
| `arch/x86_64/` | `arch/x86/` |
| `arch/<arch>/kernel.ld` | `arch/<arch>/kernel/kestrel.lds` |
| `arch/aarch64/boot/dts/oneplus-enchilada/kestrel.dts` | `arch/arm64/boot/dts/qcom/sdm845-oneplus-enchilada.dts` |
| `.../oneplus-enchilada/overlay-labels.txt` | `arch/arm64/boot/dts/qcom/sdm845-oneplus-enchilada.overlay-labels` |
| `.../oneplus-enchilada/README.md` | `Documentation/arch/arm64/oneplus-enchilada.md` |

Rust's names for the targets (`x86_64`, `aarch64`) are unchanged where Rust uses them; `cargo xtask --arch` takes either name.

#### 2026-11-16: source layout

The tree is laid out like the Linux source tree. Nothing but paths changed; crate names and module paths are the same.

| Was | Is |
| --- | --- |
| `crates/core/src/arch/<arch>/` | `arch/<arch>/kernel/` (still compiled into `kestrel-core`) |
| `crates/kernel/linker.ld`, `linker-aarch64.ld` | `arch/<arch>/kernel.ld` |
| `boot/uefi/` | `arch/x86_64/boot/uefi/` |
| `boards/<board>/` | `arch/aarch64/boot/dts/<board>/` |
| `crates/kernel/src/selftest/{user,device}/<arch>.rs` | `arch/<arch>/selftest/{user,device}.rs` |
| `crates/core/` | `kernel/core/` |
| `crates/{sched,sync,async,cap,domain}/` | `kernel/<name>/` |
| `crates/mem/` | `mm/` |
| `crates/fbcon/` | `drivers/fbcon/` |
| `crates/kernel/` | `init/` |
| `crates/bootinfo/` | `lib/bootinfo/` |
| `xtask/` | `tools/xtask/` |
| `DEVELOPERS_GUIDE.md`, `CHANGELOG.md` | `Documentation/` |

`cargo xtask audit` finds the crates through the workspace manifest and counts `kernel/core` plus every `arch/<arch>/kernel` as the trusted core. A `README.md` at the top maps the tree. Entries below this one use the paths of their time.

### OnePlus 6

#### 2026-11-17: the Stage 4 build on the phone

- With milestone 4.6 too: the self-test passes on the phone (95 tests), `kq` queues among them.
- With milestone 4.7 too: the self-test passes on the phone (98 tests). `/data` is mounted there, and each of the 8 CPUs used its own block queue.
- With milestone 4.8 too: the self-test passes on the phone (98 tests), TCP and UDP between processes and `SIGALRM` among them.

- The self-test passes on the phone (95 tests), BusyBox's shell script among them. The phone has no keyboard, so the tests that need typing say "not exercised". Read over the USB serial console.
- The first attempt ran the initramfs's placeholder `/init` instead of the self-test, because the boot loader appends `init=/init`. That is why the first program is named with `rdinit=`.

### Project

#### 2026-12-30: Kestrel against Linux, measured

- `Documentation/benchmarks.md` compares Kestrel with Linux 7.3.5 on the same virtual machine: system calls, signals, processes, memory, pipes and sockets, files in memory, disks, network, start-up and memory use. Linux is faster at most of it, by three to five times for system calls and by up to seventeen times for data between processes. With an emulated IOMMU for both, Kestrel is ahead on disks and network; Linux without one is ahead there as well.
- `usr/bench` is a new test program that times system calls. It runs on both kernels, and on the host.
- `cargo xtask bench` runs it as well, starts each kernel five times in turn, and writes a Markdown report with medians and ranges. It timed only disks and network before, and took the best of three runs.
- It compares with Linux's own `defconfig` now, without mitigations for speculative execution, as Kestrel has none. Before, it used the small Linux of `difftrace`, which is configured for size, with a memory allocator to match (`SLUB_TINY`).

### Stage 5: drivers, translated from Linux

#### 2026-12-30: milestone 5.23, Intel's gigabit network cards

- The first driver for a network card that real PCs have: Intel's 82571, 82572, 82573, 82574 and 82583 with copper ports, translated in part from Linux 7.3.5's `e1000e`. Tried in QEMU only, whose `e1000e` is an 82574; the network chips built into PC chipsets (I217 to I219) are not in QEMU and not supported yet.
- The driver runs in a supervised domain. When it fails, it is restarted, its interface stays, and the link comes back.
- It was made to fail at every point of its start and of a download: 3060 failures on x86 and 3016 on AArch64. Every one was recovered. A failure costs a few hundred bytes of the kernel's memory on average, what the interrupted call held of it (see "Panics and recovery" in the developer's guide); a restart without one costs nothing.
- `cargo xtask difftrace` compares what the driver writes to the card with Linux's: it is the same, but for differences that are on purpose and listed in `tools/xtask/src/difftrace/nic.rs`. The first runs found that unused address filters were cleared in the wrong order, which let the card match half an address for a moment, and that an interface that was brought up again started with its old receive mode.
- `cargo xtask bench` measures the card. Kestrel receives at 0.85 of Linux's speed and sends at 0.63, as it does not use the card's checksums and segmentation yet.
- Fixed in TCP: a sender whose peer has a window that is not a multiple of the segments could get stuck with small segments, and a transfer then took several times as long. In the benchmark that was about one in fifty. It waits for room for a whole segment now (RFC 1122).
- Fixed in the core: when one of three devices that share an interrupt pin, or the older one of two, was let go, a debug kernel stopped with a report of its lock checker.
- Fixed in the core: every restart of a driver mapped its device's registers at new addresses and kept the old mapping, which cost a page of memory every few restarts. A range is mapped once now.
- Fixed for drivers in domains: when several failed at the same moment, one could be started on another's behalf while its device was still being reset. It was then restarted several times instead of once.
- Fixed for SCSI and USB disks: a disk that was plugged in at the moment another went could be refused, because it got the other's name while that was still in use.
- Fixed in the fault sweeps: they did not wait for a network card to be opened again after a restart, so what a driver does there was not tried.
- Not there yet: fibre ports, checksums and segmentation by the card, jumbo frames, time stamps, ethtool, and waking the machine.
- QEMU: both machines have the card as a second one, `eth1`, on a network of its own.

#### 2026-12-29: milestone 5.22, USB on PCs

- USB keyboards, mice, hubs and sticks work on PCs: a driver for xHCI controllers, a USB core, and drivers for the devices, translated in part from Linux 7.3.5. They can be plugged in and pulled out at any time; `/dev/input/eventN` and `/dev/sdX` follow. Tried in QEMU only, not on a real controller yet.
- Kestrel boots from a USB stick: `root=/dev/sdb rootwait`. `rootwait` and `usb-storage.delay_use=` are Linux's.
- The controller's driver runs in a supervised domain. When it fails, it is restarted, and every device is found again, as if it had been plugged in anew. Unlike with virtio and NVMe disks, what was being read or written on a stick at that moment fails.
- `cargo xtask difftrace` compares the controller's commands, the requests to each device and the stick's SCSI commands with Linux's. The first runs found that Kestrel asked sticks in ways that some real ones are known not to survive (READ CAPACITY(16) first), and that it let each port of a hub settle on its own; both are as in Linux now. The differences that are left are on purpose, and listed in `tools/xtask/src/difftrace/usb.rs`.
- SCSI disks write back their cache when their host goes away, as Linux's do.
- Fixed, found by making the driver fail:
  - Using DMA memory of a driver that had just been stopped stopped the kernel. It is an error now (`IoError::Gone`).
  - The kernel could go on using a list that the stopped driver had allocated. What a driver's domain hands out has to be a plain value now, which the compiler checks.
- Fixed: the numbers of `/dev/input/eventN` are the lowest free ones, as on Linux.
- `make check` runs the tests of the USB host, NVMe and fbdev crates as well, which it had left out.
- The self-test takes about 140 s with both architectures side by side, so a test boot may take 240 s now instead of 120 s.
- In a longer sweep the USB driver was made to fail 302 times on AArch64 and 373 times on x86, while it started, set up its devices and used the stick: at every point of the stick's requests on x86, at every second one on AArch64, and at every twelfth to fourteenth of the start. Every fault was recovered, and nothing leaked.
- Phone (on slot a): the self-test passes, 204 checks; it has no PCI, so the USB tests have nothing to do there. QEMU: `make test` passes on both architectures.

#### 2026-12-28: more from wall chargers

- On a wall charger the OnePlus 6 takes up to 1500 mA instead of 500 mA, Linux's limit, while the battery is charged; the battery still gets 500 mA at most. All other USB ports stay at the boot loader's 500 mA, also a computer's charging port and, unlike in Linux, a source that is not known. The limit goes back within 5 s when the cable goes or changes, and at a restart.
- Tried on the phone with OnePlus's own charger: the limit goes up and comes back. The charger chip settled at 750 mA by itself. The battery was full and took nothing, so how much faster it charges is not measured yet. Without a cable the idle phone draws about 470 mA from the battery, which is why a computer's port leaves so little for it.

#### 2026-12-28: large direct reads as fast as Linux's

- Reading an NVMe disk with `dd` in direct reads of 1 MiB went from a median of 1.5 GB/s to 2.5 GB/s in QEMU; Linux 7.3.5 has medians of 1.6 to 2.4 GB/s there. The virtio disk gained as well, to 2.2 GB/s. Linux is not clearly faster in any of the benchmark's ten tests any more; writes of 1 MiB are level and vary most.
- What is written to `/dev/null` and `/dev/zero` is no longer copied into the kernel first, as on Linux. That was part of what the benchmark measured: `dd` writes there what it has read.
- The IOMMU's tables are updated for a whole transfer at once, not entry by entry: 3 µs instead of 120 for each MiB. All drivers that move data in place gain from it.
- `cargo xtask bench` can run some of its tests, as often as asked (`KESTREL_BENCH_ONLY`, `KESTREL_BENCH_ROUNDS`).
- Phone (on slot a): the self-test passes, 199 checks. QEMU: `make test` passes on both architectures.

#### 2026-12-28: milestone 5.21, NVMe disks

- NVMe disks on PCI Express work, as `/dev/nvme0n1` and so on: a driver translated in part from Linux 7.3.5's (`drivers/nvme/host`), with one queue per CPU, scatter gather lists and page lists, shadow doorbells and transfers straight into a program's memory. Kestrel boots from such a disk with `root=/dev/nvme0n1`. Tried in QEMU only, not on a real disk yet.
- The driver runs in a supervised domain, like the virtio drivers. The self-test makes it fail at each point where it touches the kernel or its device. Before a driver is started again, its PCI function is reset if it can be (Linux's function-level reset).
- `cargo xtask difftrace` compares the driver with Linux's as well: what both ask of the disk and how they set it up is the same, apart from a few queries that only Linux makes. `cargo xtask bench` measures it.
- PCI functions can share a legacy interrupt pin.
- Drivers are told when the machine goes down (`pci::Driver::shutdown`), so that a disk can write back what it holds.
- Fixed, all found by making the new driver fail everywhere:
  - The timer of a driver that was stopped in its sleep stayed armed, with its record in memory that was gone. The kernel stopped when it ran out.
  - A driver stopped at the moment a call into it began or returned could leave a half-written value, which the kernel then took for a whole one and followed.
  - Each driver stopped while it waited for its device cost the kernel a stack of 64 KiB for good. A task's stack is now given back as soon as the task has finished.
  - A driver that was unbound on purpose could count as one that had crashed.
- Every fault of the full sweeps over the disk, NVMe and network drivers was recovered: 2513 on x86 and 2306 on AArch64.
- Speed in QEMU against Linux 7.3.5 (x86 with KVM, release build, direct I/O; three benchmark runs, each the best of three; they vary a lot): reads of 4 KiB 1.09 times Linux's speed, writes of 4 KiB 1.12 to 1.14, writes of 1 MiB 0.91 to 1.14, reads of 1 MiB 0.59 to 0.88. Why Linux was ahead in the last is in the entry above.
- LTP on x86-64: 964 passed, 74 failed, 300 not applicable, 92.9 %. Since milestone 5.14 `bind06` and `semctl06` pass, `sendto03` fails instead of being skipped (it needs packet sockets' options), and `fork14` ran into its limit of 30 s; it needs about that long on the older kernels too, and passes most of the time.
- Phone (on slot a): the self-test passes, 198 checks. QEMU: `make test` passes on both architectures.

#### 2026-12-28: milestone 5.20, the phone's battery and charger

- The OnePlus 6 charges while Kestrel runs. The boot loader leaves the charging current at 0 mA; the battery now gets up to 500 mA while Kestrel finds it safe: every 5 s it looks at the fuel gauge, and stops the current unless the battery is between 10 and 45 °C, its voltage is sane, and gauge and charger report no trouble. The charging voltage (4350 mV) and the limit for the USB port (500 mA) stay as the boot loader set them. The charger's own temperature protection cannot be relied on: it is on, but always sees 25 °C.
- If the kernel hangs, the charger's watchdog stops the charging after 24 s. Tried on the phone: the current went from 81 mA to 0.
- Known limit: charging is slow. With the screen on and nothing to do the battery got about 90 mA, at 89 % as at 100 %, most likely because the phone itself uses most of the 500 mA from USB. With all CPUs busy it still discharges, at about 700 mA.
- Drivers' interrupt handlers run ahead of programs, as on Linux: the executor's workers are real-time tasks, and threaded handlers run at Linux's priority (FIFO 50). With every CPU busy, a handler ran 28 µs late instead of 2.4 ms in QEMU, and a touch packet on the phone takes 1.3 ms instead of 19 ms. Before, the phone's touch screen lost about one packet in ten on a busy phone, with "Failed to read a packet: EIO".
- The driver for replacement touch screens begins again when a new packet takes the place of the one it reads.
- The phone's CPUs slow down from 90 °C on. Linux's device tree leaves that to the chip's firmware, which Kestrel does not set up, so with all CPUs busy the phone reached its critical temperature after a quarter of an hour and restarted into the boot loader. Tried with the threshold at 50 °C: the temperature stayed at 50 to 52 °C under full load, and the speed came back afterwards.
- Fixed: opening a FIFO for reading could wait for ever if the writer opened it, wrote and closed it at once. The self-test hung now and then on a busy computer because of it.
- `Work::schedule_after`: work that runs later (Linux's `schedule_delayed_work`).
- Phone (on slot a): the self-test passes, 188 checks. QEMU: `make test` passes on both architectures.

#### 2026-12-28: the phone's battery and charger, read only

- `/sys/class/power_supply` shows the OnePlus 6's battery (`bq27411-0`) and charger (`pmi8998-charger`), with Linux's files, units and words: charge, voltage, current, temperature and health of the battery, and whether USB feeds the phone, through what kind of port and with what limit. The drivers are translated from Linux 7.3.5's `bq27xxx_battery` and `qcom_smbx`.
- Neither driver writes to its chip, and neither has a way to. Linux's drivers write to both when they start: battery data into the fuel gauge, and charging limits into the charger.
- Reading an attribute in `/sys` can fail with an error, as in Linux.
- Known limit: the boot loader leaves the charging current at 0 mA, and the fuel gauge measured no current into the battery. So the phone does not seem to charge while Kestrel runs, although the charger reports "Charging".
- Phone (on slot a): the self-test passes, 186 checks. The battery's capacity, design capacity and temperature agree with what Android shows.

#### 2026-12-28: milestone 5.19, the phone's touch screen

- The OnePlus 6's touch screen works: programs read fingers from `/dev/input/eventN` as on Linux, each in a slot of its own. The driver is translated from Linux 7.3.5's `rmi4` (Synaptics RMI4 over I2C: the function table, F01 and F12). Unlike Linux's, it notices when a chip has reset itself and configures it again. Firmware updates (F34) and diagnosis (F54) are left out.
- Replacement screens work too. The phone this was tested on has one, whose controller only looks like Synaptics' S3706B: it answers the few registers the phone's own driver reads and has one packet for each interrupt, to be read in that driver's order. Linux 7.3.5 does not run it, and the patches for such controllers on the Linux mailing list are for a variant with a different table. The driver tells such a chip by its table and its name, and then reads what OnePlus's driver reads, and nothing else (`drivers/input/src/rmi4/replacement.rs`). No original screen was at hand: for Synaptics' own chips the driver has run against a simulated one only.
- The input core has multi-touch slots (Linux's `input-mt.c`), with `EVIOCGMTSLOTS` and `EVIOCGPROP` for programs, and held keys repeat (`EV_REP`, `EVIOCGREP`, `EVIOCSREP`; gpio-keys' `autorepeat`).
- An I2C chip's driver gets the interrupt of its device tree node (`I2cClient::irq`).
- Fixed: the self-test of large blocks took so much of the phone's memory that the drivers starting at the same time ran out of it, and the kernel stopped.
- Phone (on slot a): the self-test passes, 185 checks. In a test with a person's fingers on the screen, up to five at once were followed over the whole of it, 60 times a second, with no event lost and no finger jumping.

#### 2026-12-27: large kernel blocks, and waits that only their own files wake

- A kernel list may grow past 8 MiB, the largest piece of memory there is, or be allocated while memory is in small pieces. Before, that stopped the kernel, twice on the phone. Such a block is now put together from separate pages, 2 MiB ones where there are some, and mapped at addresses of its own, as Linux's `kvmalloc` does. A driver's domain keeps its own heap.
- A program that waits in `poll`, `select`, `epoll_wait` or a blocking call is woken only when one of its own files changes. Before, each network packet and each typed byte woke every program that waited for a socket or a terminal. An epoll instance that is itself polled is still woken by every change.
- The network's timer task no longer runs for every packet. It wakes when something is due, or when something is to happen earlier than it knew.
- Fixed: a driver that was stopped while it looked at a value on the exchange heap could end the kernel, or leave the value in use for ever. The record of what it was looking at was put on the task's list before it was complete, and the recovery gate followed what happened to be on the stack. The exchange heap has had this since 2026-11-16; the disk driver's fault test hit it in a release build. Taking and giving back a pin is now one step, and a self-test stops 400 calls while they look at values.
- Enabling interrupts is now a barrier for the compiler, as in Linux. Before, it was allowed to move a write out of a section with interrupts masked.
- Phone (on slot a): the self-test passes, 182 checks. Three transfers of 128 MiB each way in one boot ran at 37 to 39 MB/s to the computer and 31 to 37 MB/s to the phone, where the two boots measured before the change gave 28 to 31 and 16.5 to 23 MB/s. The shell and the servers that wait meanwhile use no measurable CPU time; before, it was 12 to 48 seconds each.

#### 2026-12-27: milestone 5.18, a network over the USB cable

- The OnePlus 6 and the computer it is plugged into reach each other by IP. The phone is a network interface and a serial port in one USB device (`CONFIG_USB_CDC_COMPOSITE`, now the board's default, `1d6b:0104`), translated from Linux 7.3.5: the interface `usb0` (`u_ether.c`), CDC NCM (`f_ncm.c`) and `g_cdc` (`cdc2.c`, with NCM in place of ECM). `CONFIG_USB_G_SERIAL` is still there for a serial port alone.
- Gadgets can be made through configfs with the scripts that Linux uses (`CONFIG_USB_CONFIGFS`), from `ncm` and `acm` functions, and `/sys/class/udc` lists the controllers. configfs got links and default groups for it.
- Packet sockets (`AF_PACKET`), `SO_BINDTODEVICE`, `SO_BROADCAST` and UDP ports shared between sockets: BusyBox's `udhcpc`, `udhcpd`, `arping` and `ping -I` run. `ip=dhcp` on the command line gets the address from a DHCP server at boot.
- A driver of a network interface hears when it goes up and down (`open` and `stop`).
- Fixed: a peer could end the kernel. TCP kept what a program had not read yet in one buffer, and with 6 MiB of it the buffer's next doubling needed a larger block than the page allocator has. TCP's queues are now made of 64 KiB pieces. An upload to the phone found it, and a self-test now leaves 10 MiB waiting.
- Fixed, found by more uploads: a sleeper that was woken early left its timer behind until the deadline. The network's timer task is woken early for every packet, so timers piled up, about 90 bytes for each packet, until the heap that held them needed 16 MiB in one piece and the kernel stopped, on the phone after 8 or 9 uploads of 128 MiB. A sleeper that is woken early, and a future that is dropped, now take their timer with them, and a CPU's timers are in a tree that needs no large block.
- Phone (on slot a): the self-test passes (175 checks). With the gadget made through configfs by a script, the computer gets its address by DHCP and keeps its own default route, and 20 of 20 pings return in 1.6 to 2.2 ms on average. 24 uploads of 128 MiB in a row pass and the phone's memory use stays the same. The speed differs from boot to boot, whichever way the gadget is made: most downloads run at 27 to 40 MB/s and most uploads at 16 to 35 MB/s, and in one boot uploads at 11 MB/s. Every packet still wakes every program that waits in `poll` for a socket or a terminal, which takes CPU time from the transfer.

#### 2026-12-27: milestone 5.17, the phone's USB port in safe drivers

- The OnePlus 6 is a USB serial device through drivers translated from Linux 7.3.5: the QUSB2 PHY with its calibration fuse (`qfprom`, on a small nvmem framework), the DWC3 controller with Qualcomm's glue, the gadget core, composite devices, the CDC-ACM function and `g_serial` (`CONFIG_USB_G_SERIAL`). The controller's DMA goes through the SMMU, to its driver's buffers and nothing else.
- `console=ttyGS0` puts the kernel console on it, for reading and typing. The option works for any serial port, with Linux's settings (`console=ttyMSM0,115200n8`). Text waits in memory for a port that comes late or goes away.
- The temporary USB console is gone from the trusted core: `kernel/core/src/usbcon.rs`, `CONFIG_USB_CONSOLE`, the `usbcon` option and its device tree file. The core is 775 lines smaller and has no USB driver any more. On the command line `console=ttyGS0` replaces `usbcon`. Two things are different: a kernel that stops before its drivers have started, and a panic, show why on the screen only.
- The core's console can have several outputs besides the serial port, each of which starts with the last 64 KiB of the log.
- `panic=SECONDS` restarts the machine after a panic. `fs/pstore` keeps the console log in memory that survives a restart, as Linux's `ramoops`; the OnePlus 6's firmware cuts the power to memory for a moment, so it does not help there yet.
- Clocks get the rates the device tree assigns (`assigned-clock-rates`) before a driver's probe.
- Serial ports: a sender that can wait is made to while nobody reads, the last close waits until the output is sent, and who had a port open before gets its input back when the latest user closes it.
- `cargo test -p kestrel-dwc3` runs the controller's driver against a simulated controller with a host at the other end of the cable, `cargo test -p kestrel-usb-gadget` the gadgets against a simulated computer.
- Phone: the self-test passes (172 checks) with its log read over the new driver. A shell on `/dev/ttyACM0` takes typing and pasted text without loss, and 20 MiB written to `/dev/ttyGS0` arrive complete at 24.8 to 29.1 MB/s.

#### 2026-12-27: direct I/O in the program's own pages

- Large reads and writes of a disk (whole blocks, 512 KiB or more, from an address on a 512-byte boundary) go between the device and the program's pages without a copy, as Linux's direct I/O does. Smaller ones are copied as before: having the IOMMU forget a mapping takes about as long as copying a few hundred KiB in a virtual machine. Files of a file system, and machines whose devices do not snoop the caches (the phone), copy as before too.
- The rule of the core changed for it: a device now reaches memory the core allocated for DMA, and user pages pinned for it (`PinnedPages`, `DmaSpace::map`). Such pages hold no Rust object. The mapping holds them, so they are freed only once the device cannot reach them any more, whatever the program or the driver does meanwhile, and pages held for reading are never mapped to be written.
- `fork` and copy-on-write leave a page alone that a device writes, as Linux's do with `FOLL_PIN`: the program keeps the page and the child gets a copy at once.
- The block layer keeps a request's memory until its driver has finished it (`Span`, `Disk::transfer`), so a driver that fails in the middle of a transfer in place costs time and nothing else. A complete sweep of the disk driver's faults (`selftest.sweep=all`), now with transfers in place: 525 on x86 and 561 on AArch64, every one recovered.
- Drivers get at the memory with `Request::map_data` in `kestrel-rfl`; virtio-blk does. The device sees the same requests as before: `cargo xtask difftrace` still finds no difference to Linux on x86 with KVM, with split and with packed rings, and on AArch64.
- Fixed, found by a benchmark run in which QEMU stopped the network card with "Guest moved used index from 39688 to 39680": the core copied numbers to and from memory shared with devices and programs a byte at a time, or with a string instruction that promises no more, so a device could see half of a new ring index and half of the old. An aligned number of 2, 4 or 8 bytes now moves with one access. The self-test saw halves of numbers on both architectures before. The stopped card itself was seen once and not reproduced.
- Fixed: a call that came into a driver's domain just as its life ended was counted as a second fault of the driver. It is refused now.
- The wait for a VT-d flush looks at memory before it reads the unit's status register, which costs a virtual machine an exit, about 10 µs a flush.
- `cargo xtask bench --arch x86 --kvm --release`, three runs of 5.16's kernel and of this one in turn, the best in MB/s of this one, of 5.16's and of Linux (six runs) in the same session: disk reads of 1 MiB 1548, 1118 and 1573, of 4 KiB 53, 51 and 28; disk writes of 1 MiB 341, 334 and 367, of 4 KiB 45, 41 and 24; TCP receive 239, 239 and 207, send 96, 96 and 37. The host was busy with other things: Linux's 1 MiB reads ranged from 685 to 1573 and its 1 MiB writes from 88 to 367, so the two are level there, where 5.16 read at about 0.7 of Linux's best.
- Phone run (on slot a): self-test passes, 169 checks, and the phone returns to its boot loader. Its disk copies as before; the run shows that the changed core works on the hardware.

#### 2026-12-26: milestone 5.16, the virtio drivers in supervised domains

- The driver of every PCI virtio device runs in a Tier 1 domain of its own: its code, bus binding, queues and handlers live in the domain's heap, its device reaches only the memory it was given. When the driver panics, touches memory that is not there, runs out of memory, hangs, waits for ever, or lets its device go astray, the supervisor waits until the last call has left, takes the device's registers, interrupts and DMA memory away and offers the function to its driver again, whose probe resets the device. `driver_domains=off` on the command line runs the drivers in the kernel proper as before.
- Nobody else notices. A disk (`kestrel_blk::shell`) keeps every request with its data until its driver has finished it, and gives what a failed driver left to the next one; a request that five drivers in a row did not survive fails with `EIO`. A network interface keeps its name, addresses and routes and has no carrier meanwhile; TCP repeats what was lost.
- What it is built on: `Life` (`kestrel-domain`), the name of one incarnation of a domain, through which the kernel enters a driver again and again and which refuses once the driver has failed; `recover::outside`, for services of the kernel that a driver calls and that are finished even when it is being stopped; `isolation` in `kestrel-rfl`, where the two sides of a driver meet; leases of DMA memory, so that data a disk has read outlives the driver that read it.
- Fault injection (`CONFIG_FAULT_INJECTION`, on in debug builds): every call of a driver to the kernel or its device is a numbered point, and the self-test makes the disk's and the network card's drivers fail at one after the other, in turn by each kind of fault, while they are used and while they start. Mistakes only the device sees (a wrong address in a descriptor, a request never passed on) are tried as well. `selftest.sweep=all` tries every point, `driver_faults=N` makes drivers fail all the time, and `cargo xtask test` boots once more from a disk whose driver does, with a script that writes, copies and compares files. `--timeout SECONDS` gives test boots more time.
- What the injected faults brought to light, all fixed:
  - A call stopped from outside at the very moment it began or returned went back to a stack frame that was not there yet or not any more, and the kernel went on with whatever lay there. This was in the core since Stage 3. And a stop that ended a call inside the call that was meant did not end that one.
  - A driver that blocked with a lock of its own held brought down the kernel, not only itself.
  - A probe that hung hung the supervisor, and with it the recovery of every other driver.
  - A driver that failed right after its probe stayed on the bus as bound, for ever.
  - Kernel objects made for a driver were lost if it failed before it had stored them.
  - Closing a socket ran the network driver under the spin lock of the process's file table.
- Routes of an interface stay while it has no carrier, as on Linux; `connect` failed with `ENETUNREACH` before.
- A complete sweep (`selftest.sweep=all`): 2090 faults on x86 and 1828 on AArch64, every one recovered, with no request lost and no life's record left behind.
- `cargo xtask difftrace` still finds no difference to Linux on x86 with KVM, with split and with packed rings, and on AArch64.
- The domains cost nothing that can be measured: `cargo xtask bench --arch x86 --kvm --release`, now with `--cmdline driver_domains=on` or `off` for Kestrel, three runs of each in turn, the best in MB/s with domains, without, and of Linux in the same session: disk reads of 1 MiB 1053, 1078 and 1255, of 4 KiB 50, 49 and 26; disk writes of 1 MiB 336, 325 and 337, of 4 KiB 43, 36 and 24; TCP receive 236, 237 and 214, send 96, 96 and 38. The host was slower than for 5.15's numbers, and single runs varied by up to a third, those of 1 MiB disk transfers by more.
- Phone run (on slot a): self-test passes, 164 checks, and the phone returns to its boot loader. The run before it failed "tier 2: a hang is stopped": the time the kernel took to print a program's log line on the phone's USB console counted against the program's deadline, and the supervisor, which now watches programs while they restart too, stopped it for that. The kernel's time no longer counts.

#### 2026-12-25: milestone 5.15, the virtio drivers traced against Linux's, and benchmarks

- `cargo xtask difftrace --arch x86|arm64 [--kvm] [--packed]` builds Linux 7.3.5 with its C virtio drivers, boots it and Kestrel on the same QEMU machine with the same BusyBox workload (disk reads, writes, a flush, discards and zeroing, ARP, ping, TCP, receive modes, a new hardware address), has QEMU trace what the devices see and compares the two: each driver's register session with its device, the features offered and taken, the disk requests, the frames, the card's receive filter and what the workload printed. It fails if anything differs. The traces match on x86 (with KVM) and on AArch64, with split rings and with packed ones.
- What the comparison found, fixed to do what Linux does: small configuration fields read without the generation counter, a device bound without rereading its status, all four feature words read and written, the doorbell looked up after the queue is active, the disk's topology and cache mode read before `DRIVER_OK`, short Ethernet frames left unpadded (the card pads them), and a read or write of a disk or regular file moving its whole count instead of at most 1 MiB (BusyBox's `dd` printed "0+1 records in" for a direct 2 MiB read on Kestrel only). Devices are now shut down before the machine restarts, halts or powers off, as Linux's `device_shutdown` does: a virtio device's queues are broken and the device reset, so that it does not reach memory after the IOMMU is reset.
- The features Linux's drivers take and Kestrel's did not: indirect descriptors and the packed ring in `kestrel-rfl`'s virtio (`--packed` gives QEMU's devices packed rings in `run`, `test`, `difftrace` and `bench`), resetting one queue alone, discard and write-zeroes for virtio-blk (with `kestrel-blk`'s new request kinds, `kestrel-rfl`'s, and `BLKDISCARD`, `BLKZEROOUT` and `fallocate` on block devices for programs), and for virtio-net the control queue (receive modes, multicast lists, VLAN filters, the MAC address, guest offloads and announcements) and mergeable receive buffers. Interfaces now have receive modes, multicast lists and hardware addresses that can change, with Linux's `ioctl`s for them and `/proc/net/dev_mcast`; `kestrel-rfl` gained the system work queue and C-style work items, and `virtio_config_changed`.
- The block layer splits requests to what the device takes, as Linux splits bios, and disks get Linux's queue limits.
- `cargo xtask bench --arch x86 --kvm --release` times the same transfers on Linux and on Kestrel: BusyBox's `dd` with direct reads and writes of 1 MiB and 4 KiB on the virtio disk, and 256 MiB over TCP each way to a server on the host.
- What the benchmarks led to: virtio-blk keeps its request buffers mapped and lends a read's buffer to the reader instead of copying it twice (`kestrel_blk::Data`), and puts a request's data first in its buffer, page-aligned (16 bytes off, every copy hit 4K aliasing and ran at about 2.7 GB/s); the block layer splits requests without copying the pieces; virtio-net keeps its send and receive buffers instead of freeing them (one CPU of four had been waiting for IOMMU flushes under TCP receive); TCP reads copy from the receive buffer in slices. A DMA space now gives a freed buffer's IO addresses back: before, a space stopped working after 1 GiB of allocations over its life, which virtio-blk reached after about 1 GiB of disk I/O.
- TCP brought up to Linux's: timestamps (RFC 7323) and Minshall's Nagle, D-SACK (RFC 2883) and undoing a window cut it shows needless, RFC 6675's rescue retransmission, RACK-TLP (RFC 8985), ECN (RFC 3168, Linux's `tcp_ecn` default of answering it), the receive and send buffers growing with the flow as Linux's do, a cork that holds a short segment for at most the probe timer, `TCP_USER_TIMEOUT`, `SO_LINGER`, `TCP_INFO` in Linux 7.3.5's 280-byte layout, `connect` sharing a port when no other is free and taking over a connection in `TIME_WAIT` as `tcp_tw_reuse` allows, and `/proc/sys/net/ipv4`'s `tcp_ecn`, `tcp_timestamps`, `tcp_tw_reuse`, `tcp_moderate_rcvbuf`, `tcp_rmem` and `tcp_wmem`. Accurate ECN is not implemented: `tcp_ecn` 3 and 4 ask for RFC 3168's.
- The traces match Linux's on x86 with KVM, on AArch64, and on x86 with packed rings. `cargo xtask bench --arch x86 --kvm --release`, best of three runs, in MB/s, Linux against Kestrel: disk reads of 1 MiB 1388.6 and 1257.6 (0.91), of 4 KiB 31.1 and 64.9 (2.08); disk writes of 1 MiB 298.9 and 317.5 (1.06), of 4 KiB 27.9 and 51.5 (1.84); TCP receive 251.6 and 327.5 (1.30), send 44.9 and 105.9 (2.36). Linux's own results vary much from run to run (its 1 MiB reads from 979 to 1576 over several runs). The one test where Linux leads is the 1 MiB direct read: Linux's direct I/O has the device write into the program's pages, while Kestrel's devices reach only memory the core allocated for DMA, so the data is copied once to the program; the difference is about 80 µs a MiB.
- Phone run (on slot a): self-test passes, 153 checks, and the phone returns to its boot loader. The phone has no PCI, so the virtio tests report that they are not exercised.

#### 2026-12-20: milestone 5.14, virtio-net, a real network interface, and Linux's Rust PHY drivers

- Ethernet in `kestrel-net`: frames and ARP messages (`ether`); interfaces on a driver's link (`iface`: up and running with the carrier, IPv4 addresses, counters), routes by longest prefix with the connected route of each address, and an ARP cache that queues up to three packets for a neighbour, asks again every second and gives up after three tries. IPv4 packets larger than the interface's MTU are fragmented; TCP takes its segment size from the route. A host's own addresses count only while their interface is up.
- A registry of network devices (`kestrel_net::device`): drivers register a link under Linux's names (`eth%d`) and it joins the initial network namespace's stack; new namespaces get only loopback, as on Linux.
- `kestrel-linux`: the interface `ioctl`s for every interface (`SIOCGIFCONF`, flags, address, netmask with Linux's class prefix for an address set alone, broadcast, MTU, hardware address, index, name), routes through `SIOCADDRT` and `SIOCDELRT`, and `/proc/net/dev`, `/proc/net/route` and `/proc/net/arp`. BusyBox's `ifconfig`, `route` and `arp` work.
- `kernel::net`, Kestrel's network device API shaped like Linux's C one (Linux's Rust crate has none): `NetDeviceOps::start_xmit`, `register_netdev`, `NetDevice` (receive, carrier, transmit queue), and NAPI (`Napi`, `NapiScheduler`), which polls on a task of its own.
- virtio-net (`drivers/net`, the new crate `kestrel-net-drivers`), translated from Linux's `virtio_net.c`: one queue pair with small receive buffers, NAPI, a send queue that stops when the ring fills and wakes on the device's interrupt, and the MAC address and link status from the device's configuration (a random, locally administered address without one). Mergeable buffers, offloads, the control queue and multiple queues are left out.
- Linux's `ip=` boot option, its static form (`ip=10.0.2.15::10.0.2.2:255.255.255.0:host:eth0:off`): an address, the default route and the host's name, logged as Linux's `IP-Config` lines. DHCP, BOOTP and RARP are not spoken yet.
- `cargo xtask` gives both QEMU machines a virtio-net card on QEMU's user network; `cargo xtask test` serves HTTP on the host and puts `ip=` on the command line. The self-test has BusyBox's `wget` fetch a line and 1 MiB from the host and send the 1 MiB back, which the server compares byte for byte.
- Route A: Linux's Rust PHY drivers, `drivers/net/phy/ax88796b_rust.rs` (Asix AX88772A, AX88772C, AX88796B) and `qt2025.rs` (AMCC QT2025 10G SFP+), build unchanged on `kestrel-rfl`. They brought `kernel::net::phy` with Linux's Rust API on a translation of Linux's phylib (the generic Clause 22 and Clause 45 code, the state machine, link capabilities), MDIO buses that are scanned for PHYs (`kernel::net::phy::mdio`, Kestrel's), a simulated bus and PHYs for tests (`kernel::net::phy::fake`), `kernel::firmware` (firmware built in, then Linux's `/lib/firmware` paths and `firmware_class.path=`), `kernel::sizes` and `kernel::uapi` (Linux's MII, MDIO and ethtool constants). No machine Kestrel runs on has an MDIO bus yet: the drivers are tested on simulated PHYs, on the host and in the self-test.
- TCP made fit for real networks, which it had been waiting for since 4.8: window scaling, the round-trip time measured (RFC 6298, Karn's rule) and the retransmission timeout from it (Linux's 200 ms floor), fast retransmit with NewReno recovery, selective acknowledgements both ways with recovery guided by them (RFC 6675), segments out of order kept, acknowledgements delayed as Linux delays them, Nagle's algorithm and `TCP_CORK`, the receiver's silly window avoidance, closed windows probed as Linux probes them (the old probe sent a byte the window had no room for), keepalive. `TIME_WAIT` lasts Linux's minute off loopback. Host tests run it over a link that loses, reorders and delays, and count the retransmissions: one loss costs one, three in a window three, reordering none, and none waits for the timer.
- IPv4 fragments are put together, with Linux's rules (30 seconds, overlaps drop the packet, 4 MiB held), and ICMP's "reassembly time exceeded" when time runs out.
- Socket options take effect: `SO_REUSEADDR` as Linux's bind conflict rule has it (a connection in `TIME_WAIT` keeps a new server without it off the port), `SO_RCVBUF` and `SO_SNDBUF` (doubled as Linux reports them; a UDP socket's buffer now holds datagrams by size), `SO_KEEPALIVE` with `TCP_KEEPIDLE`, `TCP_KEEPINTVL` and `TCP_KEEPCNT`, `TCP_NODELAY`, `TCP_CORK`, `TCP_MAXSEG`; accepted sockets inherit their listener's. `MSG_PEEK` works on TCP, UDP, ping and raw sockets. A `connect` that would duplicate a connection fails instead of replacing it.
- System V semaphores: what `SEM_UNDO` takes back when a process ends is one sum per semaphore, kept with the set as Linux's `semadj` is, and applied at once. Before, each operation was taken back on its own, each stopped at zero, and a decrement by another process could be partly lost in between (LTP's `semctl06` failed about one run in five). A sum outside Linux's range makes `semop` fail with `ERANGE`, and `SETVAL` and `SETALL` clear the sums.
- LTP on x86 (KVM): 1338 tests, 963 passed, 73 failed, 302 not applicable, 93.0% of those that ran. The one test that failed where it had passed before was `semctl06`, the semaphore bug above; with the fix it passed ten runs out of ten, and LTP's other semaphore tests pass. No network test changed.
- Phone run (on slot b): self-test passes, 151 checks, and the phone returns to its boot loader. The phone has no PCI, so the virtio tests report that they are not exercised.

#### 2026-12-20: milestone 5.13, virtio-blk, BusyBox from a disk, and Linux's rnull

- `kernel::block::mq`, Linux's Rust blk-mq API on `kestrel-blk`: `Operations`, `TagSet`, `GenDisk` and `GenDiskBuilder`, with a tag per request on its hardware queue. Kestrel adds the request's operation, sector, size and data, which Linux's API does not have yet. The block layer does not trust the driver: a request dropped unended fails with `EIO`, a second end does nothing, only the last reference ends a request, and `ENOMEM`, `EBUSY` or `EAGAIN` from `queue_rq` requeue it.
- virtio-blk (`drivers/block`, the new crate `kestrel-block-drivers`), translated from Linux's `virtio_blk.c`: read, write and flush on a queue per CPU, the device's segment limits, block sizes, read-only bit and write cache, and Linux's names (`vda`, `vdb`, ...). Discard, write zeroes, zoned devices, `GET_ID` and resizing are left out.
- Locks held across disk I/O sleep: the block cache, the log-structured file system, ext2, the mount table, file offsets, a process's memory (a page of a mapped file is read from its file system) and the futex table. The lock checker found the places that took a sleeping lock under a spin lock; they take their locks in another order now. Its report also names the spin lock that was held.
- `root=/dev/vda` boots from a disk, as Linux's `prepare_namespace` does: the kernel mounts the disk's log-structured file system on `/root`, puts `/dev`, `/proc`, `/sys` and `/data` below it, and starts `init=` (`/sbin/init` by default) with `/root` as its root; `ro` mounts it read-only.
- `cargo xtask` gives both QEMU machines a 64 MiB virtio disk, made afresh for each boot with the kernel's own `kestrel-lfs`: BusyBox and its links, an `inittab` and a test script. `cargo xtask run --cmdline root=/dev/vda` boots into BusyBox's `init` and a shell from the disk. `cargo xtask test` boots each machine a second time with the script as init. The self-test runs the disk's BusyBox in a `chroot`.
- `TIOCSCTTY`: a session leader takes the console as its controlling terminal, so BusyBox's `init` gives its shells a working terminal (before, the shell stopped itself with `SIGTTIN`). `/proc/<pid>/stat` reports the terminal's foreground group.
- Route A: Linux's Rust null block driver, `drivers/block/rnull`, builds unchanged on `kestrel-rfl`. It brought `module!` with `Module` and `InPlaceModule`, configfs with Linux's Rust API (mounted at `/sys/kernel/config`; `mount -t configfs` works too), `Box` in the prelude, `kstrtobool`, `str::Formatter` and `page::PAGE_SIZE`. Linux's `samples/rust/rust_configfs.rs` builds unchanged too and is tested. As on Linux, `mkdir /sys/kernel/config/rnull/nullb0`, a size, and `echo 1 > power` make a disk; the self-test does that from BusyBox's shell.
- Disks that come after boot get their node in `/dev`, and lose it when they go, as with Linux's devtmpfs (`kestrel_blk::genhd::set_listener`).
- LTP on x86 with the new locks: 1338 tests, 93.1% of those that ran pass, as before. The lock checker reported nothing.
- The phone's boot loader adds `root=PARTUUID=...` for Android to every command line. Kestrel ignores a `root=` that does not name a disk, so the phone still runs its self-test. Phone run (on slot b): self-test passes, 148 ok, rnull among them (virtio-blk not exercised, the phone has no PCI).

#### 2026-12-16: milestone 5.12, virtio: the PCI transport and the split ring

- `kernel::virtio`, the virtio bus, shaped like Linux's C API: transports register devices with their `ConfigOps`, drivers bind with an ID table and their feature bits, and binding negotiates features as Linux's `virtio_dev_probe` does. Configuration reads retry while the device changes its configuration, and configuration changes reach the driver while it is bound. Kestrel takes only virtio 1.0 devices that reach memory through the IOMMU (`VIRTIO_F_VERSION_1` and `VIRTIO_F_ACCESS_PLATFORM`), and the bus, not the driver, resets a device when its driver is unbound, before the driver's data is dropped.
- `kernel::virtio::ring`, the split ring translated from Linux's `virtio_ring.c`: descriptor chains, event index suppression, callbacks on and off, unused buffers handed back after a reset; a device that names a descriptor no chain starts at breaks the queue. Buffers are ranges of the device's DMA allocations, checked to lie inside them.
- `kestrel-virtio` (`drivers/virtio`), the modern PCI transport, translated from Linux's `virtio_pci_modern_dev.c`, `virtio_pci_common.c` and `virtio_pci_modern.c`: the structures found through vendor capabilities, MSI-X with a vector per queue or one shared, and the legacy pin with the interrupt status register. A device that does not reset within a second, or a capability list that loops, no longer hangs the kernel as it would Linux.
- `kernel::pci` finds capabilities (`find_capability`, `find_next_capability`), and `kernel::dma` has Linux's `dma_wmb` and `dma_rmb`.
- `cargo xtask` starts QEMU's virtio entropy device on both machines, modern only and behind the IOMMU; the self-test reads random bytes from it with a small driver of its own, through MSI-X on x86 and through the legacy pin on AArch64, and checks that unbinding resets the device.

#### 2026-12-14: milestone 5.11, a shell on the phone (its first tier complete)

- The USB console takes input: what is typed on the computer reaches the kernel's console, so BusyBox's shell runs on the phone with `usbcon rdinit=/bin/sh` (`Documentation/arch/arm64/oneplus-enchilada.md`, "A shell").
- UFS links change to high speed after they come up, as Linux does (HS-G3 on the phone), and AArch64 copies memory 16 bytes at a time: the phone reads its storage at 32 MB/s.
- Serial terminals have the modem-control ioctls (`TIOCMGET`, `TIOCMSET`, `TIOCMBIS`, `TIOCMBIC`) and wake `poll` when there is room to write.
- I2C: adapters that speak SMBus themselves (`Algorithm::smbus_xfer`), adapters without a parent device, and adapter numbers that stay unique when adapters register at the same time. Linux's `i2c-stub` is translated (`i2c_stub.chip_addr=0x50` on the command line, as its module parameters), and the self-test runs BusyBox's i2c tools on it. `/sys/class/i2c-dev` lists the buses for `i2cdetect -l`.
- Late in boot the kernel turns off what nobody uses, as Linux does: `kernel::driver::sync_state` tells a provider when every device that uses it has a driver (fw_devlink's strict `sync_state`); unused clocks go off (`clk_disable_unused`), then unused power domains (`genpd_power_off_unused`; a domain left on by the boot loader stays on until its provider's `sync_state`), and 30 s later unused regulators (`regulator_late_cleanup`). `clk_ignore_unused`, `pd_ignore_unused` and `regulator_ignore_unused` keep them on. The RPMh power domains drop to their consumers' votes at `sync_state`.
- `/chosen`'s `simple-framebuffer` is a platform device and OPP tables are not, as in Linux. `kestrel-fbdev` translates the part of Linux's `simplefb.c` that holds the framebuffer's clocks, supplies and power domains, and the phone's device tree gets a file of Kestrel's own (`sdm845-oneplus-enchilada-kestrel.dtsi`) that names the panel's supplies on the framebuffer; `xtask` takes any number of such files per board.
- On the OnePlus 6: BusyBox's shell runs over USB with the six UFS units and their partitions, the PMIC clock, the four input devices, 21 thermal zones and both CPU frequency policies, and the I2C buses. Late in boot 23 unused clocks go off; the power domains wait for `sync_state` (the modem, the RNG, the video codec and the display have no drivers yet), and no regulator is left unused. The self-test passes (144 tests).

#### 2026-12-14: milestone 5.10, the phone's thermal sensors and CPU frequency

- `kestrel-rfl` gained Linux's Rust `kernel::cpu`, `kernel::cpumask`, `kernel::opp` and `kernel::cpufreq` (drivers, policies and frequency tables; the `performance`, `powersave`, `userspace` and `schedutil` governors; a policy as a cooling device; `/sys/devices/system/cpu/cpufreq`), and, of Kestrel's own, `kernel::sysfs` (the tree mounted at `/sys`) and `kernel::thermal` (zones from the device tree's `thermal-zones`, trips with hysteresis, the `step_wise` governor, cooling maps, `/sys/class/thermal`). A critical temperature restarts the machine into its boot loader. The core reports each CPU's idle time, for `schedutil`, and its hardware id, to find its device tree node.
- OPPs now vote for the power domain level their `required-opps` name, as Linux's do, and run the clock at the rate asked for; the QUP serial engines set their rate through their OPP tables, so an open UART votes for the CX level it needs (level 48 seen on the phone).
- New drivers translated from Linux 7.3.5: Qualcomm's TSENS v2 temperature sensors (`kestrel-qcom-thermal`) and its CPUFreq HW (`kestrel-cpufreq`). Linux's own Rust `cpufreq-dt` driver builds against `kestrel-rfl` as a check of its API, with a host test.
- Disks are block device files under Linux's numbers (`/dev/sda`, `/dev/sda1`, ...), with `/proc/partitions`; BusyBox reads the phone's disk through `/dev/sda`. UFS commands that time out are aborted (QUERY TASK, ABORT TASK), and if that fails the host is reset and restored.
- On the OnePlus 6: both TSENS controllers (v2.4) read 21 zones; the silver cluster runs from 300 to 1766.4 MHz and the gold one from 825.6 to 2803.2 MHz, where a timed loop runs 5.8 and 3.2 times faster than at the lowest frequency. The self-test passes (143 tests).

#### 2026-12-14: the phone's user data partition can be written

- The block layer: a read-only device may still take writes in some ranges (`Device::writable`); `Disk` refuses every write outside them with `EROFS` before the driver sees it, and a partition is writable only if its disk takes writes everywhere in it.
- The SCSI midlayer: a unit of a read-only host can get write windows (`ScsiDevice::allow_writes`). WRITE(10) and WRITE(16) commands that lie wholly inside one, and SYNCHRONIZE CACHE on that unit, pass; every other command that writes is refused as before. `scsi::sd::allow_partition_writes` opens the partition with a given GPT label.
- `rw_partitions=userdata` on the command line opens the phone's `userdata` partition, and no other: the boot loader recreates it (`fastboot -w`), while the other partitions hold the boot loaders, the modem's firmware and the phone's calibration. Without the option the phone's storage stays read-only.
- On the OnePlus 6 the self-test wrote three blocks in the middle of `userdata` (sda17), read them back through the partition and the whole disk, and put back what was there; the blocks next to the partition were refused. Both runs, with and without the option, passed (143 tests).

#### 2026-12-13: milestone 5.9, the phone's UFS storage, read-only

- `kestrel-rfl` gained Linux's Rust PCI driver API (`kernel::pci`: `pci::Driver`, `pci_device_table!`, BARs, bus mastering, interrupt vectors, configuration-space reads, DMA through the core's IOMMU); a SCSI midlayer of Kestrel's own in the shape of Linux's C one (`kernel::scsi`: host templates, commands, logical unit scans, timeouts with abort and host reset, polled hosts) with the `sd` disk driver translated in part from Linux; generic PHYs (`kernel::phy`, counted as Linux counts them); and `clk::bulk_get_all` with its enable and disable.
- `kestrel-blk` gained GPT partitions, translated from Linux's `efi.c` (both headers and their CRCs, the protective MBR), partitions as devices of their own, read-only disks that refuse writes with `EROFS`, and `genhd`: the kernel's disks by name (`sda`, `sda1`, `mmcblk0p1`).
- Translated from Linux: the UFS host controller core (`ufshcd`, in part), its PCI glue (QEMU's UFS) and its platform glue, Qualcomm's UFS host controller (`ufs-qcom`), and the Qualcomm QMP UFS PHY with the SDM845's tables (`phy-qcom-qmp-ufs`, crate `kestrel-qcom-phy`). Each has a host test against a simulated controller or PHY.
- The phone's storage holds everything it boots from, so the code itself keeps it safe: a UFS host is read-only unless its glue says otherwise (only QEMU's is writable); a read-only SCSI host passes only commands that read, and fails the rest with `EROFS` before the driver sees them; UFS query requests only read, apart from the initialisation flag the standard requires; no attribute or descriptor is written, and nothing of WriteBooster, background operations, purge, RPMB or inline crypto is used. The link stays in the mode link startup leaves it in.
- `cargo xtask test` gives both QEMU machines a UFS controller with a disk of two GPT partitions that it writes itself. The self-test reads, writes and reads back the scratch partition, and drives QEMU's `edu` device with a `kestrel-rfl` PCI driver (MSI on x86, the pin on AArch64).
- On the phone (self-test PASS, 137 tests): the PHY and the controller bind (UFSHCI 2.1, Qualcomm controller 3.1.1), the link comes up at gear 1 on two lanes, and the Samsung device shows six logical units, `sda` to `sdf` (57880 MiB down to 4 MiB), with 103 GPT partitions between them (`ssd`, `persist`, `xbl_a`, `aop_a`, `modemst1` and the rest). Every disk reads, and a write to each is refused before it reaches the device.

#### 2026-12-13: milestone 5.8, the phone's SMMU and firmware calls

- The core drives the OnePlus 6's IOMMU, Arm's MMU-500 (an SMMUv2), with Qualcomm's quirks: each DMA space gets a context bank of its own, every stream the device tree lists is blocked from boot until its device is attached, and the stream groups the boot loader left are replaced: the display and the USB console, which the boot loader started, keep identity-mapped spaces of only their own memory, and the rest are blocked. Faults are read from the context banks and reported by `dma::faults()`. Booting with `nosmmu` keeps the boot loader's setup, with no DMA for drivers.
- Qualcomm's firmware calls (SCM) through the core: the calling convention is probed (the phone's firmware answers ARM64), "interrupted" calls are resumed, and only named calls with checked arguments exist, so far the SMMU's wait-safe toggle that Linux makes at the same point.
- Devices that are not PCI functions are DMA masters by their device tree node (`DmaMaster`), and the phone's SMMU and devices do not snoop the caches, so DMA buffers there are pages the core maps write-combining, zeroed when they are reused.
- `kestrel-rfl` gained Linux's Rust DMA API (`kernel::dma`: `Coherent` allocations, DMA masks, attributes) and `kernel::transmute`, with copies in place of references into memory a device may change; Linux's `driver_override` (`Bus::set_driver_override`); and `dma::DmaDevice`, through which a QUP wrapper shares its DMA context with its serial engines.
- The QUP serial engines move data with their own DMA, as in Linux: I2C messages of 32 bytes or more, and every transfer of a `qcom,geni-uart` port. The host tests simulate the engines' DMA.
- The phone's self-test grows five tests: the core's devices reach their memory and nothing faults; DMA buffers read back and come back zeroed; a 32-byte read from the fuel gauge by DMA agrees with the same registers read through the FIFO; the Bluetooth UART arms its receive DMA (nothing is sent: the Bluetooth chip is off); and an engine pointed at a buffer its driver already let go of is stopped by the SMMU, and the fault is reported.
- On the phone (self-test PASS, 134 tests): MMU-500 r2p4 with 76 stream groups and 45 context banks; 41 device tree streams blocked until attached; no fault from the display or the USB console; the lost buffer's read (stream 0x6c3) is blocked with a bus error for the engine, and the phone carries on.

#### 2026-12-07: milestone 5.7, the QUP serial engines: I2C and UART

- `kestrel-rfl` gained the I2C core (`kernel::i2c`: adapters numbered from their `i2cN` aliases, clients from the device tree, `i2c_transfer`, SMBus emulated over messages, Linux's Rust I2C client API with its two samples unchanged) and a serial core shaped like Linux's (`kernel::serial`: UART drivers and ports, a transmit buffer, received bytes handed on without calling back into the driver, settings and modem lines).
- `/dev/i2c-N` (`kestrel-linux`'s `i2cdev`), with Linux's rules for `I2C_SLAVE`, `I2C_RDWR`, `I2C_SMBUS` and `I2C_FUNCS`, so that programs such as BusyBox's `i2cget` can reach a bus; and serial ports as terminals (`/dev/ttyMSM0`, `/dev/ttyHSn`), through the console's line discipline.
- Translated from Linux: the QUP wrapper and the serial-engine library (`qcom-geni-se`), the GENI I2C controller and the GENI UART, in FIFO mode. A register access with the engine's clocks off hangs the SDM845, so every access is refused unless they are on, and the host tests check that none happens. Each has a host test against a simulated engine: chips on an I2C bus, and a UART in internal loopback.
- The phone's self-test grows four read-only tests: the QUP engines bind, the fuel gauge reports the battery's voltage and charge, the touchscreen controller lists its functions (or, unpowered, does not answer), and the debug UART receives what it sends in loopback.
- On the phone (self-test PASS, 129 tests): both QUP wrappers, the four I2C controllers and the two UARTs bind; the fuel gauge reads 4.31 V and 100%; UART 9 gets back what it sends. The touchscreen does not answer yet: its 1.8 V supply, switched by a GPIO that nothing turns on, also feeds the bus's pull-ups, so the lines stay low and the read times out (as in Linux) before an address goes out. The test reads the line levels to tell that apart from a stuck controller.
- `kernel::gpio`: a chip's line levels can be read without requesting the lines (`GpioDevice::get_raw_value`), so pins muxed to another block stay with it.

#### 2026-12-07: milestone 5.6, SPMI, the PMICs and input

- `kestrel-rfl` gained the SPMI bus (`kernel::spmi`), input devices (`kernel::input`: keys, switches and absolute axes, with Linux's event filtering and frames), reboot notifiers (`kernel::reboot`), devices with parents and a regmap per device, interrupt domains that translate their own specifiers, and requests of interrupts by node or by the number a GPIO gives.
- `/dev/input/eventN` (`kestrel-linux`'s `evdev`), with Linux's event format, frames, overflow handling, grabs, clocks and ioctls, including the absolute axes'.
- Translated from Linux: the SPMI PMIC arbiter, the Qualcomm SPMI PMICs, the PON's restart reason with the reboot-mode library, the PMIC power key and volume-down key, the PMIC RTC, the PMIC GPIOs, gpio-keys and the PL061 GPIO controller. Each has a host test against simulated hardware.
- On QEMU `virt` the power button works end to end: `cargo xtask test` presses it through QEMU's monitor when the self-test asks, and the self-test reads the press and the release from `/dev/input/eventN`.
- `reboot(2)`: root's programs restart, halt or switch off the machine (`LINUX_REBOOT_CMD_RESTART2` passes a command to the drivers; in a PID namespace of its own the request ends the namespace's first process, as in Linux), so BusyBox's `reboot -f` works. `reboot=SECONDS,COMMAND` on the kernel command line does the same after the self-test: on the OnePlus 6 `bootloader` is meant to restart into fastboot. Without a way to cut the power, switching off stops the machine as halting does.
- On the phone (self-test PASS, 124 tests): the arbiter (version 5) finds the four SPMI slaves, the PM8998 (v2.0) and PMI8998 (v2.1) report their revisions, and the PON, the power key, both PMIC GPIO blocks, the volume keys, the alert slider, the hall sensor and the PMIC clock bind. The clock reads the PMIC's own count (February 1970), as Linux does without the offset the vendor firmware keeps elsewhere, and its alarm fires. With `reboot=30,bootloader` the phone restarts into fastboot by itself, so test runs no longer need somebody to put it back.
- On the OnePlus 6 both volume keys are PMIC GPIOs (gpio-keys); the PON's RESIN input is disabled in Linux's device tree.

Fixed

- `cargo xtask audit` rejected copyright lines that Linux writes without "(C)" (`Copyright 2005 Phil Blundell`), which a translation keeps as they are.
- `make check` did not run the tests of `kestrel-power-reset` and `kestrel-input`.
- The PMIC self-test counted the device tree's nodes, which on the phone include a PMIC GPIO block from the boot loader's overlay fragments that never becomes a device; it counts devices now.

#### 2026-12-06: milestone 5.5, the OnePlus 6's regulators, pins and GPIOs

- `kestrel-rfl` gained regulators (`kernel::regulator`: consumers with Linux's Rust API, providers shaped like Linux's C API, with Linux's rules for constraints, enable counts, voltages, loads, modes, supplies and enable GPIOs), interrupt domains (`kernel::irq::domain`: interrupt controllers behind the GIC with level and edge flows), pin control (`kernel::pinctrl`: pin ownership, muxes and generic configuration from the device tree, hogs, and the `init` or `default` state selected by the platform bus before probe) and GPIOs (`kernel::gpio`: chips, consumer descriptors with Linux's polarity rules, reserved lines, lines held as interrupts).
- Translated from Linux: the RPMh regulators (PM8998, PMI8998 and PM8005), fixed regulators and the TLMM (`pinctrl-msm.c` with the SDM845's tables). The TLMM never touches the lines the device tree reserves for the secure world, not even to read them. Each has a host test against simulated hardware.
- On the phone: the TLMM binds with 143 usable lines and 8 reserved ones; the battery rail, the always-on 1.8 V rail, and the touchscreen and panel switches register; the three PMICs' RPMh regulators register and set the voltages Linux sets (self-test PASS, 119 tests).

Fixed

- **Every lock of `kestrel-rfl` was one class to the lock-order checker**: its `SpinLock` and `Mutex` did not pass their caller's location to the core's constructors, so holding any two at once was reported as one lock taken twice. The first code to do so, the regulator core setting a panel switch's GPIO, made the phone panic with interrupts masked, before the USB console could send the message. Each lock now has the class of the line that creates it, as in Linux, and the lock-order self-test checks it.
- The regulator core sets an enable GPIO under a mutex rather than a spin lock, as Linux does, since a GPIO chip may sleep.

#### 2026-12-05: milestone 5.4, the OnePlus 6's clocks, power domains and resets

- The phone's device tree is Linux 7.3.5's own, unchanged (`sdm845.dtsi` and the rest, listed in `FROM-LINUX`, with the `dt-bindings` headers); `cargo xtask bootimg` runs it through `cpp` and `dtc` as Linux's build does. The kernel makes 121 platform devices from it.
- `kestrel-rfl` gained clock providers (`kernel::clk`, with Linux's semantics for parents, rates and prepare and enable counts), register maps (`kernel::regmap`), reset controllers (`kernel::reset`), power domains (`kernel::pm_domain`, attached by the platform bus before probe), `Completion` and `WaitQueue`.
- Translated from Linux: the command DB, RPMh (`rpmh-rsc.c`, `rpmh.c`), the RPMh clocks, the RPMh power domains, Qualcomm's common clock code (branches, RCG2 with DFS and shared-RCG parking, Fabia PLLs, GDSCs, resets) and the SDM845's global clock controller with its 184 clocks, 26 resets and 13 power switches. Each has a host test against simulated hardware.
- On the phone: the command DB answers, the RSC sends RPMh votes and the crystal's vote is acknowledged, the RPMh power domains and the GCC bind, and GPLL0 reads at the boot loader's 600 MHz (self-test PASS, 118 tests).
- While the USB debug console runs, the USB controller's shared clock generators are protected from the GCC's driver, which would otherwise park them on the crystal under the console (`sdm845-oneplus-enchilada-usbcon.dtsi`).
- `Documentation/driver-status.md` records each driver's state.

#### 2026-12-01: milestone 5.3, real-time clocks and a real wall clock

- `kernel::rtc` in `kestrel-rfl`: a real-time clock class shaped like Linux's (`RtcOps` is `rtc_class_ops`), with time conversions and range checks.
- `drivers/rtc`: Linux's PL031 driver (QEMU `virt`) and CMOS driver with its MC146818 library (PCs), translated onto `kestrel-rfl`, each with a host test against a simulated chip.
- `kestrel-rfl` gained I/O ports, ISA interrupts and devices registered by name, for the PC's legacy devices.
- The kernel starts its drivers at boot: the platform devices of the device tree, the CMOS clock on x86, then the driver modules. The wall clock is set from `rtc0`, so files and `date` show the real time on QEMU (it started at a fixed date before).
- `/dev/rtcN` for programs: reading and setting the time and the alarm, alarm events through `read`; BusyBox's `hwclock` works.
- Self-test: the drivers bind, `rtc0` sets the wall clock, its alarm fires, `hwclock` reads and writes it, on both architectures.

#### 2026-12-01: milestone 5.2, kestrel-rfl: Linux's Rust driver API

- Stage 5's order changed: `kestrel-rfl` first, then the OnePlus 6 drivers needed to boot and use a shell, then the virtio drivers of the exit gate. `Documentation/driver-status.md` tracks every driver.
- `rust/kernel` (`kestrel-rfl`, crate name `kernel`): the API of Linux 7.3.5's Rust `kernel` crate on Kestrel, in safe code. Errors, `KBox`/`KVec`, `CStr`/`CString`/`fmt!`, printing, initialisers, `Arc`/`ARef`/`Mutex`/`SpinLock`, device contexts, device tree properties, OF and ACPI tables, the platform bus with deferred probing, `Devres`, `IoMem`, interrupt handlers, delays and polling.
- `rust/macros`: `fmt!`, `#[pin_data]`, `#[pinned_drop]` and `#[vtable]`, written without `syn`.
- A bound driver's data lives in a future that the bus polls to bind and to unbind, which lets it borrow from the device without `unsafe` code.
- `samples/rust`: Linux's `rust_driver_platform.rs`, unchanged, builds and runs in a host test and prints exactly what it prints on Linux.
- In the kernel: the platform bus makes QEMU `virt`'s devices from its device tree with Linux's names, and a test driver binds the PL031, reads its identification, takes its alarm interrupt, unbinds and binds again (self-test: 111 tests on arm64).

#### 2026-11-21: milestone 5.1, the driver model and what the core needed for it

Added

- **`kestrel-driver`** (`drivers/base`): `registers!` (typed register blocks, checked against the claimed range once; read-only registers cannot be written), `dma_layout!` and `DmaArray` (structures in a device's memory layout, little-endian, bounds-checked), and PCI drivers: match tables, `probe` that claims each matching function and binds the first driver whose probe succeeds, a registry with `bound_device` and `unbind`, `interrupt` (MSI where safe, else the legacy pin) and `next_interrupt` as a future. Host tests; the self-test drives QEMU's edu device with a driver written this way.
- **MSI** for PCI functions (`IrqLine::msi`). On x86 the message names a VT-d interrupt remapping entry that accepts that function's requests only. On AArch64 MSI needs the GIC's ITS, not driven yet.
- **Legacy PCI interrupts** (`IrqLine::intx`), routed by the host bridge's `interrupt-map` in the device tree (AArch64). x86 would need ACPI `_PRT`.
- **VT-d interrupt remapping**, on whenever DMA is, with compatibility-format interrupts off; the I/O APIC's entries are in remappable format. Invalidations now go through VT-d's queued invalidation interface. A unit that cannot remap interrupts is not used: no DMA there.
- **Device ordering**: register writes come after earlier memory writes are visible to devices and register reads before later memory reads (Linux's `writel`/`readl`), and `dma::write_barrier`/`read_barrier` order DMA memory. Matters on AArch64.
- `cargo xtask linux-source`: Linux 7.3.5, the release drivers are translated from, checked against kernel.org's SHA-256 and unpacked under `target/linux/`.

Fixed

- **A device could raise any interrupt vector by writing to the interrupt window** (`0xFEE00000`), and a safe driver chooses where its device writes. Vector 17 reached the alignment-check handler, which read an error code the interrupt never pushed: the kernel double-faulted. With interrupt remapping such writes are blocked; QEMU's VT-d lets them through regardless, so vectors 17, 21, 29 and 30 (the exceptions with an error code that an interrupt can carry, none of which the kernel lets happen) are now taken as unexpected interrupts. A self-test has the device try it.

The build passed the self-test on the OnePlus 6 (102 tests; the PCI ones are not exercised there).

### Stage 4: I/O stacks and the Linux ABI

#### 2026-11-30: milestone 4.9 done, and with it Stage 4

Every item deferred to 4.9 is done, and LTP's system call tests pass at **93.1% on x86-64** (964 passed, 72 failed, 302 not applicable, under KVM) and **93.6% on AArch64** (929 passed, 64 failed, 263 not applicable), above the 90% the milestone asks for; no test hangs the machine. The last pieces, described with the rest of 4.9 below: namespaces of all eight kinds, inode flags, asynchronous I/O, `CLONE_VM` without `CLONE_THREAD`, loop device partitions, translations tagged by address space (PCIDs and ASIDs), and the lfs segment usage table.

- The x86-64 PCID path has not run yet: neither the development machine's CPU nor QEMU's emulation has PCIDs. ASIDs run on AArch64 in QEMU and on the phone.
- What is still missing is listed in the developer's guide ("What is not there yet"); none of it is needed by the milestone.

The build passed the self-test on the OnePlus 6 (109 tests, read over the USB console), the test that guards address-space tags among them.

#### 2026-11-23: milestone 4.9 (second part), most of Linux's system calls

Measured with LTP's own list of system call tests (`runtest/syscalls`, 1338 entries on x86-64, 1256 on AArch64): **91.2% pass on x86-64** (897 passed, 87 failed, 354 not applicable; LTP built with musl) at a92e080, and **90.4% on AArch64** (872 passed, 93 failed, 291 not applicable; built with glibc) at 279e1b6. Both are above the 90% the milestone asks for. With the rest of the work listed below, the runs of 2026-11-30 give **92.9% on x86-64** (961 passed, 74 failed, 303 not applicable) and **93.0% on AArch64** (924 passed, 70 failed, 262 not applicable); no test hangs the machine on either. The milestone stayed open until the deferred work was done (2026-11-30, above).

Added

- **Users and permissions**: real, effective and saved user and group IDs, supplementary groups, the `set*id` calls, permission checks in the VFS as Linux makes them, set-ID programs (not on `nosuid` mounts), `chroot`, resource limits (`getrlimit`, `setrlimit`, `prlimit64`; `RLIMIT_CPU`, `RLIMIT_FSIZE`, `RLIMIT_SIGPENDING`, `RLIMIT_NOFILE`, `RLIMIT_STACK` and the rest).
- **Processes**: copy-on-write `fork`; dynamically linked programs (`PT_INTERP`: musl's and glibc's dynamic linkers run, with shared libraries and `dlopen`); `execveat`; `clone3`, `CLONE_VFORK` (the parent waits until the child runs a new program or ends), `CLONE_PARENT`, exit signals other than `SIGCHLD`; pidfds (`pidfd_open`, `pidfd_send_signal`, `pidfd_getfd`, `waitid(P_PIDFD)`, `clone3`'s `CLONE_PIDFD`); `unshare`; `ptrace` (`TRACEME`, `ATTACH`, `SEIZE`, peeking and poking, `CONT`, `SYSCALL`, `KILL`, `DETACH`, `GETSIGINFO`); `prctl`; core dumps; job control (`SIGSTOP`, `SIGTSTP`, `SIGCONT`, `WUNTRACED`, `WCONTINUED`, `waitid`); robust futex lists.
- **Signals**: `siginfo` and `ucontext` in signal frames as Linux lays them out (registers and mask), which `rt_sigreturn` restores, changes by the handler included; alternate signal stacks; `sigtimedwait`; `signalfd`; queued real-time signals.
- **Time**: CPU-time accounting per thread (`getrusage`, `times`, the CPU clocks, `ITIMER_VIRTUAL`, `ITIMER_PROF`), POSIX timers (`timer_create` and the rest), a settable wall clock (`settimeofday`, `clock_settime`, `adjtimex`).
- **Scheduling**: nice values (per thread, as on Linux) weigh threads in the fair class; CPU affinity is applied (`sched_setaffinity`, inherited by new threads and processes); the `sched_*` policy calls.
- **Memory**: shared mappings through one page store per file, so that processes mapping a file apart share its pages; `mremap`; `mlock` and friends, `mincore`, `madvise`, `fadvise`; `ETXTBSY`.
- **Files**: block device files, `mount` and `umount2` with their flags, and Linux's mount API (`fsopen`, `fsconfig`, `fsmount`, `fspick`, `open_tree`, `move_mount`, `mount_setattr`); `renameat2`'s `RENAME_EXCHANGE`; `statx`; `name_to_handle_at`, `open_by_handle_at`; `splice`, `tee`, `vmsplice`, `copy_file_range`; `SEEK_DATA`, `SEEK_HOLE`; `flock`, leases (broken by a conflicting `open` or `truncate`: the holder gets `SIGIO` and the call waits until it gives way, at most `lease-break-time`), `F_GETOWN_EX`; FIFOs and device nodes; `select` and `pselect6`; `/proc/<pid>/mountinfo`, `fdinfo`, `smaps`, `/proc/sysvipc`, writable `/proc/sys`, `/proc/config.gz`.
- **IPC**: System V shared memory, semaphores and message queues; POSIX message queues.
- **Sockets**: Unix domain datagram and sequenced-packet sockets; passing open files (`SCM_RIGHTS`); `SO_PEERCRED`; `sendmmsg`, `recvmmsg`; `SHUT_RD`; `MSG_MORE` (TCP holds back a short segment, UDP sends the parts as one datagram).
- **IPv6**: `AF_INET6` TCP and UDP sockets over `::1`. One socket serves both families as on Linux: an IPv6 socket bound to `::` takes IPv4 traffic too, its peers seen as mapped addresses (`::ffff:a.b.c.d`), unless `IPV6_V6ONLY`; `IPV6_ADDRFORM`; `connect` to `AF_UNSPEC` takes a socket's peer away. Listeners and UDP ports now check the address they were bound to.
- **ICMP, raw and ping sockets**: the stack answers echo requests over IPv4 and IPv6. Raw sockets (root only) get a copy of every packet of their protocol and send with or without a header of their own (`IP_HDRINCL`, `IPPROTO_RAW`), with `ICMP_FILTER` and `ICMP6_FILTER`; ping sockets (`SOCK_DGRAM` with `IPPROTO_ICMP` or `IPPROTO_ICMPV6`) send echo requests and get their replies. BusyBox's `ping` and `ping6` work.
- **Faster system calls on x86-64**: `sysretq` after a system call; FSGSBASE where the CPU has it, so that entering user mode writes the FS and GS bases only when they changed (programs may use `wrfsbase`, announced in `AT_HWCAP2`); no global lock and no other lock in the common case on the way back to the program (CPU-clock timers are counted, signal work is looked for with atomics first). A `getppid` round trip under KVM went from about 250 to 135 ns; linux-test prints the figure as `measure: getppid N ns`.
- **Namespaces**: all eight kinds, through `unshare`, `clone`'s `CLONE_NEW*` flags and `setns`, with `/proc/<pid>/ns/*`, the `NS_GET_*` `ioctl`s and `pivot_root`. UTS (host and domain names), IPC (System V objects and POSIX message queues), mount (a copy of the mount table; private, no propagation), PID (numbers from 1, translated wherever a program gives or gets one; the namespace ends with its first process), user (uid and gid maps, `setgroups`; IDs translated, no privilege granted), network (a stack of its own, loopback down until brought up), time (`CLOCK_MONOTONIC` and `CLOCK_BOOTTIME` offsets through `timens_offsets`) and cgroup.
- **Shared memory between processes**: `CLONE_VM` without `CLONE_THREAD` (`vfork`, `posix_spawn`) runs the child in its parent's memory until it calls `execve`; futexes in it are the same for both.
- **Inode flags**: `FS_IOC_GETFLAGS`, `FS_IOC_SETFLAGS`; immutable and append-only files and directories on tmpfs and ext2 (kept in `i_flags`), refused what Linux refuses them.
- **Asynchronous I/O**: `io_setup`, `io_submit`, `io_getevents`, `io_pgetevents`, `io_cancel`, `io_destroy`; requests are carried out when submitted and can signal an eventfd (`IOCB_FLAG_RESFD`).
- **TLB**: `VmSpace::gather` unmaps scattered pages with one round of flush requests; `madvise(MADV_DONTNEED)` and `mremap` use it. Translations are tagged by address space, PCIDs on x86-64 (where CPUID reports them) and ASIDs on AArch64: each CPU keeps the last eight address spaces' translations across switches, and a flush generation per space tells it whether they are still good when it switches back.
- **Interfaces**: the `SIOCGIF*` requests and `SIOCGIFCONF` describe `lo`, the one interface, which BusyBox's `ip` and `ifconfig` can bring up (it is); `SIOCATMARK`.
- **Waiting**: edge-triggered and nested `epoll`; waits on pipes and Unix connections are woken by those files only.
- **Core**: changing the permissions of mapped user pages in place (`VmSpace::protect`), compare-and-exchange on user memory (for futex words), CPU time per task and kicking the CPU a task runs on, `call_rcu` and `Rcu::replace_deferred`. The scheduler keeps a task's CPU affinity and lets its weight change, and a fair task whose slice ends competes with the waiting ones (two fair tasks used to take strict turns whatever their weights).
- **lfs**: `fsync` makes a partial commit (the changed blocks and inodes after a header, one sync) instead of a checkpoint, and mounting rolls partial commits forward after a crash; file data can never pass for a header. Each checkpoint carries a segment usage table and the open inodes with no name left, so mounting reads only the root and those, not every inode; inodes are read when a name leads to them and leave memory after a commit when nothing holds them. File systems written before the table mount as before.
- **ext2** (`fs/ext2`, `kestrel-ext2`): the second extended file system read and written, mounted with `mount -t ext2` or the mount API from `/dev/ram0` or a loop device; images made by BusyBox's and e2fsprogs' `mke2fs` and changed by Kestrel pass `e2fsck`. `/proc/filesystems` lists it, so LTP's tests for every file system run on it as well. `fallocate` is a file system's to have (ext2 has none, as on Linux); every block device has `/sys/block/NAME/queue`.
- **Loop device partitions**: with `LO_FLAGS_PARTSCAN` (and on `BLKRRPART`) a loop device's MBR primary partitions become `/dev/loopNpM` (major 259) and `/sys/block/loopN/loopNpM`.
- **Loop devices**: `/dev/loop-control` and `/dev/loop0` to `loop7` (more on demand), bound to a file with `LOOP_SET_FD` or `LOOP_CONFIGURE`, with Linux's other loop `ioctl`s and `/sys/block/loopN`; `/lib/modules/RELEASE/modules.builtin` names the drivers that are built in, for programs that look there.
- **Lockup detector** (`CONFIG_LOCKUP_DETECTOR`): a task in `kestrel-sched` interrupts every CPU twice a second and reports one that has taken no interrupt for two seconds; on x86-64 that CPU is sent a non-maskable interrupt and prints where it is. The core counts interrupts per CPU for it.
- **LTP runner**: runs LTP's own `runtest/syscalls` list, every relevant suite, in batches, keeping the last 30 lines of a failed test.

Fixed

- `rt_sigreturn` ignored what a handler changed in its frame, which made musl's thread cancellation an endless stream of signals.
- A CPU spinning on a spin lock answers TLB flush requests (fcntl34/36 hung the machine).
- Many error numbers and the order of checks, as LTP's tests expect them.
- **An NMI that came while a CPU ran a program used the program's GS base as the CPU's per-CPU area** (x86-64), and the program chooses that base. NMI, double fault and machine check now load their CPU's area from their own stack and restore GS afterwards. A self-test sends NMIs to a CPU running a program with GS base 0; the kernel used to double-fault there.
- `mount` inside a `chroot` mounted on the path as seen from the real root; `sysinfo` rounds the uptime up, as Linux does.
- `sendmsg` on a stream ignores the address, as Linux's TCP does (it answered `EISCONN`); socket calls on an `O_PATH` descriptor are `EBADF`.

#### 2026-11-21: milestone 4.9 (first part), threads, /proc, events and LTP

Added

- **Threads**: `clone` with `CLONE_THREAD`, `CLONE_VM`, `CLONE_SIGHAND`, `CLONE_SETTLS`, `CLONE_PARENT_SETTID`, `CLONE_CHILD_SETTID`/`CLEARTID` and `CLONE_VFORK`: what glibc's and musl's `pthread_create` use. What a process's threads share (memory, descriptors, working directory, signal actions, umask) is its `Group`; each thread has its own pending signals and mask. `exit` ends a thread, `exit_group`, `execve` and fatal signals all of them. `gettid`, `tgkill`, `set_tid_address`, `sched_getaffinity`/`setaffinity` (reported, not applied).
- **`futex`**: wait, wake, requeue, compare-requeue and the bitset forms, with timeouts; keyed by the address in the process, or by the frame for shared mappings, so processes sharing memory meet too.
- **`/proc`**: a directory per process (`status`, `stat`, `cmdline`, `comm`, `maps`, `fd/`, `cwd`, `exe`), `self`, `cpuinfo`, `meminfo`, `mounts`, `filesystems`, `loadavg`, `uptime`, `version`, and `/proc/sys` (`fs`, `kernel`, `vm`). **`/dev`** gained `full`, `random`, `urandom`, `tty` and the `stdin`/`stdout`/`stderr` links; **`/sys`** has the CPU lists. All three are mounted at boot.
- **`eventfd`**, **`timerfd`** and **`epoll`** (level-triggered, with `EPOLLONESHOT`; `epoll_wait` and `epoll_pwait`).
- **Unix domain stream sockets**: `socketpair`, and `bind`/`listen`/`connect` by path or in the abstract name space.
- **`SA_RESTART`**: a call that a signal handler with the flag interrupts is made again after the handler, as on Linux; without the flag it fails with `EINTR`.
- **`MAP_SHARED`** of files and anonymous memory: the frames stay shared across `fork`, and file mappings are written back by `msync`, `munmap` and at exit. `msync`, `fallocate`, `F_GETPIPE_SZ`/`F_SETPIPE_SZ`.
- **Record locks**: `fcntl`'s `F_GETLK`, `F_SETLK`, `F_SETLKW` and the open file description forms, with `EDEADLK` for a wait that would close a cycle.
- **LTP**: `cargo xtask ltp` downloads LTP 20240930, builds its system call tests and runs them in QEMU, with a watchdog that records a test that hangs the machine and boots again after it. First full runs: on x86-64, 486 tests, 265 passed, 193 failed, 28 not applicable: a **pass rate of 57.9%**; on AArch64, 472 tests, 252 passed, 193 failed, 27 not applicable: **56.6%**. No test hangs the machine. Not run on the phone. The milestone goes on: the target is 90% of the tests that need no hardware Kestrel lacks, with the work it still owes (copy-on-write `fork`, job control, alternate signal stacks and full signal frames, POSIX timers, block device files and `mount`). The rest of the failures, grouped, are in the developer's guide's list of what is missing.
- `KESTREL_QEMU_ARGS` adds arguments to every QEMU `xtask` starts (a monitor socket for a hung machine, for example).

Fixed

- **A CPU spinning on a spin lock now answers TLB flush requests.** A CPU that unmapped pages while holding a spin lock waited for every CPU with the address space loaded to flush; a CPU spinning on the same lock had interrupts masked and never did, so both stopped for good. LTP's `fcntl34` and `fcntl36` stopped the whole machine this way (a process's `Memory` lock held across `munmap`).
- Kernel panics a program could cause: an `mmap` whose end overflowed, and a private file mapping copied into one huge allocation. Every address and length from a program is now checked arithmetic, deadlines saturate.
- A race between two threads faulting in the same page killed one of them with `SIGSEGV`.
- A parent woken by `wait4` could see the child's memory not yet freed: a process now announces its end only after its last thread is gone.
- TCP kept a closed connection's buffers until `TIME_WAIT` ended.
- The LTP runner treats a firmware that hangs silently (OVMF under KVM) like one that says it found nothing: it boots again.

#### 2026-11-17: file gaps closed: rename, attributes, times, statfs

Added

- **`rename`**, `renameat`, `renameat2` (`RENAME_NOREPLACE`): in the VFS, the RAM file system and the log-structured one. BusyBox `mv` works, also for directories.
- **`chmod`, `chown`** and their `f`, `l` and `at` forms, and **`utimensat`**: they did nothing before. Permissions, owners and times change through one `Inode::set_attributes`.
- **Timestamps**: every inode has access, modification and change times; the log-structured file system keeps them on disk. Times come from the wall clock (the fixed boot date plus the time since boot), not 1970.
- **`statfs`, `fstatfs`**.
- Host tests for all of it in the VFS and lfs; the Linux test program renames, changes mode and times, and reads `statfs` on `/data`.

#### 2026-11-17: milestone 4.8, TCP/IP and sockets

Added

- **`kestrel-net`** (`net/`): IPv4, TCP and UDP in safe Rust, built per core (connection tables in shards with a lock each), packets carried to completion on the sending CPU. TCP has the handshake, sliding windows, retransmission with backoff, slow start, window probes, orderly close and resets. Loopback only, so far.
- **Sockets in the Linux ABI**: `socket`, `bind`, `listen`, `accept`/`accept4`, `connect`, `send*`/`recv*` (also with `msghdr`), `shutdown`, `getsockname`, `getpeername`, `setsockopt`, `getsockopt`, for IPv4 streams and datagrams. Sockets are files: `read`, `write` and `poll` work. BusyBox's `nc`, `httpd` and `wget` talk to each other over 127.0.0.1.
- **`O_NONBLOCK`** (deferred since 4.6): set by `open`, `pipe2`, `socket`, `accept4`, `fcntl` and `FIONBIO`, shared by `dup` and `fork`; reads and writes try once.
- **`alarm`, `setitimer`, `getitimer`** (`ITIMER_REAL`): `SIGALRM` from a kernel task that sleeps until the earliest timer. `alarm` was accepted and ignored before.
- **`linux.trace`**: logs every system call with its arguments and result.
- Host tests: TCP over a link that loses every seventh segment, closing, resets, timeouts, flow control; the stack over loopback. The Linux test program sends 100 kB over TCP between two processes, uses UDP, non-blocking descriptors, `poll` on sockets, and `setitimer`.

Fixed

- A TCP sender probing a closed window gave up after eight probes although the receiver answered each one; it now probes for as long as the receiver answers.

#### 2026-11-17: milestone 4.7, the block layer and a log-structured file system

Added

- **`kestrel-blk`** (`block/`): block devices with a queue per CPU and requests that own their buffers; a RAM disk built from frames of the frame pool; a write-back page cache in shards.
- **`kestrel-lfs`** (`fs/lfs/`): Kestrel's native log-structured file system. Every change is appended to a log; a checkpoint, written in turn to one of two slots, makes it durable, and a crash leaves the file system as of the last one. A cleaner moves the live blocks out of the emptiest segments when space runs short. Files up to about 1 GiB, directories, hard and symbolic links, device nodes.
- **`/data`**: a 32 MiB RAM disk with the new file system, mounted at boot. BusyBox works on it.
- **`fsync`, `fdatasync`, `sync`, `syncfs`** reach the file systems (they did nothing before), and `kq` has an `fsync` operation.
- Host tests: crashes before a sync, torn checkpoints, the cleaner carrying 9 MiB of writes through a 2 MiB log, a full disk that recovers. Self-tests: per-CPU block queues, a file that outlives its mount, `/data`; the Linux test program writes, syncs and reads a file there.
- `make check` runs the host tests of the block layer, the file system and the Linux ABI too.
- The developer's guide lists what is not implemented yet (section 12).

#### 2026-11-17: milestone 4.6, `kq` queues

Added

- **`kq` queues**, Kestrel's own I/O interface (the spec's kernel-ring path): `kq_setup` (call 1000) maps a submission ring and a completion ring into the program, and `kq_enter` (1001) submits a batch and waits for completions. Operations: nop, read, write (at the file position or at an offset), close, timeout. An operation on a file that would make it wait is kept and retried, so completions come in the order operations finish. The developer's guide describes the format.
- The kernel trusts nothing in a queue's memory: it keeps its own indices, checks the program's, and reaches the region only through its own frame handles.
- **POSIX on the same path**: `read`, `write`, `pread64`, `pwrite64` (new) and `close` run through the executor queues use, waiting where a queue only tries.
- Files can be tried without waiting (`try_read`, `try_write`), implemented by pipes and the terminal.
- `ETIME`, and `OpenFile::write_at` in the VFS.
- The Linux test program checks a batch of seven operations, a read that waits, a corrupted ring, and that a queue belongs to its process.

#### 2026-11-17: milestone 4.5, BusyBox's shell (the Stage 4 exit gate)

Added

- **`cargo xtask busybox`**: downloads BusyBox 1.37.0, checks it against its published SHA-256 and builds it statically under `target/busybox/<arch>/` (musl on x86-64, glibc on AArch64). With it built, the initramfs carries `/bin/busybox` and a link for every applet, plus `/tmp`, `/dev/tty`, `/dev/null` and `/dev/zero`.
- **Two exit-gate self-tests**: `ash` runs a script (arithmetic, a pipe in a command substitution, applets through `execve`, a loop, a trap on a signal it sends itself, a background job, an exit status), and an interactive `ash` reads a typed line. Both pass on x86-64 and AArch64.
- **`rdinit=PATH`** on the command line runs that program on the console instead of the self-test, with the console as its controlling terminal: `cargo xtask run --cmdline rdinit=/bin/sh` is a shell with line editing, job control and ^C.
- **`poll`, `ppoll`, `sendfile`**, and the `termios2` ioctls (`TCGETS2`, `TCSETS2`) that recent glibc uses for `tcgetattr`. `rseq` fails quietly with `ENOSYS`. Unknown terminal ioctls are logged.

Fixed

- The self-test sometimes ran on another CPU than CPU 0 ("every CPU is online" failed): the console input task was spawned before the scheduling policy existed, and the core's stand-in queue moved the self-test task. Input now starts after the policy.
- `/bin/sh` is now the shell; the symbolic link the tests read is `/usr/test/link`.
- The option is `rdinit=`, not `init=`: the OnePlus 6's boot loader appends `init=/init`, which ran the initramfs's placeholder `/init` instead of the self-test.

#### 2026-11-17: milestone 4.4, processes, pipes and signals

Added

- **`fork`, `clone` (without threads), `execve`, `wait4`**: a child gets a copy of every page, the descriptors, the working directory and the signal actions, and runs on a task of its own. `execve` loads the new program in place (`#!` scripts too) and closes close-on-exec descriptors. Copy-on-write comes later: the copy is made at once.
- **The process table** (`kestrel_linux::family`): parents and children, zombies until `wait4`, orphans collected at once, process groups and sessions (`setpgid`, `getpgid`, `setsid`, `getsid`), `kill` to a process, a group or everyone.
- **Signals**: `rt_sigaction`, `rt_sigprocmask`, `rt_sigsuspend`, `pause`, `kill`, `tkill`, `tgkill`, `rt_sigreturn`. Handlers run on the program's stack with Linux's arguments. A program without `SA_RESTORER` returns through a trampoline page. Default actions terminate or ignore; stopping waits for job control. Ignored signals are dropped when sent, as on Linux.
- **Pipes** (`pipe`, `pipe2`): 64 KiB. Reading returns 0 once the writers are gone; writing fails with `EPIPE` and raises `SIGPIPE` once the readers are.
- **Interrupted waits**: reads from pipes and the terminal, `wait4`, `nanosleep` and `clock_nanosleep` end with `EINTR` when a signal arrives.
- **The terminal's foreground group** (`TIOCSPGRP`, `TIOCGPGRP`): ^C and ^\ send `SIGINT` and `SIGQUIT` to it.
- `umask`, `getrusage`, `times`, `gettimeofday`, `sysinfo`, `truncate`, `ftruncate`, `symlink`, `link` and their `*at` forms, plus calls that may succeed doing nothing until there are users and groups (`setuid` and the like, `sync`).
- `VmSpace::pages` and `UFrame::duplicate` in the core, so that safe code can copy an address space.
- The Linux test program checks fork and memory isolation, a pipe to EOF, `execve`, a handler, a blocked signal, `kill` of a waiting child and a new process group. On AArch64 it also checks the trampoline.

#### 2026-11-17: milestone 4.3, the console as a terminal

Added

- **Serial input**: the 16550 and the PL011 raise their receive interrupts; `kestrel_core::console::input()` hands out what is typed.
- **`kestrel_linux::tty`**: the line discipline, with Linux's default termios: canonical editing (erase, word erase, kill, end-of-file), echo, CR to NL, signal characters, raw mode. Host tests.
- **`/dev/console` reads** from the console's terminal; `TCGETS` and `TCSETS` use its real settings.
- **Typing in tests**: `cargo xtask test` answers `KESTREL-TYPE` by typing into QEMU's serial console. Three self-tests: a typed line, an edited line, and the Linux test program reading its terminal.

#### 2026-11-17: milestone 4.2, the core of the Linux ABI

Added

- **`kestrel-linux`** (`kernel/linux`): static Linux programs run in their own address space. ELF loading (fixed and position independent), the starting stack with the auxiliary vector, the system call tables of x86-64 and AArch64, about fifty system calls (I/O, files and directories, working directory, `brk`, `mmap`, `munmap`, `mprotect`, identity, time, sleep, TLS on x86-64, terminal `ioctl`s on the console, `getrandom`, `prlimit64`, exit), pages mapped on first touch, and the signal Linux would send for a fault. Host tests for the formats.
- **`usr/linux-test`**: a static Linux program that checks the system calls; it passes on the host's Linux too, where it does not depend on Kestrel's files. The self-test runs it from the initramfs, and checks exit codes and `SIGSEGV`.

### OnePlus 6

#### 2026-11-17: a console over USB serial, and a scrolling screen

- `CONFIG_USB_CONSOLE` (with `usbcon` on the command line): the phone is a USB serial device carrying the kernel console to `/dev/ttyACM0` on the computer. In the trusted core by exception and temporary (see `Documentation/arch/arm64/oneplus-enchilada.md`). It opens the controller's stream in the SMMU, powers up the PHY the boot loader left down, and waits on the controller's interrupt with no timer. The bring-up probe and diagnostics are gone.
- The framebuffer console scrolls like a terminal instead of starting again at the top, through a write-combining mapping (`IoMem::claim_write_combining`, `PteFlags::WRITE_COMBINE`) and a copy of the screen in memory.
- `bootimg` packs the initramfs as the boot image's ramdisk, so the phone runs the Linux tests too.
- The whole self-test passes on the phone, its result read over USB.

#### 2026-11-17: milestone 4.1, the VFS and the initramfs

Added

- **`kestrel-vfs`** (`fs/`): the `Inode` trait, path resolution (`.`, `..`, symbolic links, trailing slashes, stacked mounts), open files with offsets and directory reading, Linux error numbers; a RAM file system with hard links and device nodes; the cpio "newc" initramfs format. Host tests: `cargo test -p kestrel-vfs`, also in `make check`.
- **The root file system** is a RAM file system with the initramfs unpacked into it, as in Linux (`init/src/rootfs.rs`); `boot::initrd()` hands out the archive after checking where it lies.
- **`cargo xtask`** builds a small initramfs for every QEMU run and passes it to both machines; `--initrd FILE` uses another.
- Self-tests: the initramfs arrived intact; a 1 MiB file is written, sought, read and removed in the kernel.

### OnePlus 6

#### 2026-11-17: the Stage 3 build on the phone; looking at its USB controller

- The Stage 3 build passed the self-test on the phone.
- The phone's device tree gains its clock controller and the USB-C port's controller (DWC3) and PHY. A temporary probe (`CONFIG_QCOM_USB_PROBE`, `init/src/usbprobe.rs`) reports whether the boot loader leaves them powered, the first step towards a console over USB serial. It only reads, and goes once that console works.

### Stage 3: isolation domains and recovery (continued)

#### 2026-11-17: milestone 3.6, Tier 1; Stage 3 complete

Stage 3's exit gate, "every injected fault in a test domain is recovered without reboot at each tier that the QEMU machine can emulate", is met: language domains (3.5), Tier 1 (below) and Tier 2 (3.7), on both architectures.

Added

- **PCI** (`kestrel_core::pci`): host bridges from ACPI MCFG or the device tree, enumeration through bridges, BAR sizing, BAR placement where no firmware did it. `PciFunction`, a claimed function: it reads configuration space and writes only what cannot move registers, steer interrupts, bypass the IOMMU or make new functions; its BARs are claimed through it. No function masters the bus at boot.
- **DMA** (`kestrel_core::dma`): `DmaSpace`, `DmaBuffer`, `dma::faults`. A function masters the bus only while attached to a space, and reaches only that space's buffers. Destroying a space, or the end of its domain, stops its devices before any memory is freed.
- **IOMMU drivers in the core**: VT-d on x86 (`arch/x86/kernel/iommu.rs`), SMMUv3 on AArch64 (`arch/arm64/kernel/iommu.rs`). Both start with nothing mapped.
- **Protection keys** for domain heaps on x86 CPUs with PKS: a domain cannot read or write another live domain's heap; the attempt is its own fault. Per-task key rights, loaded on every switch.
- `IoError::NoIommu`; `Domain::protection_key`; parsers for the MCFG, the DMAR and a host bridge's `ranges`, with host tests.
- **QEMU machines**: `intel-iommu` on `q35`, `iommu=smmuv3` on `virt`, an `edu` test device on both.
- **Tests.** PCI function handles; DMA through the device and back, writes outside buffers blocked and reported, DMA ending with its domain; protection keys; the Tier 1 exit gate (27 faults of up to five kinds recovered, with the device working again each time).

Changed

- The boot display no longer keeps bus mastering (nothing in the kernel uses the firmware's screen on x86).

Known limits

- No interrupt remapping or MSI; memory the firmware reserves for devices (RMRR) is not mapped; the SMMU's stream table covers buses 0 to 15; AArch64 has no protection keys; heaps that share one of the fifteen keys are not kept apart.

#### 2026-11-17: milestone 3.7, Tier 2 domains

A domain can now be a program of its own, running at user privilege in an address space nobody else uses. Whatever it does, it cannot reach kernel memory or run privileged instructions. Milestone 3.6 (Tier 1) came after this one, because it needs PCI and an IOMMU that nothing else had needed.

Added

- **`kestrel_domain::Tier2`**: loads an ELF program (both architectures), serves calls of four words plus up to a page of data through a mailbox page, and turns everything the program does wrong into a domain fault: exceptions, privileged instructions, `EXIT`, running past a deadline. `restart()` loads the program afresh in a new address space and frees the old one. The program's side is three system calls: `RECEIVE`, `LOG`, `EXIT`.
- **`usr/selftest`**: a user-mode test program, built by `cargo xtask build` before the kernel and embedded in it.
- **Supervision of Tier 2 domains**: `Supervisor::watch` takes a `Tier2` as well as a `Service`, with the same policy.
- `UserContext::set_syscall_arguments`; `recover::Fault::new` is public; `DomainError::Refused` for a request turned away before it reached the domain (more than a page of data for a Tier 2 domain).
- **Tests.** Requests with words and data; four kinds of fault contained, restart, no memory lost over twenty restarts; a program spinning in user mode stopped by its supervisor's deadline.

Fixed

- `Domain::stop_overdue` could panic on an underflowing time subtraction when a call began on another CPU while it was looking (seen once in an optimised x86 build).

Changed

- The developer's guide shows the tree as it is since the move to Linux's layout (`arch/x86`, `arch/arm64`, `kestrel.lds`, `configs/`, `usr/`, `scripts/`).

#### 2026-11-17: milestone 3.5, supervision and fault injection

The Stage 3 exit gate, "every injected fault recovered without reboot", is met for language domains: the self-test injects about fifty faults of five kinds into a supervised service and recovers every one, on both architectures and on one CPU as on sixteen.

Added

- **Stopping a call from outside** (`recover::AbortToken`, `catch_abortable`): the call ends with a fault at its next interrupt, wake-up or return from user mode. Sound because the stopped code is `Send` and `'static` (see the guide). Domain calls are stoppable: `Domain::stop`, `Domain::stop_overdue(deadline)`.
- **Revocation of device claims**: `IoMem`, `IoPort` and `IrqLine` remember the domain that claimed them. When the domain's heap goes, its claims are released and its lines masked; a handle that got out panics on use; dropping it does not release a newer claim.
- **`kestrel_domain::Supervisor`** with a `Policy` (deadline, restarts per window): stops hung calls, restarts failed services, gives up on services that fail too often.
- **`Service::call_replaying`**: the caller makes its request again once the service is back.
- **`kestrel_domain::inject`**: `Panic`, `Hang`, `Block`, `WildPointer`, `OutOfMemory`.
- **Tests.** Hung and blocked calls stopped; `stop` ending every call; restarts and giving up; device claims released and smuggled handles revoked on both architectures; the fault-injection exit gate.

Changed

- `Domain::call` requires a `Send` closure, and `Service` a `Send` state.

#### 2026-11-17: milestone 3.4, domain interfaces

- **`kestrel_domain::Service<S>`**: a domain with state of its own. The state is made inside the domain, so it lives in the domain's heap; every call moves it into the domain and back, so a fault leaves nothing half-updated; `restart()` makes a new incarnation with a new state.
- **`domain_interface!`**: writes a typed proxy from a list of entry points. Each method enters the domain, adopts the exchange values in its arguments and result, and returns `Result<_, DomainError>`.
- `Exchangeable` for one- and four-element tuples and for `Result`.
- **Tests.** State that persists and lives in the domain heap; a fault, refusal while dead, restart from fresh state; a RAM disk moving `RRef` buffers through its interface, with a buffer that outlives the driver's fault and no exchange values left over; callers on every CPU taking turns.

#### 2026-11-16: milestone 3.3, the exchange heap

Data crosses domain boundaries without being copied, and a domain that fails does not take what it was handed with it for good.

Added

- **`exchange::RRef<T>`**: an owned handle to a value on the exchange heap. The value is reached inside a closure (`with`, `with_mut`); it is freed when the handle is dropped, or when the domain heap that owns it is destroyed.
- **Safety without trusting the owner tag.** Handles carry a generation and slot headers are never given back, so a stale handle is recognised and refused; a value that is being looked at is pinned and outlives even its owner until the look is over; a recovery gate releases the pins of the frames it abandons.
- **`exchange::Exchangeable`** and the **`exchangeable!`** macro: the types that may cross a boundary, and how the handles inside a value change owner.
- **`Domain::call_with(argument, function)`**: hands an exchangeable argument to a plain function inside the domain and returns its exchangeable result.
- **`exchange::stats()`**.
- **Tests.** Basics and reuse; a buffer through a domain and back at the same address; 201 values held in every way by a failing domain, all freed, ten times, in constant memory; stale handles refused and harmless; a fault in the middle of an update; a reader that outlasts the owner; all CPUs at once. The self-test with these also passed on the OnePlus 6.

#### 2026-11-16: milestone 3.2, domain heaps

A fault no longer costs memory.

Added

- **`mm::DomainHeap`**: a heap whose pages are mapped at addresses of their own, in an area where an address is used once and never again. Destroying it unmaps the pages on every CPU and frees the frames and the page tables that served them. A pointer that outlives the heap is a kernel fault when used, not an access to somebody else's memory, so safe code can do what it likes with pointers into a domain and the core need not trust it.
- **Heap context.** The heap a task allocates from is set for the length of a closure (`DomainHeap::run`) and restored by a recovery gate. With interrupts masked allocations always come from the kernel heap; `mm::in_kernel_heap` forces it elsewhere. Frees go by address.
- **Kernel faults are recoverable** inside `recover::catch` when interrupts were enabled: the trap handlers continue in a function that panics in the faulting context.
- **`vm::flush_kernel`**: a flush of kernel translations on all CPUs.
- **`Mapper::detach_empty_table`**: page tables emptied by a teardown are freed.
- **Domains** (`kestrel-domain`): every incarnation has its own heap, which goes at the fault once no call is inside; `memory()`, `with_memory_limit()`.
- **Tests.** Twelve faults in a row with megabytes allocated leave the frame pool where it was; a pointer smuggled out of a domain faults afterwards, contained; a memory limit turns runaway allocation into the domain's fault; what the kernel owns survives a domain; concurrent callers keep a working heap until the last has left. Host tests for the page bookkeeping and the page-table change.

Changed

- The stack of an abandoned call is unmapped and freed instead of leaked.
- Tasks, address spaces and user frame records are always allocated from the kernel heap.

Not yet

- Kernel services called from inside a domain are not yet entered through interfaces that switch heaps (3.4).

### A second architecture: AArch64, and a phone

#### 2026-11-16: the kernel runs on a OnePlus 6

- The self-test passes on the phone: eight CPUs, the console on the screen, the timed restart. Nothing on the phone is changed to get there.
- What it took: the phone's boot loader merges the overlay of its `dtbo` partition into every device tree and declines to boot when a label is missing. `cargo xtask bootimg` gives the tree a `__symbols__` entry for each of the 246 labels OnePlus's overlays use, all resolving to one node the kernel ignores.
- Learned on the way, and written into the board's README: a refused `fastboot boot` can switch the phone's active slot.

#### 2026-11-15: the port, steps P.1 to P.6

Kestrel now runs on two architectures. On AArch64 it passes the same self-test as on x86-64, on QEMU's `virt` machine with 1 to 16 CPUs. A boot image for the OnePlus 6 is built and checked on the host; **it has not run on the phone yet**.

Added

- **Architecture interface.** Everything specific to x86-64 moved behind `crates/core/src/arch/x86_64`; the functions and types every architecture provides are listed in `arch/mod.rs`. Page tables take their entry encoding from the architecture (`EntryFormat`, with `X86_64` and `AArch64`).
- **Device trees.** `fdt` reads a flattened device tree in place, without allocating, and builds the boot memory map from one (RAM minus reserved memory minus what the boot loader loaded). `boot::device_tree()` gives the tree to drivers. `BootInfo` carries the blob (version 2).
- **AArch64** (`arch/aarch64`): boot as a Linux arm64 `Image` with the entry code doing the loader's work (EL2 to EL1, entry page tables, memory map from the device tree); PL011 console; GIC version 3; the generic timer; PSCI to start the other processors and to restart the machine; exception vectors with a per-CPU stack for synchronous exceptions; user mode in EL0 with separate tables for the user half; vector-register state; privileged access never where the CPU has it.
- **`cargo xtask --arch aarch64`** builds the kernel, turns the ELF file into a flat image and boots it on `qemu-system-aarch64`. `--cmdline TEXT` sets the kernel command line on both architectures.
- **Deliberate crashes.** `crash=panic` and `crash=stack-overflow` on the command line, and `cargo xtask crash`, which requires each to end in a panic report and the failure status. This tests the guard pages of kernel stacks and the stacks fatal exceptions run on, on both architectures.
- **A second console output.** `console::set_sink` lets safe code receive everything the kernel prints, panic reports included, starting with a replay of what was printed since boot.
- **`kestrel-fbcon`**, a safe crate: the console on a `simple-framebuffer`, with a 5 by 9 bitmap font drawn for the kernel and text layout that has host tests.
- **`power::reset()`** and the `reboot=SECONDS` command-line option.
- **OnePlus 6 board** (`boards/oneplus-enchilada`): a device tree with what the kernel uses, and `cargo xtask bootimg`, which packages the kernel as an Android boot image for `fastboot boot` after checking the tree with the kernel's own parser. The kernel stops a watchdog the boot loader left running (`crates/kernel/src/board.rs`).
- **Tests.** The user-mode and device self-tests run on both architectures, with the machine code and the devices in per-architecture files; on QEMU's `virt` the device is the PL031 clock, whose level-triggered alarm exercises the mask-until-serviced path of `IrqLine`. Host tests: the memory map built from a device tree; the font and the text layout.

Changed

- The direct map is built from 2 MiB pages with 4 KiB pages at the ragged ends of a range, and on AArch64 covers RAM only.
- `UserContext` has accessors for what every architecture has (program counter, stack pointer, system call number, arguments, result), and `ReturnReason::memory_fault()` reports a bad memory access without naming an exception vector.
- The classification of interrupts (`Interrupt`) moved from the architecture to `irq`. `IrqLine::spi` names a line the way device trees do.
- `xtask` depends on the host build of `kestrel-core`.

Known limits on AArch64

- System errors (SError) stay masked. There are no address-space identifiers: the user half of the translation cache is flushed on every address-space switch (added in 4.9). Addresses in the device tree are not translated through `ranges`, which is fine while device nodes sit under the root.
- No serial console on the phone, on purpose; see the board's README.

### Follow-ups to Stage 2

#### 2026-11-14: Miri, and a dedicated control CPU

Closes the two gaps that the Stage 2 notes recorded.

Added

- **Miri.** `cargo xtask miri` runs the trusted core's host tests under Miri (needs the nightly toolchain with the `miri` component). All 28 tests pass with no undefined behaviour and no leak.
- **Dedicated control CPU.** `start_dedicated_core_allocator(cpu, interval)` gives the core allocator a CPU of its own. The control task polls the clock instead of sleeping, so a round can be as short as some microseconds; free tasks are taken off that CPU and kept off it, and no core group can own it. `core_allocator_rounds()` counts control rounds.
- **Tests.** The dedicated control task does well over a hundred rounds in 20 ms at a 20 µs interval; a busy group gets every other CPU quickly; no task is found on the control CPU; the CPU is usable again after the control task stops.

Fixed

- **Page-table test harness.** Found by Miri: the harness took its table pointers through a shared borrow and later wrote through them, which is undefined behaviour. The kernel's own table access (through the direct map) was not affected. The harness now keeps raw pointers from `Box::into_raw`.
- **Slab tests** ended with pages still held by their depot, which Miri reports as leaks. They now return everything.

### Stage 3: isolation domains and recovery

#### 2026-11-14: milestone 3.1

A panic no longer has to stop the kernel.

Added

- **Panic recovery (core).** `recover::catch(action)` runs a closure on a stack of its own. If the closure panics, the panic handler switches back to the caller, which gets `Err(Fault)` with the message and location. There is no unwinding: the stack the closure ran on is abandoned and never used again. The closure must be `'static`; a panic with interrupts masked (a spin-lock section, an interrupt handler) is still fatal.
- **`kestrel-domain` (new crate, safe Rust).** A `Domain` is a unit of fault containment. `Domain::call` runs code inside it; a panic marks the domain as faulted and returns `Err(DomainError::Fault)`, later calls are refused with `DomainError::Dead` until `restart()`, and faults are counted per domain.
- **Tests.** A `panic!`, an out-of-bounds index and a failed `expect` are all caught with their messages; nested calls; faults on every CPU at once; a lock held by an abandoned call stays locked, its preemption guard is released, and what it owned is leaked rather than freed; a faulted domain refuses calls until restarted and does not affect another domain.

What a fault costs for now

- The abandoned call's stack (64 KiB) and heap objects are leaked, and blocking locks it held stay locked. Giving a domain its own heap, so that its memory comes back when it is restarted, is the next milestone.

### Stage 2: execution model

#### 2026-11-14: milestone 2.11, Stage 2 complete

The core allocator skeleton, and with it the execution model.

Stage 2 exit gate: SMP stress tests pass in every configuration tried (1, 2, 3, 4, 8 and 16 CPUs, TCG and KVM, debug and release, x2APIC and xAPIC); the pure-logic parts (buddy allocator, page tables, ACPI parser, SPSC ring, slab bookkeeping, lock, once cell) pass 28 host tests; and the hot paths take no cross-core lock: allocation and free use per-CPU caches, capability and RCU lookups are lock-free, channels and wait queues take no lock unless a side has to wait, and each CPU schedules from its own queue. The one part of the gate that is not met is running the pure-logic parts under Miri, which needs a nightly toolchain that is not installed.

Added

- **Core groups (`kestrel-sched`).** `create_group(guaranteed, limit)` makes a group of tasks with CPUs of its own; `spawn_in` starts a task in one. A group's tasks run only on its CPUs, and no two groups share a CPU.
- **Core allocator.** `start_core_allocator(interval)` starts a real-time control task that, every interval, gives a group whose tasks have to wait another CPU, takes unused CPUs back from a group that leaves them idle, and lets a group below its guaranteed number claim CPUs from a group above its own, running tasks included.
- **Eviction hook (core).** `Scheduler::must_leave` lets the policy take a preempted task off a CPU even when nothing else waits there, which is what moving a CPU to another group needs.
- **Tests.** A busy group collects the free CPUs; when it goes idle and another becomes busy the CPUs move; a group with a guarantee of two claims its CPUs from a busy group, whose evicted tasks keep running elsewhere; no task is found on a CPU its group does not own.

Limits of the skeleton

- The control task runs every millisecond on CPU 0, which it shares with other work. The architecture's target of a decision every 5 to 10 microseconds needs a dedicated, polling control core.
- The congestion signal is "a task is waiting"; queueing delay is not measured. Real-time and idle-class tasks are not confined to group CPUs.

#### 2026-11-14: milestone 2.10

Capabilities.

Added

- **`kestrel-cap` (new crate, safe Rust).** A `Capability` is a reference to a kernel object plus the `Rights` of its holder (read, write, execute, map, grant). A `CapTable` maps integer `Handle`s to capabilities for one holder. Rights can only be reduced when a capability is duplicated or granted; granting to another table needs the grant right; a handle to a slot that has been reused is refused.
- Lookups take no lock: the table is read under RCU and replaced as a whole by changes.
- **Tests.** Rights are enforced and cannot be widened; made-up and stale handles are refused; the table limit holds; granting needs the right and drops it unless asked to keep it; an object lives exactly as long as some entry names it; lookups on every CPU stay correct while a writer adds and removes entries.

Not done

- Nothing uses the tables yet. The system-call layer of Stage 4 will keep one per process and resolve file descriptors and object handles through it.
- Every change waits for an RCU grace period. Deferred reclamation would make changes cheap.

#### 2026-11-14: milestone 2.9

A lock-order checker for debug builds.

Added

- **`sync::lockdep` (core).** Every `SpinLock`, `Mutex` and `RwLock` belongs to a class, the source location where it was created. The checker records which class was taken while which was held and reports the moment a new order would close a cycle, naming both locations. One pass through each code path is enough; the two orders never have to meet at run time. It also reports a blocking lock taken while a spin lock is held, and two spin locks of one class held at once.
- A report is a panic by default. `lockdep::set_fatal(false)` switches to report-and-count, for testing the checker.
- Release builds contain none of it.
- **Tests.** The whole self-test runs with the checker armed and finds no violation in the kernel. A dedicated test takes locks in inverted orders on purpose and checks that each of the three kinds is reported once.

Fixed

- **Boot order on application processors.** A new processor allocated its exception stacks itself, taking a lock before its per-CPU area was installed. Nothing depended on the per-CPU area in a lock before, so it worked; the checker does, and exposed it. The boot CPU now prepares the stacks before it starts the processor, and a new processor takes no lock and allocates nothing until its area is installed.

#### 2026-11-14: milestone 2.8

Batched TLB shootdowns.

Added

- **`VmSpace::unmap_range`.** Removes every mapping in a range under one hold of the table lock and then makes one round of flush requests, instead of one round per page. Unmapped pages in the range are skipped. The frames come back in address order, after every CPU with the space loaded has flushed.
- **Local flush choice.** Up to 32 pages are invalidated one by one on the calling CPU; beyond that the whole user cache is dropped.
- **`vm::flush_request_count()`.** Counts flush requests sent to other CPUs.
- **Eviction on last handle.** A CPU keeps the last user address space loaded until it loads another one, so a space could outlive all its `VmSpace` handles for an unbounded time. Dropping the last handle now takes the space off every CPU that still has it loaded and frees it at once.
- **Tests.** 256 pages unmapped at once while a reader on another CPU uses them: the reader faults, at most one flush request is sent, bad ranges are refused, and no frame leaks. An address space left loaded on another CPU is freed the moment its last handle is dropped.

Fixed

- The self-test for vector registers across preemption could hang: once the other tasks on a CPU had finished, the last one was alone, was no longer preempted, and spun in user mode for ever. It now runs with the helper that interrupts the CPUs.

Not done

- Deferring flushes across several unmap calls (a gather object), and per-address-space identifiers (PCID) to avoid full flushes on switches.

#### 2026-11-14: milestone 2.7

Per-CPU memory caches, with the tunable decisions outside the core.

Added

- **Slab allocator (core).** The heap now cuts whole frames into equal objects per size class (16 bytes to 2 KiB). Each slab records which of its objects are handed out, so an object that is given back twice or at a wrong address is refused instead of corrupting a free list. The bookkeeping is pure logic with host tests.
- **Per-CPU object caches (core).** Every CPU keeps free objects per size class. Allocating and freeing normally touch only that cache, with interrupts masked and no lock; a cache that runs empty or full exchanges half a cache with the class's depot.
- **Per-CPU frame cache (core).** Single frames, the most common request, are served from a per-CPU stack in front of the buddy allocator.
- **`kestrel-mem` (new crate, safe Rust).** The memory policy: cache sizes per object size, how many empty slabs the heap keeps, the frame cache size. It answers through the core's `MemoryPolicy` trait; the core clamps the answers. `kestrel_mem::report()` returns the frame counters.
- **Tests.** Five host tests for the slab bookkeeping. In the kernel: every CPU allocates blocks of all sizes and the next CPU checks and frees them, twice, with no damage, no leaked frame and no heap growth on the repeat; 5,000 single frames taken and returned with exact accounting.

Changed

- The previous heap (one global lock, free lists threaded through the objects) is gone.
- Leak checks in the self-test compare free frames plus heap frames, which does not move when the heap merely grows or shrinks a slab.

#### 2026-11-14: milestone 2.6

Read-copy-update.

Added

- **Preemption guards (core).** `task::PreemptGuard` keeps the calling task on its CPU: it is not preempted (a preemption that comes due is carried out when the last guard is dropped), `yield_now` does nothing, and blocking is a fatal error.
- **Quiescent states (core).** Every CPU counts the moments it was seen outside all guards: context switches, passes through the idle task, and interrupts that found the running task outside a guard.
- **RCU (core).** `sync::rcu::Rcu<T>` is read with `read(&RcuGuard)`, which returns a plain reference with no lock and no shared write, and replaced with `replace`, which frees the old value after a grace period. `synchronize()` waits for a grace period and interrupts CPUs that are halted or run a single task without switching.
- **Tests.** Readers on every CPU hold references across 300 replacements and never see a freed or changing value; every old value is freed exactly once; grace periods end with idle CPUs and a CPU that never switches; a task holding a guard for several time slices is not preempted.

Not done

- Deferred reclamation without blocking (`call_rcu`) and batching of grace periods. `replace` blocks its caller for one grace period per call.

#### 2026-11-14: milestone 2.5

Futures.

Added

- **`kestrel-async` (new crate, safe Rust).** One executor per CPU, each a kernel task pinned to its CPU. `spawn` returns a `JoinHandle` that can be awaited; `block_on` runs a future on the calling task. A future stays on its executor; an executor with nothing to do takes one from another, and a backlog wakes one idle executor. A per-future state machine guarantees that a future is never polled by two workers at once and that a wake-up during a poll causes one more poll.
- **Async primitives.** `yield_now`, `sleep`, `sleep_until`, and `interrupt` (wait for a device interrupt).
- **Wakers in the scheduler and the core.** `kestrel_sched::wake_at` wakes a `Waker` at a deadline; `IrqLine::poll_wait` registers a waker to be called by the interrupt's top half.
- **Tests.** 2,000 futures across the CPUs; 60 concurrent async sleeps that are never early and overlap; a future woken from every CPU at once is never polled concurrently; a future that drives the interval timer through its interrupt.

#### 2026-11-14: milestone 2.3

Scheduling classes.

Added

- **Three classes (`kestrel-sched`).** Real-time tasks (priority 1 to 99, FIFO or round robin within a priority) run before everything else. Fair tasks share the remaining time in proportion to their weights using earliest eligible virtual deadline first (EEVDF). Idle-class tasks run only when a CPU has nothing else. `spawn_with(name, class, cpu, entry)` starts a task in any class; `runtime(task)` reports its CPU time.
- **Placement and stealing.** A free task returns to the CPU it last ran on if that CPU is idle and otherwise goes to the least loaded CPU. A CPU that runs out of work takes a fair task from the busiest CPU.
- **Scheduler hook (core).** `Scheduler::enqueue` now says why the task became runnable (`Runnable::{New, Woken, Yielded, Preempted}`) and `Scheduler::pick_next` says whether the current task carries on when nothing is picked. `Task::state()` reports a task's state for diagnostics.
- **Tests.** A real-time task wakes on time while three fair tasks keep its CPU busy; real-time tasks run in priority order; weights 1 : 2 : 4 get CPU time near that ratio; an idle-class task gets no time while a fair task wants the CPU and resumes when it leaves.

Fixed

- **Channel closure.** A blocked receiver (or sender) could sleep forever when the other end was dropped: the wake-up was sent before the ring handle was released, so the woken task still saw the other end as present. Each end now sets a flag before waking the other. Regression tests added for both directions.

Changed

- The self-test's polling helper sleeps between checks instead of yielding.
- The test "tasks run on other CPUs" no longer requires every CPU to be used; where free tasks run is the policy's decision.

Known limits

- Nothing throttles a real-time task that never blocks.
- The fair queue is a plain vector scanned on every pick; fine for tens of tasks per CPU, to be replaced by an ordered structure when it matters.

#### 2026-11-14: milestone 2.4

Lock-free rings for work that crosses CPUs. (Done ahead of 2.3 because it is self-contained.)

Added

- **SPSC ring (core).** `sync::spsc::ring` returns a `Producer` and a `Consumer` for a bounded single-producer, single-consumer ring. Each side owns one index and caches the other's, so a transfer normally touches one shared cache line and no lock. Builds for the host, with unit tests including a two-thread transfer.
- **SPSC channel (`kestrel-sync`).** `channel::spsc` wraps the ring with blocking `send` and `recv`, non-blocking `try_send` and `try_recv`, and disconnect detection in both directions.
- **Lock-free waking.** `WaitQueue::wake_one` and `wake_all` return without taking a lock when nobody waits, so a channel that never blocks takes no lock at all.
- **Tests.** Four host tests for the ring; in the kernel, 20,000 values through a 16-slot channel between two CPUs, in order and complete.

Not done

- The ring has not been run under Miri: that needs a nightly toolchain, which is not installed.

#### 2026-11-14: milestone 2.2

Blocking synchronisation.

Added

- **Blocking locks (core).** `sync::Mutex` and `sync::RwLock` block the calling task instead of spinning. They are the two primitives that need an unsafe cell, so they live in the core; waiting uses `park`/`unpark` with a FIFO wait list. The read-write lock holds back new readers while a writer waits.
- **`kestrel-sync` (new crate, safe Rust).** `WaitQueue` (wait until a condition holds, with and without a timeout), `Condvar` (`wait`, `wait_while`, `wait_timeout`, `notify_one`, `notify_all`) and a counting `Semaphore`. Re-exports the core's locks.
- **Tests.** Mutual exclusion with tasks on every CPU that yield inside the critical section; readers never observe a half-finished write and do share the lock; a bounded producer/consumer queue on two condition variables; semaphore limits and timed acquisition; wait queues with a timeout.

#### 2026-11-14: milestone 2.1

Sleeping, timeouts and tickless operation.

Added

- **One-shot timer mechanism (core).** `time::TimerHandler` lets the policy decide when each CPU's timer fires; `time::arm` programs the calling CPU's timer. Until a handler is registered the periodic tick stays. The handler is consulted on timer interrupts and on reschedule interrupts.
- **Timer queue and sleeping (`kestrel-sched`).** One timer heap per CPU; `sleep`, `sleep_until` and `park_timeout`.
- **Time slices.** A running task is preempted after 4 ms if another task waits on its CPU (previously: at the next periodic tick).
- **Tickless.** A CPU's timer is armed only for the earliest sleeper it holds and for the end of a slice somebody is waiting for. An idle CPU, and a CPU running a single task, take no timer interrupts.
- **Tests.** Sleeps are never early; 40 sleepers across all CPUs; park with a timeout that expires and one that is cut short; at most a handful of timer interrupts during 300 ms of idleness.

Changed

- A program that spins alone on a CPU is no longer interrupted by a tick. The user-mode self-tests that relied on that now run a helper task that interrupts the CPUs.

### Stage 1: trusted core boots

#### 2026-11-14: milestone 1.10, Stage 1 complete

Stage 1 exit gate met: the kernel boots under OVMF on 4 cores (also tested with 1, 8 and 16), runs preemptive kernel tasks on every core, runs a ring-3 program that makes system calls and whose faults are reported to safe code, and passes the unsafe audit. The trusted core is about 4,300 of its 20,000 lines; every other kernel crate is `#![forbid(unsafe_code)]`.

Added

- **Port I/O handles (1.10).** `io::IoPort::claim` gives safe code access to a range of I/O ports. Ranges the core uses, ranges that can break the memory model (interrupt controllers, ISA DMA, keyboard controller, system control port, PCI configuration, firmware command port) and ranges already held are refused.
- **Device memory handles (1.10).** `io::IoMem::claim` maps a physical range uncached and gives bounds- and alignment-checked volatile register access. Anything overlapping RAM in the boot memory map or the interrupt controllers is refused.
- **Interrupt lines (1.10).** `irq::IrqLine` owns a vector and an I/O APIC route. The handler in the core only counts the interrupt and wakes the task blocked in `wait()`; the driver's work runs in that task. Level-triggered lines are masked while the driver works.
- **Tests.** Port claim rules; a driver for the legacy interval timer written in safe code that programs the device through `IoPort` and counts its interrupts through `IrqLine`; the HPET found through ACPI and read through `IoMem`; refused claims for RAM, the kernel image and the local APIC.

Known limits carried into later stages

- A device handle is trusted not to program its device for DMA into arbitrary memory. Confining that needs the IOMMU (Stage 3).
- TLB shootdowns are synchronous and unbatched; the scheduler is plain round robin with a periodic tick; there is no sleeping with a timeout (Stage 2).

#### 2026-11-14: milestone 1.9

User mode. A ring-3 program runs, makes system calls, faults, is preempted, and its address space is torn down again, all driven from safe Rust.

Added

- **User address spaces (1.9).** `mm::vm::VmSpace` (map, unmap, query, copy bytes in and out) and `UFrame`, a reference-counted frame of untyped user memory. The kernel reaches user memory only by copying through the direct map, never through user addresses, so SMAP stays on permanently and no fault handling is needed for kernel access.
- **Entering and leaving ring 3 (1.9).** `arch::user::UserContext::execute` runs a program until it makes a system call, raises an exception or is interrupted, and returns a `ReturnReason`. Safe code owns the loop. Contexts the CPU must not be given (kernel or non-canonical addresses, privileged flag bits) are refused or sanitised.
- **TLB shootdown (1.9).** Unmapping flushes the page on every CPU that has the address space loaded and waits for their acknowledgement before the frame is released. Synchronous and unbatched; batching is Stage 2.
- **FPU, SSE and AVX state (1.9).** Enabled on every CPU. A task's user state is restored on the way into user mode and saved when the task is switched out. Kernel code is built without these instructions.
- **Page tables.** Sharing of the kernel half between address spaces, teardown of the user half, and a cache-disable flag for device memory.
- **Tests.** A hand-assembled ring-3 program: system calls with arguments and return values, the user stack, vector registers, a page fault resolved by mapping the page and resuming, a privileged instruction, timer interruption. Also: hostile contexts and mapping requests are refused, address spaces free all their frames, vector registers survive preemption between user tasks, and an unmap on one CPU stops a reader on another.

#### 2026-11-14: milestone 1.8

Preemptive kernel tasks on every CPU, with the scheduling policy in a safe crate.

Added

- **Tasks (1.8).** `task::Task` with its own guarded stack: `spawn`, `current`, `join`, `unpark`, and the free functions `yield_now`, `park` and `exit`. Switching is direct, task to task; the bookkeeping for the task that was left runs on the next context, after the old one is saved.
- **Scheduler hook (1.8).** The `task::Scheduler` trait (`enqueue`, `pick_next`, `tick`) and `task::set_scheduler`. The core accepts a task from the policy only after atomically moving it from runnable to running, so a faulty policy cannot run one task on two CPUs. Until a policy is registered a built-in first-come-first-served queue is used.
- **Preemption (1.8).** The timer tick asks the policy; the trap handler switches away from the interrupted task at its end when told to.
- **`kestrel-sched` (new crate, safe Rust).** Round-robin policy with one run queue per CPU, optional pinning (`spawn_on`), and a reschedule interrupt (`cpu::kick`) to wake a halted CPU.
- **Boot flow.** Kernel main now runs as the first task on a guarded stack; every CPU has an idle task. A panic stops the other CPUs.
- **Tests.** Tasks before a policy exists, policy registration, 32 tasks across all CPUs with join, park/unpark ping-pong, and two non-yielding tasks per CPU that only progress if preemption works.

Changed

- **Boot image.** `xtask` now writes a FAT32 image (`target/esp.img`) itself and boots from that, replacing QEMU's emulated FAT directory drive.
- **Test runner.** A boot in which the firmware never starts the loader is detected after 20 seconds and repeated (up to six times). OVMF under KVM occasionally stalls before booting anything; this was reproduced with a build that predates the task code, so it is not caused by the kernel.

#### 2026-11-14: milestones 1.6 and 1.7

All CPUs come up. Verified with 1, 4, 8 and 16 CPUs, under TCG and KVM, in debug and release builds, and with x2APIC disabled.

Added

- **Per-CPU areas (1.6).** `cpu::CpuLocal`, reached through the `GS` base. A reference is only handed out together with an `IrqGuard`, because a preempted task can resume on another CPU. Each CPU has its own GDT, TSS and fatal-exception stacks; the IDT is shared.
- **ACPI (1.6).** Table discovery from the RSDP through the XSDT or RSDT and a MADT parser (processors, I/O APICs, interrupt overrides). Pure byte-slice code with host tests. `acpi::table()` returns any table by signature.
- **Interrupt controllers (1.6).** Local APIC in x2APIC or xAPIC mode, inter-processor interrupts, I/O APIC routing. The legacy PICs are remapped and masked. Vector layout and dispatch in the `irq` module.
- **Clock and tick (1.6).** TSC and APIC timer calibrated against the PIT; `time::now()` (monotonic, TSC based) and a 250 Hz periodic tick on every CPU.
- **Kernel stacks (1.7).** 64 KiB stacks with a guard page in a dedicated kernel virtual area; freed stacks are cached and stay mapped.
- **SMP bring-up (1.7).** Real-mode trampoline at physical `0x8000` with temporary page tables; INIT/STARTUP sequence; each processor installs its own tables and per-CPU area and starts its tick.
- **CPU protections.** SMEP, SMAP and UMIP are enabled on every CPU that has them, in addition to write protection and no-execute.
- **Tooling.** `cargo xtask ... --cpu MODEL` selects the QEMU CPU model.
- **Tests.** Host tests for the ACPI parser; in-kernel tests for the clock and tick and for all CPUs being online.

#### 2026-11-14: milestones 1.1 to 1.5

First bootable state. Verified in QEMU under OVMF with TCG and KVM, in debug and release builds.

Added

- **Workspace and tooling (1.1).** Cargo workspace on stable Rust, edition 2024, `panic = "abort"`, no external crates. `cargo xtask build | run | test | audit`. The audit checks that only `kestrel-core` contains `unsafe`, that every unsafe block there carries a `SAFETY:` comment, and that the core stays under 20,000 code lines.
- **Boot protocol (1.2).** `kestrel-bootinfo`: the `BootInfo` structure and the memory-map format shared by the loader and the kernel.
- **UEFI loader (1.2).** `kestrel-boot`: loads `\kestrel\kernel.elf` (and an optional initrd and command line) from the EFI system partition, builds page tables with an identity map, a direct map of physical memory at `0xFFFF_8000_0000_0000` and the kernel image with per-segment permissions, exits boot services, converts the memory map, and jumps to the kernel.
- **Console and panic path (1.3).** 16550 serial console on COM1, the `kprint!`/`kprintln!`/`info!`/`warn!`/`error!` macros, a panic handler that prints and stops the machine, and result reporting through QEMU's `isa-debug-exit` device.
- **Descriptor tables and traps (1.4).** GDT with kernel and user segments, TSS with dedicated stacks for double fault, NMI and machine check, a 256-entry IDT, uniform entry stubs, `TrapFrame`, and a dispatcher that reports exceptions with a register dump.
- **Memory management (1.5).** Buddy frame allocator over a safe metadata array; a four-level page-table editor that is generic over table access; the kernel's own address space with text read-execute, read-only data read-only and data non-executable, write protection and global pages enabled; a boot heap behind `alloc`.
- **Synchronisation.** `SpinLock` that masks interrupts while held, and `Once`.
- **Kernel image.** `kestrel-kernel` with a boot-time self-test: boot information, breakpoint trap round trip, heap behaviour, and the kernel address-space layout.
- **Tests.** 14 host unit tests (buddy allocator, page tables, lock, once cell) and six in-kernel tests.
- **Documentation.** `DEVELOPERS_GUIDE.md` and this changelog.

Fixed

- The page-table host tests used unaligned heap boxes as stand-ins for frames, so the low address bits were lost in the entry mask. They now use page-aligned frames.
