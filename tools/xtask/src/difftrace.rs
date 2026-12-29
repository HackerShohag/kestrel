// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `cargo xtask difftrace`: Kestrel's virtio and NVMe drivers against Linux's.
//!
//! Kestrel's virtio-blk and virtio-net, and the PCI transport under them,
//! are translations of Linux 7.3.5's C drivers. This boots each kernel
//! once on the same QEMU machine (the one `cargo xtask run` uses), with
//! the same workload from the same initramfs, and records what the
//! devices see: QEMU's trace of every access to their registers, of the
//! requests the disk serves, and the frames on the network. The two
//! records are made comparable (addresses the kernels choose themselves
//! are masked) and compared:
//!
//! - each driver's session with its device, from the reset before it
//!   starts the device to the end: the registers in order, with the
//!   features offered and taken;
//! - the disk requests of the workload, in order: operation, sector and
//!   length;
//! - the same for the NVMe disk's I/O queues, with requests that continue
//!   each other counted as one: behind an IOMMU, Linux asks an NVMe disk
//!   for no more than 128 KiB at a time and Kestrel for as much as the disk
//!   takes. The requests as they were, and the commands of the admin
//!   queue, are reported but not counted;
//! - the frames the guest sends before its first TCP segment (ARP and
//!   ping), which both kernels make the same.
//!
//! The firmware drives the devices too before a kernel starts (OVMF's
//! virtio drivers, on x86); it does the same in both runs, so its
//! sessions are compared as well but only reported. Linux is built from
//! the pinned release by [`crate::linux::build`].

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

use crate::linux::Flavor;
use crate::{Arch, IP_CONFIG, Options, Result};

mod nic;
mod usb;

/// The host's HTTP server for the workload's `wget`. Fixed, as the x86
/// Linux image carries its command line, and so the address, built in.
pub const PORT: u16 = 47815;

/// The disk the workload reads and writes: each 512-byte sector holds its
/// own number, so any read shows where it came from.
const DISK_SECTORS: u32 = 64 * 2048;

/// The first request of the workload, a block nothing reads before:
/// what comes before it in the disk's requests is the boot's.
const MARKER_SECTOR: u64 = 12345 * 8;

/// The workload, `/init` of the initramfs both kernels boot. Reads of
/// different sizes (a direct read of 1 MiB is split by the queue's
/// limits), copies with direct writes of 4 KiB and 1 MiB and a flush, a discard and two zeroings
/// (Kestrel's Linux test program, keeping the space and not), then ARP, ping and a TCP
/// transfer, and the machine is switched off (which resets the devices).
const SCRIPT: &str = "#!/bin/sh
mount -t proc proc /proc
mount -t sysfs sys /sys 2>/dev/null
mount -t devtmpfs dev /dev 2>/dev/null
echo DIFFTRACE-START
dd if=/dev/vda of=/dev/null bs=4096 count=1 skip=12345
dd if=/dev/vda bs=4096 count=1 skip=16 2>/tmp/dd | md5sum; head -2 /tmp/dd
dd if=/dev/vda bs=65536 count=1 skip=32 iflag=direct 2>/tmp/dd | md5sum; head -2 /tmp/dd
dd if=/dev/vda bs=1048576 count=1 skip=2 iflag=direct 2>/tmp/dd | md5sum; head -2 /tmp/dd
dd if=/dev/vda bs=2097152 count=1 skip=2 iflag=direct 2>/tmp/dd | md5sum; head -2 /tmp/dd
dd if=/dev/vda of=/dev/vda bs=4096 count=4 skip=64 seek=200 iflag=direct oflag=direct conv=fsync
dd if=/dev/vda of=/dev/vda bs=1048576 count=1 skip=2 seek=8 iflag=direct oflag=direct conv=fsync
blkdiscard -o 1048576 -l 65536 /dev/vda && echo discarded
/usr/test/linux zero /dev/vda 2097152 8192 zeroout
/usr/test/linux zero /dev/vda 2162688 4096 punch
dd if=/dev/vda bs=4096 count=17 skip=512 iflag=direct 2>/dev/null | md5sum
dd if=/dev/nvme0n1 of=/dev/null bs=4096 count=1 skip=12345
dd if=/dev/nvme0n1 bs=4096 count=1 skip=16 2>/tmp/dd | md5sum; head -2 /tmp/dd
dd if=/dev/nvme0n1 bs=65536 count=1 skip=32 iflag=direct 2>/tmp/dd | md5sum; head -2 /tmp/dd
dd if=/dev/nvme0n1 bs=1048576 count=1 skip=2 iflag=direct 2>/tmp/dd | md5sum; head -2 /tmp/dd
dd if=/dev/nvme0n1 bs=2097152 count=1 skip=2 iflag=direct 2>/tmp/dd | md5sum; head -2 /tmp/dd
dd if=/dev/nvme0n1 of=/dev/nvme0n1 bs=4096 count=4 skip=64 seek=200 iflag=direct oflag=direct conv=fsync
dd if=/dev/nvme0n1 of=/dev/nvme0n1 bs=1048576 count=1 skip=2 seek=8 iflag=direct oflag=direct conv=fsync
blkdiscard -o 1048576 -l 65536 /dev/nvme0n1 && echo discarded
/usr/test/linux zero /dev/nvme0n1 2097152 8192 zeroout
/usr/test/linux zero /dev/nvme0n1 2162688 4096 punch
dd if=/dev/nvme0n1 bs=4096 count=17 skip=512 iflag=direct 2>/dev/null | md5sum
while ! U=$(grep ' 65536 sd.$' /proc/partitions); do sleep 1; done; U=/dev/${U##* }
dd if=$U of=/dev/null bs=4096 count=1 skip=12345
dd if=$U bs=65536 count=1 skip=32 iflag=direct 2>/tmp/dd | md5sum; head -2 /tmp/dd
dd if=$U bs=1048576 count=1 skip=2 iflag=direct 2>/tmp/dd | md5sum; head -2 /tmp/dd
dd if=$U of=$U bs=4096 count=4 skip=64 seek=200 iflag=direct oflag=direct conv=fsync
card() { ifconfig -a | grep \"HWaddr 52:54:00:12:34:$1\" | cut -d' ' -f1; }
V=$(card 56); I=$(card 58)
ifconfig $I 10.0.3.15 netmask 255.255.255.0 up
link() { for n in $(seq 100); do ifconfig $I | grep -q 'UP .*RUNNING' && break; usleep 50000; done; }
link; ping -c 2 10.0.3.2
wget -q -O - http://10.0.3.2:47815/big | md5sum
ifconfig $I promisc; ifconfig $I -promisc
ifconfig $I allmulti; ifconfig $I -allmulti
ifconfig $I hw ether 52:54:00:12:34:59
ifconfig $I down; ifconfig $I up; link; ping -c 1 10.0.3.2
ifconfig $I down
ping -c 2 10.0.2.2
wget -q -O - http://10.0.2.2:47815/big | md5sum
ifconfig $V promisc
ifconfig $V allmulti
ifconfig $V hw ether 52:54:00:12:34:57
sleep 1
echo DIFFTRACE-QMP
sleep 3
echo DIFFTRACE-END
poweroff -f
";

/// QEMU's trace events this reads.
const EVENTS: &[&str] = &[
    "memory_region_ops_read",
    "memory_region_ops_write",
    "virtio_set_status",
    "virtio_queue_notify",
    "virtqueue_pop",
    "virtio_blk_handle_read",
    "virtio_blk_handle_write",
    "bdrv_co_pwrite_zeroes",
    "pci_nvme_admin_cmd",
    "pci_nvme_io_cmd",
    "pci_nvme_read",
    "pci_nvme_write",
    "pci_nvme_dsm_deallocate",
];

/// The guest's MAC address on QEMU's user network, and the one the
/// workload gives it at the end.
const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
const NEW_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x57];
/// The Intel card's.
const NIC_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x58];

