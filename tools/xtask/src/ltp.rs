// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `cargo xtask ltp`: the Linux Test Project's system call tests, run on
//! Kestrel, as a pass rate.
//!
//! LTP is C and is not part of Kestrel. One pinned release is downloaded,
//! checked against its published SHA-256, and built statically under
//! `target/ltp/<arch>/` (musl on x86-64, glibc on AArch64), for every
//! test directory of the system calls but those in [`EXCLUDED`]. What runs
//! is LTP's own list, `runtest/syscalls`: each entry a name and a command
//! (a program with its arguments), for the programs that were built; the
//! other programs are helpers that tests start. The programs go into the
//! initramfs under `/ltp/bin`, the list into `/ltp/tests`, and a script run
//! as `rdinit` runs each entry and prints its exit status. LTP's statuses:
//! 0 passed, 32 not applicable here (`TCONF`); anything else failed. The
//! tests are run in batches, a boot each, so that the machine needs
//! little memory however many there are.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::{Arch, Options, Result};

const VERSION: &str = "20240930";
const SHA256: &str = "3e9e806405aa602e2d21d221d885fd4914ff2da23eb8bba3d0f0f468bdf60238";

/// The directories of `testcases/kernel/syscalls` that are not built:
/// what Kestrel leaves out by design, the interfaces of other
/// architectures, and what would harm the run itself. Every other
/// directory counts towards the pass rate, whether Kestrel has its call
/// yet or not.
pub const EXCLUDED: &[(&str, &str)] = &[
    ("utils", "helpers, not tests"),
    (
        "init_module",
        "no loadable modules: the kernel is one image",
    ),
    ("finit_module", "no loadable modules"),
    ("delete_module", "no loadable modules"),
    ("swapon", "no swap"),
    ("swapoff", "no swap"),
    ("bpf", "no eBPF"),
    ("perf_event_open", "no perf events"),
    ("mbind", "NUMA memory policy: one memory node"),
    ("get_mempolicy", "NUMA memory policy"),
    ("set_mempolicy", "NUMA memory policy"),
    ("migrate_pages", "NUMA memory policy"),
    ("move_pages", "NUMA memory policy"),
    ("add_key", "no kernel keyrings"),
    ("keyctl", "no kernel keyrings"),
    ("request_key", "no kernel keyrings"),
    ("quotactl", "no disk quotas"),
    (
        "ioperm",
        "programs never reach I/O ports: devices belong to drivers",
    ),
    ("iopl", "programs never reach I/O ports"),
    ("modify_ldt", "32-bit x86 segments"),
    ("set_thread_area", "32-bit x86 thread storage"),
    ("cacheflush", "MIPS only"),
    ("switch", "PowerPC only"),
    ("reboot", "would restart the machine the tests run on"),
];

/// The suites to build: every directory of `syscalls` but the excluded.
fn suites(source: &Path) -> Result<Vec<String>> {
    let directory = source.join("testcases/kernel/syscalls");
    let mut suites: Vec<String> = fs::read_dir(&directory)
        .map_err(|e| format!("reading {}: {e}", directory.display()))?
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !EXCLUDED.iter().any(|(excluded, _)| excluded == name))
        .collect();
    suites.sort();
    Ok(suites)
}

/// LTP's exit status for "not applicable here".
const TCONF: i32 = 32;
/// What xtask records for a test during which the machine stopped
/// answering: a failure, listed apart.
const HUNG: i32 = 99;
/// What xtask records for a test during which the machine ended (the
/// kernel panicked, or QEMU stopped): a failure, listed apart.
const ENDED: i32 = 98;
/// No new output for this long: the machine is taken to have hung.
const QUIET: Duration = Duration::from_secs(300);

const FIRMWARE_STALL: &str = "the firmware did not start the kernel";

/// The entries of the current boot, or `None` for all of them.
static BATCH: Mutex<Option<Vec<Entry>>> = Mutex::new(None);
/// The programs that some entry runs: every other program is a helper.
static PROGRAMS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// One entry of `runtest/syscalls`: its name, and the command it runs.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Entry {
    pub name: String,
    pub command: String,
}

