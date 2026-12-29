// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `cargo xtask bench`: Kestrel against Linux, by speed.
//!
//! Both kernels start in turn on the same QEMU machine as `cargo xtask
//! run`, with the same initramfs. Its `/init` runs a program that times
//! what the kernel does for programs (`usr/bench`), and then BusyBox's `dd`
//! on the virtio disk, the NVMe disk and a TCP connection to the host's
//! server ([`crate::http`]). The disk tests use direct I/O, so that they
//! time the block layer and the driver rather than a cache. Linux is built
//! from its `defconfig` ([`Flavor::Bench`]).
//!
//! A result is the median over all runs, with the lowest and the highest.
//! `KESTREL_BENCH_BOOTS=N` starts each kernel N times,
//! `KESTREL_BENCH_ROUNDS=N` runs `dd` N times in each, and
//! `KESTREL_BENCH_ONLY=TEXT` runs only the tests with TEXT in their name.
//! `--cmdline` adds words to Kestrel's command line.
//! `KESTREL_BENCH_LINUX=tinyconfig` takes the small Linux of `cargo xtask
//! difftrace` instead, to see what Linux's configuration does to a result,
//! and `KESTREL_BENCH_LINUX_CMDLINE` adds words to its command line.
//! The report, in Markdown, goes to `target/bench/ARCH/report.md`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{fs, thread};

use crate::difftrace::{PORT, boot, initramfs, linux_machine};
use crate::linux::Flavor;
use crate::{IP_CONFIG, Options, Result};

/// How often each kernel starts, and how often each `dd` runs in each.
const BOOTS: usize = 5;
const ROUNDS: usize = 3;

/// The disks' size, sparse on the host.
const DISK_BYTES: u64 = 512 << 20;

/// The tests by what they are about: a heading, and each test's name in the
/// results and in the report.
const GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "Control",
        &[("cpu-loop", "Arithmetic, 1000 steps (no kernel involved)")],
    ),
    (
        "System calls and signals",
        &[
            ("syscall-null", "`getppid`"),
            ("syscall-read", "`read` of 1 byte, `/dev/zero`"),
            ("syscall-write", "`write` of 1 byte, `/dev/null`"),
            ("syscall-stat", "`stat`"),
            ("syscall-open-close", "`open` and `close`"),
            ("signal", "Signal sent and handled"),
        ],
    ),
    (
        "Processes",
        &[
            ("process-fork", "`fork`, exit, `wait`"),
            ("process-exec", "`fork`, `execve`, exit, `wait`"),
            ("process-shell", "`sh -c /bin/true`"),
        ],
    ),
    (
        "Memory",
        &[
            ("memory-map", "`mmap` and `munmap` of 1 MiB, untouched"),
            ("memory-fault", "First write to a page"),
        ],
    ),
    (
        "Between processes",
        &[
            ("pipe-same-cpu", "Pipe, there and back, same CPU"),
            ("pipe-other-cpu", "Pipe, there and back, other CPU"),
            ("unix-other-cpu", "Unix socket, there and back, other CPU"),
            (
                "tcp-other-cpu",
                "TCP on loopback, there and back, other CPU",
            ),
            ("pipe-stream", "Pipe, 64 KiB at a time"),
            ("unix-stream", "Unix socket, 64 KiB at a time"),
            ("tcp-stream", "TCP on loopback, 64 KiB at a time"),
        ],
    ),
    (
        "Files in memory (tmpfs)",
        &[
            ("file-create", "Create and remove a file"),
            ("file-write", "Write, 64 KiB at a time"),
            ("file-read", "Read, 64 KiB at a time"),
        ],
    ),
    (
        "Four processes at once, one per CPU",
        &[
            ("parallel-syscall", "`getppid`"),
            ("parallel-fork", "`fork`, exit, `wait`"),
            ("parallel-fault", "First write to a page"),
            ("parallel-create", "Create and remove a file"),
        ],
    ),
    (
        "Disks, direct I/O",
        &[
            ("virtio-read-1m", "virtio disk, read, 1 MiB at a time"),
            ("virtio-read-4k", "virtio disk, read, 4 KiB at a time"),
            ("virtio-write-1m", "virtio disk, write, 1 MiB at a time"),
            ("virtio-write-4k", "virtio disk, write, 4 KiB at a time"),
            ("nvme-read-1m", "NVMe, read, 1 MiB at a time"),
            ("nvme-read-4k", "NVMe, read, 4 KiB at a time"),
            ("nvme-write-1m", "NVMe, write, 1 MiB at a time"),
            ("nvme-write-4k", "NVMe, write, 4 KiB at a time"),
        ],
    ),
    (
        "Network (virtio), TCP to and from the host",
        &[
            ("net-receive", "Receive, 256 MiB"),
            ("net-send", "Send, 256 MiB"),
        ],
    ),
    (
        "Network (Intel 82574), TCP to and from the host",
        &[
            ("e1000e-receive", "Receive, 128 MiB"),
            ("e1000e-send", "Send, 128 MiB"),
        ],
    ),
    (
        "Start-up and memory",
        &[
            ("start", "QEMU's start to the first program"),
            ("memory-used", "Memory in use when it runs"),
        ],
    ),
];

