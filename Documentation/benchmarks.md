<!-- SPDX-License-Identifier: GPL-2.0-only -->

<!-- Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com> -->

# Kestrel against Linux

The same programs, timed on Kestrel and on Linux 7.3.5 on the same virtual machine. Measured on 2026-12-30.

## In short

Geometric means of each group's tests. 1 is as fast as Linux, 2 twice as fast, 0.5 half as fast.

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

- **Linux is clearly faster at what programs ask of the kernel directly.** The simplest system call takes 239 ns instead of 54 ns, `stat` and `open` about five times as long. Only signals come close. With four processes at once the gap widens: `getppid` then takes 702 ns on Kestrel and 65 ns on Linux, so on Kestrel the processes get in each other's way.
- **Moving data between processes is Kestrel's weakest point.** Pipes and Unix sockets carry about a ninth of what they carry on Linux, TCP on loopback a seventeenth (489 MB/s against 8.17 GB/s). A message there and back takes 1.7 to 6 times as long.
- **Starting programs costs more.** `fork` alone takes 1.3 times as long, with `execve` 2.6 times, and `sh -c /bin/true` 11 times (1.43 ms against 130 µs).
- **Close to Linux:** mapping memory, reading and writing files in memory (about 0.8), and `fork` with four processes at once, where Kestrel is slightly ahead (1.12).
- **Disks and network depend on the IOMMU.** With one for both, which is how Kestrel always runs, Kestrel is ahead on most tests: 1.4 times as fast on disks, 1.7 times on the network. Linux without one is faster than Kestrel, 1.4 times on disks and 1.2 times on the network. [Why](#linux-without-an-iommu) is below.
- **The Intel network card is slower than on Linux**, also with an IOMMU for both: 0.85 when receiving, 0.63 when sending. Linux lets the card cut large pieces of data into segments and compute their checksums; Kestrel's driver does not use that yet, and hands over every segment by itself.
- **Kestrel starts sooner and needs less memory.** QEMU's start to the first program takes 3.1 s instead of 3.7 s, and 76 MiB are in use then instead of 90 MiB. Linux's `defconfig` has many more drivers built in, and the firmware's time counts for both.

## How it was measured

- **Computer:** AMD Ryzen 7 4800H (8 cores, 16 threads), Linux 7.3.6, QEMU 11.1.4 with KVM. A desktop session was running. During the main run files were copied for about a minute; an earlier set of runs, with one more of the 16 threads busy, gave the same picture.
- **Virtual machine, the same for both:** `q35`, 4 CPUs, 512 MiB of memory, a virtio disk, an NVMe disk, a virtio network card and, for its own tests, an Intel one, all behind an emulated Intel IOMMU.
- **Linux:** 7.3.5 as it configures itself (`defconfig`), with the drivers the machine needs built in, and the IOMMU's strict mode, which is how Kestrel uses it. Mitigations for speculative execution are off (`mitigations=off`), because Kestrel has none. That is in Linux's favour.
- **Kestrel:** the release build with its default configuration for `q35`. Drivers run in isolation domains, as they always do.
- **Programs:** `usr/bench`, a small program that uses system calls directly, and BusyBox's `dd` for disks and network. Both kernels run the same binaries from the same initramfs.
- **Repetitions:** each kernel starts 5 times (3 times for the runs without an IOMMU), in turn, and the order alternates. In each start `usr/bench` measures every test 11 times for at least 20 ms, and every `dd` runs 3 times. The tables have the median, and the lowest and highest result.
- **The Intel card** was added and measured later on the same day, on its own, in the same way. Both kernels had a second network card then, which the other tests did not have. A mistake in Kestrel's TCP that was found on the way was fixed before (it could make a transfer several times slower); the other network results are from before the fix, and a shorter run after it gave the same picture.
- **Control:** a loop of arithmetic that no kernel is involved in. It has to come out the same on both.

## What the numbers do not say

- They are from a virtual machine. An emulated IOMMU is much slower than a real one, and an emulated disk is as fast as the host's page cache.
- x86-64 only. AArch64 is emulated on this computer, so times there would say more about QEMU than about the kernels.
- These are small tests of single operations, not applications. An application that mostly computes runs equally fast on both.
- Linux does more in some of these paths, such as accounting, security hooks and tracing points, and has had decades of tuning. Kestrel checks more in others, as it is written in safe Rust.
- Results of the disks vary a lot from run to run; look at the ranges, not only at the medians.

## Full results

### Control

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| Arithmetic, 1000 steps (no kernel involved) | 1.44 µs (1.43 to 1.58) | 1.42 µs (1.42 to 1.71) | 1.01 |

### System calls and signals

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| `getppid` | 54.1 ns (51.4 to 59.1) | 239 ns (236 to 252) | 0.23 |
| `read` of 1 byte, `/dev/zero` | 80.5 ns (78.0 to 89.0) | 301 ns (290 to 323) | 0.27 |
| `write` of 1 byte, `/dev/null` | 68.0 ns (65.8 to 76.0) | 199 ns (192 to 210) | 0.34 |
| `stat` | 312 ns (298 to 339) | 1.77 µs (1.71 to 1.86) | 0.18 |
| `open` and `close` | 517 ns (491 to 557) | 2.73 µs (2.63 to 2.86) | 0.19 |
| Signal sent and handled | 831 ns (808 to 921) | 1.05 µs (1.01 to 1.13) | 0.79 |

### Processes

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| `fork`, exit, `wait` | 18.8 µs (18.6 to 25.2) | 24.4 µs (22.5 to 27.3) | 0.77 |
| `fork`, `execve`, exit, `wait` | 43.8 µs (42.6 to 56.4) | 115 µs (113 to 128) | 0.38 |
| `sh -c /bin/true` | 130 µs (124 to 143) | 1.43 ms (1.37 to 1.57) | 0.09 |

### Memory

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| `mmap` and `munmap` of 1 MiB, untouched | 1.10 µs (1.07 to 1.14) | 1.13 µs (1.09 to 1.19) | 0.97 |
| First write to a page | 805 ns (791 to 823) | 1.14 µs (1.11 to 1.20) | 0.70 |

### Between processes

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| Pipe, there and back, same CPU | 2.14 µs (2.03 to 2.26) | 13.0 µs (12.8 to 13.3) | 0.16 |
| Pipe, there and back, other CPU | 6.28 µs (5.88 to 6.92) | 15.9 µs (15.8 to 17.7) | 0.39 |
| Unix socket, there and back, other CPU | 7.04 µs (6.55 to 7.46) | 16.2 µs (16.2 to 17.2) | 0.43 |
| TCP on loopback, there and back, other CPU | 10.9 µs (10.6 to 12.5) | 18.5 µs (18.5 to 18.9) | 0.59 |
| Pipe, 64 KiB at a time | 5.96 GB/s (5.70 to 6.16) | 653 MB/s (634 to 700) | 0.11 |
| Unix socket, 64 KiB at a time | 8.91 GB/s (8.56 to 9.17) | 1.11 GB/s (1.03 to 1.19) | 0.12 |
| TCP on loopback, 64 KiB at a time | 8.17 GB/s (7.41 to 8.55) | 489 MB/s (440 to 509) | 0.06 |

### Files in memory (tmpfs)

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| Create and remove a file | 2.36 µs (2.30 to 2.52) | 4.16 µs (4.07 to 4.71) | 0.57 |
| Write, 64 KiB at a time | 7.75 GB/s (7.21 to 7.77) | 6.25 GB/s (6.07 to 6.55) | 0.81 |
| Read, 64 KiB at a time | 11.3 GB/s (10.9 to 11.4) | 9.01 GB/s (8.48 to 9.06) | 0.79 |

### Four processes at once, one per CPU

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| `getppid` | 64.8 ns (61.1 to 67.8) | 702 ns (693 to 928) | 0.09 |
| `fork`, exit, `wait` | 33.3 µs (31.7 to 36.3) | 29.6 µs (28.6 to 34.7) | 1.12 |
| First write to a page | 1.61 µs (1.53 to 1.87) | 2.04 µs (1.97 to 2.08) | 0.79 |
| Create and remove a file | 6.66 µs (6.06 to 8.94) | 21.9 µs (18.9 to 22.2) | 0.30 |

### Disks, direct I/O

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| virtio disk, read, 1 MiB at a time | 700 MB/s (250 to 1305) | 2.41 GB/s (1.79 to 2.83) | 3.44 |
| virtio disk, read, 4 KiB at a time | 27.6 MB/s (25.6 to 32.5) | 51.0 MB/s (49.6 to 59.3) | 1.85 |
| virtio disk, write, 1 MiB at a time | 223 MB/s (149 to 325) | 270 MB/s (107 to 300) | 1.21 |
| virtio disk, write, 4 KiB at a time | 24.2 MB/s (19.9 to 27.9) | 42.9 MB/s (27.3 to 47.6) | 1.77 |
| NVMe, read, 1 MiB at a time | 2.18 GB/s (1.58 to 2.62) | 2.23 GB/s (1.26 to 2.93) | 1.03 |
| NVMe, read, 4 KiB at a time | 29.8 MB/s (28.5 to 32.9) | 32.8 MB/s (31.2 to 34.3) | 1.10 |
| NVMe, write, 1 MiB at a time | 313 MB/s (112 to 359) | 285 MB/s (98.7 to 405) | 0.91 |
| NVMe, write, 4 KiB at a time | 26.0 MB/s (22.4 to 28.1) | 29.0 MB/s (24.0 to 30.0) | 1.12 |

### Network (virtio), TCP to and from the host

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| Receive, 256 MiB | 191 MB/s (164 to 207) | 272 MB/s (245 to 289) | 1.43 |
| Send, 256 MiB | 46.3 MB/s (41.2 to 49.1) | 96.0 MB/s (90.5 to 100) | 2.07 |

### Network (Intel 82574), TCP to and from the host

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| Receive, 128 MiB | 60.3 MB/s (58.2 to 63.4) | 51.0 MB/s (49.9 to 52.8) | 0.85 |
| Send, 128 MiB | 37.7 MB/s (36.4 to 40.2) | 23.7 MB/s (23.4 to 24.5) | 0.63 |

### Start-up and memory

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| QEMU's start to the first program | 3.69 s (3.57 to 4.15) | 3.12 s (3.06 to 3.22) | 1.18 |
| Memory in use when it runs | 90.0 MiB (86.4 to 95.1) | 75.5 MiB (75.5 to 75.5) | 1.19 |

## Linux without an IOMMU

With the IOMMU on, Linux maps memory in it for every request and removes the mapping afterwards. Each time costs an exit to QEMU. Kestrel keeps its drivers' buffers mapped, and maps anew only for large direct transfers, which go straight to the program's pages; that is why it is ahead above. Without an IOMMU (`intel_iommu=off`) Linux saves that work, and devices can reach all of its memory. Kestrel always uses the IOMMU, as that is what confines its drivers' devices, so its side is the same as above, measured again.

### Disks, direct I/O, Linux without an IOMMU

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| virtio disk, read, 1 MiB at a time | 4.90 GB/s (2.08 to 6.14) | 1.74 GB/s (1.31 to 2.63) | 0.35 |
| virtio disk, read, 4 KiB at a time | 70.2 MB/s (69.2 to 72.0) | 53.1 MB/s (50.5 to 57.2) | 0.76 |
| virtio disk, write, 1 MiB at a time | 295 MB/s (92.4 to 362) | 287 MB/s (80.5 to 351) | 0.97 |
| virtio disk, write, 4 KiB at a time | 60.4 MB/s (45.2 to 63.2) | 45.8 MB/s (39.8 to 47.7) | 0.76 |
| NVMe, read, 1 MiB at a time | 5.05 GB/s (2.88 to 5.46) | 2.15 GB/s (1.71 to 2.81) | 0.43 |
| NVMe, read, 4 KiB at a time | 35.9 MB/s (35.5 to 36.5) | 32.6 MB/s (32.4 to 33.7) | 0.91 |
| NVMe, write, 1 MiB at a time | 339 MB/s (114 to 369) | 302 MB/s (87.7 to 390) | 0.89 |
| NVMe, write, 4 KiB at a time | 31.9 MB/s (27.6 to 32.5) | 29.5 MB/s (24.6 to 30.8) | 0.92 |

### Network (virtio), TCP to and from the host, Linux without an IOMMU

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| Receive, 256 MiB | 371 MB/s (357 to 425) | 282 MB/s (254 to 290) | 0.76 |
| Send, 256 MiB | 106 MB/s (103 to 111) | 101 MB/s (98.8 to 107) | 0.95 |

### Network (Intel 82574), TCP to and from the host, Linux without an IOMMU

| Test | Linux | Kestrel | Kestrel / Linux |
| --- | --- | --- | --- |
| Receive, 128 MiB | 163 MB/s (73.6 to 168) | 51.3 MB/s (49.9 to 51.7) | 0.32 |
| Send, 128 MiB | 63.3 MB/s (54.2 to 82.1) | 23.8 MB/s (23.0 to 24.4) | 0.38 |

## Run it yourself

```
cargo xtask bench --arch x86 --kvm --release
```

It downloads and builds Linux the first time, takes about 12 minutes after that, and writes `target/bench/x86/report.md`. Leave the computer alone meanwhile. For the runs without an IOMMU:

```
KESTREL_BENCH_BOOTS=3 KESTREL_BENCH_LINUX_CMDLINE=intel_iommu=off cargo xtask bench --arch x86 --kvm --release
```

`DEVELOPERS_GUIDE.md` has the other settings, and says how to add a test.