impl Entry {
    /// The program the command starts (after a `ulimit ...;` and the like,
    /// the last program of the line).
    fn program(&self) -> &str {
        let last = self.command.rsplit(';').next().unwrap_or(&self.command);
        last.split_whitespace().next().unwrap_or("")
    }
}

/// The entries of LTP's list whose program was built, in its order.
pub fn entries(root: &Path, arch: Arch, built: &[Test]) -> Result<Vec<Entry>> {
    let path = dir(root, arch).join("runtest");
    let text = fs::read_to_string(&path).map_err(|e| {
        format!(
            "reading {}: {e} (cargo xtask ltp-build copies it there)",
            path.display()
        )
    })?;
    let names: BTreeSet<&str> = built.iter().map(|(name, _)| name.as_str()).collect();
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once(char::is_whitespace))
        .map(|(name, command)| Entry {
            name: name.to_string(),
            command: command.trim().to_string(),
        })
        .filter(|entry| names.contains(entry.program()))
        .collect())
}

/// The list the runner reads: one entry a line, name then command.
pub fn tests_file() -> Option<Vec<u8>> {
    let batch = BATCH.lock().unwrap();
    let entries = batch.as_ref()?;
    let mut text = String::new();
    for entry in entries {
        text.push_str(&format!("{} {}\n", entry.name, entry.command));
    }
    Some(text.into_bytes())
}

/// About this much of tests goes into one boot.
const BATCH_BYTES: usize = 96 << 20;

/// Programs that tests start: those no entry runs. They go into every
/// batch.
fn is_helper(name: &str) -> bool {
    !PROGRAMS.lock().unwrap().contains(name)
}

/// Whether the initramfs of this boot carries program `name`.
pub fn in_batch(name: &str) -> bool {
    match &*BATCH.lock().unwrap() {
        None => true,
        Some(entries) => is_helper(name) || entries.iter().any(|entry| entry.program() == name),
    }
}

/// The test the next boot goes on after, for the initramfs.
static AFTER: Mutex<Option<String>> = Mutex::new(None);

pub fn after() -> Option<String> {
    AFTER.lock().unwrap().clone()
}

pub fn dir(root: &Path, arch: Arch) -> PathBuf {
    root.join("target/ltp").join(arch.dir())
}

/// A built test: its name and its executable.
pub type Test = (String, Vec<u8>);

/// The built tests for `arch`, by name, if `cargo xtask ltp` built them.
pub fn built(root: &Path, arch: Arch) -> Result<Option<Vec<Test>>> {
    let bin = dir(root, arch).join("bin");
    let Ok(entries) = fs::read_dir(&bin) else {
        return Ok(None);
    };
    let mut tests = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let data = fs::read(entry.path())
            .map_err(|e| format!("reading {}: {e}", entry.path().display()))?;
        tests.push((name, data));
    }
    tests.sort();
    Ok(Some(tests))
}

/// Whether `KESTREL_LTP_DEBUG=1` asks for where every thread is, 40 s into
/// each test.
pub fn debug() -> bool {
    std::env::var("KESTREL_LTP_DEBUG").is_ok_and(|value| value == "1")
}

/// Only the tests whose names match these shell patterns (separated by
/// spaces), from `KESTREL_LTP_ONLY` (for example `gettid* fchdir*`), or
/// all of them.
pub fn only() -> Option<String> {
    std::env::var("KESTREL_LTP_ONLY")
        .ok()
        .filter(|pattern| !pattern.is_empty())
}

