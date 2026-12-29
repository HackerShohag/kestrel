// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `cargo xtask linux-source`: the Linux release that drivers are
//! translated from.
//!
//! Stage 5 rewrites Linux C drivers in safe Rust, against one pinned
//! release so that every translation reads the same code: the latest
//! stable release when it was pinned (the user's choice, 2026-11-21, over
//! the spec's long-term release). Its
//! source is downloaded (checked against kernel.org's published SHA-256)
//! and unpacked under `target/linux/`, never into the tree: no C is part
//! of Kestrel. A translated file names the file of this release it comes
//! from and carries that file's copyright lines.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Arch, Result};

/// The latest stable release on 2026-11-21.
pub const VERSION: &str = "7.3.5";
const SHA256: &str = "8f293f83d54f0b7b9be56863ebc5e4ea79d73e530b4ae55c572be97ef39f0990";

/// Where the source is unpacked.
pub fn dir(root: &Path) -> PathBuf {
    root.join("target/linux").join(format!("linux-{VERSION}"))
}

fn run(command: &mut Command) -> Result<()> {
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

/// Download, check and unpack the release, if that was not done yet.
pub fn source(root: &Path) -> Result<()> {
    let source = dir(root);
    if source.join("MAINTAINERS").exists() {
        println!("xtask: Linux {VERSION} is in {}", source.display());
        return Ok(());
    }
    let base = root.join("target/linux");
    fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    let tarball = base.join(format!("linux-{VERSION}.tar.xz"));
    if !tarball.exists() {
        let major = VERSION.split('.').next().unwrap_or("7");
        let url =
            format!("https://cdn.kernel.org/pub/linux/kernel/v{major}.x/linux-{VERSION}.tar.xz");
        println!("xtask: downloading {url}");
        // About 150 MB: an interrupted download goes on where it stopped.
        let partial = tarball.with_extension("part");
        run(Command::new("curl")
            .args(["-sSfL", "-C", "-", "-o"])
            .arg(&partial)
            .arg(&url))?;
        fs::rename(&partial, &tarball).map_err(|e| e.to_string())?;
    }
    let sum = Command::new("sha256sum")
        .arg(&tarball)
        .output()
        .map_err(|e| format!("cannot run sha256sum: {e}"))?;
    let sum = String::from_utf8_lossy(&sum.stdout);
    if sum.split_whitespace().next() != Some(SHA256) {
        let _ = fs::remove_file(&tarball);
        return Err(format!(
            "{} does not have the published SHA-256; removed it",
            tarball.display()
        ));
    }
    println!("xtask: unpacking into {}", base.display());
    run(Command::new("tar")
        .arg("-xJf")
        .arg(&tarball)
        .arg("-C")
        .arg(&base))?;
    println!("xtask: Linux {VERSION} is in {}", source.display());
    Ok(())
}

/// What Linux needs to run on the trace machine (`cargo xtask
/// difftrace`), on top of `tinyconfig`: the virtio, NVMe and USB
/// drivers Kestrel's are compared with and the PCI transport under them, the machine's IOMMU,
/// a serial console, an initramfs, and the network for `ip=`. No
/// partition parsers: Kestrel's block layer reads no table on a virtio
/// disk either, and their reads would only be noise before the workload.
/// Built for speed, with the timers of a distribution's kernel. `cargo
/// xtask bench` needs the same drivers, on top of `defconfig`.
const TRACE_CONFIG: &str = "\
CONFIG_64BIT=y
CONFIG_SMP=y
CONFIG_CC_OPTIMIZE_FOR_PERFORMANCE=y
CONFIG_HIGH_RES_TIMERS=y
CONFIG_NO_HZ_IDLE=y
CONFIG_NR_CPUS=64
CONFIG_PRINTK=y
CONFIG_PRINTK_TIME=y
CONFIG_BUG=y
CONFIG_TTY=y
CONFIG_BINFMT_ELF=y
CONFIG_BINFMT_SCRIPT=y
CONFIG_BLK_DEV_INITRD=y
CONFIG_DEVTMPFS=y
CONFIG_PROC_FS=y
CONFIG_SYSFS=y
CONFIG_TMPFS=y
CONFIG_MULTIUSER=y
CONFIG_FUTEX=y
CONFIG_EPOLL=y
CONFIG_SHMEM=y
CONFIG_POSIX_TIMERS=y
CONFIG_PCI=y
CONFIG_PCI_MSI=y
CONFIG_VIRTIO_MENU=y
CONFIG_VIRTIO=y
CONFIG_VIRTIO_PCI=y
CONFIG_BLOCK=y
CONFIG_BLK_DEV=y
CONFIG_VIRTIO_BLK=y
CONFIG_BLK_DEV_NVME=y
CONFIG_EXPERT=y
CONFIG_SCSI=y
CONFIG_BLK_DEV_SD=y
CONFIG_INPUT=y
CONFIG_INPUT_EVDEV=y
CONFIG_HID_SUPPORT=y
CONFIG_USB_SUPPORT=y
CONFIG_USB=y
CONFIG_USB_XHCI_HCD=y
CONFIG_USB_STORAGE=y
CONFIG_USB_KBD=y
CONFIG_USB_MOUSE=y
CONFIG_PARTITION_ADVANCED=y
CONFIG_NET=y
CONFIG_INET=y
CONFIG_PACKET=y
CONFIG_UNIX=y
CONFIG_NETDEVICES=y
CONFIG_NET_CORE=y
CONFIG_VIRTIO_NET=y
CONFIG_ETHERNET=y
CONFIG_NET_VENDOR_INTEL=y
CONFIG_E1000E=y
CONFIG_IP_PNP=y
CONFIG_HW_RANDOM=y
CONFIG_HW_RANDOM_VIRTIO=y
CONFIG_IOMMU_SUPPORT=y
CONFIG_IOMMU_DEFAULT_DMA_STRICT=y
";

/// Which Linux to build.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flavor {
    /// The smallest that has the drivers: its traces show nothing else.
    Trace,
    /// As Linux configures itself (`defconfig`), for `cargo xtask bench`.
    /// `tinyconfig` would not be fair: it saves memory where that costs
    /// speed (`SLUB_TINY`, for one).
    Bench,
}

