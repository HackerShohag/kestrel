// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The root file system: a RAM file system with the initramfs the boot
//! loader brought unpacked into it, as in Linux. And `/data`: Kestrel's
//! log-structured file system on a RAM disk, until there are real disks
//! (Stage 5).

use alloc::sync::Arc;

use kestrel_blk::Disk;
use kestrel_blk::ramdisk::RamDisk;
use kestrel_core::sync::Once;
use kestrel_core::{boot, cpu, info, warn};
use kestrel_lfs::Lfs;
use kestrel_vfs::{FileType, Vfs, cpio, ramfs};

static ROOT: Once<Vfs> = Once::new();
static DATA: Once<Lfs> = Once::new();
/// The file system `root=` names, once mounted.
static ROOT_DISK: Once<Lfs> = Once::new();

/// Page cache blocks for the root disk: 16 MiB.
const ROOT_CACHE: usize = 4096;

/// The RAM disk behind `/data`: 32 MiB. Memory is taken only as it is
/// written.
const DATA_BLOCKS: u64 = 8192;
/// Page cache blocks for `/data`: 4 MiB.
const DATA_CACHE: usize = 1024;
/// `/dev/ram0`, a spare RAM disk as a block device (for test suites that
/// want a device of their own): 320 MiB, taking memory only as written.
const RAM0_BLOCKS: u64 = 81_920;

/// Make the root file system and unpack the initramfs into it. A damaged
/// archive leaves what was unpacked before the damage.
pub fn mount() {
    // A tmpfs of half the memory, as Linux's root file system is: files
    // cannot take the memory the kernel itself needs.
    let half = kestrel_core::mm::frame::stats().total as u64 * 4096 / 2;
    let vfs = ROOT.call_once(|| Vfs::new(ramfs::tmpfs(half)));
    let Some(archive) = boot::initrd() else {
        info!("root file system: empty (no initramfs)");
        return;
    };
    match cpio::unpack(vfs, &vfs.root(), archive) {
        Ok(members) => info!(
            "root file system: initramfs of {} KiB, {} members",
            archive.len().div_ceil(1024),
            members
        ),
        Err(error) => warn!("root file system: the initramfs is damaged ({error:?})"),
    }
}

/// The disk name in `root=`'s `value`, if it is one Kestrel boots from:
/// `/dev/vda` or `vda`. Linux's other forms (`PARTUUID=`, `PARTLABEL=`,
/// `UUID=`, `LABEL=`, a device number such as `fe00` or `8:1`) give
/// `None`, and the option is ignored: boot loaders add them for their own
/// system (the OnePlus 6's adds `root=PARTUUID=...` for Android), which
/// Kestrel does not boot, as it ignores their `init=`.
pub fn root_disk(value: &str) -> Option<&str> {
    let name = value.strip_prefix("/dev/").unwrap_or(value);
    let named = !name.is_empty()
        && !name.contains(['=', ':', '/'])
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    // A bare hexadecimal number is a device number to Linux.
    let number = value == name && name.chars().all(|c| c.is_ascii_hexdigit());
    (named && !number).then_some(name)
}

/// Mount the disk `root=` names (`/dev/vda`, or just `vda`) on `/root`
/// and move `/dev`, `/proc`, `/sys` and `/data` there, as Linux's
/// `prepare_namespace` does; returns `/root`, the directory to start
/// init in as its root. The disk holds Kestrel's log-structured file
/// system; `ro` on the command line mounts it read-only. With `wait`
/// (`rootwait`) the disk may take its time to appear, as a USB stick does.
/// Needs the drivers started.
pub fn mount_root(
    device: &str,
    read_only: bool,
    wait: bool,
) -> Result<Arc<kestrel_vfs::Location>, alloc::string::String> {
    use alloc::format;
    let name = device.strip_prefix("/dev/").unwrap_or(device);
    if wait && kestrel_blk::genhd::find(name).is_none() {
        info!("Waiting for root device /dev/{name}...");
        while kestrel_blk::genhd::find(name).is_none() {
            kestrel_sched::sleep(core::time::Duration::from_millis(5));
        }
    }
    let entry = kestrel_blk::genhd::find(name).ok_or_else(|| format!("no disk {name}"))?;
    let disk = Arc::new(Disk::new(entry.device));
    let fs = Lfs::mount(disk, ROOT_CACHE, cpu::present_count())
        .map_err(|error| format!("{name} holds no file system Kestrel mounts ({error:?})"))?;
    let vfs = root();
    let top = vfs.root();
    let fail = |what: &str, error: kestrel_vfs::Errno| format!("{what}: {error:?}");
    if vfs.stat(&top, "/root", true).is_err() {
        vfs.make_node(&top, "/root", FileType::Directory, 0o700, (0, 0))
            .map_err(|error| fail("/root", error))?;
    }
    let disk_root = fs.root();
    vfs.mount_with(&top, "/root", disk_root, read_only)
        .map_err(|error| fail("mounting /root", error))?;
    ROOT_DISK.call_once(|| fs);
    for place in ["/dev", "/proc", "/sys", "/data"] {
        let moved = format!("/root{place}");
        if vfs.stat(&top, &moved, true).is_err() {
            kestrel_core::warn!("root: {name} has no {place}; it stays out of sight");
            continue;
        }
        let mounted = vfs
            .resolve(&top, place, true)
            .map_err(|error| fail(place, error))?;
        vfs.mount(&top, &moved, mounted.inode().clone())
            .map_err(|error| fail(&moved, error))?;
    }
    info!(
        "root: {name}, log-structured file system{}",
        if read_only { ", read-only" } else { "" }
    );
    vfs.resolve(&top, "/root", true)
        .map_err(|error| fail("/root", error))
}