/// The script `rdinit` runs: every entry of `/ltp/tests`, its status, and
/// the end of its output when it failed.
pub const RUNNER: &[u8] = b"#!/bin/sh
export TMPDIR=/tmp LTPROOT=/ltp PATH=/ltp/bin:/bin:/sbin:/usr/bin:/usr/sbin
# Tests that want a device of their own get the spare RAM disk, with tmpfs
# on it: the file systems Kestrel has are not made on devices yet.
export LTP_DEV=/dev/ram0 LTP_DEV_FS_TYPE=tmpfs
cd /tmp
pattern='*'
[ -f /ltp/only ] && read pattern < /ltp/only
# After a boot that hung, the next one goes on after the test that hung.
after=''
[ -f /ltp/after ] && read after < /ltp/after
# The patterns are names to match, not files to look for.
set -f
exec 3< /ltp/tests
while IFS= read -r line <&3; do
    name=${line%% *}
    command=${line#* }
    if [ -n \"$after\" ]; then
        [ \"$name\" = \"$after\" ] && after=''
        continue
    fi
    wanted=''
    for one in $pattern; do
        case $name in $one) wanted=1 ;; esac
    done
    [ -n \"$wanted\" ] || continue
    echo \"LTP-START $name\"
    # KESTREL_LTP_DEBUG: 40 s in, show where every thread is.
    if [ -f /ltp/debug ]; then
        ( sleep 40; for status in /proc/[0-9]*/status; do grep -E '^(Name|Pid|Kestrel)' $status | sed 's/^/LTP-DEBUG /'; done ) &
    fi
    # A plain command runs as it is; one with shell syntax (abort01's
    # ulimit -c 1024;abort01) through a shell, which leaves SIGQUIT and
    # SIGINT ignored in what it starts, so only then.
    case $command in
        *[\\;\\|\\&\\<\\>\\$]*) timeout 60 sh -c \"$command\" </dev/null >/tmp/ltp.out 2>&1 ;;
        *) timeout 60 $command </dev/null >/tmp/ltp.out 2>&1 ;;
    esac
    code=$?
    if [ $code -ne 0 ] && [ $code -ne 32 ]; then
        tail -n 30 /tmp/ltp.out | sed \"s/^/LTP-LOG $name: /\"
    fi
    echo \"LTP-RESULT $name $code\"
done
echo LTP-DONE
";

fn run_command(command: &mut Command) -> Result<()> {
    let shown = format!("{command:?}");
    let status = command
        .status()
        .map_err(|e| format!("cannot run {shown}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{shown} failed: {status}"))
    }
}

/// Download, check, unpack, configure and build the suites for `arch`.
pub fn build(root: &Path, arch: Arch) -> Result<()> {
    let base = root.join("target/ltp");
    fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    let tarball = base.join(format!("ltp-full-{VERSION}.tar.xz"));
    if !tarball.exists() {
        let url = format!(
            "https://github.com/linux-test-project/ltp/releases/download/{VERSION}/ltp-full-{VERSION}.tar.xz"
        );
        println!("xtask: downloading {url}");
        let partial = tarball.with_extension("part");
        run_command(
            Command::new("curl")
                .args(["-sSfL", "-o"])
                .arg(&partial)
                .arg(&url),
        )?;
        fs::rename(&partial, &tarball).map_err(|e| e.to_string())?;
    }
    let sum = Command::new("sha256sum")
        .arg(&tarball)
        .output()
        .map_err(|e| format!("cannot run sha256sum: {e}"))?;
    if String::from_utf8_lossy(&sum.stdout)
        .split_whitespace()
        .next()
        != Some(SHA256)
    {
        let _ = fs::remove_file(&tarball);
        return Err(format!(
            "{} does not have the published SHA-256; removed it",
            tarball.display()
        ));
    }
    // LTP builds in its tree: one tree per architecture.
    let out = dir(root, arch);
    let source = out.join(format!("ltp-full-{VERSION}"));
    if !source.exists() {
        fs::create_dir_all(&out).map_err(|e| e.to_string())?;
        run_command(
            Command::new("tar")
                .arg("-xJf")
                .arg(&tarball)
                .arg("-C")
                .arg(&out),
        )?;
    }
    if !source.join("include/config.h").exists() {
        let mut configure = Command::new("./configure");
        configure
            .current_dir(&source)
            .args(["LDFLAGS=-static", "--without-tirpc"]);
        match arch {
            Arch::X86_64 => configure.arg("CC=musl-gcc"),
            Arch::Aarch64 => {
                configure.args(["--host=aarch64-linux-gnu", "CC=aarch64-linux-gnu-gcc"])
            }
        };
        run_command(configure.stdout(Stdio::null()))?;
    }
    let jobs = std::thread::available_parallelism().map_or(4, |n| n.get());
    let make = |directory: &str| {
        let mut command = Command::new("make");
        command
            .current_dir(&source)
            .arg(format!("-j{jobs}"))
            .args(["-C", directory])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    };
    run_command(&mut make("lib"))?;
    let bin = out.join("bin");
    let _ = fs::remove_dir_all(&bin);
    fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
    let strip = match arch {
        Arch::X86_64 => "strip",
        Arch::Aarch64 => "aarch64-linux-gnu-strip",
    };
    let mut count = 0;
    for suite in &suites(&source)? {
        let directory = format!("testcases/kernel/syscalls/{suite}");
        if !source.join(&directory).exists() {
            continue;
        }
        if let Err(error) = run_command(&mut make(&directory)) {
            // A suite that does not build with this C library is left out.
            println!("xtask: ltp: {suite} did not build ({error})");
            continue;
        }
        // Some suites keep their tests a level down (ipc/shmget, ...).
        let mut places = subdirectories(&source.join(&directory));
        places.insert(0, source.join(&directory));
        for entry in places
            .iter()
            .filter_map(|place| fs::read_dir(place).ok())
            .flat_map(|entries| entries.flatten())
        {
            let path = entry.path();
            if path.is_dir() {
                continue;
            }
            let mut magic = [0u8; 4];
            let is_elf = fs::File::open(&path)
                .and_then(|mut file| file.read_exact(&mut magic))
                .is_ok()
                && magic == *b"\x7fELF";
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_elf || name.ends_with(".o") || name.ends_with(".so") {
                continue;
            }
            let target = bin.join(&name);
            fs::copy(&path, &target).map_err(|e| e.to_string())?;
            run_command(Command::new(strip).arg(&target))?;
            count += 1;
        }
    }
    // LTP's list of what to run, with the programs.
    fs::copy(source.join("runtest/syscalls"), out.join("runtest")).map_err(|e| e.to_string())?;
    println!("xtask: ltp: {count} programs built in {}", bin.display());
    Ok(())
}