/// What the workload prints when xtask is to ask QEMU, over QMP, for
/// the card's receive filter (what the driver's commands set) and then
/// to have the card ask for an announcement.
const QMP_MARKER: &str = "DIFFTRACE-QMP";

/// A register block of a modern virtio PCI device.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Region {
    Common,
    Isr,
    Device,
    Notify,
}

/// One access to a virtio device's registers.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Access {
    pub write: bool,
    pub region: Region,
    pub offset: u64,
    pub value: u64,
    pub size: u8,
}

/// The common configuration's registers (virtio 1.3, 4.1.4.3).
fn common_name(offset: u64) -> Option<&'static str> {
    Some(match offset {
        0x00 => "device_feature_select",
        0x04 => "device_feature",
        0x08 => "driver_feature_select",
        0x0c => "driver_feature",
        0x10 => "config_msix_vector",
        0x12 => "num_queues",
        0x14 => "device_status",
        0x15 => "config_generation",
        0x16 => "queue_select",
        0x18 => "queue_size",
        0x1a => "queue_msix_vector",
        0x1c => "queue_enable",
        0x1e => "queue_notify_off",
        0x20 => "queue_desc_lo",
        0x24 => "queue_desc_hi",
        0x28 => "queue_driver_lo",
        0x2c => "queue_driver_hi",
        0x30 => "queue_device_lo",
        0x34 => "queue_device_hi",
        0x38 => "queue_notify_data",
        0x3a => "queue_reset",
        _ => return None,
    })
}

impl Access {
    /// The access as a line of a transcript. The ring addresses each
    /// kernel picks are masked; everything else the device sees is kept.
    pub fn line(&self) -> String {
        let rw = if self.write { 'W' } else { 'R' };
        let name = match self.region {
            Region::Common => match common_name(self.offset) {
                Some(name) => name.to_string(),
                None => format!("common+{:#x}", self.offset),
            },
            Region::Isr => format!("isr+{:#x}", self.offset),
            Region::Device => format!("config+{:#x}", self.offset),
            Region::Notify => format!("notify+{:#x}", self.offset),
        };
        let masked = self.region == Region::Common && (0x20..0x38).contains(&self.offset);
        if masked {
            format!("{rw} {name} <address> /{}", self.size)
        } else {
            format!("{rw} {name} {:#x} /{}", self.value, self.size)
        }
    }
}

/// What QEMU's trace says about the devices.
#[derive(Default, Debug)]
pub struct Trace {
    /// Register accesses, by device (`virtio-blk`, `virtio-net`...), in
    /// order.
    pub accesses: Vec<(String, Vec<Access>)>,
    /// The disk's requests in the order the device took them: `read
    /// SECTOR+COUNT`, `write SECTOR+COUNT`, `write-zeroes SECTOR+COUNT
    /// flags F` (QEMU's block layer flags), or `other in I out O` (a flush
    /// or a discard, for two) with its buffer counts.
    pub disk_requests: Vec<String>,
    /// The commands of the NVMe disk's I/O queues, in the same form:
    /// `flush` and `discard SECTOR+COUNT` have names of their own here.
    pub nvme_requests: Vec<String>,
    /// The names of the commands of its admin queue.
    pub nvme_admin: Vec<String>,
    /// The USB controller and its devices.
    pub usb: usb::UsbTrace,
    /// The Intel network card.
    pub nic: nic::NicTrace,
}

/// The command name in a trace line: `NVME_NVM_CMD_FLUSH` is `flush`.
fn opname(line: &str) -> String {
    let name = line.split('\'').nth(1).unwrap_or("?");
    opname_of(name.rsplit("_CMD_").next().unwrap_or(name))
}

