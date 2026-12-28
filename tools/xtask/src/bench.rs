// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `cargo xtask bench`: Kestrel's virtio and NVMe drivers against
//! Linux's, by speed.
//!
//! The same QEMU machine as `cargo xtask difftrace` (and `cargo xtask
//! run`), the same Linux 7.3.5, the same initramfs: its `/init` runs each
//! test a few times and BusyBox's `dd` says how long each took. The disk
//! tests use direct I/O on the virtio disk and the NVMe disk, so that they time the block
//! layer and the driver rather than a cache; the network tests move data
//! over TCP to and from the host's server ([`crate::http`]). The best run
//! of each test counts. `KESTREL_BENCH_ONLY=TEXT` runs only the tests with
//! TEXT in their name, `KESTREL_BENCH_ROUNDS=N` each of them N times.
//! `--cmdline` adds words to Kestrel's command line.
//! The report goes to `target/bench/ARCH/report.txt`.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::difftrace::{PORT, boot, initramfs, linux_machine};
use crate::{IP_CONFIG, Options, Result};

/// How often each test runs.
const ROUNDS: usize = 3;

/// The disk's size, sparse on the host.
const DISK_BYTES: u64 = 512 << 20;

/// The tests: a name and the shell command, whose `dd` prints the time.
const TESTS: &[(&str, &str)] = &[
    (
        "disk read, 1 MiB direct",
        "dd if=/dev/vda of=/dev/null bs=1M count=256 iflag=direct",
    ),
    (
        "disk read, 4 KiB direct",
        "dd if=/dev/vda of=/dev/null bs=4k count=16384 iflag=direct",
    ),
    (
        "disk write, 1 MiB direct",
        "dd if=/dev/zero of=/dev/vda bs=1M count=256 oflag=direct conv=fsync",
    ),
    (
        "disk write, 4 KiB direct",
        "dd if=/dev/zero of=/dev/vda bs=4k count=16384 oflag=direct conv=fsync",
    ),
    (
        "NVMe read, 1 MiB direct",
        "dd if=/dev/nvme0n1 of=/dev/null bs=1M count=256 iflag=direct",
    ),
    (
        "NVMe read, 4 KiB direct",
        "dd if=/dev/nvme0n1 of=/dev/null bs=4k count=16384 iflag=direct",
    ),
    (
        "NVMe write, 1 MiB direct",
        "dd if=/dev/zero of=/dev/nvme0n1 bs=1M count=256 oflag=direct conv=fsync",
    ),
    (
        "NVMe write, 4 KiB direct",
        "dd if=/dev/zero of=/dev/nvme0n1 bs=4k count=16384 oflag=direct conv=fsync",
    ),
    (
        "TCP receive, 256 MiB",
        "wget -q -O - http://10.0.2.2:PORT/stream/256 | dd of=/dev/null bs=64k",
    ),
    (
        "TCP send, 256 MiB",
        "{ printf 'PUT /sink HTTP/1.1\\r\\nContent-Length: 268435456\\r\\n\\r\\n'; dd if=/dev/zero bs=1M count=256; } | nc 10.0.2.2 PORT >/dev/null",
    ),
];

/// The workload: every test with `only` in its name `rounds` times, each run
/// after a line that names it, and the machine switched off.
fn script(only: &str, rounds: usize) -> String {
    let mut script = String::from(
        "#!/bin/sh
mount -t proc proc /proc
mount -t sysfs sys /sys 2>/dev/null
mount -t devtmpfs dev /dev 2>/dev/null
echo BENCH-START
",
    );
    for round in 0..rounds {
        for (index, (name, command)) in TESTS.iter().enumerate() {
            if !name.contains(only) {
                continue;
            }
            let command = command.replace("PORT", &PORT.to_string());
            let _ = writeln!(script, "echo BENCH-TEST {index} {round}");
            let _ = writeln!(script, "{command}");
        }
    }
    script.push_str("echo BENCH-END\npoweroff -f\n");
    script
}

/// From a console: for each test, the best rate of its runs in bytes a
/// second, or `None` if no run printed one. `dd`'s last line says
/// `N bytes (...) copied, S seconds, ...`.
pub fn rates(console: &str) -> Vec<Option<f64>> {
    let mut best = vec![None::<f64>; TESTS.len()];
    let mut test = None;
    for line in console.lines() {
        if let Some(rest) = line.trim().strip_prefix("BENCH-TEST ") {
            test = rest
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|&n| n < TESTS.len());
            continue;
        }
        let Some(index) = test else { continue };
        let Some((bytes, rest)) = line.split_once(" bytes (") else {
            continue;
        };
        let Some(seconds) = rest
            .split_once("copied, ")
            .and_then(|(_, rest)| rest.split_once(" seconds"))
            .and_then(|(seconds, _)| seconds.trim().parse::<f64>().ok())
        else {
            continue;
        };
        let Ok(bytes) = bytes.trim().rsplit(' ').next().unwrap_or("").parse::<f64>() else {
            continue;
        };
        if seconds > 0.0 {
            let rate = bytes / seconds;
            best[index] = Some(best[index].map_or(rate, |b: f64| b.max(rate)));
        }
        test = None;
    }
    best
}

