// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Build, run, test and audit tooling for Kestrel.
//!
//! ```text
//! cargo xtask build [--arch ARCH] [--release]
//! cargo xtask run   [--arch ARCH] [--release] [--smp N] [--mem MIB] [--kvm] [--cpu MODEL]
//! cargo xtask test  [--arch ARCH] [--release] [--smp N] [--mem MIB] [--kvm] [--cpu MODEL]
//! cargo xtask crash [--arch ARCH] [--release] [--kvm]
//! cargo xtask bootimg [--board NAME] [--release] [--cmdline TEXT]
//! cargo xtask audit
//! cargo xtask miri
//! ```
//!
//! `run` and `test` also take `--cmdline TEXT`, the kernel command line.
//! `crash` boots the kernel once for every deliberate crash it knows
//! (`crash=KIND` on the command line) and checks that each ends in a
//! panic report and a failure status.
//!
//! `bootimg` packages the AArch64 kernel for a real machine, one of the
//! boards with a device tree in `arch/arm64/boot/dts/`: so far `oneplus-enchilada`, the
//! OnePlus 6.
//!
//! `ARCH` is `x86` (the default) or `arm64`, the names Linux uses;
//! `x86_64` and `aarch64` are accepted too. The x86-64 kernel boots
//! through its UEFI loader on QEMU's `q35` machine; the AArch64 kernel is
//! a flat image that QEMU's `virt` machine loads directly.

mod audit;
mod board;
mod fat;
mod image;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

const LOADER_TARGET: &str = "x86_64-unknown-uefi";

/// `ExitCode::Success` and `ExitCode::Failure` in `kestrel_core::power`.
const KERNEL_SUCCESS: i32 = 0x10;
const KERNEL_FAILURE: i32 = 0x11;
const PANIC_MARKER: &str = "KERNEL PANIC";
/// The crashes the kernel can be asked for, and what its report must
/// mention (one of the phrases; the architectures name the exception that
/// a stack overflow ends in differently).
const CRASHES: &[(&str, &[&str])] = &[
    ("panic", &["crash requested"]),
    ("stack-overflow", &["double fault", "stack overflow"]),
];

/// The architecture to build and run for.
#[derive(Clone, Copy, PartialEq)]
enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    fn kernel_target(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64-unknown-none",
            Arch::Aarch64 => "aarch64-unknown-none-softfloat",
        }
    }

    fn qemu(self) -> &'static str {
        match self {
            Arch::X86_64 => "qemu-system-x86_64",
            Arch::Aarch64 => "qemu-system-aarch64",
        }
    }

    /// QEMU's exit status when the kernel stops with `code`. The x86 debug
    /// exit device reports `(code << 1) | 1`; an ARM semihosting exit
    /// passes the code through.
    fn qemu_status(self, code: i32) -> i32 {
        match self {
            Arch::X86_64 => (code << 1) | 1,
            Arch::Aarch64 => code,
        }
    }

    /// A line that shows the machine got as far as running our code: the
    /// loader's first line, or the kernel's where there is no loader.
    fn started_marker(self) -> &'static str {
        match self {
            Arch::X86_64 => LOADER_MARKER,
            Arch::Aarch64 => "kestrel-core: entered",
        }
    }
}
const PASS_MARKER: &str = "KESTREL-SELFTEST: PASS";
const TEST_TIMEOUT: Duration = Duration::from_secs(120);
/// First line the loader prints.
const LOADER_MARKER: &str = "kestrel-boot: started";
/// How long the firmware gets to start the loader. OVMF under KVM
/// occasionally hangs before it boots anything; such a run is repeated.
const FIRMWARE_TIMEOUT: Duration = Duration::from_secs(20);
const FIRMWARE_ATTEMPTS: u32 = 6;

type Result<T> = std::result::Result<T, String>;

