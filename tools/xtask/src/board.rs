// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Boot images for real machines.
//!
//! A board is a device tree source in `arch/arm64/boot/dts/<vendor>/` and the way its
//! boot loader wants a kernel packaged. For a phone that is an Android
//! boot image: the kernel compressed with gzip, the device tree appended
//! to it, wrapped by `mkbootimg` with the load offsets the boot loader
//! expects.
//!
//! Before anything is packaged, the device tree is read with the kernel's
//! own parser and checked for what the kernel will look for: a mistake in
//! it is much cheaper to find here than on the machine.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use kestrel_core::bootinfo::{MemoryKind, MemoryRegion};
use kestrel_core::fdt::{self, Fdt};

type Result<T> = std::result::Result<T, String>;

/// How a board's boot loader wants its kernel.
pub struct Board {
    pub name: &'static str,
    /// The device tree source, under `arch/arm64/boot/dts/`, without its
    /// `.dts`. A file of the same name ending in `.overlay-labels` lists
    /// the labels the boot loader's overlay refers to, if there is one.
    dts: &'static str,
    /// Device tree sources of Kestrel's own included after it, under the
    /// same directory: what Kestrel needs that Linux's tree does not say.
    dtsi: &'static [&'static str],
    /// One more, last, when the USB debug console is built in
    /// (`CONFIG_USB_CONSOLE`).
    usb_console_dtsi: Option<&'static str>,
    /// What the root of its device tree must be compatible with.
    compatible: &'static str,
    cpus: usize,
    /// Start of RAM; the kernel is loaded 0x80000 above it.
    ram_base: u64,
    /// RAM size assumed for the check. The boot loader fills in the real
    /// one.
    ram_size: u64,
    /// `mkbootimg` arguments.
    base: &'static str,
    kernel_offset: &'static str,
    ramdisk_offset: &'static str,
    second_offset: &'static str,
    tags_offset: &'static str,
    page_size: &'static str,
}

pub const BOARDS: &[Board] = &[Board {
    name: "oneplus-enchilada",
    dts: "qcom/sdm845-oneplus-enchilada",
    dtsi: &["qcom/sdm845-oneplus-enchilada-kestrel.dtsi"],
    usb_console_dtsi: Some("qcom/sdm845-oneplus-enchilada-usbcon.dtsi"),
    compatible: "oneplus,enchilada",
    cpus: 8,
    ram_base: 0x8000_0000,
    ram_size: 6 << 30,
    base: "0x00000000",
    kernel_offset: "0x00008000",
    ramdisk_offset: "0x01000000",
    second_offset: "0x00f00000",
    tags_offset: "0x00000100",
    page_size: "4096",
}];

/// The board called `name`, if it needs a boot image.
pub fn find(name: &str) -> Option<&'static Board> {
    BOARDS.iter().find(|board| board.name == name)
}

fn run(command: &mut Command, what: &str) -> Result<()> {
    let status = command
        .status()
        .map_err(|e| format!("cannot run {what}: {e} (is it installed?)"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{what} failed"))
    }
}

fn require(condition: bool, what: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(format!("device tree check: {what}"))
    }
}