/// The tests that are `dd`, whose last line says how long it took.
const DD_TESTS: &[(&str, &str)] = &[
    (
        "virtio-read-1m",
        "dd if=/dev/vda of=/dev/null bs=1M count=256 iflag=direct",
    ),
    (
        "virtio-read-4k",
        "dd if=/dev/vda of=/dev/null bs=4k count=16384 iflag=direct",
    ),
    (
        "virtio-write-1m",
        "dd if=/dev/zero of=/dev/vda bs=1M count=256 oflag=direct conv=fsync",
    ),
    (
        "virtio-write-4k",
        "dd if=/dev/zero of=/dev/vda bs=4k count=16384 oflag=direct conv=fsync",
    ),
    (
        "nvme-read-1m",
        "dd if=/dev/nvme0n1 of=/dev/null bs=1M count=256 iflag=direct",
    ),
    (
        "nvme-read-4k",
        "dd if=/dev/nvme0n1 of=/dev/null bs=4k count=16384 iflag=direct",
    ),
    (
        "nvme-write-1m",
        "dd if=/dev/zero of=/dev/nvme0n1 bs=1M count=256 oflag=direct conv=fsync",
    ),
    (
        "nvme-write-4k",
        "dd if=/dev/zero of=/dev/nvme0n1 bs=4k count=16384 oflag=direct conv=fsync",
    ),
    (
        "net-receive",
        "wget -q -O - http://10.0.2.2:PORT/stream/256 | dd of=/dev/null bs=64k",
    ),
    (
        "net-send",
        "{ printf 'PUT /sink HTTP/1.1\\r\\nContent-Length: 268435456\\r\\n\\r\\n'; dd if=/dev/zero bs=1M count=256; } | nc 10.0.2.2 PORT >/dev/null",
    ),
    (
        "e1000e-receive",
        "wget -q -O - http://10.0.3.2:PORT/stream/128 | dd of=/dev/null bs=64k",
    ),
    (
        "e1000e-send",
        "{ printf 'PUT /sink HTTP/1.1\\r\\nContent-Length: 134217728\\r\\n\\r\\n'; dd if=/dev/zero bs=1M count=128; } | nc 10.0.3.2 PORT >/dev/null",
    ),
];

/// What a number means.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Unit {
    /// Nanoseconds; less is better.
    Time,
    /// Bytes a second; more is better.
    Rate,
    /// Bytes; less is better.
    Size,
}

/// The values of each test, by its name.
type Results = BTreeMap<String, (Unit, Vec<f64>)>;

