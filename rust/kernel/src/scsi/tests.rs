// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of `kernel::scsi` and `sd`, on a simulated host adapter
//! whose logical units are byte arrays: scanning, disk names and
//! partitions, reading and writing through the block layer, what a
//! read-only host refuses, timeouts, and removing a host.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use rust_alloc::sync::Arc;
use rust_alloc::vec;
use rust_alloc::vec::Vec;

use kestrel_blk::partitions::efi::{efi_crc32, guid};
use kestrel_blk::{BLOCK_SIZE, Disk, genhd};

use super::sd::format_disk_name;
use super::*;

/// One simulated logical unit.
struct Unit {
    lun: u64,
    sector: usize,
    image: SpinLock<Vec<u8>>,
    write_protect: bool,
    /// TEST UNIT READYs that fail with "initializing command required"
    /// until START STOP UNIT comes.
    needs_start: AtomicBool,
}

/// A host adapter that runs commands on its units at once, or never.
struct FakeHost {
    units: Vec<Unit>,
    /// Opcodes seen, in order.
    seen: SpinLock<Vec<u8>>,
    /// Sectors of each READ(10), and the lengths of MODE SENSE(6).
    reads: SpinLock<Vec<(u32, u16)>>,
    senses: SpinLock<Vec<u8>>,
    /// READs that fail with a hardware error first.
    stumbles: AtomicU32,
    /// Commands with this opcode are taken and never completed.
    hang_on: SpinLock<Option<u8>>,
    /// Hung commands, as the hardware would hold them.
    held: SpinLock<Vec<Arc<Command>>>,
    abort_works: bool,
    aborts: AtomicU32,
    resets: AtomicU32,
}

fn check(cmd: &Command, key: u8, asc: u8, ascq: u8) {
    let mut sense = [0u8; 18];
    sense[0] = 0x70;
    sense[2] = key;
    sense[7] = 10;
    sense[12] = asc;
    sense[13] = ascq;
    cmd.set_sense(&sense);
    cmd.done(Ok(status::CHECK_CONDITION));
}

impl FakeHost {
    fn new(units: Vec<Unit>) -> FakeHost {
        FakeHost {
            units,
            seen: SpinLock::new(Vec::new()),
            reads: SpinLock::new(Vec::new()),
            senses: SpinLock::new(Vec::new()),
            stumbles: AtomicU32::new(0),
            hang_on: SpinLock::new(None),
            held: SpinLock::new(Vec::new()),
            abort_works: true,
            aborts: AtomicU32::new(0),
            resets: AtomicU32::new(0),
        }
    }

    fn saw(&self, op: u8) -> bool {
        self.seen.lock().contains(&op)
    }