/// The command `name` of QEMU's source, as text.
fn opname_of(name: &str) -> String {
    let name = name.strip_prefix("CR_").unwrap_or(name);
    name.to_lowercase().replace('_', "-")
}

/// `requests` with those that go on where the one before ended, doing the
/// same, made one with it.
pub fn joined(requests: &[String]) -> Vec<String> {
    let parts = |request: &str| -> Option<(String, u64, u64)> {
        let (op, range) = request.split_once(' ')?;
        let (start, count) = range.split_once('+')?;
        Some((op.to_string(), start.parse().ok()?, count.parse().ok()?))
    };
    let mut out: Vec<String> = Vec::new();
    for request in requests {
        if let Some((op, start, count)) = parts(request)
            && let Some(last) = out.last_mut()
            && let Some((last_op, last_start, last_count)) = parts(last)
            && op == last_op
            && start == last_start + last_count
        {
            *last = format!("{op} {last_start}+{}", last_count + count);
        } else {
            out.push(request.clone());
        }
    }
    out
}

/// The value of `key` (followed by a space) in a trace line.
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let at = line.find(&format!(" {key} "))? + key.len() + 2;
    line[at..].split_whitespace().next()
}

fn number(text: &str) -> Option<u64> {
    match text.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// Whether an access belongs to the data path rather than to the
/// driver's handling of the device: reading the interrupt status (once
/// per interrupt on a shared pin) and ringing a queue's doorbell. How
/// often either happens depends on timing (how many requests one
/// interrupt or one kick covers), so the transcripts leave them out; what
/// the queues carried is compared as the disk's requests and the frames.
fn data_path(access: &Access) -> bool {
    matches!(access.region, Region::Isr | Region::Notify)
}

/// Read QEMU's trace (its log backend's lines).
pub fn parse(text: &str) -> Trace {
    let mut trace = Trace::default();
    // The disk's queues by ring, and the elements taken from them.
    let mut queues: Vec<(String, String)> = Vec::new();
    let mut popped: Vec<(String, String, usize)> = Vec::new();
    let mut disks: Vec<String> = Vec::new();
    // The NVMe disk has just been told to write zeroes.
    let mut nvme_zeroes = false;
    for line in text.lines() {
        let Some(event) = line.split_whitespace().next() else {
            continue;
        };
        // QEMU may put the process and time in front of the event.
        let event = event.rsplit(':').next().unwrap_or(event);
        match event {
            "memory_region_ops_read" | "memory_region_ops_write" => {
                let Some(name) = line.split('\'').nth(1) else {
                    continue;
                };
                let Some(rest) = name.strip_prefix("virtio-pci-") else {
                    trace.nic.access(event.ends_with("write"), name, line);
                    continue;
                };
                let Some((region, device)) = rest.split_once('-') else {
                    continue;
                };
                let region = match region {
                    "common" => Region::Common,
                    "isr" => Region::Isr,
                    "device" => Region::Device,
                    "notify" => Region::Notify,
                    _ => continue,
                };
                let (Some(addr), Some(value), Some(size)) = (
                    field(line, "addr").and_then(number),
                    field(line, "value").and_then(number),
                    field(line, "size").and_then(number),
                ) else {
                    continue;
                };
                let access = Access {
                    write: event.ends_with("write"),
                    region,
                    // Each block is a page of its own in QEMU's layout.
                    offset: addr & 0xfff,
                    value,
                    size: size as u8,
                };
                if data_path(&access) {
                    continue;
                }
                match trace.accesses.iter_mut().find(|(name, _)| name == device) {
                    Some((_, list)) => list.push(access),
                    None => trace.accesses.push((device.to_string(), vec![access])),
                }
            }
            "virtio_queue_notify" => {
                if let (Some(vdev), Some(vq)) = (field(line, "vdev"), field(line, "vq"))
                    && !queues.iter().any(|(_, known)| known == vq)
                {
                    queues.push((vdev.to_string(), vq.to_string()));
                }
            }
            "virtqueue_pop" => {
                let (Some(vq), Some(elem), Some(ins), Some(outs)) = (
                    field(line, "vq"),
                    field(line, "elem"),
                    field(line, "in_num"),
                    field(line, "out_num"),
                ) else {
                    continue;
                };
                let Some((vdev, _)) = queues.iter().find(|(_, known)| known == vq) else {
                    continue;
                };
                trace
                    .disk_requests
                    .push(format!("other in {ins} out {outs}"));
                popped.push((
                    vdev.clone(),
                    elem.to_string(),
                    trace.disk_requests.len() - 1,
                ));
            }
            "virtio_blk_handle_read" | "virtio_blk_handle_write" => {
                let (Some(vdev), Some(req), Some(sector), Some(count)) = (
                    field(line, "vdev"),
                    field(line, "req"),
                    field(line, "sector"),
                    field(line, "nsectors"),
                ) else {
                    continue;
                };
                if !disks.iter().any(|disk| disk == vdev) {
                    disks.push(vdev.to_string());
                }
                let op = if event.ends_with("read") {
                    "read"
                } else {
                    "write"
                };
                if let Some(&(_, _, index)) =
                    popped.iter().rev().find(|(v, e, _)| v == vdev && e == req)
                {
                    trace.disk_requests[index] = format!("{op} {sector}+{count}");
                }
            }
            "pci_nvme_admin_cmd" => trace.nvme_admin.push(opname(line)),
            // Its details, if it has any, come in the next event.
            "pci_nvme_io_cmd" => {
                nvme_zeroes = false;
                trace.nvme_requests.push(opname(line));
            }
            "pci_nvme_read" | "pci_nvme_write" | "pci_nvme_dsm_deallocate" => {
                let discard = event == "pci_nvme_dsm_deallocate";
                let (Some(start), Some(count), Some(last)) = (
                    field(line, if discard { "slba" } else { "lba" }).and_then(number),
                    field(line, "nlb").and_then(number),
                    trace.nvme_requests.last_mut(),
                ) else {
                    continue;
                };
                nvme_zeroes = last == "write-zeroes";
                let op = if discard { "discard" } else { last.as_str() };
                *last = format!("{op} {start}+{count}");
            }
            "bdrv_co_pwrite_zeroes" if nvme_zeroes => {
                nvme_zeroes = false;
                if let (Some(flags), Some(last)) =
                    (field(line, "flags"), trace.nvme_requests.last_mut())
                {
                    let _ = write!(last, " flags {flags}");
                }
            }
            // The block layer's, with no device: it belongs to the disk's
            // latest request that is not a read, write or flush.
            "bdrv_co_pwrite_zeroes" => {
                let (Some(offset), Some(bytes), Some(flags)) = (
                    field(line, "offset").and_then(number),
                    field(line, "bytes").and_then(number),
                    field(line, "flags"),
                ) else {
                    continue;
                };
                if let Some(&(_, _, index)) = popped.iter().rev().find(|(v, _, index)| {
                    disks.contains(v) && trace.disk_requests[*index] == "other in 1 out 2"
                }) {
                    trace.disk_requests[index] = format!(
                        "write-zeroes {}+{} flags {flags}",
                        offset / 512,
                        bytes / 512
                    );
                }
            }
            _ => {
                trace.usb.event(event, line);
            }
        }
    }
    trace.usb.finish();
    // Only the disk's rings count: the element lists of the others go.
    let kept: Vec<usize> = popped
        .iter()
        .filter(|(vdev, _, _)| disks.contains(vdev))
        .map(|&(_, _, index)| index)
        .collect();
    trace.disk_requests = trace
        .disk_requests
        .into_iter()
        .enumerate()
        .filter(|(index, _)| kept.contains(index))
        .map(|(_, request)| request)
        .collect();
    trace
}

/// The accesses of the last driver that started the device: from the
/// reset before the last ACKNOWLEDGE on. `None` if nothing started it.
pub fn last_session(accesses: &[Access]) -> Option<&[Access]> {
    let status = |access: &Access, value| {
        access.write
            && access.region == Region::Common
            && access.offset == 0x14
            && access.value == value
    };
    let ack = accesses.iter().rposition(|access| status(access, 1))?;
    let reset = accesses[..ack]
        .iter()
        .rposition(|access| status(access, 0))
        .unwrap_or(0);
    Some(&accesses[reset..])
}

/// A feature word: its number and its bits.
pub type Word = (u64, u64);

/// The features a session's driver read from the device and wrote back,
/// by feature word (`device_feature` after `device_feature_select`).
pub fn features(session: &[Access]) -> (Vec<Word>, Vec<Word>) {
    let (mut offered, mut taken) = (Vec::new(), Vec::new());
    let (mut device_select, mut driver_select) = (0, 0);
    for access in session.iter().filter(|a| a.region == Region::Common) {
        match (access.offset, access.write) {
            (0x00, true) => device_select = access.value,
            (0x04, false) => offered.push((device_select, access.value)),
            (0x08, true) => driver_select = access.value,
            (0x0c, true) => taken.push((driver_select, access.value)),
            _ => {}
        }
    }
    (offered, taken)
}

/// The frames of a pcap file (the format of QEMU's `filter-dump`).
pub fn pcap_frames(bytes: &[u8]) -> Vec<&[u8]> {
    let mut frames = Vec::new();
    let mut at = 24;
    while at + 16 <= bytes.len() {
        let length = u32::from_le_bytes(bytes[at + 8..at + 12].try_into().unwrap()) as usize;
        let start = at + 16;
        let Some(frame) = bytes.get(start..start + length) else {
            break;
        };
        frames.push(frame);
        at = start + length;
    }
    frames
}

/// The frames the guest sent after its last TCP segment (the
/// announcement's), as text: ARP whole, the rest by type and size.
pub fn guest_frames_after_tcp(frames: &[&[u8]]) -> Vec<String> {
    let from_guest =
        |frame: &[u8]| frame.len() >= 34 && (frame[6..12] == GUEST_MAC || frame[6..12] == NEW_MAC);
    let tcp = |frame: &[u8]| u16::from_be_bytes([frame[12], frame[13]]) == 0x0800 && frame[23] == 6;
    let start = frames
        .iter()
        .rposition(|frame| from_guest(frame) && tcp(frame))
        .map_or(0, |at| at + 1);
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    frames[start..]
        .iter()
        .filter(|frame| from_guest(frame))
        .map(|frame| match u16::from_be_bytes([frame[12], frame[13]]) {
            0x0806 => format!("arp {}", hex(frame)),
            other => format!("ethertype {other:#06x} {} bytes", frame.len()),
        })
        .collect()
}

/// QEMU's answer to `query-rx-filter`, a line per field: what each
/// driver's control commands left in the card.
pub fn rx_filter_lines(answer: &str) -> Vec<String> {
    answer
        .split(['{', '}', '[', ']', ','])
        .map(str::trim)
        .filter(|piece| !piece.is_empty() && *piece != "\"return\":")
        .map(String::from)
        .collect()
}

/// The frames the guest sent before its first TCP segment, as text: ARP
/// whole; IPv4 with what each stack picks for itself masked (the
/// identification, checksums, ICMP's identifier, sequence and data).
pub fn guest_frames_before_tcp(frames: &[&[u8]], guest: [u8; 6]) -> Vec<String> {
    let mut lines = Vec::new();
    for frame in frames {
        if frame.len() < 14 || frame[6..12] != guest {
            continue;
        }
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        match ethertype {
            0x0806 => lines.push(format!("arp {}", hex(frame))),
            0x0800 if frame.len() >= 34 => {
                let ip = &frame[14..];
                let header = usize::from(ip[0] & 0xf) * 4;
                let protocol = ip[9];
                if protocol == 6 {
                    break;
                }
                let mut masked = ip[..header.min(ip.len())].to_vec();
                // Identification and header checksum.
                masked[4..6].fill(0);
                masked[10..12].fill(0);
                let rest = &ip[header.min(ip.len())..];
                let payload = if protocol == 1 && rest.len() >= 4 {
                    // Type and code; the rest is the stack's own.
                    format!("icmp {} bytes", hex(&rest[..2]))
                } else {
                    hex(rest)
                };
                lines.push(format!(
                    "ipv4 {} {} {payload}",
                    hex(&frame[..14]),
                    hex(&masked)
                ));
            }
            // The firmware's network drivers send multicast listener
            // reports and neighbour solicitations before a kernel runs,
            // as many as time allows; neither kernel speaks IPv6 on the
            // card here (Linux's trace build has none).
            0x86dd => {}
            other => lines.push(format!("ethertype {other:#06x} {} bytes", frame.len())),
        }
    }
    lines
}

/// A line diff of `a` and `b` (the longest common subsequence), as `  `
/// for lines in both, `- ` for lines only in `a` and `+ ` for lines only
/// in `b`. Empty if they are the same.
pub fn diff(a: &[String], b: &[String]) -> Vec<String> {
    if a == b {
        return Vec::new();
    }
    let (n, m) = (a.len(), b.len());
    let mut table = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i][j] = if a[i] == b[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            out.push(format!("  {}", a[i]));
            i += 1;
            j += 1;
        } else if i < n && (j == m || table[i + 1][j] >= table[i][j + 1]) {
            out.push(format!("- {}", a[i]));
            i += 1;
        } else {
            out.push(format!("+ {}", b[j]));
            j += 1;
        }
    }
    out
}