/// The workload: the program that times system calls, then every `dd` with
/// `only` in its name `rounds` times, each after a line that names it, and
/// the machine switched off.
fn script(only: &str, rounds: usize) -> String {
    let mut script = format!(
        "#!/bin/sh
echo BENCH-START
mount -t proc proc /proc
mount -t sysfs sys /sys 2>/dev/null
mount -t devtmpfs dev /dev 2>/dev/null
grep MemFree /proc/meminfo
mount -t tmpfs tmp /tmp
ifconfig lo 127.0.0.1 up 2>/dev/null
/usr/test/bench {only}
# The first reads are slower, whoever makes them.
for disk in vda nvme0n1; do dd if=/dev/$disk of=/dev/null bs=1M iflag=direct 2>/dev/null; done
# The Intel card, whichever name it has.
card=$(ifconfig -a | grep 'HWaddr 52:54:00:12:34:58' | cut -d' ' -f1)
ifconfig $card 10.0.3.15 netmask 255.255.255.0 up
for n in $(seq 100); do ifconfig $card | grep -q 'UP .*RUNNING' && break; usleep 50000; done
"
    );
    for _ in 0..rounds {
        for (name, command) in DD_TESTS.iter().filter(|(name, _)| name.contains(only)) {
            let command = command.replace("PORT", &PORT.to_string());
            let _ = writeln!(script, "echo BENCH-TEST {name}\n{command}");
        }
    }
    script.push_str("echo BENCH-END\npoweroff -f\n");
    script
}

/// The bytes a second of `dd`'s last line, `N bytes (...) copied, S
/// seconds, ...`.
fn dd_rate(line: &str) -> Option<f64> {
    let (bytes, rest) = line.split_once(" bytes (")?;
    let (seconds, _) = rest.split_once("copied, ")?.1.split_once(" seconds")?;
    let seconds: f64 = seconds.trim().parse().ok()?;
    let bytes: f64 = bytes.trim().rsplit(' ').next()?.parse().ok()?;
    (seconds > 0.0).then_some(bytes / seconds)
}

/// The median of `UBENCH NAME BYTES MEDIAN MIN MAX` (see `usr/bench`).
fn program_result(line: &str) -> Option<(&str, Unit, f64)> {
    let mut words = line.strip_prefix("UBENCH ")?.split(' ');
    let name = words.next()?;
    let bytes: f64 = words.next()?.parse().ok()?;
    let picoseconds: f64 = words.next()?.parse().ok()?;
    // A line that something ran into has another number of words.
    if words.count() != 2 || picoseconds <= 0.0 {
        return None;
    }
    Some(if bytes > 0.0 {
        (name, Unit::Rate, bytes / picoseconds * 1e12)
    } else {
        (name, Unit::Time, picoseconds / 1e3)
    })
}

/// Add what a console says to `results`; the machine has `memory_mib`.
pub fn collect(console: &str, memory_mib: u32, results: &mut Results) {
    let mut add = |name: &str, unit, value| {
        results
            .entry(name.into())
            .or_insert((unit, Vec::new()))
            .1
            .push(value);
    };
    let mut test = None;
    for line in console.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix("BENCH-TEST ") {
            test = Some(name);
        } else if let Some((name, unit, value)) = program_result(line) {
            add(name, unit, value);
        } else if let (Some(name), Some(rate)) = (test, dd_rate(line)) {
            add(name, Unit::Rate, rate);
            test = None;
        } else if let Some(free) = line
            .strip_prefix("MemFree:")
            .and_then(|rest| rest.trim().strip_suffix(" kB"))
            .and_then(|kib| kib.parse::<f64>().ok())
        {
            let all = f64::from(memory_mib) * 1024.0;
            add("memory-used", Unit::Size, (all - free) * 1024.0);
        }
    }
}

fn median(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    match sorted.len() {
        0 => None,
        n if n % 2 == 1 => Some(sorted[middle]),
        _ => Some((sorted[middle - 1] + sorted[middle]) / 2.0),
    }
}

/// Three digits that count, for a reader.
fn digits(value: f64) -> String {
    match value {
        v if v >= 100.0 => format!("{v:.0}"),
        v if v >= 10.0 => format!("{v:.1}"),
        v => format!("{v:.2}"),
    }
}

