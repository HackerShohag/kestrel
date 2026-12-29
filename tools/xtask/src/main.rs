// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Build, run, test and audit tooling for Kestrel.
//!
//! Like Linux, the kernel is configured before it is built, with the same
//! targets: `make menuconfig` (or `cargo xtask menuconfig`), `make
//! <board>_defconfig`, and so on; the `Makefile` at the root runs this
//! program. `cargo xtask help` lists everything. The configuration targets
//! are described in `Documentation/kbuild/kconfig.md`.
//!
//! Options for the commands that build:
//!
//! - `--defconfig NAME`: use that defconfig instead of `.config`, for this
//!   command only; `--arch x86|arm64` is short for the architecture's
//!   QEMU board (`q35`, `virt`). `x86_64` and `aarch64` are accepted too.
//! - `--release`: a release build, whatever `CONFIG_DEBUG_KERNEL` says.
//! - `--cmdline TEXT`: the kernel command line, instead of `CONFIG_CMDLINE`.
//! - For QEMU: `--smp N`, `--mem MIB`, `--kvm`, `--cpu MODEL`,
//!   `--timeout SECONDS` (how long one boot of a test may take).

mod audit;
mod bench;
mod board;
mod busybox;
mod config;
mod cpio;
mod difftrace;
mod disk;
mod fat;
mod gpt;
mod http;
mod image;
mod kconfig;
mod linux;
mod ltp;
mod menuconfig;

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
/// a stack overflow ends in differently). The last one asks for a restart
/// afterwards, which ends QEMU with success (`-no-reboot`).
const CRASHES: &[(&str, &[&str], bool)] = &[
    ("crash=panic", &["crash requested"], false),
    (
        "crash=stack-overflow",
        &["double fault", "stack overflow"],
        false,
    ),
    ("crash=panic panic=1", &["crash requested"], true),
];

/// The architecture to build and run for.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    /// The architecture's directory under `arch/`, named as in Linux.
    pub fn dir(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86",
            Arch::Aarch64 => "arm64",
        }
    }

    /// The `Kconfig` symbol that says the kernel is for this architecture.
    pub fn symbol(self) -> &'static str {
        match self {
            Arch::X86_64 => "X86",
            Arch::Aarch64 => "ARM64",
        }
    }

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
    pub fn started_marker(self) -> &'static str {
        match self {
            Arch::X86_64 => LOADER_MARKER,
            Arch::Aarch64 => "kestrel-core: entered",
        }
    }
}