/// Check that the device tree in `blob` has what the kernel looks for on
/// `board`, by asking the kernel's own parser.
fn check(board: &Board, blob: &[u8]) -> Result<()> {
    // The memory node comes without a size. Put one in, as the boot
    // loader will: two cells of address, then two of size.
    let mut blob = blob.to_vec();
    let empty: Vec<u8> = [0, board.ram_base as u32, 0, 0]
        .iter()
        .flat_map(|cell: &u32| cell.to_be_bytes())
        .collect();
    let position = blob
        .windows(empty.len())
        .position(|window| window == empty)
        .ok_or("device tree check: no memory node for the boot loader to fill in")?;
    blob[position + 8..position + 16].copy_from_slice(&board.ram_size.to_be_bytes());

    let tree = Fdt::new(&blob).ok_or("device tree check: the kernel cannot parse the blob")?;
    let root = tree.root().ok_or("device tree check: no root node")?;
    require(
        root.is_compatible(board.compatible),
        "the root node names another board",
    )?;
    require(
        root.property("qcom,msm-id").is_some() && root.property("qcom,board-id").is_some(),
        "the identifiers the boot loader matches on are missing",
    )?;

    let cpus: Vec<u64> = tree
        .find("/cpus")
        .ok_or("device tree check: no /cpus node")?
        .children()
        .filter(|node| node.string("device_type") == Some("cpu"))
        .filter_map(|node| node.reg().next())
        .map(|(id, _)| id)
        .collect();
    let mut distinct = cpus.clone();
    distinct.sort_unstable();
    distinct.dedup();
    require(
        cpus.len() == board.cpus && distinct.len() == board.cpus,
        "wrong number of CPUs, or two with the same identifier",
    )?;
    let method = tree.find("/psci").and_then(|node| node.string("method"));
    require(
        matches!(method, Some("smc" | "hvc")),
        "no way to start the other CPUs",
    )?;

    let controller = tree
        .compatible("arm,gic-v3")
        .ok_or("device tree check: no interrupt controller")?;
    let frames: Vec<(u64, u64)> = controller.reg().collect();
    require(
        frames.len() >= 2 && frames[1].1 >= 0x2_0000 * board.cpus as u64,
        "the interrupt controller lacks a redistributor per CPU",
    )?;
    let timer = tree
        .compatible("arm,armv8-timer")
        .ok_or("device tree check: no timer")?;
    require(
        timer.cells("interrupts").count() == 12,
        "the timer does not list four interrupts",
    )?;

    // The memory map as the kernel will build it, with the kernel where
    // the boot loader puts it.
    let mut regions = [MemoryRegion {
        start: 0,
        len: 0,
        kind: MemoryKind::RESERVED,
        reserved: 0,
    }; 128];
    let kernel = (board.ram_base + 0x8_0000, 4 << 20);
    let count = fdt::memory_map(&tree, &[kernel], &mut regions)
        .ok_or("device tree check: the memory map has too many pieces")?;
    let regions = &regions[..count];
    let kind_at = |address: u64| {
        regions
            .iter()
            .find(|region| region.start <= address && address < region.end())
            .map(|region| region.kind)
    };
    require(
        kind_at(kernel.0) == Some(MemoryKind::LOADER),
        "the kernel's load address is not RAM",
    )?;
    let reserved: Vec<(u64, u64)> = tree
        .find("/reserved-memory")
        .ok_or("device tree check: no reserved memory")?
        .children()
        .flat_map(|node| node.reg())
        .collect();
    require(reserved.len() >= 10, "suspiciously little reserved memory")?;
    for &(start, len) in &reserved {
        require(
            len > 0
                && kind_at(start) == Some(MemoryKind::RESERVED)
                && kind_at(start + len - 1) == Some(MemoryKind::RESERVED),
            "a reserved range is usable in the memory map",
        )?;
        require(
            start + len <= kernel.0 || kernel.0 + kernel.1 <= start,
            "a reserved range overlaps the kernel",
        )?;
    }
    let usable: u64 = regions
        .iter()
        .filter(|region| region.kind == MemoryKind::USABLE)
        .map(|region| region.len)
        .sum();
    require(usable > board.ram_size / 2, "most of the RAM is not usable")?;

    // The screen, if the tree describes one, must lie in reserved memory:
    // that is what lets a driver claim it as a device.
    let mut screen = None;
    tree.for_each(&mut |node| {
        if node.is_compatible("simple-framebuffer") {
            screen = Some(node);
        }
        screen.is_none()
    });
    if let Some(node) = screen {
        let number = |name: &str| node.u32(name).unwrap_or(0) as u64;
        let (width, height, stride) = (number("width"), number("height"), number("stride"));
        // Its memory is in `reg`, or in the reserved-memory node that
        // `memory-region` names (Linux's trees for phones do that).
        let (start, len) = node
            .reg()
            .next()
            .or_else(|| tree.by_phandle(node.u32("memory-region")?)?.reg().next())
            .ok_or("device tree check: the framebuffer has no memory")?;
        require(
            width > 0 && height > 0 && stride >= 4 * width && stride * height <= len,
            "the framebuffer's size does not fit its memory",
        )?;
        require(
            reserved
                .iter()
                .any(|&(from, size)| from <= start && start + len <= from + size),
            "the framebuffer is not in reserved memory",
        )?;
        println!(
            "xtask: device tree ok: {} CPUs, {} MiB of {} usable, {} reserved ranges, {width}x{height} screen",
            cpus.len(),
            usable >> 20,
            board.ram_size >> 20,
            reserved.len()
        );
    } else {
        println!(
            "xtask: device tree ok: {} CPUs, {} reserved ranges, no screen",
            cpus.len(),
            reserved.len()
        );
    }
    Ok(())
}