/// The subdirectories of `directory`.
fn subdirectories(directory: &Path) -> Vec<PathBuf> {
    fs::read_dir(directory)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect()
        })
        .unwrap_or_default()
}

/// Boot with the tests and report the pass rate.
pub fn run(root: &Path, options: &mut Options) -> Result<()> {
    if built(root, options.arch)?.is_none() {
        build(root, options.arch)?;
    }
    options.ltp = true;
    let tests = built(root, options.arch)?.unwrap_or_default();
    let entries = entries(root, options.arch, &tests)?;
    *PROGRAMS.lock().unwrap() = entries
        .iter()
        .map(|entry| entry.program().to_string())
        .collect();
    let sizes: BTreeMap<&str, usize> = tests
        .iter()
        .map(|(name, data)| (name.as_str(), data.len()))
        .collect();
    let helpers: usize = tests
        .iter()
        .filter(|(name, _)| is_helper(name))
        .map(|(_, data)| data.len())
        .sum();
    // Batches of about BATCH_BYTES of programs; a pattern
    // (KESTREL_LTP_ONLY) picks its entries in the machine, so then there
    // is one batch of all.
    let mut batches: Vec<(Vec<Entry>, usize)> = Vec::new();
    if only().is_some() {
        let size = tests.iter().map(|(_, data)| data.len()).sum();
        batches.push((entries.clone(), size));
    } else {
        for entry in &entries {
            let size = sizes.get(entry.program()).copied().unwrap_or(0);
            match batches.last_mut() {
                Some((batch, total)) if *total + size <= BATCH_BYTES => {
                    // A program that two entries run is there once.
                    if !batch.iter().any(|other| other.program() == entry.program()) {
                        *total += size;
                    }
                    batch.push(entry.clone());
                }
                _ => batches.push((vec![entry.clone()], helpers + size)),
            }
        }
    }
    // The initramfs is in memory twice (the archive, and unpacked), with
    // room besides for the tests.
    let size = batches.iter().map(|(_, size)| *size).max().unwrap_or(0);
    options.memory_mib = options
        .memory_mib
        .max(1536)
        .max(((3 * size) >> 20) as u32 + 768);
    // KESTREL_LTP_TRACE=1 logs every system call of the tests.
    let trace = std::env::var("KESTREL_LTP_TRACE").is_ok_and(|value| value == "1");
    options.cmdline = Some(
        if trace {
            "rdinit=/ltp/run linux.trace"
        } else {
            "rdinit=/ltp/run"
        }
        .into(),
    );
    let started = Instant::now();
    // What every boot printed, one after the other.
    let mut console = String::new();
    let count = batches.len();
    for (index, (batch, _)) in batches.into_iter().enumerate() {
        if count > 1 {
            println!("xtask: ltp: batch {} of {count}", index + 1);
        }
        *BATCH.lock().unwrap() = Some(batch);
        run_batch(root, options, &mut console, started)?;
    }
    *BATCH.lock().unwrap() = None;
    report(root, options.arch, &console)
}