/// What the workload printed, between its markers, without what differs
/// from run to run: how long the copies and the pings took. Kestrel's log
/// goes to the same console; it is not the workload's.
pub fn workload_output(console: &str) -> Vec<String> {
    let Some((_, rest)) = console.split_once("DIFFTRACE-START") else {
        return Vec::new();
    };
    let text = rest.split("DIFFTRACE-END").next().unwrap_or("");
    text.lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty() && !line.starts_with("round-trip"))
        .filter(|line| !line.starts_with("[info] "))
        // The end of a line that the log came into.
        .filter(|line| !line.ends_with("B/s") || line.contains(" copied, "))
        .map(|line| {
            let line = line.split(" copied, ").next().unwrap_or(line);
            line.split(" time=").next().unwrap_or(line).to_string()
        })
        .collect()
}

/// What one comparison found.
#[derive(Default)]
pub struct Report {
    pub text: String,
    /// Differences that fail the comparison.
    pub differences: usize,
}

impl Report {
    fn section(&mut self, title: &str, a: &[String], b: &[String], counts: bool) {
        let lines = diff(a, b);
        let _ = writeln!(self.text, "== {title}");
        if lines.is_empty() {
            let _ = writeln!(self.text, "   the same ({} lines)\n", a.len());
            return;
        }
        let changed = lines.iter().filter(|line| !line.starts_with("  ")).count();
        let _ = writeln!(
            self.text,
            "   {changed} lines differ (- Linux only, + Kestrel only){}",
            if counts {
                ""
            } else {
                "; reported, not counted"
            }
        );
        for line in &lines {
            let _ = writeln!(self.text, "   {line}");
        }
        let _ = writeln!(self.text);
        if counts {
            self.differences += changed;
        }
    }
}