/// The largest firmware file the loader reads.
const FIRMWARE_MAX: usize = 64 << 20;

/// Read the firmware `name` for `kernel::firmware`, from the places
/// Linux looks (`fw_path`): `firmware_class.path=` first, then
/// `/lib/firmware/updates/<release>`, `/lib/firmware/updates`,
/// `/lib/firmware/<release>` and `/lib/firmware`, on the disk the root
/// is on if there is one.
pub fn read_firmware(name: &str) -> Option<alloc::vec::Vec<u8>> {
    use alloc::format;
    let release = kestrel_linux::abi::RELEASE;
    let on_disk = if ROOT_DISK.get().is_some() {
        "/root"
    } else {
        ""
    };
    let mut directories = alloc::vec::Vec::new();
    if let Some(path) = crate::option("firmware_class.path=") {
        directories.push(format!("{on_disk}{path}"));
    }
    for directory in [
        format!("/lib/firmware/updates/{release}"),
        "/lib/firmware/updates".into(),
        format!("/lib/firmware/{release}"),
        "/lib/firmware".into(),
    ] {
        directories.push(format!("{on_disk}{directory}"));
    }
    let vfs = root();
    let options = kestrel_vfs::vfs::OpenOptions {
        read: true,
        ..Default::default()
    };
    for directory in directories {
        let Ok(file) = vfs.open(&vfs.root(), &format!("{directory}/{name}"), options) else {
            continue;
        };
        let mut data = alloc::vec::Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match file.read(&mut chunk) {
                Ok(0) => return Some(data),
                Ok(read) if data.len() + read <= FIRMWARE_MAX => {
                    data.extend_from_slice(&chunk[..read])
                }
                _ => break,
            }
        }
    }
    None
}

/// Make a RAM disk, put a new file system on it and mount it at `/data`.
pub fn mount_data() {
    let vfs = root();
    let disk = Arc::new(Disk::new(Arc::new(RamDisk::new(DATA_BLOCKS))));
    let mounted = kestrel_lfs::format(&disk)
        .and_then(|()| Lfs::mount(disk, DATA_CACHE, cpu::present_count()))
        .and_then(|fs| {
            if vfs.stat(&vfs.root(), "/data", true).is_err() {
                vfs.make_node(&vfs.root(), "/data", FileType::Directory, 0o755, (0, 0))?;
            }
            vfs.mount(&vfs.root(), "/data", fs.root())?;
            Ok(fs)
        });
    match mounted {
        Ok(fs) => {
            let stats = fs.stats();
            DATA.call_once(|| fs);
            info!(
                "/data: log-structured file system on a {} MiB RAM disk, {} segments",
                (DATA_BLOCKS * 4096) >> 20,
                stats.segments
            );
        }
        Err(error) => warn!("/data: not mounted ({error:?})"),
    }
}