/// Boot until every test of the current batch ran, a new boot going on
/// after a test that hung the machine.
fn run_batch(root: &Path, options: &Options, console: &mut String, started: Instant) -> Result<()> {
    *AFTER.lock().unwrap() = None;
    let mut stalls = 0;
    for boot in 1.. {
        let (text, hung) = match boot_once(root, options, console) {
            Ok(outcome) => outcome,
            // OVMF under KVM sometimes fails to start anything (see
            // `cargo xtask test`): that boot says nothing; try it again.
            Err(error) if error == FIRMWARE_STALL && stalls < 5 => {
                stalls += 1;
                println!("xtask: ltp: the firmware did not start the kernel; booting again");
                continue;
            }
            Err(error) => return Err(error),
        };
        console.push_str(&text);
        let Some((test, code)) = hung else { break };
        let how = if code == HUNG {
            "the machine stopped answering"
        } else {
            "the machine ended"
        };
        println!("LTP-RESULT {test} {code} ({how}; boot {boot} ends)");
        console.push_str(&format!("\nLTP-RESULT {test} {code}\n"));
        if started.elapsed() > Duration::from_secs(8 * 3600) {
            println!("xtask: ltp: no end after eight hours; stopping");
            break;
        }
        *AFTER.lock().unwrap() = Some(test);
    }
    *AFTER.lock().unwrap() = None;
    Ok(())
}