struct Options {
    arch: Arch,
    release: bool,
    smp: u32,
    memory_mib: u32,
    kvm: bool,
    /// QEMU CPU model, for example `max,-x2apic`.
    cpu: Option<String>,
    /// The kernel command line.
    cmdline: Option<String>,
    /// The machine to package a boot image for.
    board: Option<String>,
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or_else(|| "help".into());
    let result = parse_options(args).and_then(|options| match command.as_str() {
        "build" => build(&options).map(|_| ()),
        "run" => run(&options),
        "test" => test(&options),
        "crash" => crash(options),
        "bootimg" => bootimg(options),
        "audit" => audit::run(&workspace_root()),
        "miri" => miri(),
        "help" | "--help" | "-h" => {
            println!("usage: cargo xtask <build|run|test|crash|bootimg|audit|miri> [--arch x86|arm64] [--release] [--smp N] [--mem MIB] [--kvm] [--cpu MODEL] [--cmdline TEXT] [--board NAME]");
            Ok(())
        }
        other => Err(format!("unknown command `{other}`")),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("xtask: {message}");
            ExitCode::FAILURE
        }
    }
}

fn parse_options(mut args: impl Iterator<Item = String>) -> Result<Options> {
    let mut options = Options {
        arch: Arch::X86_64,
        release: false,
        smp: 4,
        memory_mib: 512,
        kvm: false,
        cpu: None,
        cmdline: None,
        board: None,
    };
    while let Some(arg) = args.next() {
        let mut number = |name: &str| -> Result<u32> {
            args.next()
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| format!("{name} needs a number"))
        };
        match arg.as_str() {
            "--release" => options.release = true,
            "--kvm" => options.kvm = true,
            "--smp" => options.smp = number("--smp")?,
            "--mem" => options.memory_mib = number("--mem")?,
            "--cpu" => options.cpu = Some(args.next().ok_or("--cpu needs a model")?),
            "--cmdline" => options.cmdline = Some(args.next().ok_or("--cmdline needs text")?),
            "--board" => options.board = Some(args.next().ok_or("--board needs a name")?),
            "--arch" => {
                options.arch = match args.next().as_deref() {
                    Some("x86" | "x86_64") => Arch::X86_64,
                    Some("arm64" | "aarch64") => Arch::Aarch64,
                    _ => return Err("--arch needs `x86` or `arm64`".into()),
                }
            }
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    if options.kvm && options.arch == Arch::Aarch64 && !cfg!(target_arch = "aarch64") {
        return Err("--kvm needs a host of the same architecture as the kernel".into());
    }
    Ok(options)
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("xtask lives two levels below the workspace root")
        .to_path_buf()
}

fn cargo_build(package: &str, target: &str, release: bool) -> Result<()> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut command = Command::new(cargo);
    command
        .current_dir(workspace_root())
        .args(["build", "--package", package, "--target", target]);
    if release {
        command.arg("--release");
    }
    let status = command
        .status()
        .map_err(|e| format!("cannot run cargo: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("building {package} failed"))
    }
}

/// Build what QEMU boots and return its path. For x86-64 that is a FAT32
/// image of an EFI system partition with the loader and the kernel; for
/// AArch64 it is the kernel as a flat image.
fn build(options: &Options) -> Result<PathBuf> {
    let kernel_target = options.arch.kernel_target();
    cargo_build("kestrel-kernel", kernel_target, options.release)?;

    let root = workspace_root();
    let profile = if options.release { "release" } else { "debug" };
    let target = root.join("target");
    let kernel = target.join(kernel_target).join(profile).join("kestrel");
    if options.arch == Arch::Aarch64 {
        let flat = kernel.with_file_name("kestrel.img");
        image::write(&kernel, &flat)?;
        return Ok(flat);
    }

    cargo_build("kestrel-boot", LOADER_TARGET, options.release)?;
    let esp = target.join("esp");
    let copy = |from: PathBuf, to: PathBuf| -> Result<()> {
        fs::create_dir_all(to.parent().unwrap()).map_err(|e| e.to_string())?;
        fs::copy(&from, &to)
            .map(|_| ())
            .map_err(|e| format!("copying {}: {e}", from.display()))
    };
    copy(
        target
            .join(LOADER_TARGET)
            .join(profile)
            .join("kestrel-boot.efi"),
        esp.join("EFI/BOOT/BOOTX64.EFI"),
    )?;
    copy(kernel, esp.join("kestrel/kernel.elf"))?;
    // The loader reads the command line from a file next to the kernel.
    let cmdline = esp.join("kestrel/cmdline");
    match &options.cmdline {
        Some(text) => fs::write(&cmdline, text).map_err(|e| e.to_string())?,
        None => {
            let _ = fs::remove_file(&cmdline);
        }
    }
    // The firmware boots from a FAT32 image of that directory.
    let image = target.join("esp.img");
    fat::write_image(&esp, &image)?;
    Ok(image)
}

/// Run the host tests of the trusted core under Miri, which checks the
/// unsafe code in them for undefined behaviour. Needs the nightly toolchain
/// with the `miri` component (`rustup toolchain install nightly --component
/// miri`).
fn miri() -> Result<()> {
    let status = Command::new("cargo")
        .current_dir(workspace_root())
        .args(["+nightly", "miri", "test", "--package", "kestrel-core"])
        // The page-table and slab tests turn addresses back into pointers,
        // as the kernel does with physical addresses. Miri allows that in
        // this mode and still checks everything else.
        .env("MIRIFLAGS", "-Zmiri-permissive-provenance")
        // `cargo xtask` runs under the pinned stable toolchain; do not hand
        // its settings on to the nightly one.
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("CARGO")
        .env_remove("RUSTC")
        .status()
        .map_err(|e| format!("cannot run cargo: {e}"))?;
    if status.success() {
        println!("xtask: miri found nothing");
        Ok(())
    } else {
        Err("miri reported a problem (or the nightly toolchain with miri is not installed)".into())
    }
}

/// Locate the OVMF firmware image and its variable store template.
fn find_ovmf() -> Result<(PathBuf, PathBuf)> {
    if let (Ok(code), Ok(vars)) = (env::var("KESTREL_OVMF_CODE"), env::var("KESTREL_OVMF_VARS")) {
        return Ok((code.into(), vars.into()));
    }
    const CANDIDATES: &[(&str, &str)] = &[
        (
            "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
            "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
        ),
        (
            "/usr/share/edk2-ovmf/x64/OVMF_CODE.4m.fd",
            "/usr/share/edk2-ovmf/x64/OVMF_VARS.4m.fd",
        ),
        (
            "/usr/share/OVMF/OVMF_CODE_4M.fd",
            "/usr/share/OVMF/OVMF_VARS_4M.fd",
        ),
        (
            "/usr/share/OVMF/OVMF_CODE.fd",
            "/usr/share/OVMF/OVMF_VARS.fd",
        ),
        (
            "/usr/share/edk2/ovmf/OVMF_CODE.fd",
            "/usr/share/edk2/ovmf/OVMF_VARS.fd",
        ),
    ];
    CANDIDATES
        .iter()
        .map(|(code, vars)| (PathBuf::from(code), PathBuf::from(vars)))
        .find(|(code, vars)| code.exists() && vars.exists())
        .ok_or_else(|| {
            "OVMF firmware not found; install it or set KESTREL_OVMF_CODE and KESTREL_OVMF_VARS"
                .to_string()
        })
}

/// QEMU's `virt` machine with a version 3 interrupt controller, loading
/// the kernel image itself. Semihosting is how the kernel ends the run.
fn qemu_aarch64(options: &Options, kernel: &Path) -> Command {
    let mut command = Command::new(Arch::Aarch64.qemu());
    command
        .args(["-machine", "virt,gic-version=3"])
        .args(["-smp", &options.smp.to_string()])
        .args(["-m", &format!("{}M", options.memory_mib)])
        .arg("-kernel")
        .arg(kernel)
        .args([
            "-serial",
            "stdio",
            "-display",
            "none",
            "-net",
            "none",
            "-no-reboot",
            "-semihosting",
        ]);
    if let Some(cmdline) = &options.cmdline {
        command.args(["-append", cmdline]);
    }
    if options.kvm {
        command.arg("-enable-kvm");
    }
    let default_cpu = if options.kvm { "host" } else { "max" };
    command.args(["-cpu", options.cpu.as_deref().unwrap_or(default_cpu)]);
    command
}

fn qemu(options: &Options, esp: &Path) -> Result<Command> {
    if options.arch == Arch::Aarch64 {
        return Ok(qemu_aarch64(options, esp));
    }
    let (code, vars_template) = find_ovmf()?;
    // The firmware writes to its variable store, so it gets a private copy.
    let vars = workspace_root().join("target/OVMF_VARS.fd");
    fs::copy(&vars_template, &vars).map_err(|e| format!("copying OVMF variables: {e}"))?;

    let mut command = Command::new("qemu-system-x86_64");
    command
        .args(["-machine", "q35"])
        .args(["-smp", &options.smp.to_string()])
        .args(["-m", &format!("{}M", options.memory_mib)])
        .args([
            "-drive",
            &format!("if=pflash,format=raw,readonly=on,file={}", code.display()),
        ])
        .args([
            "-drive",
            &format!("if=pflash,format=raw,file={}", vars.display()),
        ])
        .args(["-drive", &format!("format=raw,file={}", esp.display())])
        .args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"])
        .args([
            "-serial",
            "stdio",
            "-display",
            "none",
            "-net",
            "none",
            "-no-reboot",
        ]);
    if options.kvm {
        command.arg("-enable-kvm");
    }
    let default_cpu = if options.kvm { "host" } else { "max" };
    command.args(["-cpu", options.cpu.as_deref().unwrap_or(default_cpu)]);
    Ok(command)
}

fn run(options: &Options) -> Result<()> {
    let esp = build(options)?;
    let status = qemu(options, &esp)?
        .status()
        .map_err(|e| format!("cannot run {}: {e}", options.arch.qemu()))?;
    println!("xtask: qemu exited with {status}");
    Ok(())
}

/// How one boot of the test image ended.
enum Boot {
    /// QEMU exited by itself with this status and console output.
    Exited(std::process::ExitStatus, String),
    /// The firmware never started the loader.
    FirmwareStalled,
    /// The loader ran but the kernel did not finish in time.
    TimedOut,
}

/// Boot the image once and echo its console.
fn boot_once(options: &Options, image: &Path) -> Result<Boot> {
    let mut child = qemu(options, image)?
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", options.arch.qemu()))?;

    let output = Arc::new(Mutex::new(Vec::new()));
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let reader = {
        let output = output.clone();
        thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            while let Ok(read) = stdout.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                let _ = std::io::stdout().write_all(&buffer[..read]);
                let _ = std::io::stdout().flush();
                output.lock().unwrap().extend_from_slice(&buffer[..read]);
            }
        })
    };
    let text =
        |output: &Mutex<Vec<u8>>| String::from_utf8_lossy(&output.lock().unwrap()).into_owned();

    let started = Instant::now();
    let mut loader_seen = false;
    let ended = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break Ok(status);
        }
        loader_seen = loader_seen || text(&output).contains(options.arch.started_marker());
        if !loader_seen && started.elapsed() > FIRMWARE_TIMEOUT {
            break Err(Boot::FirmwareStalled);
        }
        if started.elapsed() > TEST_TIMEOUT {
            break Err(Boot::TimedOut);
        }
        thread::sleep(Duration::from_millis(50));
    };
    if ended.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = reader.join();
    Ok(match ended {
        Ok(status) => Boot::Exited(status, text(&output)),
        Err(outcome) => outcome,
    })
}