/// Mount `/dev` (the device nodes, made here rather than taken from the
/// initramfs), `/proc` and `/sys`, as Linux's early boot does.
pub fn mount_system() {
    let vfs = root();
    let top = vfs.root();
    let result = (|| -> kestrel_vfs::Result<()> {
        for directory in ["/dev", "/proc", "/sys"] {
            if vfs.stat(&top, directory, true).is_err() {
                vfs.make_node(&top, directory, FileType::Directory, 0o755, (0, 0))?;
            }
        }
        vfs.mount(&top, "/dev", ramfs::new())?;
        for (rdev, name) in kestrel_linux::file::DEVICES {
            let path = alloc::format!("/dev/{name}");
            let permissions = if name == "console" { 0o600 } else { 0o666 };
            vfs.make_node(&top, &path, FileType::CharDevice, permissions, rdev)?;
            let node = vfs.stat(&top, &path, true)?;
            kestrel_linux::file::register_node(rdev, node.device, node.inode);
        }
        // /dev/ram0, block device 1:0 as on Linux.
        kestrel_linux::blockdev::register(
            (1, 0),
            Arc::new(Disk::new(Arc::new(RamDisk::new(RAM0_BLOCKS)))),
        );
        vfs.make_node(&top, "/dev/ram0", FileType::BlockDevice, 0o660, (1, 0))?;
        // Loop devices: /dev/loop-control and /dev/loop0 to loop7.
        let (major, minor) = kestrel_linux::loopdev::CONTROL;
        vfs.make_node(
            &top,
            "/dev/loop-control",
            FileType::CharDevice,
            0o660,
            (major, minor),
        )?;
        // /dev/shm, a tmpfs for POSIX shared memory and what puts files
        // there to share them (a quarter of the memory: the root file
        // system is in memory too).
        vfs.make_node(&top, "/dev/shm", FileType::Directory, 0o1777, (0, 0))?;
        let quarter = kestrel_core::mm::frame::stats().total as u64 * 4096 / 4;
        vfs.mount(&top, "/dev/shm", ramfs::tmpfs(quarter))?;
        vfs.symlink(&top, "/proc/self/fd", "/dev/fd")?;
        for (fd, name) in ["stdin", "stdout", "stderr"].iter().enumerate() {
            vfs.symlink(
                &top,
                &alloc::format!("/proc/self/fd/{fd}"),
                &alloc::format!("/dev/{name}"),
            )?;
        }
        vfs.mount(&top, "/proc", kestrel_linux::procfs::new(vfs))?;
        // The tree drivers add to (kernel::sysfs).
        vfs.mount(&top, "/sys", kernel::sysfs::root())?;
        for index in 0..kestrel_linux::loopdev::INITIAL {
            kestrel_linux::loopdev::add(vfs, index)?;
        }
        // /sys/block/ram0, as for any block device: its size in sectors,
        // and its queue.
        vfs.make_node(&top, "/sys/block/ram0", FileType::Directory, 0o755, (0, 0))?;
        let options = kestrel_vfs::vfs::OpenOptions {
            write: true,
            create: true,
            truncate: true,
            permissions: 0o444,
            ..Default::default()
        };
        let sectors = RAM0_BLOCKS * kestrel_blk::BLOCK_SIZE as u64 / 512;
        vfs.open(&top, "/sys/block/ram0/size", options)?
            .write(alloc::format!("{sectors}\n").as_bytes())?;
        vfs.open(&top, "/sys/block/ram0/ro", options)?
            .write(b"0\n")?;
        kestrel_linux::loopdev::queue(vfs, "/sys/block/ram0", 512);
        // What is built in, where programs that look for kernel modules
        // (test suites) look: Kestrel has no modules, and these drivers.
        let modules = alloc::format!("/lib/modules/{}", kestrel_linux::abi::RELEASE);
        for directory in ["/lib", "/lib/modules", modules.as_str()] {
            if vfs.stat(&top, directory, true).is_err() {
                vfs.make_node(&top, directory, FileType::Directory, 0o755, (0, 0))?;
            }
        }
        for (name, text) in [
            (
                "modules.builtin",
                "kernel/drivers/block/loop.ko\nkernel/drivers/block/brd.ko\n",
            ),
            ("modules.dep", ""),
        ] {
            let options = kestrel_vfs::vfs::OpenOptions {
                write: true,
                create: true,
                truncate: true,
                permissions: 0o644,
                ..Default::default()
            };
            vfs.open(&top, &alloc::format!("{modules}/{name}"), options)?
                .write(text.as_bytes())?;
        }
        for directory in [
            "/sys/devices",
            "/sys/devices/system",
            "/sys/devices/system/cpu",
            "/sys/kernel",
        ] {
            vfs.make_node(&top, directory, FileType::Directory, 0o755, (0, 0))?;
        }
        let cpus = cpu::present_count();
        let list = if cpus > 1 {
            alloc::format!("0-{}\n", cpus - 1)
        } else {
            alloc::string::String::from("0\n")
        };
        for name in ["online", "possible", "present"] {
            let options = kestrel_vfs::OpenOptions {
                write: true,
                create: true,
                permissions: 0o444,
                ..kestrel_vfs::OpenOptions::default()
            };
            vfs.open(
                &top,
                &alloc::format!("/sys/devices/system/cpu/{name}"),
                options,
            )?
            .write(list.as_bytes())?;
        }
        // configfs, where user space makes kernel objects (rnull's
        // disks), where Linux's distributions mount it.
        vfs.make_node(
            &top,
            "/sys/kernel/config",
            FileType::Directory,
            0o755,
            (0, 0),
        )?;
        vfs.mount(&top, "/sys/kernel/config", kernel::configfs::root())?;
        Ok(())
    })();
    match result {
        Ok(()) => info!("/dev, /proc and /sys mounted"),
        Err(error) => warn!("/dev, /proc or /sys: {error:?}"),
    }
}