impl Flavor {
    /// The configuration it starts from.
    pub fn base(self) -> &'static str {
        match self {
            Flavor::Trace => "tinyconfig",
            Flavor::Bench => "defconfig",
        }
    }
}

/// The options `TRACE_CONFIG` turns off, which `tinyconfig` or a default
/// would otherwise leave on.
const TRACE_CONFIG_OFF: &[&str] = &[
    "VIRTIO_PCI_LEGACY",
    "MSDOS_PARTITION",
    "EFI_PARTITION",
    "IPV6",
    "NVME_MULTIPATH",
    "NVME_HWMON",
    // Kestrel's keyboard and mouse drivers are the simple ones of Linux.
    "USB_HID",
    "USB_EHCI_HCD",
];

/// The parts of the trace machine that differ by architecture. x86 boots
/// from an ESP through the firmware, as Kestrel's loader does, so the
/// command line and the initramfs are built in (the firmware's boot entry
/// passes none); arm64 is loaded by QEMU and takes them from it.
fn trace_config_for(arch: Arch) -> &'static str {
    match arch {
        Arch::X86_64 => {
            "\
CONFIG_X86_X2APIC=y
CONFIG_ACPI=y
CONFIG_PCI_MMCONFIG=y
CONFIG_INTEL_IOMMU=y
CONFIG_INTEL_IOMMU_DEFAULT_ON=y
CONFIG_IRQ_REMAP=y
CONFIG_SERIAL_8250=y
CONFIG_SERIAL_8250_CONSOLE=y
CONFIG_EFI=y
CONFIG_EFI_STUB=y
CONFIG_CMDLINE_BOOL=y
"
        }
        Arch::Aarch64 => {
            "\
CONFIG_PCI_HOST_GENERIC=y
CONFIG_ARM_SMMU_V3=y
CONFIG_ARM_GIC_V3=y
CONFIG_SERIAL_AMBA_PL011=y
CONFIG_SERIAL_AMBA_PL011_CONSOLE=y
CONFIG_ARM_PSCI_FW=y
"
        }
    }
}