/// Boot the kernel and require both the pass marker and the success exit
/// status. A boot in which the firmware never reaches the loader says
/// nothing about the kernel and is repeated.
fn test(options: &Options) -> Result<()> {
    let image = build(options)?;
    for attempt in 1..=FIRMWARE_ATTEMPTS {
        match boot_once(options, &image)? {
            Boot::FirmwareStalled => println!(
                "\nxtask: the firmware did not start the loader within {} s (attempt {attempt} of {FIRMWARE_ATTEMPTS})",
                FIRMWARE_TIMEOUT.as_secs()
            ),
            Boot::TimedOut => return Err(format!("timed out after {} s", TEST_TIMEOUT.as_secs())),
            Boot::Exited(status, output) => {
                if !output.contains(PASS_MARKER) {
                    return Err(format!(
                        "the kernel did not print `{PASS_MARKER}` ({status})"
                    ));
                }
                let success = options.arch.qemu_status(KERNEL_SUCCESS);
                if status.code() != Some(success) {
                    return Err(format!(
                        "qemu exited with {status}, expected status {success}"
                    ));
                }
                println!("xtask: self-test passed");
                return Ok(());
            }
        }
    }
    Err(format!(
        "the firmware stalled {FIRMWARE_ATTEMPTS} times in a row"
    ))
}

