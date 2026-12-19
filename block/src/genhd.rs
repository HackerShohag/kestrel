// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The kernel's disks, by name: what Linux's `add_disk` and `del_gendisk`
//! do for Kestrel's block layer.
//!
//! [`add_disk`] lists a device under a name (`sda`), reads its partition
//! table and lists each partition as a device of its own (`sda1`; `p1`
//! after a name that ends in a digit, as `mmcblk0p1`). Dropping the
//! returned [`DiskHandle`] takes them off the list again; a device that
//! is still in use elsewhere stays usable, as an open block device
//! outlives `del_gendisk` in Linux.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

use crate::Device;
use crate::partitions::{self, Partition, PartitionDevice};

/// A listed disk or partition.
#[derive(Clone)]
pub struct Entry {
    pub name: String,
    pub device: Arc<dyn Device>,
    /// The table entry, for a partition.
    pub partition: Option<Partition>,
    /// The disk a partition is on.
    pub parent: Option<String>,
}

static DISKS: SpinLock<Vec<Entry>> = SpinLock::new(Vec::new());

/// Who hears of disks that come and go, as Linux's uevents reach
/// devtmpfs.
static LISTENER: SpinLock<Option<fn()>> = SpinLock::new(None);

/// Have `listener` called after each disk is added or removed (with its
/// partitions), without a lock of the list held, in the context that
/// added or removed it. Disks listed before it is set are its own to
/// find.
pub fn set_listener(listener: fn()) {
    *LISTENER.lock() = Some(listener);
}

fn changed() {
    let listener = *LISTENER.lock();
    if let Some(listener) = listener {
        listener();
    }
}

/// What [`add_disk`] listed; dropping it takes the disk and its
/// partitions off the list.
pub struct DiskHandle {
    name: String,
}

impl DiskHandle {
    /// The disk's name.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for DiskHandle {
    fn drop(&mut self) {
        let removed: Vec<Entry> = {
            let mut disks = DISKS.lock();
            let (gone, kept) = core::mem::take(&mut *disks).into_iter().partition(|entry| {
                entry.name == self.name || entry.parent.as_deref() == Some(self.name.as_str())
            });
            *disks = kept;
            gone
        };
        // Devices dropped outside the lock.
        let any = !removed.is_empty();
        drop(removed);
        if any {
            changed();
        }
    }
}

/// The name of partition `number` of disk `disk`.
pub fn partition_name(disk: &str, number: u32) -> String {
    if disk.ends_with(|c: char| c.is_ascii_digit()) {
        alloc::format!("{disk}p{number}")
    } else {
        alloc::format!("{disk}{number}")
    }
}

/// List `device` as `name` with the partitions its table describes;
/// returns the handle and what the scan warned about. `EEXIST` if the
/// name is taken. A table that cannot be read leaves the disk listed
/// without partitions, with a warning.
pub fn add_disk(name: &str, device: Arc<dyn Device>) -> Result<(DiskHandle, Vec<String>)> {
    if DISKS.lock().iter().any(|entry| entry.name == name) {
        return Err(Errno::EEXIST);
    }
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    match partitions::scan(&device, false) {
        Ok(table) => {
            warnings.extend(table.warnings);
            for partition in table.partitions {
                match PartitionDevice::new(device.clone(), partition.clone()) {
                    Ok(part) => entries.push(Entry {
                        name: partition_name(name, partition.number),
                        device: Arc::new(part),
                        partition: Some(partition),
                        parent: Some(name.into()),
                    }),
                    Err(_) => warnings.push(alloc::format!(
                        "partition {} lies outside the disk; skipped",
                        partition.number
                    )),
                }
            }
        }
        Err(error) => warnings.push(alloc::format!("cannot read the partition table: {error:?}")),
    }
    let mut disks = DISKS.lock();
    if disks.iter().any(|entry| entry.name == name) {
        return Err(Errno::EEXIST);
    }
    disks.push(Entry {
        name: name.into(),
        device,
        partition: None,
        parent: None,
    });
    disks.extend(entries);
    drop(disks);
    changed();
    Ok((DiskHandle { name: name.into() }, warnings))
}

/// The listed disks and partitions, in the order they were added.
pub fn disks() -> Vec<Entry> {
    DISKS.lock().clone()
}

/// The disk or partition called `name`.
pub fn find(name: &str) -> Option<Entry> {
    DISKS
        .lock()
        .iter()
        .find(|entry| entry.name == name)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BLOCK_SIZE;
    use crate::memory::MemoryDisk;
    use crate::partitions::tests::{TWO, image};

    #[test]
    fn partitions_are_named_after_their_disk() {
        assert_eq!(partition_name("sda", 1), "sda1");
        assert_eq!(partition_name("mmcblk0", 12), "mmcblk0p12");
    }

    #[test]
    fn a_disk_and_its_partitions_come_and_go_together() {
        let disk: Arc<dyn Device> = MemoryDisk::from_image(image(BLOCK_SIZE, 64, &TWO));
        let (handle, warnings) = add_disk("gtest", disk.clone()).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(handle.name(), "gtest");
        let names: Vec<String> = disks()
            .into_iter()
            .filter(|entry| entry.name.starts_with("gtest"))
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, ["gtest", "gtest1", "gtest2"]);
        let second = find("gtest2").unwrap();
        assert_eq!(second.parent.as_deref(), Some("gtest"));
        // Unprintable characters become `!`, as in Linux.
        assert_eq!(second.partition.unwrap().name, "data!x");
        assert!(matches!(
            add_disk("gtest", disk.clone()),
            Err(Errno::EEXIST)
        ));
        drop(handle);
        assert!(find("gtest").is_none() && find("gtest1").is_none());
        // The name is free again, and an empty disk has no partitions.
        let (handle, warnings) = add_disk("gtest", MemoryDisk::new(8)).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(find("gtest1").is_none());
        drop(handle);
    }

    #[test]
    fn the_listener_hears_of_disks_that_come_and_go() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        static HEARD: AtomicUsize = AtomicUsize::new(0);
        // What the listener sees: the list as it is after the change.
        static LISTED: AtomicUsize = AtomicUsize::new(0);
        fn listener() {
            HEARD.fetch_add(1, Ordering::SeqCst);
            if find("ltest").is_some() {
                LISTED.fetch_add(1, Ordering::SeqCst);
            }
        }
        set_listener(listener);
        let before = (HEARD.load(Ordering::SeqCst), LISTED.load(Ordering::SeqCst));
        let (handle, _) = add_disk("ltest", MemoryDisk::new(8)).unwrap();
        assert!(HEARD.load(Ordering::SeqCst) > before.0);
        assert!(
            LISTED.load(Ordering::SeqCst) > before.1,
            "called once listed"
        );
        let heard = HEARD.load(Ordering::SeqCst);
        drop(handle);
        assert!(HEARD.load(Ordering::SeqCst) > heard);
    }
}