/// Compare the records of a Linux run and a Kestrel run.
/// What one run left: QEMU's trace, the frames, the console.
pub struct Run<'a> {
    pub trace: &'a Trace,
    pub frames: &'a [&'a [u8]],
    /// The same on the Intel card's network.
    pub nic_frames: &'a [&'a [u8]],
    pub console: &'a str,
    /// QEMU's answer to `query-rx-filter`.
    pub rx_filter: &'a str,
}

/// Compare the records of a Linux run and a Kestrel run.
pub fn compare(linux_run: &Run<'_>, kestrel_run: &Run<'_>) -> Report {
    let (linux, kestrel) = (linux_run.trace, kestrel_run.trace);
    let (linux_frames, kestrel_frames) = (linux_run.frames, kestrel_run.frames);
    let mut report = Report::default();
    report.section(
        "the workload's output",
        &workload_output(linux_run.console),
        &workload_output(kestrel_run.console),
        true,
    );
    for device in ["virtio-blk", "virtio-net"] {
        let of = |trace: &Trace| {
            trace
                .accesses
                .iter()
                .find(|(name, _)| name == device)
                .map(|(_, accesses)| accesses.clone())
                .unwrap_or_default()
        };
        let (l, k) = (of(linux), of(kestrel));
        let (ls, ks) = (
            last_session(&l).unwrap_or(&[]),
            last_session(&k).unwrap_or(&[]),
        );
        let lines = |session: &[Access]| session.iter().map(Access::line).collect::<Vec<_>>();
        // What comes before the kernel's session is the firmware's.
        let before = |all: &[Access], session: &[Access]| lines(&all[..all.len() - session.len()]);
        report.section(
            &format!("{device}: before the kernel (the firmware)"),
            &before(&l, ls),
            &before(&k, ks),
            false,
        );
        let feature_lines = |session: &[Access]| {
            let (offered, taken) = features(session);
            let mut text: Vec<String> = offered
                .iter()
                .map(|(word, bits)| format!("offered word {word}: {bits:#010x}"))
                .collect();
            text.extend(
                taken
                    .iter()
                    .map(|(word, bits)| format!("taken word {word}: {bits:#010x}")),
            );
            text
        };
        report.section(
            &format!("{device}: features"),
            &feature_lines(ls),
            &feature_lines(ks),
            true,
        );
        report.section(
            &format!("{device}: the driver's registers"),
            &lines(ls),
            &lines(ks),
            true,
        );
    }
    let workload = |requests: &[String]| {
        let marker = format!("read {MARKER_SECTOR}+8");
        let at = requests.iter().position(|request| *request == marker);
        let (boot, workload) = requests.split_at(at.unwrap_or(requests.len()));
        (boot.to_vec(), workload.to_vec())
    };
    let ((lb, lw), (kb, kw)) = (
        workload(&linux.disk_requests),
        workload(&kestrel.disk_requests),
    );
    report.section("virtio-blk: requests while booting", &lb, &kb, false);
    report.section("virtio-blk: requests of the workload", &lw, &kw, true);
    let ((lb, lw), (kb, kw)) = (
        workload(&linux.nvme_requests),
        workload(&kestrel.nvme_requests),
    );
    report.section(
        "nvme: commands of the admin queue",
        &linux.nvme_admin,
        &kestrel.nvme_admin,
        false,
    );
    report.section("nvme: requests while booting", &lb, &kb, false);
    report.section("nvme: requests of the workload, as made", &lw, &kw, false);
    report.section(
        "nvme: requests of the workload, joined",
        &joined(&lw),
        &joined(&kw),
        true,
    );
    let (l, k) = (&linux.usb, &kestrel.usb);
    report.section("xhci: registers", &l.controller, &k.controller, false);
    let ports: BTreeSet<&String> = l.devices.keys().chain(k.devices.keys()).collect();
    for port in ports {
        let of = |trace: &usb::UsbTrace| trace.devices.get(port).cloned().unwrap_or_default();
        report.section(
            &format!("usb: the device on port {port}, but for the known differences"),
            &usb::without_extras(&of(l)),
            &usb::without_boot_protocol(&of(k)),
            true,
        );
    }
    report.section("usb-storage: SCSI commands", &l.scsi, &k.scsi, false);
    report.section(
        "virtio-net: frames from the guest before TCP",
        &guest_frames_before_tcp(linux_frames, GUEST_MAC),
        &guest_frames_before_tcp(kestrel_frames, GUEST_MAC),
        true,
    );
    report.section(
        "virtio-net: the card's receive filter at the end",
        &rx_filter_lines(linux_run.rx_filter),
        &rx_filter_lines(kestrel_run.rx_filter),
        true,
    );
    report.section(
        "virtio-net: frames from the guest after TCP (the announcement)",
        &guest_frames_after_tcp(linux_frames),
        &guest_frames_after_tcp(kestrel_frames),
        true,
    );
    report.section(
        "e1000e: every register access",
        &linux.nic.lines(),
        &kestrel.nic.lines(),
        false,
    );
    report.section(
        "e1000e: words read from the NVM",
        &linux.nic.nvm_words(),
        &kestrel.nic.nvm_words(),
        false,
    );
    report.section(
        "e1000e: how the driver sets the card, but for the known differences",
        &linux.nic.settings(),
        &kestrel.nic.settings(),
        true,
    );
    report.section(
        "e1000e: frames from the guest before TCP",
        &guest_frames_before_tcp(linux_run.nic_frames, NIC_MAC),
        &guest_frames_before_tcp(kestrel_run.nic_frames, NIC_MAC),
        true,
    );
    report
}

