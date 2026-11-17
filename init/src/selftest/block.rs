// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for the block layer and the log-structured file system: the
//! parts that need the machine (RAM disk frames, CPUs, the mounted
//! `/data`). The file system's logic is tested on the host
//! (`cargo test -p kestrel-lfs`).

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kestrel_blk::ramdisk::RamDisk;
use kestrel_blk::{BLOCK_SIZE, Disk};
use kestrel_core::cpu;
use kestrel_lfs::Lfs;
use kestrel_sched::Class;
use kestrel_vfs::FileType;

use crate::rootfs;

fn error(what: &'static str) -> impl Fn(kestrel_vfs::Errno) -> String {
    move |error| alloc::format!("{what}: {error:?}")
}

pub fn every_cpu_uses_its_own_queue() -> Result<(), String> {
    let cpus = cpu::present_count();
    let disk = Arc::new(Disk::new(Arc::new(RamDisk::new(64))));
    check!(
        disk.queues() == cpus,
        "{} queues for {} CPUs",
        disk.queues(),
        cpus
    );
    let mut tasks = Vec::new();
    for index in 0..cpus {
        let disk = disk.clone();
        let task = kestrel_sched::spawn_with("block test", Class::NORMAL, Some(index), move || {
            let block = index as u64;
            let ok = disk
                .write(block, alloc::vec![index as u8 + 1; BLOCK_SIZE])
                .is_ok()
                && disk
                    .read(block, 1)
                    .is_ok_and(|data| data.iter().all(|&byte| byte == index as u8 + 1));
            assert!(ok, "block {block} did not read back");
        })
        .ok_or("out of memory")?;
        tasks.push(task);
    }
    for task in &tasks {
        task.join();
    }
    for queue in 0..cpus {
        check!(
            disk.submitted(queue) >= 2,
            "queue {} took {} requests",
            queue,
            disk.submitted(queue)
        );
    }
    // Blocks never written read as zeros, and the device's end holds.
    check!(
        disk.read(63, 1)
            .is_ok_and(|data| data.iter().all(|&byte| byte == 0)),
        "a fresh block is not zero"
    );
    check!(disk.read(64, 1).is_err(), "a read past the end worked");
    Ok(())
}

pub fn files_outlive_their_mount() -> Result<(), String> {
    let disk = Arc::new(Disk::new(Arc::new(RamDisk::new(2048))));
    kestrel_lfs::format(&disk).map_err(error("format"))?;
    let data: Vec<u8> = (0..1_000_000u32).map(|index| (index % 251) as u8).collect();
    {
        let fs = Lfs::mount(disk.clone(), 128, cpu::present_count()).map_err(error("mount"))?;
        let root = fs.root();
        let directory = root
            .create("dir", FileType::Directory, 0o755, (0, 0))
            .map_err(error("mkdir"))?;
        let file = directory
            .create("file", FileType::Regular, 0o644, (0, 0))
            .map_err(error("create"))?;
        file.write_at(0, &data).map_err(error("write"))?;
        fs.sync().map_err(error("sync"))?;
    }
    // A new mount knows only what is on the disk.
    let fs = Lfs::mount(disk, 128, cpu::present_count()).map_err(error("mount again"))?;
    let file = fs
        .root()
        .lookup("dir")
        .and_then(|dir| dir.lookup("file"))
        .map_err(error("lookup"))?;
    let mut back = alloc::vec![0; data.len()];
    let read = file.read_at(0, &mut back).map_err(error("read"))?;
    check!(
        read == data.len() && back == data,
        "the file came back as {} different bytes",
        read
    );
    Ok(())
}

pub fn data_is_mounted() -> Result<(), String> {
    let Some(fs) = rootfs::data() else {
        return Err(String::from("/data was not mounted"));
    };
    let vfs = rootfs::root();
    let root = vfs.root();
    let at = vfs
        .stat(&root, "/data", true)
        .map_err(error("stat /data"))?;
    let top = vfs.stat(&root, "/", true).map_err(error("stat /"))?;
    check!(at.kind == FileType::Directory, "/data is {:?}", at.kind);
    check!(
        at.device != top.device,
        "/data is not a file system of its own"
    );
    let before = fs.stats().sequence;
    vfs.sync_all().map_err(error("sync"))?;
    check!(fs.stats().sequence >= before, "sync went backwards");
    Ok(())
}