/// One boot: until the runner is done, QEMU ends, the kernel panics, or
/// nothing has been printed for `QUIET`. Returns what it printed, and,
/// when the boot ended before the runner was done, the test that was
/// running with [`HUNG`] or [`ENDED`].
fn boot_once(
    root: &Path,
    options: &Options,
    before: &str,
) -> Result<(String, Option<(String, i32)>)> {
    let image = crate::build(options)?;
    let mut child = crate::qemu(options, &image)?
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", options.arch.qemu()))?;
    let output = Arc::new(Mutex::new(Vec::new()));
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let reader = {
        let output = output.clone();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            while let Ok(read) = stdout.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                output.lock().unwrap().extend_from_slice(&buffer[..read]);
            }
        })
    };
    let mut shown = 0;
    let mut length = 0;
    let started = Instant::now();
    let mut last_change = started;
    let mut ended: Option<(String, i32)> = None;
    loop {
        let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
        if text.len() != length {
            length = text.len();
            last_change = Instant::now();
            // Kept as it comes, so that a run cut short says how far it got.
            let _ = fs::write(
                dir(root, options.arch).join("console.txt"),
                format!("{before}{text}"),
            );
        }
        for line in text
            .lines()
            .filter(|line| line.starts_with("LTP-RESULT"))
            .skip(shown)
        {
            println!("{line}");
            shown += 1;
        }
        // The test that started and has no result.
        let last_started = || {
            text.lines()
                .filter_map(|line| line.trim_end_matches('\r').strip_prefix("LTP-START "))
                .next_back()
                .map(str::to_string)
        };
        if text.contains("LTP-DONE") {
            break;
        }
        // A panic, or a machine that stopped, ends this boot; the test
        // that was running is to blame, and the next boot goes on after
        // it.
        let panicked = text.contains("KERNEL PANIC");
        if panicked || child.try_wait().map_err(|e| e.to_string())?.is_some() {
            if panicked {
                std::thread::sleep(Duration::from_secs(1));
            }
            ended = last_started().map(|test| (test, ENDED));
            break;
        }
        // The firmware either says it found nothing, or (OVMF under KVM)
        // hangs before it starts the loader.
        let stalled = text.contains("No bootable option or device was found")
            || (!text.contains(options.arch.started_marker())
                && started.elapsed() > crate::FIRMWARE_TIMEOUT);
        if stalled {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(FIRMWARE_STALL.into());
        }
        if last_change.elapsed() > QUIET {
            ended = last_started().map(|test| (test, HUNG));
            if ended.is_none() {
                return Err("the machine went quiet before the first test".into());
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    std::thread::sleep(Duration::from_millis(500));
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
    Ok((text, ended))
}

/// Count the results, write them to `target/ltp/<arch>/results.txt`, and
/// say the pass rate.
fn report(root: &Path, arch: Arch, console: &str) -> Result<()> {
    let _ = fs::write(dir(root, arch).join("console.txt"), console);
    let mut results = BTreeMap::new();
    let mut logs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in console.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("LTP-RESULT ") {
            let mut words = rest.split_whitespace();
            if let (Some(name), Some(code)) = (
                words.next(),
                words.next().and_then(|code| code.parse::<i32>().ok()),
            ) {
                results.insert(name.to_string(), code);
            }
        } else if let Some(rest) = line.strip_prefix("LTP-LOG ")
            && let Some((name, log)) = rest.split_once(": ")
        {
            logs.entry(name.to_string())
                .or_default()
                .push(log.to_string());
        }
    }
    let passed = results.values().filter(|&&code| code == 0).count();
    let skipped = results.values().filter(|&&code| code == TCONF).count();
    let hung: Vec<&String> = results
        .iter()
        .filter(|(_, code)| **code == HUNG)
        .map(|(name, _)| name)
        .collect();
    let ended: Vec<&String> = results
        .iter()
        .filter(|(_, code)| **code == ENDED)
        .map(|(name, _)| name)
        .collect();
    let failed: Vec<&String> = results
        .iter()
        .filter(|(_, code)| **code != 0 && **code != TCONF)
        .map(|(name, _)| name)
        .collect();
    let run = passed + failed.len();
    let rate = if run == 0 {
        0.0
    } else {
        100.0 * passed as f64 / run as f64
    };
    let mut summary = format!(
        "LTP {VERSION} on Kestrel ({}): {} tests, {passed} passed, {} failed ({} of them hung the machine, {} ended it), {skipped} not applicable (TCONF)\npass rate: {rate:.1}% of the tests that ran\n",
        arch.dir(),
        results.len(),
        failed.len(),
        hung.len(),
        ended.len()
    );
    if !ended.is_empty() {
        summary.push_str("\nended the machine (kernel panic or stop; the run went on after it):\n");
        for name in &ended {
            summary.push_str(&format!("  {name}\n"));
        }
    }
    if !hung.is_empty() {
        summary.push_str("\nhung the machine (boot ended, the run went on after it):\n");
        for name in &hung {
            summary.push_str(&format!("  {name}\n"));
        }
    }
    summary.push_str("\nfailed:\n");
    for name in &failed {
        summary.push_str(&format!("  {name} ({})\n", results[*name]));
        for line in logs.get(*name).into_iter().flatten() {
            summary.push_str(&format!("      {line}\n"));
        }
    }
    let path = dir(root, arch).join("results.txt");
    fs::write(&path, &summary).map_err(|e| e.to_string())?;
    println!(
        "\n{}",
        summary.lines().take(2).collect::<Vec<_>>().join("\n")
    );
    println!("xtask: ltp: details in {}", path.display());
    if results.is_empty() {
        for line in console
            .lines()
            .rev()
            .take(15)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            println!("  | {line}");
        }
        return Err("no LTP results: the run did not get going".into());
    }
    Ok(())
}