/// `MEDIAN (LOWEST to HIGHEST) UNIT`.
fn cell(unit: Unit, values: &[f64]) -> String {
    let Some(median) = median(values) else {
        return "-".into();
    };
    let (scale, name) = match unit {
        Unit::Time if median >= 1e9 => (1e9, "s"),
        Unit::Time if median >= 1e6 => (1e6, "ms"),
        Unit::Time if median >= 1e3 => (1e3, "µs"),
        Unit::Time => (1.0, "ns"),
        Unit::Rate if median >= 1e9 => (1e9, "GB/s"),
        Unit::Rate => (1e6, "MB/s"),
        Unit::Size => (f64::from(1 << 20), "MiB"),
    };
    let lowest = values.iter().copied().fold(f64::INFINITY, f64::min);
    let highest = values.iter().copied().fold(0.0, f64::max);
    format!(
        "{} {name} ({} to {})",
        digits(median / scale),
        digits(lowest / scale),
        digits(highest / scale)
    )
}

/// How many times as good as Linux Kestrel is: above 1, it is better.
fn ratio(linux: &(Unit, Vec<f64>), kestrel: &(Unit, Vec<f64>)) -> Option<f64> {
    let (l, k) = (median(&linux.1)?, median(&kestrel.1)?);
    Some(match linux.0 {
        Unit::Rate => k / l,
        Unit::Time | Unit::Size => l / k,
    })
}

/// The report: a table for each group of tests, and the groups' geometric
/// means.
pub fn report(heading: &str, linux: &Results, kestrel: &Results) -> String {
    let none = (Unit::Time, Vec::new());
    let mut tables = String::new();
    let mut means = String::new();
    for (group, tests) in GROUPS {
        let mut logs = Vec::new();
        let mut rows = String::new();
        for (name, label) in *tests {
            let (l, k) = (
                linux.get(*name).unwrap_or(&none),
                kestrel.get(*name).unwrap_or(&none),
            );
            if l.1.is_empty() && k.1.is_empty() {
                continue;
            }
            let ratio = ratio(l, k);
            logs.extend(ratio.map(f64::ln));
            let _ = writeln!(
                rows,
                "| {label} | {} | {} | {} |",
                cell(l.0, &l.1),
                cell(k.0, &k.1),
                ratio.map_or("-".into(), |r| format!("{r:.2}"))
            );
        }
        if rows.is_empty() {
            continue;
        }
        let _ = write!(
            tables,
            "\n### {group}\n\n| Test | Linux | Kestrel | Kestrel / Linux |\n| --- | --- | --- | --- |\n{rows}"
        );
        if !logs.is_empty() {
            let mean = (logs.iter().sum::<f64>() / logs.len() as f64).exp();
            let _ = writeln!(means, "| {group} | {mean:.2} |");
        }
    }
    format!(
        "{heading}\n\nMedian (lowest to highest). Kestrel / Linux is how many times as fast, or as small, Kestrel is: above 1, Kestrel is better.\n\n| Group | Kestrel / Linux, geometric mean |\n| --- | --- |\n{means}{tables}"
    )
}

/// A fresh sparse disk.
fn disk(path: &Path) -> Result<PathBuf> {
    let file = fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    file.set_len(DISK_BYTES)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path.to_path_buf())
}

/// Start the kernel in `boot_from` once and add its results.
fn measure(
    dir: &Path,
    name: &str,
    options: &mut Options,
    boot_from: &Path,
    results: &mut Results,
) -> Result<()> {
    // Fresh ones each time: the first write to a block of a sparse file is
    // slower than the next.
    options.virtio_disk = Some(disk(&dir.join(format!("disk-{name}.img")))?);
    options.nvme_disk = Some(disk(&dir.join(format!("nvme-{name}.img")))?);
    let command = crate::qemu(options, boot_from)?;
    let console = dir.join(format!("{name}.console"));
    let _ = fs::remove_file(&console);
    let limit = Duration::from_secs(if options.kvm { 300 } else { 3600 });
    let done = AtomicBool::new(false);
    let start = Instant::now();
    let (text, started) = thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                if fs::read_to_string(&console).is_ok_and(|text| text.contains("BENCH-START")) {
                    return Some(start.elapsed());
                }
                thread::sleep(Duration::from_millis(5));
            }
            None
        });
        let text = boot(command, &console, limit, "BENCH-END", None);
        done.store(true, Ordering::Relaxed);
        (text, watcher.join().ok().flatten())
    });
    collect(&text?, options.memory_mib, results);
    if let Some(started) = started {
        results
            .entry("start".into())
            .or_insert((Unit::Time, Vec::new()))
            .1
            .push(started.as_nanos() as f64);
    }
    Ok(())
}