/// The file system at `/data`, if it was mounted.
pub fn data() -> Option<&'static Lfs> {
    DATA.get()
}

/// The root file system. Panics before [`mount`].
pub fn root() -> &'static Vfs {
    ROOT.get().expect("the root file system is mounted at boot")
}

/// Make `/dev/<name>`, character device `rdev`, readable and writable by
/// root only, unless it is there already.
pub fn add_device_node(name: &str, rdev: (u32, u32)) {
    add_node(name, FileType::CharDevice, 0o600, rdev);
}

/// Make `/dev/<name>`, block device `rdev`, readable and writable by
/// root and group 0 (Linux's `disk` group is udev's), unless it is there
/// already.
pub fn add_block_device_node(name: &str, rdev: (u32, u32)) {
    add_node(name, FileType::BlockDevice, 0o660, rdev);
}

/// Bring the block devices in `/dev` in line with the disks, as Linux's
/// devtmpfs does: a disk or partition that came gets its node, one that
/// went loses it. `genhd` calls this after each change once the boot's
/// disks are in.
pub fn sync_block_devices() {
    let changes = kestrel_linux::blockdev::sync_disks();
    for (name, rdev) in &changes.removed {
        remove_node(name, FileType::BlockDevice, *rdev);
    }
    for (name, rdev) in &changes.added {
        add_block_device_node(name, *rdev);
    }
}

/// The numbers of the `/dev/input/eventN` made by
/// [`sync_input_devices`].
static INPUT_NODES: kestrel_sync::Mutex<alloc::collections::BTreeSet<u32>> =
    kestrel_sync::Mutex::new(alloc::collections::BTreeSet::new());

/// Bring `/dev/input` in line with the input devices, as devtmpfs does.
/// Called after each change once the boot's devices are in.
pub fn sync_input_devices() {
    use kestrel_linux::evdev;
    let mut nodes = INPUT_NODES.lock();
    let present: alloc::collections::BTreeSet<u32> = evdev::devices().into_iter().collect();
    let name = |number: u32| alloc::format!("input/event{number}");
    let rdev = |number: u32| (evdev::INPUT_MAJOR, evdev::EVDEV_MINOR_BASE + number);
    for &number in nodes.difference(&present) {
        remove_node(&name(number), FileType::CharDevice, rdev(number));
    }
    for &number in present.difference(&nodes) {
        add_device_node(&name(number), rdev(number));
    }
    *nodes = present;
}

/// Remove `/dev/<name>` if it is the node made for the device `rdev`: one
/// somebody put there since stays.
fn remove_node(name: &str, kind: FileType, rdev: (u32, u32)) {
    let vfs = root();
    let top = vfs.root();
    let path = alloc::format!("/dev/{name}");
    let ours = vfs
        .stat(&top, &path, false)
        .is_ok_and(|node| node.kind == kind && node.rdev == rdev);
    if ours && let Err(error) = vfs.unlink(&top, &path, false) {
        kestrel_core::warn!("cannot remove {path}: {error:?}");
    }
}

fn add_node(name: &str, kind: FileType, mode: u16, rdev: (u32, u32)) {
    let vfs = root();
    let top = vfs.root();
    let path = alloc::format!("/dev/{name}");
    if vfs.stat(&top, &path, true).is_ok() {
        return;
    }
    // A node in a directory of its own (`input/event0`) gets it first.
    if let Some((directory, _)) = name.rsplit_once('/') {
        let directory = alloc::format!("/dev/{directory}");
        if vfs.stat(&top, &directory, true).is_err()
            && let Err(error) = vfs.make_node(&top, &directory, FileType::Directory, 0o755, (0, 0))
        {
            kestrel_core::warn!("cannot make {directory}: {error:?}");
        }
    }
    let made = vfs
        .make_node(&top, &path, kind, mode, rdev)
        .and_then(|_| vfs.stat(&top, &path, true));
    match made {
        Ok(node) if kind == FileType::CharDevice => {
            kestrel_linux::file::register_node(rdev, node.device, node.inode)
        }
        Ok(_) => {}
        Err(error) => kestrel_core::warn!("cannot make {path}: {error:?}"),
    }
}