/// The pattern disk image.
fn pattern_disk(path: &Path) -> Result<()> {
    let mut image = Vec::with_capacity(DISK_SECTORS as usize * 512);
    for sector in 0..DISK_SECTORS {
        for _ in 0..128 {
            image.extend_from_slice(&sector.to_le_bytes());
        }
    }
    fs::write(path, image).map_err(|e| format!("{}: {e}", path.display()))
}

/// The workload's initramfs: BusyBox, Kestrel's Linux test program (for
/// `BLKZEROOUT` and `fallocate`, which BusyBox does not make) and `/init`.
pub(crate) fn initramfs(root: &Path, arch: Arch, path: &Path, script: &str) -> Result<()> {
    let (busybox, links) = crate::busybox::built(root, arch)?
        .ok_or("difftrace needs BusyBox: run `cargo xtask busybox` first")?;
    let mut archive = crate::cpio::Archive::default();
    for directory in [
        "bin", "sbin", "usr", "usr/bin", "usr/sbin", "proc", "sys", "dev", "tmp",
    ] {
        archive.add(directory, crate::cpio::Kind::Directory, 0o755);
    }
    // Linux opens it for init before devtmpfs is mounted.
    archive.add("dev/console", crate::cpio::Kind::CharDevice(5, 1), 0o600);
    archive.add("bin/busybox", crate::cpio::Kind::File(&busybox), 0o755);
    for link in &links {
        let name = link.trim_start_matches('/');
        if name != "bin/busybox" {
            archive.add(name, crate::cpio::Kind::Symlink("/bin/busybox"), 0o777);
        }
    }
    crate::cargo_build("kestrel-usr-linux-test", arch.kernel_target(), false, None)?;
    let test = root
        .join("target")
        .join(arch.kernel_target())
        .join("debug/linux-test");
    let test = fs::read(&test).map_err(|e| format!("{}: {e}", test.display()))?;
    archive.add("usr/test", crate::cpio::Kind::Directory, 0o755);
    archive.add("usr/test/linux", crate::cpio::Kind::File(&test), 0o755);
    crate::cargo_build("kestrel-usr-bench", arch.kernel_target(), true, None)?;
    let bench = root
        .join("target")
        .join(arch.kernel_target())
        .join("release/bench");
    let bench = fs::read(&bench).map_err(|e| format!("{}: {e}", bench.display()))?;
    archive.add("usr/test/bench", crate::cpio::Kind::File(&bench), 0o755);
    archive.add("init", crate::cpio::Kind::File(script.as_bytes()), 0o755);
    fs::write(path, archive.finish()).map_err(|e| format!("{}: {e}", path.display()))
}