/// Check that every label resolves to the sink, with the kernel's parser.
fn check_overlay_sink(blob: &[u8], labels: &[String]) -> Result<()> {
    if labels.is_empty() {
        return Ok(());
    }
    let tree = Fdt::new(blob).ok_or("device tree check: the kernel cannot parse the blob")?;
    let sink = format!("/{OVERLAY_SINK}");
    require(
        tree.find(&sink)
            .and_then(|node| node.u32("phandle"))
            .is_some(),
        "the overlay sink is missing or has no phandle",
    )?;
    let symbols = tree
        .find("/__symbols__")
        .ok_or("device tree check: no __symbols__ node")?;
    for label in labels {
        require(
            symbols.string(label) == Some(sink.as_str()),
            "a label does not resolve to the overlay sink",
        )?;
    }
    println!(
        "xtask: device tree accepts overlays that refer to any of {} labels",
        labels.len()
    );
    Ok(())
}

/// Run the C preprocessor over device tree source `source`, as Linux's
/// build does: its `#include`s of other trees and of `include/dt-bindings`
/// headers, and the macros those headers define.
fn preprocess(root: &Path, source: &Path, extra: &[PathBuf]) -> Result<String> {
    let directory = source
        .parent()
        .ok_or("a device tree source without a directory")?;
    // Further sources follow the first: all but the last go in through
    // `-include`, in order, before the last, which is the input. Each sees
    // the labels and macros of those before it.
    let (input, before) = match extra.split_last() {
        Some((last, others)) => (last.as_path(), others),
        None => (source, &[][..]),
    };
    let mut includes = Vec::new();
    if !extra.is_empty() {
        for file in core::iter::once(source).chain(before.iter().map(PathBuf::as_path)) {
            includes.push(std::ffi::OsString::from("-include"));
            includes.push(file.as_os_str().to_owned());
        }
    }
    let output = Command::new("cpp")
        .args([
            "-nostdinc",
            "-undef",
            "-D__DTS__",
            "-x",
            "assembler-with-cpp",
            "-P",
        ])
        .arg("-I")
        .arg(root.join("include"))
        .arg("-I")
        .arg(directory)
        .args(&includes)
        .arg(input)
        .output()
        .map_err(|e| format!("running cpp (the C preprocessor, needed for device trees): {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "cpp failed on {}:\n{}",
            source.display(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| format!("cpp output: {e}"))
}

/// Name of the node that takes in what a boot loader's overlay adds.
const OVERLAY_SINK: &str = "kestrel,overlay-sink";

/// The labels in the file at `path`, if there is one: one per line, `#`
/// starts a comment.
fn overlay_labels(path: &Path) -> Result<Vec<String>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let labels: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(String::from)
        .collect();
    let valid = |label: &String| {
        label
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    };
    match labels.iter().find(|label| !valid(label)) {
        Some(bad) => Err(format!("{}: `{bad}` is not a label", path.display())),
        None => Ok(labels),
    }
}

/// Device tree source that makes a tree accept an overlay which refers to
/// `labels`: every label resolves to one node, the sink, which the kernel
/// never looks at. Whatever the overlay adds to or changes in the nodes
/// it believes it is addressing ends up there.
///
/// Some boot loaders merge an overlay kept on the machine (Android's
/// `dtbo` partition) into the tree a boot image brings and refuse to boot
/// when a label is missing. This is how a tree that has nothing to do
/// with that overlay passes.
fn overlay_sink(labels: &[String]) -> String {
    let mut source = format!(
        "\n/ {{\n\t{OVERLAY_SINK} {{\n\t\tphandle = <0x4b53>;\n\t}};\n\n\t__symbols__ {{\n"
    );
    for label in labels {
        source.push_str(&format!("\t\t{label} = \"/{OVERLAY_SINK}\";\n"));
    }
    source.push_str("\t};\n};\n");
    source
}

/// Package the flat kernel image at `kernel` for `board`. Returns the
/// path of the boot image.
pub fn package(
    root: &Path,
    board: &Board,
    kernel: &Path,
    cmdline: &str,
    initramfs: &Path,
    usb_console: bool,
) -> Result<PathBuf> {
    let base = root.join("arch/arm64/boot/dts").join(board.dts);
    let source = base.with_extension("dts");
    let out = root.join("target/boards").join(board.name);
    fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let path = |name: &str| out.join(name);

    let labels = overlay_labels(&base.with_extension("overlay-labels"))?;
    let extra: Vec<PathBuf> = board
        .dtsi
        .iter()
        .copied()
        .chain(board.usb_console_dtsi.filter(|_| usb_console))
        .map(|dtsi| root.join("arch/arm64/boot/dts").join(dtsi))
        .collect();
    let mut text = preprocess(root, &source, &extra)?;
    if !labels.is_empty() {
        text.push_str(&overlay_sink(&labels));
    }
    let complete = path("kestrel.dts");
    fs::write(&complete, text).map_err(|e| e.to_string())?;

    let dtb = path("kestrel.dtb");
    run(
        Command::new("dtc")
            .args(["-q", "-I", "dts", "-O", "dtb", "-o"])
            .arg(&dtb)
            .arg(&complete),
        "dtc",
    )?;
    let blob = fs::read(&dtb).map_err(|e| e.to_string())?;
    check(board, &blob)?;
    check_overlay_sink(&blob, &labels)?;

    // The kernel compressed, with the device tree right behind it: the
    // form in which this kind of boot loader looks for both.
    let compressed = path("Image.gz");
    let output = File::create(&compressed).map_err(|e| e.to_string())?;
    run(
        Command::new("gzip")
            .args(["-9", "-n", "-c"])
            .arg(kernel)
            .stdout(Stdio::from(output)),
        "gzip",
    )?;
    let mut combined = fs::read(&compressed).map_err(|e| e.to_string())?;
    combined.extend_from_slice(&blob);
    let with_tree = path("Image.gz-dtb");
    fs::write(&with_tree, combined).map_err(|e| e.to_string())?;

    // The boot loader loads the ramdisk and names it in the device tree:
    // the same initramfs QEMU boots with.
    let ramdisk = initramfs.to_path_buf();

    let image = path("boot.img");
    run(
        Command::new("mkbootimg")
            .arg("--kernel")
            .arg(&with_tree)
            .arg("--ramdisk")
            .arg(&ramdisk)
            .args(["--base", board.base])
            .args(["--kernel_offset", board.kernel_offset])
            .args(["--ramdisk_offset", board.ramdisk_offset])
            .args(["--second_offset", board.second_offset])
            .args(["--tags_offset", board.tags_offset])
            .args(["--pagesize", board.page_size])
            .args(["--cmdline", cmdline])
            .arg("-o")
            .arg(&image),
        "mkbootimg",
    )?;
    Ok(image)
}