/// A number from the environment.
fn setting(name: &str, default: usize) -> Result<usize> {
    match std::env::var(name) {
        Ok(text) => match text.parse() {
            Ok(number) if number > 0 => Ok(number),
            _ => Err(format!("{name}: not a number above 0: {text}")),
        },
        Err(_) => Ok(default),
    }
}

/// `cargo xtask bench`: run the tests on both kernels and compare.
/// `--cmdline` adds to Kestrel's command line (`driver_domains=off`, to see
/// what the domains cost).
pub fn run(root: &Path, options: &mut Options) -> Result<()> {
    options.require_emulated("bench")?;
    let arch = options.arch;
    let dir = root.join("target/bench").join(arch.dir());
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let initrd = dir.join("initramfs.cpio");
    let only = std::env::var("KESTREL_BENCH_ONLY").unwrap_or_default();
    let rounds = setting("KESTREL_BENCH_ROUNDS", ROUNDS)?;
    let boots = setting("KESTREL_BENCH_BOOTS", BOOTS)?;
    let flavor = match std::env::var("KESTREL_BENCH_LINUX").as_deref() {
        Err(_) | Ok("defconfig") => Flavor::Bench,
        Ok("tinyconfig") => Flavor::Trace,
        Ok(other) => {
            return Err(format!(
                "KESTREL_BENCH_LINUX: defconfig or tinyconfig, not {other}"
            ));
        }
    };
    if !GROUPS
        .iter()
        .any(|(_, tests)| tests.iter().any(|(name, _)| name.contains(&only)))
    {
        return Err(format!("no benchmark has \"{only}\" in its name"));
    }
    initramfs(root, arch, &initrd, &script(&only, rounds))?;
    crate::http::serve_on(PORT)
        .map_err(|e| format!("the HTTP server cannot have port {PORT}: {e}"))?;

    let words = options.cmdline.take().unwrap_or_default();
    let mut linux_options = options.clone();
    linux_options.cmdline = std::env::var("KESTREL_BENCH_LINUX_CMDLINE").ok();
    let linux_words = linux_options.cmdline.clone().unwrap_or_default();
    let linux_image = linux_machine(root, &dir, &mut linux_options, &initrd, flavor)?;
    options.initrd = Some(initrd);
    options.cmdline = Some(format!("{IP_CONFIG} rdinit=/init {words}").trim().into());
    // Linux has no fault points either.
    options.features.clear();
    let kestrel_image = crate::build(options)?;

    let (mut linux, mut kestrel) = (Results::new(), Results::new());
    for turn in 1..=boots {
        // In turn, and each first as often as the other, so that what else
        // the host does meets both.
        for linux_now in [turn % 2 == 1, turn % 2 == 0] {
            if linux_now {
                println!(
                    "xtask: run {turn} of {boots}: Linux {}",
                    crate::linux::VERSION
                );
                measure(&dir, "linux", &mut linux_options, &linux_image, &mut linux)?;
            } else {
                println!("xtask: run {turn} of {boots}: Kestrel");
                measure(&dir, "kestrel", options, &kestrel_image, &mut kestrel)?;
            }
        }
    }

    let heading = format!(
        "Linux {} (`{}`{}) and Kestrel ({}) on QEMU, {}, {} CPUs, {} MiB of memory; {boots} starts of each kernel in turn.",
        crate::linux::VERSION,
        flavor.base(),
        if linux_words.is_empty() {
            String::new()
        } else {
            format!(", `{linux_words}`")
        },
        if options.release { "release" } else { "debug" },
        match (arch, options.kvm) {
            (crate::Arch::X86_64, true) => "x86 with KVM",
            (crate::Arch::X86_64, false) => "x86, emulated",
            (crate::Arch::Aarch64, _) => "arm64, emulated",
        },
        options.smp,
        options.memory_mib,
    );
    let text = report(&heading, &linux, &kestrel);
    let path = dir.join("report.md");
    fs::write(&path, &text).map_err(|e| e.to_string())?;
    print!("{text}");
    println!("xtask: the report is {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONSOLE: &str = "\
BENCH-START
MemFree:          409600 kB
UBENCH syscall-null 0 200000 190000 260000
UBENCH pipe-stream 65536 32768000 1 2
UBENCH syscall-read 0 2000[    3.1] some kernel line
BENCH-TEST virtio-read-1m
256+0 records in
256+0 records out
268435456 bytes (256.0MB) copied, 0.500000 seconds, 512.0MB/s
BENCH-TEST virtio-read-1m
[    3.1] some kernel line
268435456 bytes (256.0MB) copied, 0.250000 seconds, 1.0GB/s
BENCH-TEST virtio-read-4k
dd: can't open '/dev/vda': No such device
BENCH-TEST net-send
1000 bytes (1000B) copied, 0.001000 seconds, 1000.0KB/s
";

    #[test]
    fn a_console_gives_its_results() {
        let mut results = Results::new();
        collect(CONSOLE, 512, &mut results);
        assert_eq!(results["syscall-null"], (Unit::Time, vec![200.0]));
        assert_eq!(results["pipe-stream"], (Unit::Rate, vec![2e9]));
        assert_eq!(
            results["virtio-read-1m"],
            (Unit::Rate, vec![536870912.0, 1073741824.0])
        );
        assert_eq!(results["net-send"], (Unit::Rate, vec![1e6]));
        assert_eq!(
            results["memory-used"],
            (Unit::Size, vec![f64::from(112 << 20)])
        );
        // Nothing for a line another one ran into, or a test that failed.
        assert_eq!(results.len(), 5);
    }

    #[test]
    fn the_report_says_who_is_faster() {
        let (mut linux, mut kestrel) = (Results::new(), Results::new());
        collect(CONSOLE, 512, &mut linux);
        linux.insert("syscall-stat".into(), (Unit::Time, vec![100.0]));
        kestrel.insert(
            "syscall-null".into(),
            (Unit::Time, vec![90.0, 110.0, 100.0]),
        );
        kestrel.insert("syscall-stat".into(), (Unit::Time, vec![200.0]));
        kestrel.insert("pipe-stream".into(), (Unit::Rate, vec![1e9]));
        let text = report("heading", &linux, &kestrel);
        assert!(
            text.contains("| `getppid` | 200 ns (200 to 200) | 100 ns (90.0 to 110) | 2.00 |"),
            "{text}"
        );
        assert!(
            text.contains("| 2.00 GB/s (2.00 to 2.00) | 1.00 GB/s (1.00 to 1.00) | 0.50 |"),
            "{text}"
        );
        // Twice as fast and half as fast are the same on average.
        assert!(
            text.contains("| System calls and signals | 1.00 |"),
            "{text}"
        );
        assert!(
            text.contains("| 1.00 MB/s (1.00 to 1.00) | - | - |"),
            "{text}"
        );
        assert!(!text.contains("### Processes"), "{text}");
    }

    #[test]
    fn the_median_is_in_the_middle() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 2.0, 3.0]), Some(2.5));
    }

    #[test]
    fn the_script_runs_every_test_every_round() {
        let text = script("", ROUNDS);
        assert_eq!(text.matches("BENCH-TEST ").count(), DD_TESTS.len() * ROUNDS);
        assert!(!text.contains("PORT"));
        assert!(text.ends_with("poweroff -f\n"));
        let text = script("nvme-read", 5);
        assert_eq!(text.matches("BENCH-TEST ").count(), 2 * 5);
        assert!(text.contains("/usr/test/bench nvme-read\n"));
        assert!(!text.contains("dd if=/dev/vda"));
    }

    #[test]
    fn every_dd_test_is_in_the_report() {
        for (name, _) in DD_TESTS {
            assert!(
                GROUPS
                    .iter()
                    .any(|(_, tests)| tests.iter().any(|(known, _)| known == name)),
                "{name}"
            );
        }
    }
}
