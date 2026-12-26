// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The virtio disk of the QEMU machines: Kestrel's log-structured file
//! system with BusyBox on it, made with the kernel's own `kestrel-lfs` on
//! a disk in memory, then written out as a raw image. The self-test mounts
//! it and runs BusyBox from it; booted with `root=/dev/vda` it is the root
//! file system.

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use kestrel_blk::{BLOCK_SIZE, Completion, Device, Disk, Operation, Request};
use kestrel_vfs::{FileType, OpenOptions, Vfs};

/// 64 MiB, the file system.
const BLOCKS: u64 = 16_384;

/// The image is 1 MiB longer than the file system: room the self-test
/// discards and zeroes without touching it. The file system takes only
/// what it was made on.
const SCRATCH_BLOCKS: u64 = 256;

/// What only this disk has, for telling it from the initramfs.
pub const MARKER: &[u8] = b"KESTREL-DISK\n";

/// The init that `cargo xtask test` boots the disk with: it checks that
/// the root is the disk and that it is written to, then ends the boot.
pub const ROOT_TEST: &str = "/etc/kestrel-root-test";

const ROOT_TEST_SCRIPT: &[u8] = b"#!/bin/sh
# Run as init by `cargo xtask test`, with the root file system on the
# virtio disk. Each check prints what it saw; the last line says whether
# all of them held.
fail() { echo \"KESTREL-ROOT: FAIL ($1)\"; exit 1; }
[ \"$$\" = 1 ] || fail \"not process 1\"
grep -q KESTREL-DISK /etc/kestrel-disk || fail \"the root is not the disk\"
[ -c /dev/console ] || fail \"no /dev\"
[ -r /proc/self/stat ] || fail \"no /proc\"
setsid -c sh -c 'set -- $(cat /proc/self/stat); [ \"$8\" = \"$5\" ]' || fail \"no controlling terminal\"
echo \"written on the disk at boot\" > /tmp/written || fail \"cannot write\"
sync
grep -q \"at boot\" /tmp/written || fail \"cannot read back\"
rm /tmp/written
# The kernel asked QEMU's DHCP server (ip=...:dhcp).
ifconfig eth0 | grep -q \"inet addr:10.0.2.15 \" || fail \"no address from DHCP\"
grep -q \"PROTO: DHCP\" /proc/net/pnp || fail \"no DHCP in /proc/net/pnp\"
grep -q \"nameserver 10.0.2.3\" /proc/net/pnp || fail \"no name server from DHCP\"
# More than a few requests, for the boot whose disk driver keeps failing.
i=0
while [ $i -lt 4 ]; do
    dd if=/dev/urandom of=/tmp/a bs=64k count=16 2>/dev/null || fail \"cannot write a file\"
    cp /tmp/a /tmp/b && sync || fail \"cannot copy a file\"
    cmp /tmp/a /tmp/b || fail \"a copy differs\"
    rm /tmp/a /tmp/b
    i=$((i + 1))
done
echo \"KESTREL-ROOT: $(busybox | head -n 1)\"
echo \"KESTREL-ROOT: PASS\"
";

/// A disk in memory.
struct Memory(Mutex<Vec<u8>>);

impl Device for Memory {
    fn blocks(&self) -> u64 {
        BLOCKS
    }

    fn submit(&self, _queue: usize, mut request: Request, done: Completion) {
        let mut image = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let at = request.block as usize * BLOCK_SIZE;
        match request.operation {
            Operation::Read => {
                let len = request.data.len();
                request.data.copy_from_slice(&image[at..at + len]);
            }
            Operation::Write => image[at..at + request.data.len()].copy_from_slice(&request.data),
            // It has neither discard nor write-zeroes, so gets none.
            Operation::Flush | Operation::Discard { .. } | Operation::WriteZeroes { .. } => {}
        }
        done.complete(Ok(request.data));
    }
}

fn error(what: &str, errno: kestrel_vfs::Errno) -> String {
    format!("disk image: {what}: {}", errno.name())
}

/// Make the file `name` with `data` in it.
fn file(vfs: &Vfs, name: &str, data: &[u8], permissions: u16) -> Result<(), String> {
    let options = OpenOptions {
        write: true,
        create: true,
        truncate: true,
        permissions,
        ..OpenOptions::default()
    };
    let written = vfs
        .open(&vfs.root(), name, options)
        .and_then(|file| file.write(data))
        .map_err(|e| error(name, e))?;
    if written != data.len() {
        return Err(format!(
            "disk image: {name}: {written} of {} bytes written",
            data.len()
        ));
    }
    Ok(())
}

/// Write the disk image to `path`: the directories of a root file system,
/// the files of `etc`, and BusyBox with its applets if it is built.
pub fn write(path: &Path, busybox: Option<&(Vec<u8>, Vec<String>)>) -> Result<(), String> {
    let memory = Arc::new(Memory(Mutex::new(vec![0; BLOCKS as usize * BLOCK_SIZE])));
    let disk = Arc::new(Disk::new(memory.clone()));
    kestrel_lfs::format(&disk).map_err(|e| error("format", e))?;
    let fs = kestrel_lfs::Lfs::mount(disk, 256, 1).map_err(|e| error("mount", e))?;
    let vfs = Vfs::new(fs.root());
    let top = vfs.root();
    for (directory, permissions) in [
        ("/bin", 0o755),
        ("/sbin", 0o755),
        ("/usr", 0o755),
        ("/usr/bin", 0o755),
        ("/usr/sbin", 0o755),
        ("/etc", 0o755),
        ("/dev", 0o755),
        ("/proc", 0o755),
        ("/sys", 0o755),
        ("/data", 0o755),
        ("/mnt", 0o755),
        ("/root", 0o700),
        ("/tmp", 0o1777),
    ] {
        vfs.make_node(&top, directory, FileType::Directory, permissions, (0, 0))
            .map_err(|e| error(directory, e))?;
    }
    let files: [(&str, &[u8], u16); 6] = [
        ("/etc/hostname", b"kestrel\n", 0o644),
        ("/etc/kestrel-disk", MARKER, 0o644),
        (
            "/etc/passwd",
            b"root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:nobody:/:/bin/false\n",
            0o644,
        ),
        ("/etc/group", b"root:x:0:\nnogroup:x:65534:\n", 0o644),
        // BusyBox's init: a shell on the console, again whenever it ends.
        (
            "/etc/inittab",
            b"::sysinit:/bin/hostname -F /etc/hostname\n::respawn:-/bin/sh\n::shutdown:/bin/sync\n",
            0o644,
        ),
        (ROOT_TEST, ROOT_TEST_SCRIPT, 0o755),
    ];
    for (name, data, permissions) in files {
        file(&vfs, name, data, permissions)?;
    }
    if let Some((binary, links)) = busybox {
        file(&vfs, "/bin/busybox", binary, 0o755)?;
        for link in links {
            if link == "/bin/busybox" || !link.starts_with('/') {
                continue;
            }
            let up = "../".repeat(link.matches('/').count() - 1);
            vfs.symlink(&top, &format!("{up}bin/busybox"), link)
                .map_err(|e| error(link, e))?;
        }
    }
    fs.sync().map_err(|e| error("sync", e))?;
    drop(vfs);
    drop(fs);
    let mut image = memory
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    image.resize((BLOCKS + SCRATCH_BLOCKS) as usize * BLOCK_SIZE, 0);
    fs::write(path, &image).map_err(|e| format!("writing {}: {e}", path.display()))
}