    fn run(&self, cmd: &Command) {
        let cdb = cmd.cdb();
        let Some(unit) = self.units.iter().find(|unit| unit.lun == cmd.lun()) else {
            if cdb[0] == opcode::INQUIRY {
                // Qualifier 3: no unit at this LUN.
                let mut data = cmd.data();
                data.fill(0);
                data[0] = 0x7f;
                drop(data);
                return cmd.done(Ok(status::GOOD));
            }
            return check(cmd, sense_key::ILLEGAL_REQUEST, 0x25, 0);
        };
        let sectors = (unit.image.lock().len() / unit.sector) as u64;
        match cdb[0] {
            opcode::INQUIRY => {
                let mut data = cmd.data();
                data.fill(b' ');
                data[0] = TYPE_DISK;
                data[1] = 0;
                data[2] = 6;
                data[3] = 2;
                data[4] = 31;
                data[5..8].fill(0);
                data[8..12].copy_from_slice(b"FAKE");
                data[16..20].copy_from_slice(b"DISK");
                data[32..36].copy_from_slice(b"1.00");
            }
            opcode::REPORT_LUNS => {
                let mut data = cmd.data();
                data.fill(0);
                let len = (self.units.len() * 8) as u32;
                data[0..4].copy_from_slice(&len.to_be_bytes());
                for (index, unit) in self.units.iter().enumerate() {
                    data[8 + index * 8 + 1] = unit.lun as u8;
                }
            }
            opcode::TEST_UNIT_READY if unit.needs_start.load(Ordering::Relaxed) => {
                return check(cmd, sense_key::NOT_READY, 0x04, 0x02);
            }
            opcode::TEST_UNIT_READY | opcode::SYNCHRONIZE_CACHE => {}
            opcode::START_STOP => unit.needs_start.store(false, Ordering::Relaxed),
            opcode::READ_CAPACITY => {
                let mut data = cmd.data();
                data[0..4].copy_from_slice(&((sectors - 1) as u32).to_be_bytes());
                data[4..8].copy_from_slice(&(unit.sector as u32).to_be_bytes());
            }
            opcode::SERVICE_ACTION_IN_16 => {
                let mut data = cmd.data();
                data.fill(0);
                data[0..8].copy_from_slice(&(sectors - 1).to_be_bytes());
                data[8..12].copy_from_slice(&(unit.sector as u32).to_be_bytes());
            }
            opcode::MODE_SENSE => {
                self.senses.lock().push(cdb[4]);
                let mut data = cmd.data();
                data.fill(0);
                data[2] = if unit.write_protect { 0x80 } else { 0 };
            }
            opcode::MODE_SENSE_10 => return check(cmd, sense_key::ILLEGAL_REQUEST, 0x20, 0),
            opcode::READ_10 | opcode::WRITE_10 | opcode::READ_16 | opcode::WRITE_16 => {
                let (lba, count) = if cdb.len() == 16 {
                    (
                        u64::from_be_bytes(cdb[2..10].try_into().unwrap()),
                        u32::from_be_bytes(cdb[10..14].try_into().unwrap()) as usize,
                    )
                } else {
                    (
                        u64::from(u32::from_be_bytes(cdb[2..6].try_into().unwrap())),
                        usize::from(u16::from_be_bytes(cdb[7..9].try_into().unwrap())),
                    )
                };
                if cdb[0] == opcode::READ_10 {
                    self.reads.lock().push((lba as u32, count as u16));
                    let left = self.stumbles.load(Ordering::Relaxed);
                    if left > 0 {
                        self.stumbles.store(left - 1, Ordering::Relaxed);
                        return check(cmd, sense_key::HARDWARE_ERROR, 0x44, 0);
                    }
                }
                let start = lba as usize * unit.sector;
                let len = count * unit.sector;
                let mut image = unit.image.lock();
                let mut data = cmd.data();
                assert_eq!(data.len(), len, "the transfer length matches the CDB");
                if start + len > image.len() {
                    drop((image, data));
                    return check(cmd, sense_key::ILLEGAL_REQUEST, 0x21, 0);
                }
                if matches!(cdb[0], opcode::WRITE_10 | opcode::WRITE_16) {
                    if unit.write_protect {
                        drop((image, data));
                        return check(cmd, sense_key::DATA_PROTECT, 0x27, 0);
                    }
                    image[start..start + len].copy_from_slice(&data);
                } else {
                    data.copy_from_slice(&image[start..start + len]);
                }
            }
            _ => return check(cmd, sense_key::ILLEGAL_REQUEST, 0x20, 0),
        }
        cmd.done(Ok(status::GOOD));
    }
}

impl HostTemplate for FakeHost {
    fn queuecommand(&self, cmd: Arc<Command>) -> Result {
        self.seen.lock().push(cmd.cdb()[0]);
        if Some(cmd.cdb()[0]) == *self.hang_on.lock() {
            self.held.lock().push(cmd);
            return Ok(());
        }
        self.run(&cmd);
        Ok(())
    }

    fn eh_abort_handler(&self, cmd: &Command) -> Result {
        self.aborts.fetch_add(1, Ordering::Relaxed);
        if self.abort_works {
            self.held.lock().retain(|held| held.tag() != cmd.tag());
            Ok(())
        } else {
            Err(EIO)
        }
    }

    fn eh_host_reset_handler(&self) -> Result {
        self.resets.fetch_add(1, Ordering::Relaxed);
        Err(EIO)
    }
}

const LINUX_DATA: [u8; 16] = guid(
    0x0fc63daf,
    0x8483,
    0x4772,
    [0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4],
);

/// A GPT disk of `lbas` sectors of `lba` bytes with one Linux partition
/// over sectors `first..=last`, with both headers, as `sgdisk` writes it.
fn gpt_image(lba: usize, lbas: u64, first: u64, last: u64) -> Vec<u8> {
    gpt_image_named(lba, lbas, first, last, "")
}