/// `make`'s `ARCH` for `arch`, its cross compiler, and the image it builds.
fn kbuild(
    arch: Arch,
) -> (
    &'static str,
    Option<&'static str>,
    &'static str,
    &'static str,
) {
    match arch {
        Arch::X86_64 => ("x86_64", None, "bzImage", "arch/x86/boot/bzImage"),
        Arch::Aarch64 => (
            "arm64",
            Some("aarch64-linux-gnu-"),
            "Image",
            "arch/arm64/boot/Image",
        ),
    }
}

/// Build Linux for the trace machine of `arch` in `target/linux/build-<arch>`,
/// or `build-<arch>-bench` (out of the source tree), and return its image. `builtin` is the command
/// line and the initramfs to build in, for x86. Configured again only when
/// what it is configured from changes.
pub fn build(
    root: &Path,
    arch: Arch,
    flavor: Flavor,
    builtin: Option<(&str, &Path)>,
) -> Result<PathBuf> {
    source(root)?;
    let source = dir(root);
    let suffix = match flavor {
        Flavor::Trace => "",
        Flavor::Bench => "-bench",
    };
    let out = root
        .join("target/linux")
        .join(format!("build-{}{suffix}", arch.dir()));
    fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    let (make_arch, cross, target, image) = kbuild(arch);
    let make = || {
        let mut command = Command::new("make");
        command
            .current_dir(&source)
            .arg(format!("O={}", out.display()))
            .arg(format!("ARCH={make_arch}"));
        if let Some(cross) = cross {
            command.arg(format!("CROSS_COMPILE={cross}"));
        }
        command
    };
    let mut fragment = String::from(TRACE_CONFIG);
    fragment.push_str(trace_config_for(arch));
    match flavor {
        Flavor::Trace => {
            for option in TRACE_CONFIG_OFF {
                fragment.push_str(&format!("# CONFIG_{option} is not set\n"));
            }
        }
        // `defconfig` has the full HID driver, which rules these two out.
        Flavor::Bench => {
            fragment = fragment.replace("CONFIG_USB_KBD=y\nCONFIG_USB_MOUSE=y\n", "");
        }
    }
    if let Some((cmdline, initramfs)) = builtin {
        fragment.push_str(&format!("CONFIG_CMDLINE=\"{cmdline}\"\n"));
        fragment.push_str(&format!(
            "CONFIG_INITRAMFS_SOURCE=\"{}\"\n",
            initramfs.display()
        ));
    }
    let fragment_path = out.join("kestrel-trace.config");
    let configured = fs::read_to_string(&fragment_path).ok() == Some(fragment.clone())
        && out.join(".config").exists();
    if !configured {
        println!(
            "xtask: configuring Linux {VERSION} for the {} trace machine",
            arch.dir()
        );
        fs::write(&fragment_path, &fragment).map_err(|e| e.to_string())?;
        run(make()
            .arg(flavor.base())
            .stdout(std::process::Stdio::null()))?;
        run(Command::new(source.join("scripts/kconfig/merge_config.sh"))
            .current_dir(&source)
            .env("ARCH", make_arch)
            .args(["-m", "-O"])
            .arg(&out)
            .arg(out.join(".config"))
            .arg(&fragment_path)
            .stdout(std::process::Stdio::null()))?;
        run(make()
            .arg("olddefconfig")
            .stdout(std::process::Stdio::null()))?;
        // merge_config only warns about an option that did not stick.
        let config = fs::read_to_string(out.join(".config")).map_err(|e| e.to_string())?;
        let missing: Vec<&str> = fragment
            .lines()
            .filter(|line| line.starts_with("CONFIG_") && !line.starts_with("CONFIG_CMDLINE"))
            .filter(|line| !config.lines().any(|have| have == *line))
            .collect();
        if !missing.is_empty() {
            let _ = fs::remove_file(&fragment_path);
            return Err(format!("Linux did not take: {}", missing.join(", ")));
        }
    }
    let jobs = std::thread::available_parallelism().map_or(4, |n| n.get());
    println!(
        "xtask: building Linux {VERSION} ({target}) for the {} trace machine",
        arch.dir()
    );
    run(make().arg(format!("-j{jobs}")).arg("-s").arg(target))?;
    Ok(out.join(image))
}