const PASS_MARKER: &str = "KESTREL-SELFTEST: PASS";
/// Seconds a test boot may take, unless `--timeout` says otherwise. The whole
/// self-test takes about 140 with both architectures' side by side.
const TEST_TIMEOUT: u32 = 240;
/// First line the loader prints.
const LOADER_MARKER: &str = "kestrel-boot: started";
/// How long the firmware gets to start the loader. OVMF under KVM
/// occasionally hangs before it boots anything; such a run is repeated.
pub const FIRMWARE_TIMEOUT: Duration = Duration::from_secs(20);
const FIRMWARE_ATTEMPTS: u32 = 6;

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone)]
struct Options {
    /// A defconfig to use instead of `.config`.
    defconfig: Option<String>,
    /// Arguments that are not options, for the configuration commands.
    rest: Vec<String>,
    // What the configuration decides; filled in by `configure`.
    arch: Arch,
    release: bool,
    machine: Option<config::Machine>,
    /// Where the kernel's build script reads the configuration.
    config_file: Option<PathBuf>,
    selftest: bool,
    /// Features of the kernel's crates that the configuration turns on.
    features: Vec<&'static str>,
    smp: u32,
    /// Seconds one boot of a test may take.
    timeout: u32,
    memory_mib: u32,
    kvm: bool,
    /// QEMU CPU model, for example `max,-x2apic`.
    cpu: Option<String>,
    /// The kernel command line.
    cmdline: Option<String>,
    /// An initramfs to boot with instead of the self-test's.
    initrd: Option<PathBuf>,
    /// Put the LTP tests and their runner into the initramfs.
    ltp: bool,
    /// The virtio disk's image, instead of one made afresh with BusyBox on
    /// Kestrel's file system.
    virtio_disk: Option<PathBuf>,
    /// The same for the NVMe disk.
    nvme_disk: Option<PathBuf>,
    /// And the USB stick's.
    usb_disk: Option<PathBuf>,
    /// Give the virtio devices packed rings (`packed=on`).
    packed: bool,
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or_else(|| "help".into());
    let root = workspace_root();
    // `setconfig` (scripts/config) has options of its own, `--enable`
    // and the rest: they are its arguments, not xtask's.
    let options = if command == "setconfig" {
        Ok(Options {
            rest: args.collect(),
            ..Options::default()
        })
    } else {
        parse_options(args)
    };
    let result = options.and_then(|mut options| match command.as_str() {
        "build" | "run" | "test" | "crash" | "bootimg" | "busybox" | "ltp" | "ltp-build"
        | "difftrace" | "bench" => {
            configure(&root, &mut options)?;
            match command.as_str() {
                "build" => build(&options).map(|_| ()),
                "busybox" => busybox::build(&root, options.arch),
                "ltp-build" => ltp::build(&root, options.arch),
                "ltp" => {
                    options.require_emulated("ltp")?;
                    ltp::run(&root, &mut options)
                }
                "difftrace" => difftrace::run(&root, &mut options),
                "bench" => bench::run(&root, &mut options),
                "run" => run(&options),
                "test" => test(options),
                "crash" => crash(options),
                _ => bootimg(&options),
            }
        }
        "defconfig" => config::defconfig(&root, options.defconfig.as_deref(), None),
        name if name.ends_with("_defconfig") => config::defconfig(&root, Some(name), None),
        "config" => config::conf(&root, config::Ask::All),
        "oldconfig" => config::conf(&root, config::Ask::New),
        "olddefconfig" => config::olddefconfig(&root),
        "listnewconfig" => config::listnewconfig(&root),
        "savedefconfig" => config::savedefconfig(&root),
        "allnoconfig" => config::all(&root, config::All::No),
        "allyesconfig" => config::all(&root, config::All::Yes),
        "alldefconfig" => config::all(&root, config::All::Default),
        "menuconfig" => menuconfig::menuconfig(&root),
        "setconfig" => config::setconfig(&root, &options.rest),
        "audit" => audit::run(&root),
        "linux-source" => linux::source(&root),
        "miri" => miri(),
        "help" | "--help" | "-h" => {
            help(&root);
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

/// `help`: what can be done, in the shape of Linux's `make help`.
fn help(root: &Path) {
    let linux_version = linux::VERSION;
    println!(
        "Kestrel: run as `make TARGET` or `cargo xtask TARGET`.

Configuration targets:
  config          - Update current config utilising a line-oriented program
  menuconfig      - Update current config utilising a menu based program
  oldconfig       - Update current config utilising a provided .config as base
  olddefconfig    - Same as oldconfig but sets new symbols to their default value
                    without prompting
  listnewconfig   - List new options
  defconfig       - New config with default from ARCH supplied defconfig
                    (ARCH=x86: q35, ARCH=arm64: virt)
  savedefconfig   - Save current config as ./defconfig (minimal config)
  allnoconfig     - New config where all options are answered with no
  allyesconfig    - New config where all options are accepted with yes
  alldefconfig    - New config with all symbols set to default
  scripts/config  - Change options in .config from the command line

Board configurations:"
    );
    for (name, machine) in config::defconfigs(root) {
        println!(
            "  {name:<28} - {} [{}]",
            machine.description,
            machine.arch.dir()
        );
    }
    println!(
        "
Building and running (they read .config):
  all, build      - Build what .config describes: an image for QEMU, or the
                    boot image of a real machine
  run             - Boot in QEMU with the console on the terminal
  test            - Boot in QEMU and check that the self-test passes
  crash           - Boot with deliberate crashes; each must end in a panic report
  bootimg         - Build, for a board that needs a boot image
  busybox         - Download and build a static BusyBox (C, kept in target/);
                    once built, the initramfs carries it and the self-test
                    runs its shell
  ltp             - Build the Linux Test Project's system call tests (C, kept
                    in target/) if needed, run them on the kernel in QEMU and
                    report the pass rate (ltp-build: build only)
  difftrace       - Boot Linux {linux_version} (built from target/linux/) and Kestrel in
                    QEMU with the same workload, trace what their virtio drivers
                    do to the devices and compare (target/difftrace/ARCH/)
  bench           - Time the same programs on Linux {linux_version} and Kestrel in
                    QEMU and compare (target/bench/ARCH/report.md); use --kvm
  linux-source    - Download and unpack Linux {linux_version}, the release drivers
                    are translated from (C, kept in target/linux/)

Checks:
  audit           - The unsafe rules, the core's size budget, the file headers
  miri            - The core's host tests under Miri
  check           - Host tests: the core, the console, the driver model, the VFS, the block layer,
                    the log-structured file system, the network stack, the Linux ABI,
                    the Kconfig reader

Cleaning:
  clean           - Remove the build output (target/)
  mrproper        - clean, and remove .config, .config.old and ./defconfig

Options for the targets that build (make: XTASKFLAGS=\"...\", or ARCH=):
  --defconfig NAME | --arch x86|arm64   configure this command only
  --release   --cmdline TEXT   --initrd FILE   --smp N   --mem MIB   --kvm   --cpu MODEL
  --timeout SECONDS (of one test boot)
  --packed    the virtio devices use packed rings

Documentation/kbuild/kconfig.md describes all of it."
    );
}

impl Default for Options {
    fn default() -> Options {
        Options {
            defconfig: None,
            rest: Vec::new(),
            arch: Arch::X86_64,
            release: false,
            machine: None,
            config_file: None,
            selftest: true,
            features: Vec::new(),
            smp: 4,
            timeout: TEST_TIMEOUT,
            memory_mib: 512,
            kvm: false,
            cpu: None,
            cmdline: None,
            initrd: None,
            ltp: false,
            virtio_disk: None,
            nvme_disk: None,
            usb_disk: None,
            packed: false,
        }
    }
}

fn parse_options(mut args: impl Iterator<Item = String>) -> Result<Options> {
    let mut options = Options::default();
    while let Some(arg) = args.next() {
        let mut number = |name: &str| -> Result<u32> {
            args.next()
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| format!("{name} needs a number"))
        };
        match arg.as_str() {
            "--release" => options.release = true,
            "--kvm" => options.kvm = true,
            "--packed" => options.packed = true,
            "--smp" => options.smp = number("--smp")?,
            "--mem" => options.memory_mib = number("--mem")?,
            "--timeout" => options.timeout = number("--timeout")?,
            "--cpu" => options.cpu = Some(args.next().ok_or("--cpu needs a model")?),
            "--cmdline" => options.cmdline = Some(args.next().ok_or("--cmdline needs text")?),
            "--initrd" => options.initrd = Some(args.next().ok_or("--initrd needs a file")?.into()),
            "--defconfig" => {
                options.defconfig = Some(args.next().ok_or("--defconfig needs a name")?)
            }
            "--arch" => {
                let board = match args.next().as_deref() {
                    Some("x86" | "x86_64") => "q35",
                    Some("arm64" | "aarch64") => "virt",
                    _ => return Err("--arch needs `x86` or `arm64`".into()),
                };
                options.defconfig = Some(board.to_string());
            }
            other if other.starts_with("--") => return Err(format!("unknown option `{other}`")),
            other => options.rest.push(other.to_string()),
        }
    }
    Ok(options)
}

/// Read the configuration (`.config`, or the defconfig asked for), apply
/// the options that override it, and hand it to the kernel's build.
fn configure(root: &Path, options: &mut Options) -> Result<()> {
    let mut setup = match &options.defconfig {
        Some(name) => config::from_defconfig(root, name)?,
        None => config::from_dot_config(root)?,
    };
    if options.release {
        setup.config.set(&setup.tree, "DEBUG_KERNEL", "n")?;
    }
    options.release = !setup.config.enabled("DEBUG_KERNEL");
    options.selftest = setup.config.enabled("SELFTEST");
    options.features = FEATURES
        .iter()
        .filter(|(option, _)| setup.config.enabled(option))
        .map(|&(_, feature)| feature)
        .collect();
    if options.cmdline.is_none() && !setup.config.get("CMDLINE").is_empty() {
        options.cmdline = Some(setup.config.get("CMDLINE").to_string());
    }
    options.arch = setup.machine.arch;
    if options.kvm && options.arch == Arch::Aarch64 && !cfg!(target_arch = "aarch64") {
        return Err("--kvm needs a host of the same architecture as the kernel".into());
    }
    options.config_file = Some(config::kernel_config_file(root, &setup)?);
    println!(
        "xtask: board {} ({}), {} build",
        setup.machine.name,
        setup.machine.description,
        if options.release { "release" } else { "debug" }
    );
    options.machine = Some(setup.machine);
    Ok(())
}

impl Options {
    fn machine(&self) -> &config::Machine {
        self.machine.as_ref().expect("configured before use")
    }

    /// Refuse to go on unless the configured machine is one QEMU emulates.
    fn require_emulated(&self, command: &str) -> Result<()> {
        let machine = self.machine();
        if machine.emulated() {
            Ok(())
        } else {
            Err(format!(
                "board {} is a real machine; `{command}` needs one QEMU emulates. \
                 `cargo xtask build` makes its boot image.",
                machine.name
            ))
        }
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("xtask lives two levels below the workspace root")
        .to_path_buf()
}

/// Options that crates below the kernel image need to know, whose build
/// scripts do not read the configuration, and the image's features for them.
const FEATURES: [(&str, &str); 1] = [("FAULT_INJECTION", "fault-injection")];

fn cargo_build(
    package: &str,
    target: &str,
    release: bool,
    config_file: Option<&Path>,
) -> Result<()> {
    cargo_build_with(package, target, release, config_file, &[], &[])
}

fn cargo_build_with(
    package: &str,
    target: &str,
    release: bool,
    config_file: Option<&Path>,
    environment: &[(&str, &Path)],
    features: &[&str],
) -> Result<()> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut command = Command::new(cargo);
    command
        .current_dir(workspace_root())
        .args(["build", "--package", package, "--target", target]);
    // The kernel image's build script turns the configuration into cfgs.
    if let Some(path) = config_file {
        command.env("KESTREL_CONFIG", path);
    }
    for (name, value) in environment {
        command.env(name, value);
    }
    if release {
        command.arg("--release");
    }
    if !features.is_empty() {
        command.args(["--features", &features.join(",")]);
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

/// Build what the configured machine boots and return its path. For a
/// real machine that is its boot image. For QEMU it is, on x86-64, a FAT32
/// image of an EFI system partition with the loader and the kernel, and on
/// AArch64 the kernel as a flat image.
fn build(options: &Options) -> Result<PathBuf> {
    let kernel_target = options.arch.kernel_target();
    let root = workspace_root();
    let profile = if options.release { "release" } else { "debug" };
    let target = root.join("target");
    // The Tier 2 domain of the self-test is a program of its own, built
    // first and embedded in the kernel image.
    cargo_build("kestrel-usr-selftest", kernel_target, options.release, None)?;
    // The Linux program the self-test runs from the initramfs.
    cargo_build(
        "kestrel-usr-linux-test",
        kernel_target,
        options.release,
        None,
    )?;
    let tier2 = target
        .join(kernel_target)
        .join(profile)
        .join("selftest-domain");
    cargo_build_with(
        "kestrel-kernel",
        kernel_target,
        options.release,
        options.config_file.as_deref(),
        &[("KESTREL_TIER2_IMAGE", &tier2)],
        &options.features,
    )?;

    let kernel = target.join(kernel_target).join(profile).join("kestrel");
    let linux_test = target.join(kernel_target).join(profile).join("linux-test");
    let initrd = initramfs(options, &target, &linux_test)?;
    if options.arch == Arch::Aarch64 {
        let flat = kernel.with_file_name("kestrel.img");
        image::write(&kernel, &flat)?;
        let Some(board) = options.machine().boot_image else {
            return Ok(flat);
        };
        let cmdline = options.cmdline.as_deref().unwrap_or("");
        let image = board::package(&root, board, &flat, cmdline, &initrd)?;
        println!("xtask: boot image for {}: {}", board.name, image.display());
        println!("xtask: command line: {cmdline:?}");
        println!("xtask: to try it: fastboot boot {}", image.display());
        println!(
            "xtask: read Documentation/arch/arm64/{}.md first: a boot attempt that the boot \
             loader refuses can change the phone's active slot",
            board.name
        );
        return Ok(image);
    }

    cargo_build("kestrel-boot", LOADER_TARGET, options.release, None)?;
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
    copy(initrd, esp.join("kestrel/initrd"))?;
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

/// The initramfs to boot with: the one `--initrd` names, or a small one
/// the self-test looks into.
fn initramfs(options: &Options, target: &Path, linux_test: &Path) -> Result<PathBuf> {
    if options.initrd.is_some() {
        return Ok(initrd_path(options));
    }
    let read = |path: &Path| fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()));
    let program = read(linux_test)?;
    // A program with an interpreter, and the interpreter, built with it.
    let dynamic = read(&linux_test.with_file_name("dynamic-test"))?;
    let interpreter = read(&linux_test.with_file_name("dynamic-interp"))?;
    let busybox = busybox::built(&workspace_root(), options.arch)?;
    let mut archive = cpio::Archive::default();
    archive
        .add("etc", cpio::Kind::Directory, 0o755)
        .add("etc/hostname", cpio::Kind::File(b"kestrel\n"), 0o644)
        .add(
            "etc/passwd",
            cpio::Kind::File(
                b"root:x:0:0:root:/:/bin/sh\nbin:x:1:1:bin:/:/bin/false\ndaemon:x:2:2:daemon:/:/bin/false\nnobody:x:65534:65534:nobody:/:/bin/false\n",
            ),
            0o644,
        )
        .add(
            "etc/group",
            cpio::Kind::File(b"root:x:0:\nbin:x:1:\ndaemon:x:2:\nusers:x:100:\nnogroup:x:65534:\nnobody:x:65534:\n"),
            0o644,
        )
        .add("dev", cpio::Kind::Directory, 0o755)
        .add("dev/console", cpio::Kind::CharDevice(5, 1), 0o600)
        .add("dev/tty", cpio::Kind::CharDevice(5, 0), 0o666)
        .add("dev/null", cpio::Kind::CharDevice(1, 3), 0o666)
        .add("dev/zero", cpio::Kind::CharDevice(1, 5), 0o666)
        .add("init", cpio::Kind::File(b"#!/bin/sh\n"), 0o755)
        .add("tmp", cpio::Kind::Directory, 0o1777)
        .add("bin", cpio::Kind::Directory, 0o755)
        .add("sbin", cpio::Kind::Directory, 0o755)
        .add("usr", cpio::Kind::Directory, 0o755)
        .add("usr/bin", cpio::Kind::Directory, 0o755)
        .add("usr/sbin", cpio::Kind::Directory, 0o755)
        .add("usr/test", cpio::Kind::Directory, 0o755)
        .add("usr/test/linux", cpio::Kind::File(&program), 0o755)
        .add("usr/test/dynamic", cpio::Kind::File(&dynamic), 0o755)
        .add("usr/test/interp", cpio::Kind::File(&interpreter), 0o755)
        .add(
            "usr/test/link",
            cpio::Kind::Symlink("../../etc/hostname"),
            0o777,
        );
    // Each applet is a link to the binary, relative so that it holds
    // wherever the archive is unpacked.
    let targets: Vec<(String, String)> = busybox
        .iter()
        .flat_map(|(_, links)| links)
        .filter_map(|link| {
            let name = link.strip_prefix('/')?;
            let up = "../".repeat(name.matches('/').count());
            Some((name.to_string(), format!("{up}bin/busybox")))
        })
        .collect();
    let tests = if options.ltp {
        ltp::built(&workspace_root(), options.arch)?
    } else {
        None
    };
    if let Some(tests) = &tests {
        archive.add("ltp", cpio::Kind::Directory, 0o755);
        archive.add("ltp/bin", cpio::Kind::Directory, 0o755);
        archive.add("ltp/run", cpio::Kind::File(ltp::RUNNER), 0o755);
        let list = ltp::tests_file().unwrap_or_default();
        archive.add("ltp/tests", cpio::Kind::File(&list), 0o644);
        let only = ltp::only().map(|pattern| format!("{pattern}\n").into_bytes());
        if let Some(only) = &only {
            archive.add("ltp/only", cpio::Kind::File(only), 0o644);
        }
        let after = ltp::after().map(|test| format!("{test}\n").into_bytes());
        if let Some(after) = &after {
            archive.add("ltp/after", cpio::Kind::File(after), 0o644);
        }
        if ltp::debug() {
            archive.add("ltp/debug", cpio::Kind::File(b""), 0o644);
        }
        // Where LTP looks for the files a test needs besides itself.
        archive.add("ltp/testcases", cpio::Kind::Directory, 0o755);
        archive.add("ltp/testcases/bin", cpio::Kind::Symlink("../bin"), 0o777);
        for (name, data) in tests.iter().filter(|(name, _)| ltp::in_batch(name)) {
            archive.add(&format!("ltp/bin/{name}"), cpio::Kind::File(data), 0o755);
        }
    }
    if let Some((binary, _)) = &busybox {
        archive.add("bin/busybox", cpio::Kind::File(binary), 0o755);
        for (name, target) in &targets {
            archive.add(name, cpio::Kind::Symlink(target), 0o777);
        }
    } else if options.selftest {
        println!(
            "xtask: no BusyBox for {} (`cargo xtask busybox` builds one); its tests will not run",
            options.arch.dir()
        );
    }
    let path = target.join("initramfs.cpio");
    fs::write(&path, archive.finish()).map_err(|e| format!("writing {}: {e}", path.display()))?;
    Ok(path)
}

/// Where the initramfs of this run is.
fn initrd_path(options: &Options) -> PathBuf {
    options
        .initrd
        .clone()
        .unwrap_or_else(|| workspace_root().join("target/initramfs.cpio"))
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

/// The virtio device both QEMU machines get.
const VIRTIO_RNG: &str = "virtio-rng-pci,disable-legacy=on,iommu_platform=on";

/// The virtio disk both QEMU machines get, on the drive `vd0`: modern
/// only and behind the IOMMU, as the entropy device.
const VIRTIO_BLK: &str = "virtio-blk-pci,drive=vd0,disable-legacy=on,iommu_platform=on";

/// The NVMe disk both QEMU machines get, on the drive `nvme0`. It is behind
/// the IOMMU as every PCI device that is not virtio.
const NVME: &str = "nvme,drive=nvme0,serial=kestrel";

/// The USB devices both QEMU machines get: a controller, a keyboard behind a
/// hub, a mouse, and a stick on the drive `usb0`. Port 4 is for what the
/// self-test plugs in.
const USB: &[&str] = &[
    "qemu-xhci,id=usb",
    "usb-hub,bus=usb.0,port=1",
    "usb-kbd,bus=usb.0,port=1.1",
    "usb-mouse,bus=usb.0,port=2",
    "usb-storage,bus=usb.0,port=3,drive=usb0,serial=kestrel",
];

/// The network card both QEMU machines get, on QEMU's user network
/// (`net0`, a NAT in which the host is 10.0.2.2): modern only and behind
/// the IOMMU, without the firmware's boot ROM (UEFI would otherwise load
/// iPXE for it).
const VIRTIO_NET: &str = "virtio-net-pci,netdev=net0,disable-legacy=on,iommu_platform=on,romfile=";

/// The second network card both QEMU machines get, an Intel 82574 (Linux's
/// `e1000e`), on a network of its own (`net1`): the host is 10.0.3.2 there,
/// so that an address says which card a frame went through.
const E1000E_NET: &str = "user,id=net1,net=10.0.3.0/24";
const E1000E: &str = "e1000e,netdev=net1,mac=52:54:00:12:34:58,romfile=";

/// A virtio device's QEMU options, with packed rings if asked for.
fn virtio(options: &Options, device: &str) -> String {
    if options.packed {
        format!("{device},packed=on")
    } else {
        device.to_string()
    }
}

/// The self-test's static address on the user network, as Linux's `ip=`
/// gives it.
const IP_CONFIG: &str = "ip=10.0.2.15::10.0.2.2:255.255.255.0:kestrel:eth0:off";
/// The same address from QEMU's DHCP server, for the boots from the disk.
const DHCP_CONFIG: &str = "ip=::::kestrel:eth0:dhcp";

/// QEMU's `virt` machine with a version 3 interrupt controller, loading
/// the kernel image itself. Semihosting is how the kernel ends the run.
fn qemu_aarch64(options: &Options, kernel: &Path) -> Command {
    let mut command = Command::new(Arch::Aarch64.qemu());
    command
        .args(["-machine", "virt,gic-version=3,iommu=smmuv3"])
        // A PCI test device with a DMA engine, for the self-test. It cuts
        // DMA addresses to 28 bits unless told otherwise.
        .args(["-device", "edu,dma_mask=0xffffffff"])
        // The smallest virtio device, for the virtio transport's tests:
        // modern only, and behind the IOMMU (QEMU's virtio devices bypass
        // it unless told otherwise, and would then take our IO addresses
        // for physical ones).
        .args(["-device", &virtio(options, VIRTIO_RNG)])
        .args(["-smp", &options.smp.to_string()])
        .args(["-m", &format!("{}M", options.memory_mib)])
        .arg("-kernel")
        .arg(kernel)
        .arg("-initrd")
        .arg(initrd_path(options))
        .args([
            "-serial",
            "stdio",
            "-display",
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

/// QEMU for `options`, with `KESTREL_QEMU_ARGS` (split at white space)
/// added: a monitor socket to look at a machine that hung, for example.
fn qemu(options: &Options, esp: &Path) -> Result<Command> {
    let mut command = if options.arch == Arch::Aarch64 {
        qemu_aarch64(options, esp)
    } else {
        qemu_x86(options, esp)?
    };
    // A UFS host controller with one logical unit on a GPT disk image,
    // made afresh for every run (the self-test writes to it).
    let disk = workspace_root().join(format!("target/ufs-{}.img", options.arch.dir()));
    gpt::write(&disk)?;
    command
        .args([
            "-drive",
            &format!("if=none,id=ufs-disk,format=raw,file={}", disk.display()),
        ])
        .args(["-device", "ufs,id=ufs,serial=kestrel"])
        .args(["-device", "ufs-lu,bus=ufs,drive=ufs-disk,lun=0"]);
    // A virtio disk with BusyBox on Kestrel's own file system, also made
    // afresh: it is written to, and may be the root file system.
    let vd = match &options.virtio_disk {
        Some(image) => image.clone(),
        None => {
            let vd = workspace_root().join(format!("target/disk-{}.img", options.arch.dir()));
            let busybox = busybox::built(&workspace_root(), options.arch)?;
            disk::write(&vd, busybox.as_ref())?;
            vd
        }
    };
    command
        .args([
            "-drive",
            &format!("if=none,id=vd0,format=raw,file={}", vd.display()),
        ])
        .args(["-device", &virtio(options, VIRTIO_BLK)]);
    // An NVMe disk with the same contents.
    let nvme = match &options.nvme_disk {
        Some(image) => image.clone(),
        None => {
            let nvme = workspace_root().join(format!("target/nvme-{}.img", options.arch.dir()));
            let busybox = busybox::built(&workspace_root(), options.arch)?;
            disk::write(&nvme, busybox.as_ref())?;
            nvme
        }
    };
    command
        .args([
            "-drive",
            &format!("if=none,id=nvme0,format=raw,file={}", nvme.display()),
        ])
        .args(["-device", NVME]);
    // And a USB stick.
    let stick = match &options.usb_disk {
        Some(image) => image.clone(),
        None => {
            let stick = workspace_root().join(format!("target/usb-{}.img", options.arch.dir()));
            let busybox = busybox::built(&workspace_root(), options.arch)?;
            disk::write(&stick, busybox.as_ref())?;
            stick
        }
    };
    command.args([
        "-drive",
        &format!("if=none,id=usb0,format=raw,file={}", stick.display()),
    ]);
    for device in USB {
        command.args(["-device", device]);
    }
    command
        .args(["-netdev", "user,id=net0"])
        .args(["-device", &virtio(options, VIRTIO_NET)])
        .args(["-netdev", E1000E_NET])
        .args(["-device", E1000E]);
    if let Ok(extra) = env::var("KESTREL_QEMU_ARGS") {
        command.args(extra.split_whitespace());
    }
    Ok(command)
}

fn qemu_x86(options: &Options, esp: &Path) -> Result<Command> {
    let (code, vars_template) = find_ovmf()?;
    // The firmware writes to its variable store, so it gets a private copy.
    let vars = workspace_root().join("target/OVMF_VARS.fd");
    fs::copy(&vars_template, &vars).map_err(|e| format!("copying OVMF variables: {e}"))?;

    let mut command = Command::new("qemu-system-x86_64");
    command
        // QEMU remaps interrupts only with the I/O APIC outside KVM's
        // kernel part.
        .args([
            "-machine",
            if options.kvm {
                "q35,kernel-irqchip=split"
            } else {
                "q35"
            },
        ])
        // VT-d, so that devices can be given DMA (the core uses it only
        // with interrupt remapping); before the devices it translates for.
        .args(["-device", "intel-iommu,intremap=on,eim=on"])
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
        .args(["-device", "edu,dma_mask=0xffffffff"])
        // The smallest virtio device, for the virtio transport's tests:
        // modern only, and behind the IOMMU (QEMU's virtio devices bypass
        // it unless told otherwise, and would then take our IO addresses
        // for physical ones).
        .args(["-device", &virtio(options, VIRTIO_RNG)])
        .args(["-serial", "stdio", "-display", "none", "-no-reboot"]);
    if options.kvm {
        command.arg("-enable-kvm");
    }
    let default_cpu = if options.kvm { "host" } else { "max" };
    command.args(["-cpu", options.cpu.as_deref().unwrap_or(default_cpu)]);
    Ok(command)
}

fn run(options: &Options) -> Result<()> {
    options.require_emulated("run")?;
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

/// What the self-test asks to have typed on its serial console: a line
/// `KESTREL-TYPE N` it prints is answered with the one of this number. By
/// number, as a partial run does not ask for all of them.
const TYPED: &[&[u8]] = &[
    b"hello, kestrel\r",
    b"abc\x7f\x7fx\r",
    b"from the keyboard\r",
    b"echo typed $((6*7)); exit 5\r",
];
/// The line that asks for one, up to its number.
const TYPE_MARKER: &str = "KESTREL-TYPE ";
/// What the self-test asks QEMU's monitor for, by number: a line
/// `KESTREL-MONITOR N` is answered with the command of this number.
const MONITOR: &[&str] = &[
    "sendkey shift-k",
    "device_add usb-mouse,id=plugged,bus=usb.0,port=4",
    "device_del plugged",
];
/// The line that asks for one, up to its number.
const MONITOR_MARKER: &str = "KESTREL-MONITOR ";
/// The line that asks for the machine's power button to be pressed:
/// answered with `system_powerdown` on QEMU's monitor.
const POWERDOWN_MARKER: &str = "KESTREL-POWERDOWN\n";

/// The numbers below `count` that the `console` asks for with `marker`, in
/// this order. A line that is not complete yet does not count.
fn asked_for(console: &str, marker: &str, count: usize) -> Vec<usize> {
    console
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .filter_map(|line| line.trim_end().split_once(marker)?.1.parse().ok())
        .filter(|&number| number < count)
        .collect()
}

/// Boot the image once and echo its console, typing on it what the
/// self-test asks for.
fn boot_once(options: &Options, image: &Path) -> Result<Boot> {
    // A monitor of this run's own, for the power button.
    let monitor = workspace_root().join(format!("target/qemu-monitor-{}.sock", std::process::id()));
    let _ = fs::remove_file(&monitor);
    let mut child = qemu(options, image)?
        .arg("-monitor")
        .arg(format!("unix:{},server=on,wait=off", monitor.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", options.arch.qemu()))?;
    let mut keyboard = child.stdin.take().expect("stdin is piped");
    let mut typed = 0;
    let mut pressed = 0;
    let mut told = 0;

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
        let console = text(&output);
        loader_seen = loader_seen || console.contains(options.arch.started_marker());
        let asked = asked_for(&console, TYPE_MARKER, TYPED.len());
        while let Some(&line) = asked.get(typed) {
            let _ = keyboard.write_all(TYPED[line]);
            let _ = keyboard.flush();
            typed += 1;
        }
        if console.replace('\r', "").matches(POWERDOWN_MARKER).count() > pressed {
            pressed += 1;
            if let Err(error) = tell_monitor(&monitor, "system_powerdown") {
                println!("\nxtask: cannot press the power button: {error}");
            }
        }
        let asked = asked_for(&console, MONITOR_MARKER, MONITOR.len());
        while let Some(&number) = asked.get(told) {
            if let Err(error) = tell_monitor(&monitor, MONITOR[number]) {
                println!("\nxtask: cannot `{}`: {error}", MONITOR[number]);
            }
            told += 1;
        }
        if !loader_seen && started.elapsed() > FIRMWARE_TIMEOUT {
            break Err(Boot::FirmwareStalled);
        }
        if started.elapsed() > Duration::from_secs(options.timeout.into()) {
            break Err(Boot::TimedOut);
        }
        thread::sleep(Duration::from_millis(50));
    };
    if ended.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = reader.join();
    let _ = fs::remove_file(&monitor);
    Ok(match ended {
        Ok(status) => Boot::Exited(status, text(&output)),
        Err(outcome) => outcome,
    })
}

/// Give QEMU's monitor at `socket` a command.
fn tell_monitor(socket: &Path, command: &str) -> std::io::Result<()> {
    let mut monitor = std::os::unix::net::UnixStream::connect(socket)?;
    monitor.write_all(format!("{command}\n").as_bytes())?;
    // Wait for the monitor to take the command: it greets with a prompt, and
    // answers with another.
    monitor.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut answer = Vec::new();
    let mut buffer = [0u8; 256];
    while String::from_utf8_lossy(&answer).matches("(qemu) ").count() < 2 {
        let read = monitor.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        answer.extend_from_slice(&buffer[..read]);
    }
    Ok(())
}

/// Boot the kernel and require both the pass marker and the success exit
/// status. A boot in which the firmware never reaches the loader says
/// nothing about the kernel and is repeated.
fn test(mut options: Options) -> Result<()> {
    options.require_emulated("test")?;
    if !options.selftest {
        return Err("the configuration has no self-test: say y to CONFIG_SELFTEST".into());
    }
    // Tells the self-test that somebody types what it asks for
    // (`KESTREL-TYPE`, answered by `boot_once`).
    let cmdline = options.cmdline.take().unwrap_or_default();
    // The address the network card gets, and the server its BusyBox
    // `wget` fetches from and sends to.
    let port = http::serve().map_err(|e| format!("cannot start the HTTP server: {e}"))?;
    options.cmdline = Some(
        format!("{cmdline} typist {IP_CONFIG} selftest.http=10.0.2.2:{port}")
            .trim()
            .to_string(),
    );
    let image = build(&options)?;
    boot_until(&options, &image, &[PASS_MARKER])?;
    if cmdline.split(' ').any(|word| word.starts_with("selftest=")) {
        println!("xtask: the tests picked with `selftest=` passed; nothing else ran");
        return Ok(());
    }
    println!("xtask: self-test passed");
    // A second boot, as a machine whose root is on a disk boots: the
    // virtio disk `qemu` gives the machine holds BusyBox and a script
    // that runs as init.
    if busybox::built(&workspace_root(), options.arch)?.is_none() {
        println!(
            "xtask: BusyBox is not built (`cargo xtask busybox`); the boot from the disk is skipped"
        );
        return Ok(());
    }
    // The same from the NVMe disk and the USB stick. Then once more with drivers that keep
    // failing: the script must not notice.
    let mut boots = vec![
        ("vda", String::new(), ROOT_MARKER),
        ("nvme0n1", String::new(), ROOT_MARKER),
        // The stick, after the UFS disk; it takes its time to appear.
        ("sdb", " rootwait".into(), ROOT_MARKER),
    ];
    if options.features.contains(&"fault-injection") {
        let faults = format!(" driver_faults={FAULT_PERIOD}");
        boots.push(("vda", faults, RESTART_MARKER));
    }
    let mut booted = Ok(());
    for (disk, more, marker) in boots {
        options.cmdline = Some(
            format!(
                "{cmdline} {DHCP_CONFIG} root=/dev/{disk} init={}{more}",
                disk::ROOT_TEST
            )
            .trim()
            .to_string(),
        );
        let image = build(&options)?;
        booted = booted.and_then(|()| boot_until(&options, &image, &[ROOT_MARKER, marker]));
    }
    // Leave the self-test's command line behind in the boot image.
    options.cmdline = Some(format!("{cmdline} typist {IP_CONFIG}").trim().to_string());
    build(&options)?;
    booted?;
    println!("xtask: BusyBox booted from the virtio disk, the NVMe disk and the USB stick");
    Ok(())
}

/// What the script on the disk prints when it ran as init and every check
/// held.
const ROOT_MARKER: &str = "KESTREL-ROOT: PASS";
/// What the kernel prints when a driver that failed is back.
const RESTART_MARKER: &str = "driver restarted";
/// How often drivers fail in the last boot of a test, in points
/// (`kestrel_domain::inject`): more than a probe passes (1258 for the
/// network card), and few enough for several faults during the script.
const FAULT_PERIOD: u32 = 2000;

/// Boot `image` and require that the kernel prints all `markers` and stops
/// with the success status; a firmware that stalls is given a few tries.
fn boot_until(options: &Options, image: &Path, markers: &[&str]) -> Result<()> {
    for attempt in 1..=FIRMWARE_ATTEMPTS {
        match boot_once(options, image)? {
            Boot::FirmwareStalled => println!(
                "\nxtask: the firmware did not start the loader within {} s (attempt {attempt} of {FIRMWARE_ATTEMPTS})",
                FIRMWARE_TIMEOUT.as_secs()
            ),
            Boot::TimedOut => return Err(format!("timed out after {} s", options.timeout)),
            Boot::Exited(status, output) => {
                if let Some(marker) = markers.iter().find(|marker| !output.contains(**marker)) {
                    return Err(format!("the kernel did not print `{marker}` ({status})"));
                }
                let success = options.arch.qemu_status(KERNEL_SUCCESS);
                if status.code() != Some(success) {
                    return Err(format!(
                        "qemu exited with {status}, expected status {success}"
                    ));
                }
                return Ok(());
            }
        }
    }
    Err(format!(
        "the firmware stalled {FIRMWARE_ATTEMPTS} times in a row"
    ))
}

/// Boot the kernel once for each deliberate crash and require that it
/// reports a panic and stops with the failure status, or restarts if it
/// was asked to. A kernel that
/// hangs, resets or carries on has lost its last line of defence.
fn crash(mut options: Options) -> Result<()> {
    options.require_emulated("crash")?;
    let failure = options.arch.qemu_status(KERNEL_FAILURE);
    for &(kind, phrases, restarts) in CRASHES {
        let expected = if restarts { 0 } else { failure };
        options.cmdline = Some(kind.into());
        let image = build(&options)?;
        let mut attempts = 0;
        let (status, output) = loop {
            attempts += 1;
            match boot_once(&options, &image)? {
                Boot::Exited(status, output) => break (status, output),
                Boot::FirmwareStalled if attempts < FIRMWARE_ATTEMPTS => continue,
                Boot::FirmwareStalled => return Err("the firmware keeps stalling".into()),
                Boot::TimedOut => {
                    return Err(format!("`{kind}` hung instead of panicking"));
                }
            }
        };
        let report = output
            .split_once(PANIC_MARKER)
            .map(|(_, report)| report)
            .ok_or_else(|| format!("`{kind}` ended without a panic report ({status})"))?;
        if !phrases.iter().any(|phrase| report.contains(phrase)) {
            return Err(format!(
                "the panic report for `{kind}` mentions none of {phrases:?}"
            ));
        }
        if status.code() != Some(expected) {
            return Err(format!(
                "`{kind}`: qemu exited with {status}, expected status {expected}"
            ));
        }
        println!("\nxtask: `{kind}` ended in a panic report, as it should");
    }
    // Leave no crash request behind in the boot image.
    options.cmdline = None;
    build(&options)?;
    println!("xtask: every crash was contained");
    Ok(())
}

/// Build, for a board whose boot loader wants a boot image.
fn bootimg(options: &Options) -> Result<()> {
    if options.machine().emulated() {
        return Err(format!(
            "board {} runs in QEMU and has no boot image; configure a real machine, \
             for example `cargo xtask oneplus-enchilada_defconfig`",
            options.machine().name
        ));
    }
    build(options).map(|_| ())
}