/// A GPT disk with one partition from `first` to `last`, labelled `name`.
fn gpt_image_named(lba: usize, lbas: u64, first: u64, last: u64, name: &str) -> Vec<u8> {
    let mut disk = vec![0u8; lba * lbas as usize];
    disk[446 + 4] = 0xee;
    disk[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    disk[446 + 12..446 + 16].copy_from_slice(&((lbas - 1) as u32).to_le_bytes());
    disk[510] = 0x55;
    disk[511] = 0xaa;
    let mut array = vec![0u8; 128 * 128];
    array[0..16].copy_from_slice(&LINUX_DATA);
    array[16] = 1;
    array[32..40].copy_from_slice(&first.to_le_bytes());
    array[40..48].copy_from_slice(&last.to_le_bytes());
    for (unit, c) in name.encode_utf16().enumerate() {
        array[56 + 2 * unit..58 + 2 * unit].copy_from_slice(&c.to_le_bytes());
    }
    let array_lbas = (array.len() / lba) as u64;
    for (my, alternate, entries) in [(1, lbas - 1, 2), (lbas - 1, 1, lbas - 1 - array_lbas)] {
        let mut h = vec![0u8; 92];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&my.to_le_bytes());
        h[32..40].copy_from_slice(&alternate.to_le_bytes());
        h[40..48].copy_from_slice(&(2 + array_lbas).to_le_bytes());
        h[48..56].copy_from_slice(&(lbas - 2 - array_lbas).to_le_bytes());
        h[72..80].copy_from_slice(&entries.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&efi_crc32(&array).to_le_bytes());
        let crc = efi_crc32(&h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        let at = my as usize * lba;
        disk[at..at + 92].copy_from_slice(&h);
        let at = entries as usize * lba;
        disk[at..at + array.len()].copy_from_slice(&array);
    }
    disk
}

fn unit(lun: u64, sector: usize, image: Vec<u8>) -> Unit {
    Unit {
        lun,
        sector,
        image: SpinLock::new(image),
        write_protect: false,
        needs_start: AtomicBool::new(false),
    }
}

fn config(read_only: bool) -> HostConfig {
    HostConfig {
        name: "fake",
        can_queue: 4,
        // Small, so that requests are split.
        max_sectors: 16,
        read_only,
        ..HostConfig::default()
    }
}

#[test]
fn sense_luns_and_names_decode_as_in_linux() {
    let fixed = [0x70, 0, 0x06, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0x29, 0x01];
    assert_eq!(
        SenseHeader::normalize(&fixed),
        Some(SenseHeader {
            response_code: 0x70,
            sense_key: 6,
            asc: 0x29,
            ascq: 1
        })
    );
    // Byte 7 says only two more bytes count: asc and ascq are not there.
    let short = [0x70, 0, 0x02, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0x04, 0x01];
    assert_eq!(SenseHeader::normalize(&short).unwrap().asc, 0);
    let descriptor = [0x72, 0x05, 0x24, 0x00];
    assert_eq!(SenseHeader::normalize(&descriptor).unwrap().sense_key, 5);
    assert_eq!(SenseHeader::normalize(&[0x00, 1, 2]), None);

    assert_eq!(scsilun_to_int(&[0, 3, 0, 0, 0, 0, 0, 0]), 3);
    // UFS's device well-known LUN.
    assert_eq!(scsilun_to_int(&[0xc1, 0x50, 0, 0, 0, 0, 0, 0]), 0xc150);

    for (index, name) in [
        (0, "sda"),
        (25, "sdz"),
        (26, "sdaa"),
        (701, "sdzz"),
        (702, "sdaaa"),
    ] {
        assert_eq!(format_disk_name("sd", index), name);
    }

    assert!(allowed_on_read_only(&[opcode::READ_10; 10]));
    assert!(allowed_on_read_only(&[opcode::SERVICE_ACTION_IN_16, 0x10]));
    assert!(!allowed_on_read_only(&[opcode::SERVICE_ACTION_IN_16, 0x12]));
    for op in [
        opcode::WRITE_10,
        opcode::WRITE_16,
        opcode::UNMAP,
        opcode::MODE_SELECT,
        0xff,
    ] {
        assert!(!allowed_on_read_only(&[op; 10]), "0x{op:02x}");
    }
}

#[test]
fn a_scan_finds_disks_with_partitions_and_they_read_and_write() {
    let small = unit(0, 512, gpt_image(512, 256, 64, 191));
    small.needs_start.store(true, Ordering::Relaxed);
    let large = unit(3, 4096, vec![0x5a; 4096 * 64]);
    let fake = Arc::new(FakeHost::new(vec![small, large]));
    let host = Host::new(fake.clone(), config(false)).unwrap();
    host.scan().unwrap();
    assert!(
        fake.saw(opcode::START_STOP),
        "the disk that needed starting was started"
    );
    assert_eq!(
        host.devices()
            .iter()
            .map(|device| device.lun())
            .collect::<Vec<_>>(),
        [0, 3]
    );
    let names = host.disk_names();
    assert_eq!(names.len(), 2);
    let first =
        genhd::find(&rust_alloc::format!("{}1", names[0])).expect("the GPT partition is listed");
    assert_eq!(first.parent.as_deref(), Some(names[0].as_str()));
    assert!(genhd::find(&rust_alloc::format!("{}1", names[1])).is_none());

    // The partition: 128 sectors of 512 bytes from sector 64.
    let part = Disk::new(first.device.clone());
    assert_eq!(part.blocks(), 128 * 512 / BLOCK_SIZE as u64);
    part.write(1, vec![0xa5; 2 * BLOCK_SIZE]).unwrap();
    assert_eq!(part.read(1, 2).unwrap(), vec![0xa5; 2 * BLOCK_SIZE]);
    {
        let image = fake.units[0].image.lock();
        let at = 64 * 512 + BLOCK_SIZE;
        assert!(image[at..at + 2 * BLOCK_SIZE].iter().all(|&b| b == 0xa5));
        assert!(image[at - 1] == 0 && image[at + 2 * BLOCK_SIZE] == 0);
    }
    part.flush().unwrap();
    assert!(fake.saw(opcode::SYNCHRONIZE_CACHE));

    // The 4096-byte disk, read in commands of 16 * 512 bytes: two
    // sectors each.
    let whole_device = genhd::find(&names[1]).unwrap().device;
    let whole = Disk::new(whole_device.clone());
    assert_eq!(whole.blocks(), 64);
    let reads_before = fake
        .seen
        .lock()
        .iter()
        .filter(|&&op| op == opcode::READ_10)
        .count();
    assert_eq!(whole.read(60, 4).unwrap(), vec![0x5a; 4 * BLOCK_SIZE]);
    let reads = fake
        .seen
        .lock()
        .iter()
        .filter(|&&op| op == opcode::READ_10)
        .count()
        - reads_before;
    assert_eq!(reads, 2);
    // Past the end, the block layer refuses before any command.
    assert!(whole.read(63, 2).is_err());

    drop(host);
    // The names may be those of another test's disks by now.
    let listed = |name: &str, device: &Arc<_>| {
        genhd::find(name).is_some_and(|entry| Arc::ptr_eq(&entry.device, device))
    };
    assert!(!listed(&names[1], &whole_device) && !listed(&first.name, &first.device));
    // A disk still held fails cleanly once its host is gone.
    assert!(whole.read(0, 1).is_err());
}

#[test]
fn a_read_only_host_refuses_writes_before_the_driver() {
    let fake = Arc::new(FakeHost::new(vec![unit(0, 4096, vec![7; 4096 * 16])]));
    let host = Host::new(fake.clone(), config(true)).unwrap();
    host.scan().unwrap();
    let name = &host.disk_names()[0];
    let disk = Disk::new(genhd::find(name).unwrap().device);
    assert!(disk.read_only());
    assert_eq!(disk.read(0, 1).unwrap(), vec![7; BLOCK_SIZE]);
    assert_eq!(
        disk.write(0, vec![0; BLOCK_SIZE]),
        Err(kestrel_vfs::Errno::EROFS)
    );
    // A flush has nothing to do on a read-only disk.
    disk.flush().unwrap();
    // Asking the unit directly is refused by the midlayer.
    let device = host.devices()[0].clone();
    for cdb in [
        &rw10_write()[..],
        &[opcode::MODE_SELECT, 0x10, 0, 0, 0, 0],
        &[opcode::SYNCHRONIZE_CACHE, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        &[
            opcode::SERVICE_ACTION_IN_16,
            0x12,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ],
    ] {
        assert_eq!(
            device.execute(cdb, Data::ToDevice(&[0; 4096]), SD_TIMEOUT),
            Err(EROFS)
        );
    }
    let seen = fake.seen.lock().clone();
    assert!(
        seen.iter().all(|&op| allowed_on_read_only(&[op, 0x10])),
        "{seen:x?}"
    );
    assert!(fake.units[0].image.lock().iter().all(|&b| b == 7));
}

#[test]
fn write_windows_pass_only_writes_wholly_inside_them() {
    let windows = [(6, 10)];
    let w10 = |lba: u32, count: u16| {
        let mut cdb = [0u8; 10];
        cdb[0] = opcode::WRITE_10;
        cdb[2..6].copy_from_slice(&lba.to_be_bytes());
        cdb[7..9].copy_from_slice(&count.to_be_bytes());
        cdb
    };
    let w16 = |lba: u64, count: u32| {
        let mut cdb = [0u8; 16];
        cdb[0] = opcode::WRITE_16;
        cdb[2..10].copy_from_slice(&lba.to_be_bytes());
        cdb[10..14].copy_from_slice(&count.to_be_bytes());
        cdb
    };
    assert!(allowed_in_windows(&w10(6, 4), &windows));
    assert!(allowed_in_windows(&w16(9, 1), &windows));
    assert!(!allowed_in_windows(&w10(5, 2), &windows), "starts before");
    assert!(!allowed_in_windows(&w10(9, 2), &windows), "ends after");
    assert!(!allowed_in_windows(&w10(6, 0), &windows), "no blocks");
    assert!(!allowed_in_windows(&w16(u64::MAX, 2), &windows), "wraps");
    assert!(!allowed_in_windows(&w10(6, 1)[..9], &windows), "short");
    assert!(!allowed_in_windows(&w10(6, 1), &[]));
    let mut protected = w10(6, 1);
    protected[1] = 0x20;
    assert!(!allowed_in_windows(&protected, &windows), "WRPROTECT");
    let sync = [opcode::SYNCHRONIZE_CACHE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    assert!(allowed_in_windows(&sync, &windows));
    assert!(!allowed_in_windows(&sync, &[]));
    for op in [opcode::UNMAP, opcode::MODE_SELECT, opcode::WRITE_BUFFER] {
        let mut cdb = w10(6, 1);
        cdb[0] = op;
        assert!(!allowed_in_windows(&cdb, &windows), "0x{op:02x}");
    }
}

#[test]
fn a_partition_opened_for_writes_is_the_only_writable_part_of_a_read_only_host() {
    use kestrel_vfs::Errno;
    // Sectors 6..10 of 16 are the partition.
    let labelled = unit(0, 4096, gpt_image_named(4096, 16, 6, 9, "rfl-window"));
    let other = unit(1, 4096, vec![3; 4096 * 16]);
    let fake = Arc::new(FakeHost::new(vec![labelled, other]));
    let host = Host::new(fake.clone(), config(true)).unwrap();
    host.scan().unwrap();
    let names = host.disk_names();
    let before = fake.units[0].image.lock().clone();
    assert_eq!(sd::allow_partition_writes("rfl-window-none"), Err(ENOENT));
    let partition = sd::allow_partition_writes("rfl-window").unwrap();
    assert_eq!(partition, rust_alloc::format!("{}1", names[0]));

    let part = Disk::new(genhd::find(&partition).unwrap().device);
    let whole = Disk::new(genhd::find(&names[0]).unwrap().device);
    let other = Disk::new(genhd::find(&names[1]).unwrap().device);
    assert!(!part.read_only() && whole.read_only() && other.read_only());
    assert!(whole.writable(6, 4) && !whole.writable(5, 1) && !whole.writable(6, 5));
    part.write(1, vec![0xa5; 3 * BLOCK_SIZE]).unwrap();
    part.flush().unwrap();
    assert!(fake.saw(opcode::SYNCHRONIZE_CACHE));
    assert_eq!(whole.read(7, 3).unwrap(), vec![0xa5; 3 * BLOCK_SIZE]);
    whole.write(6, vec![0x5a; BLOCK_SIZE]).unwrap();
    assert_eq!(part.read(0, 1).unwrap(), vec![0x5a; BLOCK_SIZE]);
    assert_eq!(whole.write(0, vec![0; BLOCK_SIZE]), Err(Errno::EROFS));
    assert_eq!(whole.write(5, vec![0; 2 * BLOCK_SIZE]), Err(Errno::EROFS));
    assert_eq!(whole.write(9, vec![0; 2 * BLOCK_SIZE]), Err(Errno::EROFS));
    assert_eq!(other.write(6, vec![0; BLOCK_SIZE]), Err(Errno::EROFS));

    // The midlayer holds the line on its own, whatever asks.
    let devices = host.devices();
    let mut outside = rw10_write();
    outside[5] = 5;
    outside[8] = 2;
    assert_eq!(
        devices[0].execute(&outside, Data::ToDevice(&[0; 2 * 4096]), SD_TIMEOUT),
        Err(EROFS)
    );
    let sync = [opcode::SYNCHRONIZE_CACHE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(
        devices[1].execute(&sync, Data::None, SD_TIMEOUT),
        Err(EROFS)
    );
    let mut inside = rw10_write();
    inside[5] = 6;
    assert_eq!(
        devices[1].execute(&inside, Data::ToDevice(&[0; 4096]), SD_TIMEOUT),
        Err(EROFS),
        "the window is the first unit's"
    );

    // Two commands of two sectors for the partition's write, one for the
    // whole disk's: nothing refused reached the driver.
    let writes = fake
        .seen
        .lock()
        .iter()
        .filter(|&&op| op == opcode::WRITE_10)
        .count();
    assert_eq!(writes, 3);
    let image = fake.units[0].image.lock().clone();
    assert_eq!(image[..6 * 4096], before[..6 * 4096]);
    assert_eq!(image[10 * 4096..], before[10 * 4096..]);
    assert!(fake.units[1].image.lock().iter().all(|&b| b == 3));
}

fn rw10_write() -> [u8; 10] {
    [opcode::WRITE_10, 0, 0, 0, 0, 0, 0, 0, 1, 0]
}

#[test]
fn a_write_protected_unit_is_a_read_only_disk() {
    let mut protected = unit(0, 4096, vec![1; 4096 * 16]);
    protected.write_protect = true;
    let fake = Arc::new(FakeHost::new(vec![protected]));
    let host = Host::new(fake.clone(), config(false)).unwrap();
    host.scan().unwrap();
    let disk = Disk::new(genhd::find(&host.disk_names()[0]).unwrap().device);
    assert!(disk.read_only());
    assert_eq!(
        disk.write(0, vec![0; BLOCK_SIZE]),
        Err(kestrel_vfs::Errno::EROFS)
    );
    assert!(!fake.saw(opcode::WRITE_10));
}

#[test]
fn a_command_that_never_finishes_is_aborted_and_its_tag_kept_if_that_fails() {
    let fake = Arc::new(FakeHost::new(vec![unit(0, 4096, vec![0; 4096 * 16])]));
    let host = Host::new(
        fake.clone(),
        HostConfig {
            can_queue: 1,
            ..config(false)
        },
    )
    .unwrap();
    host.scan().unwrap();
    *fake.hang_on.lock() = Some(opcode::READ_10);
    let device = host.devices()[0].clone();
    let read = [opcode::READ_10, 0, 0, 0, 0, 0, 0, 0, 1, 0];
    let mut buffer = [0u8; 4096];
    let timeout = Delta::from_millis(10);
    assert_eq!(
        device.execute(&read, Data::FromDevice(&mut buffer), timeout),
        Err(ETIMEDOUT)
    );
    assert_eq!(fake.aborts.load(Ordering::Relaxed), 1);
    assert!(fake.held.lock().is_empty(), "the abort took it back");
    // The tag was freed: the next command runs.
    let tur = [opcode::TEST_UNIT_READY, 0, 0, 0, 0, 0];
    assert!(device.execute(&tur, Data::None, timeout).unwrap().is_good());

    // Now the abort and the reset fail: the only tag stays busy.
    let mut stuck = FakeHost::new(vec![unit(0, 4096, vec![0; 4096 * 16])]);
    stuck.abort_works = false;
    let stuck = Arc::new(stuck);
    let host = Host::new(
        stuck.clone(),
        HostConfig {
            can_queue: 1,
            ..config(false)
        },
    )
    .unwrap();
    host.scan().unwrap();
    *stuck.hang_on.lock() = Some(opcode::READ_10);
    let device = host.devices()[0].clone();
    assert_eq!(
        device.execute(&read, Data::FromDevice(&mut buffer), timeout),
        Err(ETIMEDOUT)
    );
    assert_eq!(stuck.resets.load(Ordering::Relaxed), 1);
    // A late completion of the hung command changes nothing.
    let held = stuck.held.lock().pop().unwrap();
    held.done(Ok(status::GOOD));
    assert_eq!(device.execute(&tur, Data::None, timeout), Err(ETIMEDOUT));
    let before = stuck.seen.lock().len();
    drop(host);
    assert_eq!(device.execute(&tur, Data::None, timeout), Err(ENODEV));
    assert_eq!(stuck.seen.lock().len(), before);
}

/// A host without an interrupt: it finishes commands only when polled.
struct PolledHost {
    inner: FakeHost,
    queued: SpinLock<Vec<Arc<Command>>>,
    polls: AtomicU32,
}

impl HostTemplate for PolledHost {
    fn queuecommand(&self, cmd: Arc<Command>) -> Result {
        self.queued.lock().push(cmd);
        Ok(())
    }

    fn mq_poll(&self) -> usize {
        // Finished on the third poll, as hardware takes a while.
        if self.polls.fetch_add(1, Ordering::Relaxed) % 3 != 2 {
            return 0;
        }
        let queued = core::mem::take(&mut *self.queued.lock());
        for cmd in &queued {
            self.inner.run(cmd);
        }
        queued.len()
    }
}

#[test]
fn a_polled_host_finishes_commands_through_mq_poll() {
    let polled = Arc::new(PolledHost {
        inner: FakeHost::new(vec![unit(0, 4096, vec![3; 4096 * 16])]),
        queued: SpinLock::new(Vec::new()),
        polls: AtomicU32::new(0),
    });
    let host = Host::new(
        polled.clone(),
        HostConfig {
            polled: true,
            ..config(false)
        },
    )
    .unwrap();
    host.scan().unwrap();
    let disk = Disk::new(genhd::find(&host.disk_names()[0]).unwrap().device);
    assert_eq!(disk.read(2, 1).unwrap(), vec![3; BLOCK_SIZE]);
    assert!(polled.polls.load(Ordering::Relaxed) >= 3);
}

#[test]
fn a_disk_that_comes_while_another_goes_gets_a_name() {
    let threads: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                for _ in 0..100 {
                    let fake = Arc::new(FakeHost::new(vec![unit(0, 512, vec![0; 64 * 512])]));
                    let host = Host::new(fake, config(false)).unwrap();
                    host.scan().unwrap();
                    let names = host.disk_names();
                    assert_eq!(names.len(), 1);
                    assert!(genhd::find(&names[0]).is_some());
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
fn usb_disks_are_treated_with_care() {
    let image: Vec<u8> = (0..64 * 512).map(|at| (at / 512) as u8).collect();
    let fake = Arc::new(FakeHost::new(vec![unit(0, 512, image.clone())]));
    let careful = HostConfig {
        try_rc_10_first: true,
        use_192_bytes_for_3f: true,
        read_before_ms: true,
        last_sector_bug: true,
        retry_hwerror: true,
        ..config(false)
    };
    let host = Host::new(fake.clone(), careful).unwrap();
    host.scan().unwrap();
    let seen = fake.seen.lock().clone();
    let at = |op: u8| seen.iter().position(|seen| *seen == op);
    // It claims SPC-4, but READ CAPACITY(16) is not tried.
    assert_eq!(at(opcode::SERVICE_ACTION_IN_16), None);
    assert!(at(opcode::READ_CAPACITY) < at(opcode::READ_10));
    assert!(at(opcode::READ_10) < at(opcode::MODE_SENSE), "{seen:x?}");
    assert_eq!(*fake.senses.lock(), [192]);
    assert_eq!(fake.reads.lock()[0], (0, 1));

    let name = host.devices.lock()[0]
        .disk
        .as_ref()
        .unwrap()
        .name()
        .to_string();
    let entry = genhd::find(&name).unwrap();
    let disk = Disk::new(entry.device);
    fake.reads.lock().clear();
    // Four blocks of eight sectors to the end, with a disk that fails once.
    fake.stumbles.store(1, Ordering::Relaxed);
    assert_eq!(disk.read(4, 4).unwrap(), image[32 * 512..]);
    let mut expected = vec![(32, 16), (32, 16), (48, 8)];
    expected.extend((56..64).map(|sector| (sector, 1)));
    assert_eq!(*fake.reads.lock(), expected);
}
