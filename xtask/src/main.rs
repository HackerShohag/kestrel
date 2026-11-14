// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Build, run, test and audit tooling for Kestrel.
//!
//! ```text
//! cargo xtask build [--release]
//! cargo xtask run   [--release] [--smp N] [--mem MIB] [--kvm] [--cpu MODEL]
//! cargo xtask test  [--release] [--smp N] [--mem MIB] [--kvm] [--cpu MODEL]
//! cargo xtask audit
//! cargo xtask miri
//! ```

mod audit;
mod fat;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

const KERNEL_TARGET: &str = "x86_64-unknown-none";
const LOADER_TARGET: &str = "x86_64-unknown-uefi";

/// QEMU exit status for `ExitCode::Success` in `kestrel_core::power`:
/// the debug-exit device reports `(value << 1) | 1`.
const QEMU_SUCCESS: i32 = (0x10 << 1) | 1;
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
    release: bool,
    smp: u32,
    memory_mib: u32,
    kvm: bool,
    /// QEMU CPU model, for example `max,-x2apic`.
    cpu: Option<String>,
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or_else(|| "help".into());
    let result = parse_options(args).and_then(|options| match command.as_str() {
        "build" => build(&options).map(|_| ()),
        "run" => run(&options),
        "test" => test(&options),
        "audit" => audit::run(&workspace_root()),
        "miri" => miri(),
        "help" | "--help" | "-h" => {
            println!("usage: cargo xtask <build|run|test|audit|miri> [--release] [--smp N] [--mem MIB] [--kvm] [--cpu MODEL]");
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
        release: false,
        smp: 4,
        memory_mib: 512,
        kvm: false,
        cpu: None,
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
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    Ok(options)
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives one level below the workspace root")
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

/// Build the loader and the kernel and write them into a FAT32 image of an
/// EFI system partition. Returns the path of the image.
fn build(options: &Options) -> Result<PathBuf> {
    cargo_build("kestrel-kernel", KERNEL_TARGET, options.release)?;
    cargo_build("kestrel-boot", LOADER_TARGET, options.release)?;

    let root = workspace_root();
    let profile = if options.release { "release" } else { "debug" };
    let target = root.join("target");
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
    copy(
        target.join(KERNEL_TARGET).join(profile).join("kestrel"),
        esp.join("kestrel/kernel.elf"),
    )?;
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

fn qemu(options: &Options, esp: &Path) -> Result<Command> {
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
        .map_err(|e| format!("cannot run qemu-system-x86_64: {e}"))?;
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
        .map_err(|e| format!("cannot run qemu-system-x86_64: {e}"))?;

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
        loader_seen = loader_seen || text(&output).contains(LOADER_MARKER);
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
                if status.code() != Some(QEMU_SUCCESS) {
                    return Err(format!(
                        "qemu exited with {status}, expected status {QEMU_SUCCESS}"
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
