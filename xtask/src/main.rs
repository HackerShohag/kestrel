//! Build, run, test and audit tooling for Kestrel.
//!
//! ```text
//! cargo xtask build [--release]
//! cargo xtask run   [--release] [--smp N] [--mem MIB] [--kvm] [--cpu MODEL]
//! cargo xtask test  [--release] [--smp N] [--mem MIB] [--kvm] [--cpu MODEL]
//! cargo xtask audit
//! ```

mod audit;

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
        "help" | "--help" | "-h" => {
            println!("usage: cargo xtask <build|run|test|audit> [--release] [--smp N] [--mem MIB] [--kvm] [--cpu MODEL]");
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

/// Build the loader and the kernel and lay them out as an EFI system
/// partition directory. Returns that directory.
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
    Ok(esp)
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
        .args([
            "-drive",
            &format!("format=raw,file=fat:rw:{}", esp.display()),
        ])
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

/// Boot the kernel, echo its console, and require both the pass marker and
/// the success exit status.
fn test(options: &Options) -> Result<()> {
    let esp = build(options)?;
    let mut child = qemu(options, &esp)?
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

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if started.elapsed() > TEST_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(format!("timed out after {} s", TEST_TIMEOUT.as_secs()));
        }
        thread::sleep(Duration::from_millis(50));
    };
    let _ = reader.join();

    let output = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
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
    Ok(())
}