/// The report: a line for each test with both rates in MB/s and
/// Kestrel's as a share of Linux's.
pub fn report(heading: &str, linux: &[Option<f64>], kestrel: &[Option<f64>]) -> String {
    let mut text = format!("{heading}\n\n");
    let _ = writeln!(
        text,
        "{:<28} {:>10} {:>10} {:>8}",
        "test (MB/s, best of runs)", "Linux", "Kestrel", "ratio"
    );
    let rate = |r: Option<f64>| r.map_or("-".to_string(), |r| format!("{:.1}", r / 1e6));
    for (index, (name, _)) in TESTS.iter().enumerate() {
        let (l, k) = (linux[index], kestrel[index]);
        let ratio = match (l, k) {
            (Some(l), Some(k)) if l > 0.0 => format!("{:.2}", k / l),
            _ => "-".to_string(),
        };
        let _ = writeln!(
            text,
            "{name:<28} {:>10} {:>10} {ratio:>8}",
            rate(l),
            rate(k)
        );
    }
    text
}

/// A fresh sparse disk.
fn disk(path: &Path) -> Result<()> {
    let file = fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    file.set_len(DISK_BYTES)
        .map_err(|e| format!("{}: {e}", path.display()))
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
    let rounds = match std::env::var("KESTREL_BENCH_ROUNDS") {
        Ok(rounds) => rounds
            .parse()
            .map_err(|_| format!("KESTREL_BENCH_ROUNDS: not a number: {rounds}"))?,
        Err(_) => ROUNDS,
    };
    if !TESTS.iter().any(|(name, _)| name.contains(&only)) {
        return Err(format!("no benchmark has \"{only}\" in its name"));
    }
    initramfs(root, arch, &initrd, &script(&only, rounds))?;
    crate::http::serve_on(PORT)
        .map_err(|e| format!("the HTTP server cannot have port {PORT}: {e}"))?;
    let limit = Duration::from_secs(if options.kvm { 600 } else { 3600 });

    let linux_disk = dir.join("disk-linux.img");
    disk(&linux_disk)?;
    options.virtio_disk = Some(linux_disk);
    let linux_nvme = dir.join("nvme-linux.img");
    disk(&linux_nvme)?;
    options.nvme_disk = Some(linux_nvme);
    let boot_from = linux_machine(root, &dir, options, &initrd)?;
    let command = crate::qemu(options, &boot_from)?;
    println!("xtask: Linux {}: running the tests", crate::linux::VERSION);
    let linux = boot(
        command,
        &dir.join("linux.console"),
        limit,
        "BENCH-END",
        None,
    )?;

    let kestrel_disk = dir.join("disk-kestrel.img");
    disk(&kestrel_disk)?;
    options.virtio_disk = Some(kestrel_disk);
    let kestrel_nvme = dir.join("nvme-kestrel.img");
    disk(&kestrel_nvme)?;
    options.nvme_disk = Some(kestrel_nvme);
    options.initrd = Some(initrd);
    let words = options.cmdline.take().unwrap_or_default();
    options.cmdline = Some(format!("{IP_CONFIG} rdinit=/init {words}").trim().into());
    // Linux has no fault points either.
    options.features.clear();
    let boot_from = crate::build(options)?;
    let command = crate::qemu(options, &boot_from)?;
    println!("xtask: Kestrel: running the tests");
    let kestrel = boot(
        command,
        &dir.join("kestrel.console"),
        limit,
        "BENCH-END",
        None,
    )?;

    let heading = format!(
        "Linux {} and Kestrel ({}) on QEMU, {}, {} CPUs, {} MiB",
        crate::linux::VERSION,
        if options.release { "release" } else { "debug" },
        match (arch, options.kvm) {
            (crate::Arch::X86_64, true) => "x86 with KVM",
            (crate::Arch::X86_64, false) => "x86, emulated",
            (crate::Arch::Aarch64, _) => "arm64, emulated",
        },
        options.smp,
        options.memory_mib,
    );
    let text = report(&heading, &rates(&linux), &rates(&kestrel));
    let path = dir.join("report.txt");
    fs::write(&path, &text).map_err(|e| e.to_string())?;
    print!("{text}");
    println!("xtask: the report is {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_run_of_each_test_counts() {
        let console = "\
BENCH-TEST 0 0
256+0 records in
256+0 records out
268435456 bytes (256.0MB) copied, 0.500000 seconds, 512.0MB/s
BENCH-TEST 0 1
[    3.1] some kernel line
268435456 bytes (256.0MB) copied, 0.250000 seconds, 1.0GB/s
BENCH-TEST 1 0
dd: can't open '/dev/vda': No such device
BENCH-TEST 2 0
1000 bytes (1000B) copied, 0.001000 seconds, 1000.0KB/s
";
        let rates = rates(console);
        assert_eq!(rates.len(), TESTS.len());
        assert_eq!(rates[0], Some(268435456.0 / 0.25));
        assert_eq!(rates[1], None);
        assert_eq!(rates[2], Some(1e6));
        let mut kestrel = vec![None; TESTS.len()];
        (kestrel[0], kestrel[2]) = (Some(5e8), Some(2e6));
        let text = report("heading", &rates, &kestrel);
        assert!(text.contains("disk read, 1 MiB direct"));
        assert!(text.contains("1073.7      500.0     0.47"), "{text}");
        assert!(text.contains("1.0        2.0     2.00"), "{text}");
    }

    #[test]
    fn the_script_runs_every_test_every_round() {
        let script = script("", ROUNDS);
        assert_eq!(script.matches("BENCH-TEST ").count(), TESTS.len() * ROUNDS);
        assert!(!script.contains("PORT"));
        assert!(script.ends_with("poweroff -f\n"));
    }

    #[test]
    fn the_script_runs_the_tests_asked_for() {
        let script = script("NVMe read", 5);
        assert_eq!(script.matches("BENCH-TEST ").count(), 2 * 5);
        assert!(!script.contains("/dev/vda"));
    }
}