/// Boot the kernel once for each deliberate crash and require that it
/// reports a panic and stops with the failure status. A kernel that
/// hangs, resets or carries on has lost its last line of defence.
fn crash(mut options: Options) -> Result<()> {
    let failure = options.arch.qemu_status(KERNEL_FAILURE);
    for (kind, phrases) in CRASHES {
        options.cmdline = Some(format!("crash={kind}"));
        let image = build(&options)?;
        let mut attempts = 0;
        let (status, output) = loop {
            attempts += 1;
            match boot_once(&options, &image)? {
                Boot::Exited(status, output) => break (status, output),
                Boot::FirmwareStalled if attempts < FIRMWARE_ATTEMPTS => continue,
                Boot::FirmwareStalled => return Err("the firmware keeps stalling".into()),
                Boot::TimedOut => {
                    return Err(format!("`crash={kind}` hung instead of panicking"));
                }
            }
        };
        let report = output
            .split_once(PANIC_MARKER)
            .map(|(_, report)| report)
            .ok_or_else(|| format!("`crash={kind}` ended without a panic report ({status})"))?;
        if !phrases.iter().any(|phrase| report.contains(phrase)) {
            return Err(format!(
                "the panic report for `crash={kind}` mentions none of {phrases:?}"
            ));
        }
        if status.code() != Some(failure) {
            return Err(format!(
                "`crash={kind}`: qemu exited with {status}, expected status {failure}"
            ));
        }
        println!("\nxtask: `crash={kind}` ended in a panic report, as it should");
    }
    // Leave no crash request behind in the boot image.
    options.cmdline = None;
    build(&options)?;
    println!("xtask: every crash was contained");
    Ok(())
}

/// Build the AArch64 kernel and package it the way a board's boot loader
/// wants it.
fn bootimg(mut options: Options) -> Result<()> {
    let name = options.board.as_deref().unwrap_or(board::BOARDS[0].name);
    let board = board::BOARDS
        .iter()
        .find(|board| board.name == name)
        .ok_or_else(|| {
            let known: Vec<&str> = board::BOARDS.iter().map(|board| board.name).collect();
            format!("unknown board `{name}`; known boards: {}", known.join(", "))
        })?;
    options.arch = Arch::Aarch64;
    let cmdline = options.cmdline.clone().unwrap_or(board.cmdline.into());
    // The command line travels in the boot image, not in the kernel.
    options.cmdline = None;
    let kernel = build(&options)?;
    let image = board::package(&workspace_root(), board, &kernel, &cmdline)?;
    println!("xtask: boot image for {}: {}", board.name, image.display());
    println!("xtask: command line: {cmdline:?}");
    println!("xtask: to try it: fastboot boot {}", image.display());
    println!(
        "xtask: read Documentation/arch/arm64/{}.md first: a boot attempt that the boot loader \
         refuses can change the phone's active slot",
        board.name
    );
    Ok(())
}