/// Ask QEMU's monitor at `socket` for the card's receive filter, which
/// goes into `out`, then have the card ask its driver for an
/// announcement (one round).
fn ask_qmp(socket: &Path, out: &Path) -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let failed = |e: std::io::Error| format!("QMP at {}: {e}", socket.display());
    let mut stream = UnixStream::connect(socket).map_err(failed)?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(failed)?;
    let mut reader = BufReader::new(stream.try_clone().map_err(failed)?);
    let mut line = String::new();
    // The greeting.
    reader.read_line(&mut line).map_err(failed)?;
    let mut ask = |command: &str| -> Result<String> {
        stream
            .write_all(format!("{command}\n").as_bytes())
            .map_err(failed)?;
        // Events come in between; the answer has `return` or `error`.
        loop {
            line.clear();
            if reader.read_line(&mut line).map_err(failed)? == 0 {
                return Err(format!("QMP at {}: closed", socket.display()));
            }
            if line.starts_with("{\"return\"") {
                return Ok(line.trim().to_string());
            }
            if line.starts_with("{\"error\"") {
                return Err(format!("QMP: {command}: {}", line.trim()));
            }
        }
    };
    ask(r#"{"execute": "qmp_capabilities"}"#)?;
    let filter = ask(r#"{"execute": "query-rx-filter"}"#)?;
    ask(
        r#"{"execute": "announce-self", "arguments": {"initial": 50, "max": 50, "rounds": 1, "step": 10}}"#,
    )?;
    fs::write(out, filter).map_err(|e| format!("{}: {e}", out.display()))
}

/// Boot `command` (a QEMU machine), its console into `console`, until it
/// ends or `limit` passes, the workload having printed `end`; when it
/// says so, ask QEMU's monitor at `qmp`'s socket, the receive filter
/// going into its file.
pub(crate) fn boot(
    mut command: Command,
    console: &Path,
    limit: Duration,
    end: &str,
    qmp: Option<(&Path, &Path)>,
) -> Result<String> {
    let file = fs::File::create(console).map_err(|e| e.to_string())?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(file.try_clone().map_err(|e| e.to_string())?)
        .stderr(file)
        .spawn()
        .map_err(|e| format!("cannot start QEMU: {e}"))?;
    let start = Instant::now();
    if let Some((_, filter)) = qmp {
        let _ = fs::remove_file(filter);
    }
    let mut asked = qmp.is_none();
    while child.try_wait().map_err(|e| e.to_string())?.is_none() {
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        if !asked
            && fs::read_to_string(console)
                .unwrap_or_default()
                .contains(QMP_MARKER)
        {
            asked = true;
            let (socket, filter) = qmp.expect("asked only with a monitor");
            if let Err(error) = ask_qmp(socket, filter) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    let text = fs::read_to_string(console).unwrap_or_default();
    if !text.contains(end) {
        return Err(format!(
            "the workload did not finish; see {}",
            console.display()
        ));
    }
    Ok(text)
}

/// The QEMU options that record a run into `dir` as `name`, with a
/// monitor socket there.
fn recording(command: &mut Command, dir: &Path, name: &str) {
    let socket = dir.join(format!("{name}.qmp"));
    let _ = fs::remove_file(&socket);
    command
        .arg("-qmp")
        .arg(format!("unix:{},server=on,wait=off", socket.display()));
    for event in EVENTS.iter().chain(usb::EVENTS) {
        command.args(["-trace", event]);
    }
    command.arg("-D").arg(dir.join(format!("{name}.trace")));
    for (net, file) in [("net0", "pcap"), ("net1", "nic.pcap")] {
        command.args([
            "-object",
            &format!(
                "filter-dump,id=dump-{net},netdev={net},file={}",
                dir.join(format!("{name}.{file}")).display()
            ),
        ]);
    }
}

/// Set `options` (whose command line may have words for Linux) up to boot
/// Linux 7.3.5 of `flavor` with `initrd`, whose
/// `/init` is the workload, on the same machine Kestrel runs on; what QEMU
/// boots.
pub(crate) fn linux_machine(
    root: &Path,
    dir: &Path,
    options: &mut Options,
    initrd: &Path,
    flavor: Flavor,
) -> Result<PathBuf> {
    let arch = options.arch;
    let (console, cmdline) = match arch {
        Arch::X86_64 => ("ttyS0", "intel_iommu=on"),
        // Kestrel takes PCI interrupts by pin on arm64 (no ITS yet).
        Arch::Aarch64 => ("ttyAMA0", "pci=nomsi"),
    };
    // Quiet, so that its messages do not run into the workload's.
    // Kestrel has no mitigations for speculative execution, so a race with
    // them on would not be one.
    let mitigations = match flavor {
        Flavor::Trace => "",
        Flavor::Bench => "mitigations=off ",
    };
    let words = options.cmdline.take().unwrap_or_default();
    let linux_cmdline =
        format!("console={console} quiet {cmdline} {mitigations}{IP_CONFIG} rdinit=/init {words}");
    let linux_cmdline = match arch {
        Arch::X86_64 => linux_cmdline,
        // On arm64 Linux finds the IOMMU after the cards. The virtio driver
        // waits for it, so the Intel card's comes first and takes `eth0`.
        Arch::Aarch64 => linux_cmdline.replace(":eth0:", ":eth1:"),
    };
    let linux_cmdline = linux_cmdline.trim_end().to_string();
    let image = crate::linux::build(
        root,
        arch,
        flavor,
        (arch == Arch::X86_64).then_some((linux_cmdline.as_str(), initrd)),
    )?;
    options.initrd = Some(initrd.to_path_buf());
    options.cmdline = Some(linux_cmdline);
    Ok(match arch {
        Arch::X86_64 => {
            let esp = dir.join("linux-esp");
            let _ = fs::remove_dir_all(&esp);
            fs::create_dir_all(esp.join("EFI/BOOT")).map_err(|e| e.to_string())?;
            fs::copy(&image, esp.join("EFI/BOOT/BOOTX64.EFI")).map_err(|e| e.to_string())?;
            let esp_image = dir.join("linux-esp.img");
            crate::fat::write_image(&esp, &esp_image)?;
            esp_image
        }
        Arch::Aarch64 => image,
    })
}

/// `cargo xtask difftrace`: run both kernels and compare them.
pub fn run(root: &Path, options: &mut Options) -> Result<()> {
    options.require_emulated("difftrace")?;
    let arch = options.arch;
    // With `--packed` both kernels drive packed rings: a run of its own.
    let name = if options.packed {
        format!("{}-packed", arch.dir())
    } else {
        arch.dir().to_string()
    };
    let dir = root.join("target/difftrace").join(name);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let initrd = dir.join("initramfs.cpio");
    initramfs(root, arch, &initrd, SCRIPT)?;
    let disk = dir.join("disk.img");
    pattern_disk(&disk)?;
    crate::http::serve_on(PORT)
        .map_err(|e| format!("the HTTP server cannot have port {PORT}: {e}"))?;
    let limit = Duration::from_secs(if options.kvm { 120 } else { 600 });

    // Linux, on the same machine.
    let linux_disk = dir.join("disk-linux.img");
    fs::copy(&disk, &linux_disk).map_err(|e| e.to_string())?;
    let linux_nvme = dir.join("nvme-linux.img");
    fs::copy(&disk, &linux_nvme).map_err(|e| e.to_string())?;
    options.virtio_disk = Some(linux_disk);
    options.nvme_disk = Some(linux_nvme);
    let linux_usb = dir.join("usb-linux.img");
    fs::copy(&disk, &linux_usb).map_err(|e| e.to_string())?;
    options.usb_disk = Some(linux_usb);
    options.cmdline = None;
    let boot_from = linux_machine(root, &dir, options, &initrd, Flavor::Trace)?;
    let mut command = crate::qemu(options, &boot_from)?;
    recording(&mut command, &dir, "linux");
    println!(
        "xtask: booting Linux {} with the workload",
        crate::linux::VERSION
    );
    let linux_console = boot(
        command,
        &dir.join("linux.console"),
        limit,
        "DIFFTRACE-END",
        Some((&dir.join("linux.qmp"), &dir.join("linux.rxfilter"))),
    )?;

    // Kestrel.
    let kestrel_disk = dir.join("disk-kestrel.img");
    fs::copy(&disk, &kestrel_disk).map_err(|e| e.to_string())?;
    let kestrel_nvme = dir.join("nvme-kestrel.img");
    fs::copy(&disk, &kestrel_nvme).map_err(|e| e.to_string())?;
    options.virtio_disk = Some(kestrel_disk);
    options.nvme_disk = Some(kestrel_nvme);
    let kestrel_usb = dir.join("usb-kestrel.img");
    fs::copy(&disk, &kestrel_usb).map_err(|e| e.to_string())?;
    options.usb_disk = Some(kestrel_usb);
    options.initrd = Some(initrd);
    options.cmdline = Some(format!("{IP_CONFIG} rdinit=/init"));
    let boot_from = crate::build(options)?;
    let mut command = crate::qemu(options, &boot_from)?;
    recording(&mut command, &dir, "kestrel");
    println!("xtask: booting Kestrel with the workload");
    let kestrel_console = boot(
        command,
        &dir.join("kestrel.console"),
        limit,
        "DIFFTRACE-END",
        Some((&dir.join("kestrel.qmp"), &dir.join("kestrel.rxfilter"))),
    )?;
    let filter = |name: &str| fs::read_to_string(dir.join(format!("{name}.rxfilter")));
    let (linux_filter, kestrel_filter) = (
        filter("linux").map_err(|e| format!("linux.rxfilter: {e}"))?,
        filter("kestrel").map_err(|e| format!("kestrel.rxfilter: {e}"))?,
    );

    let read = |name: &str| -> Result<(Trace, Vec<u8>, Vec<u8>)> {
        let trace = fs::read_to_string(dir.join(format!("{name}.trace")))
            .map_err(|e| format!("{name}.trace: {e}"))?;
        let pcap = |file| fs::read(dir.join(format!("{name}.{file}"))).unwrap_or_default();
        Ok((parse(&trace), pcap("pcap"), pcap("nic.pcap")))
    };
    let (linux, linux_pcap, linux_nic) = read("linux")?;
    let (kestrel, kestrel_pcap, kestrel_nic) = read("kestrel")?;
    let (linux_frames, kestrel_frames) = (pcap_frames(&linux_pcap), pcap_frames(&kestrel_pcap));
    let report = compare(
        &Run {
            trace: &linux,
            frames: &linux_frames,
            nic_frames: &pcap_frames(&linux_nic),
            console: &linux_console,
            rx_filter: &linux_filter,
        },
        &Run {
            trace: &kestrel,
            frames: &kestrel_frames,
            nic_frames: &pcap_frames(&kestrel_nic),
            console: &kestrel_console,
            rx_filter: &kestrel_filter,
        },
    );
    let path: PathBuf = dir.join("report.txt");
    fs::write(&path, &report.text).map_err(|e| e.to_string())?;
    print!("{}", report.text);
    if report.differences > 0 {
        return Err(format!(
            "{} lines differ from Linux; the report is {}",
            report.differences,
            path.display()
        ));
    }
    println!("xtask: the traces match Linux's");
    Ok(())
}

#[cfg(test)]
mod tests;
