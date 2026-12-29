// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use super::*;

/// A register access as QEMU's log backend writes it.
fn mmio(write: bool, region: &str, device: &str, offset: u64, value: u64, size: u8) -> String {
    let base = match region {
        "common" => 0x0,
        "isr" => 0x1000,
        "device" => 0x2000,
        _ => 0x3000,
    };
    format!(
        "memory_region_ops_{} cpu 0 mr 0x55d0 addr {:#x} value {value:#x} size {size} name 'virtio-pci-{region}-{device}'",
        if write { "write" } else { "read" },
        0xfe00_0000u64 + base + offset,
    )
}

fn status(device: &str, value: u64) -> String {
    mmio(true, "common", device, 0x14, value, 1)
}

#[test]
fn accesses_are_read_by_device_with_their_offsets() {
    let text = [
        "1234@1.5:memory_region_ops_read cpu 0 mr 0x1 addr 0xfebd1000 value 0x1 size 4 name 'e1000-mmio'".to_string(),
        status("virtio-blk", 0),
        mmio(false, "device", "virtio-blk", 0, 0x20000, 8),
        mmio(true, "common", "virtio-net", 0x20, 0x1234_5000, 4),
        // The data path: left out.
        mmio(false, "isr", "virtio-blk", 0, 1, 1),
        mmio(true, "notify", "virtio-net", 4, 1, 2),
    ]
    .join("\n");
    let trace = parse(&text);
    assert_eq!(trace.accesses.len(), 2);
    let (name, blk) = &trace.accesses[0];
    assert_eq!(name, "virtio-blk");
    assert_eq!((blk.len(), trace.accesses[1].1.len()), (2, 1));
    assert_eq!(blk[1].region, Region::Device);
    assert_eq!(blk[1].line(), "R config+0x0 0x20000 /8");
    assert_eq!(blk[0].line(), "W device_status 0x0 /1");
    // Ring addresses are each kernel's own.
    assert_eq!(
        trace.accesses[1].1[0].line(),
        "W queue_desc_lo <address> /4"
    );
}

#[test]
fn the_session_is_the_last_one_that_started_the_device() {
    let lines = [
        status("virtio-blk", 0),
        status("virtio-blk", 1),
        mmio(false, "common", "virtio-blk", 0x04, 7, 4),
        // The kernel's own reset, then its driver.
        status("virtio-blk", 0),
        mmio(false, "common", "virtio-blk", 0x14, 0, 1),
        status("virtio-blk", 1),
        status("virtio-blk", 3),
        // Reset at power-off: still the kernel's.
        status("virtio-blk", 0),
    ];
    let trace = parse(&lines.join("\n"));
    let all = &trace.accesses[0].1;
    let session = last_session(all).unwrap();
    assert_eq!(session.len(), 5);
    assert_eq!(session[0].line(), "W device_status 0x0 /1");
    assert_eq!(session[1].line(), "R device_status 0x0 /1");
    assert!(last_session(&all[..1]).is_none());
}

#[test]
fn features_are_read_by_word() {
    let lines = [
        mmio(true, "common", "virtio-blk", 0x00, 0, 4),
        mmio(false, "common", "virtio-blk", 0x04, 0x3000_7e54, 4),
        mmio(true, "common", "virtio-blk", 0x00, 1, 4),
        mmio(false, "common", "virtio-blk", 0x04, 0x103, 4),
        mmio(true, "common", "virtio-blk", 0x08, 1, 4),
        mmio(true, "common", "virtio-blk", 0x0c, 1, 4),
        mmio(true, "common", "virtio-blk", 0x08, 0, 4),
        mmio(true, "common", "virtio-blk", 0x0c, 0x1e54, 4),
    ];
    let trace = parse(&lines.join("\n"));
    let (offered, taken) = features(&trace.accesses[0].1);
    assert_eq!(offered, [(0, 0x3000_7e54), (1, 0x103)]);
    assert_eq!(taken, [(1, 1), (0, 0x1e54)]);
}

#[test]
fn disk_requests_follow_the_order_the_device_took_them() {
    let text = "\
virtio_queue_notify vdev 0xa n 0 vq 0xb1
virtio_queue_notify vdev 0xc n 1 vq 0xc1
virtqueue_pop vq 0xc1 elem 0xe9 in_num 1 out_num 0
virtqueue_pop vq 0xb1 elem 0xe1 in_num 2 out_num 1
virtqueue_pop vq 0xb1 elem 0xe2 in_num 1 out_num 1
virtqueue_pop vq 0xb1 elem 0xe3 in_num 1 out_num 2
virtio_blk_handle_read vdev 0xa req 0xe1 sector 98760 nsectors 8
virtio_blk_handle_write vdev 0xa req 0xe3 sector 1600 nsectors 8
virtqueue_pop vq 0xc1 elem 0xea in_num 1 out_num 2
virtqueue_pop vq 0xb1 elem 0xe4 in_num 1 out_num 2
virtqueue_pop vq 0xb1 elem 0xe5 in_num 1 out_num 2
bdrv_co_pwrite_zeroes bs 0x55 offset 1048576 bytes 4096 flags 0x4
";
    let trace = parse(text);
    // The network device's ring (no disk request on it) is left out; the
    // request without a read or write is the flush, and of the last two
    // the block layer zeroed the later one (the other is a discard).
    assert_eq!(
        trace.disk_requests,
        [
            "read 98760+8",
            "other in 1 out 1",
            "write 1600+8",
            "other in 1 out 2",
            "write-zeroes 2048+8 flags 0x4"
        ]
    );
}

#[test]
fn frames_are_read_from_a_pcap_file() {
    let mut pcap = vec![0u8; 24];
    for frame in [&[1u8, 2, 3][..], &[4, 5]] {
        let mut record = [0u8; 16];
        record[8..12].copy_from_slice(&(frame.len() as u32).to_le_bytes());
        record[12..16].copy_from_slice(&(frame.len() as u32).to_le_bytes());
        pcap.extend_from_slice(&record);
        pcap.extend_from_slice(frame);
    }
    // A record cut short at the end is left out.
    pcap.extend_from_slice(&[0; 10]);
    assert_eq!(pcap_frames(&pcap), [&[1u8, 2, 3][..], &[4, 5]]);
}

fn ipv4(protocol: u8, id: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0x52, 0x55, 0x0a, 0, 2, 2];
    frame.extend_from_slice(&GUEST_MAC);
    frame.extend_from_slice(&[0x08, 0x00]);
    let length = 20 + payload.len() as u16;
    frame.extend_from_slice(&[0x45, 0]);
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(&id.to_be_bytes());
    frame.extend_from_slice(&[0x40, 0, 64, protocol, 0xaa, 0xbb, 10, 0, 2, 15, 10, 0, 2, 2]);
    frame.extend_from_slice(payload);
    frame
}

#[test]
fn guest_frames_mask_what_each_stack_picks_and_stop_at_tcp() {
    let ping_a = ipv4(1, 7, &[8, 0, 0x12, 0x34, 0, 1, 0, 1, 9, 9]);
    let ping_b = ipv4(1, 9000, &[8, 0, 0x56, 0x78, 0, 2, 0, 1, 8, 8]);
    let tcp = ipv4(6, 1, &[0; 20]);
    let later = ipv4(1, 1, &[0, 0, 0, 0]);
    let mut from_host = ping_a.clone();
    from_host[6..12].fill(0x99);
    let mut ipv6 = ping_a.clone();
    ipv6[12..14].copy_from_slice(&[0x86, 0xdd]);
    let a = guest_frames_before_tcp(&[&from_host, &ipv6, &ping_a, &tcp, &later], GUEST_MAC);
    let b = guest_frames_before_tcp(&[&ping_b, &tcp], GUEST_MAC);
    assert_eq!(a.len(), 1);
    assert_eq!(a, b);
    assert!(a[0].contains("icmp 0800 bytes"));
}

#[test]
fn diff_shows_lines_only_in_one() {
    let a: Vec<String> = ["x", "y", "z"].iter().map(|s| s.to_string()).collect();
    let b: Vec<String> = ["x", "w", "z"].iter().map(|s| s.to_string()).collect();
    assert!(diff(&a, &a).is_empty());
    assert_eq!(diff(&a, &b), ["  x", "- y", "+ w", "  z"]);
}

#[test]
fn nvme_requests_have_their_details() {
    let text = "\
pci_nvme_admin_cmd cid 1 sqid 0 opc 0x6 opname 'NVME_ADM_CMD_IDENTIFY'
pci_nvme_io_cmd cid 1 nsid 0x1 sqid 2 opc 0x2 opname 'NVME_NVM_CMD_READ'
pci_nvme_read cid 1 nsid 1 nlb 8 count 4096 lba 0x10
pci_nvme_io_cmd cid 2 nsid 0x1 sqid 2 opc 0x0 opname 'NVME_NVM_CMD_FLUSH'
pci_nvme_io_cmd cid 3 nsid 0x1 sqid 2 opc 0x9 opname 'NVME_NVM_CMD_DSM'
pci_nvme_dsm_deallocate slba 2048 nlb 128
pci_nvme_io_cmd cid 4 nsid 0x1 sqid 2 opc 0x8 opname 'NVME_NVM_CMD_WRITE_ZEROES'
pci_nvme_write cid 4 opname 'NVME_NVM_CMD_WRITE_ZEROES' nsid 1 nlb 8 count 4096 lba 0x1000
bdrv_co_pwrite_zeroes bs 0x55 offset 2097152 bytes 4096 flags 0x4
";
    let trace = parse(text);
    assert_eq!(trace.nvme_admin, ["identify"]);
    assert_eq!(
        trace.nvme_requests,
        [
            "read 16+8",
            "flush",
            "discard 2048+128",
            "write-zeroes 4096+8 flags 0x4"
        ]
    );
    assert!(trace.disk_requests.is_empty());
}

#[test]
fn requests_that_continue_each_other_are_joined() {
    let requests = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let made = requests(&[
        "read 0+256",
        "read 256+256",
        "write 512+8",
        "flush",
        "write 520+8",
        "write 536+8",
    ]);
    assert_eq!(
        joined(&made),
        requests(&[
            "read 0+512",
            "write 512+8",
            "flush",
            "write 520+8",
            "write 536+8"
        ])
    );
}

#[test]
fn firmware_differences_are_reported_but_not_counted() {
    let session = |extra: bool| {
        let mut lines = vec![status("virtio-blk", 0), status("virtio-blk", 1)];
        if extra {
            lines.insert(0, mmio(false, "common", "virtio-blk", 0x12, 1, 2));
        }
        parse(&lines.join("\n"))
    };
    let report = compare(&run(&session(false)), &run(&session(true)));
    assert_eq!(report.differences, 0);
    assert!(report.text.contains("reported, not counted"));
    let mut kestrel = session(false);
    kestrel.accesses[0].1.push(mmio_access(0x14));
    let report = compare(&run(&session(false)), &run(&kestrel));
    assert_eq!(report.differences, 1);
}

fn mmio_access(offset: u64) -> Access {
    Access {
        write: false,
        region: Region::Common,
        offset,
        value: 0,
        size: 1,
    }
}

#[test]
fn the_workload_starts_at_the_marker() {
    let trace = |requests: &[&str]| Trace {
        accesses: Vec::new(),
        disk_requests: requests.iter().map(|s| s.to_string()).collect(),
        ..Trace::default()
    };
    let marker = format!("read {MARKER_SECTOR}+8");
    let linux = trace(&["read 0+8", &marker, "read 128+8"]);
    let kestrel = trace(&["read 0+8", "read 8+8", &marker, "read 128+8"]);
    let report = compare(&run(&linux), &run(&kestrel));
    // Booting reads differ, the workload's do not.
    assert_eq!(report.differences, 0);
    let kestrel = trace(&[&marker, "read 128+16"]);
    assert_eq!(compare(&run(&linux), &run(&kestrel)).differences, 2);
}

fn run(trace: &Trace) -> Run<'_> {
    Run {
        trace,
        frames: &[],
        nic_frames: &[],
        console: "",
        rx_filter: "",
    }
}

#[test]
fn the_receive_filter_is_a_line_per_field() {
    let answer = r#"{"return": [{"promiscuous": true, "name": "net0", "main-mac": "52:54:00:12:34:57", "vlan-table": [], "multicast-table": ["01:00:5e:00:00:01"]}]}"#;
    assert_eq!(
        rx_filter_lines(answer),
        [
            r#""promiscuous": true"#,
            r#""name": "net0""#,
            r#""main-mac": "52:54:00:12:34:57""#,
            r#""vlan-table":"#,
            r#""multicast-table":"#,
            r#""01:00:5e:00:00:01""#,
        ]
    );
}

#[test]
fn the_frames_after_tcp_are_the_announcement() {
    let frame = |source: [u8; 6], ethertype: u16, protocol: u8| {
        let mut bytes = vec![0xffu8; 6];
        bytes.extend(source);
        bytes.extend(ethertype.to_be_bytes());
        bytes.resize(60, 0);
        bytes[23] = protocol;
        bytes
    };
    let guest = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
    let new = [0x52, 0x54, 0x00, 0x12, 0x34, 0x57];
    let host = [0x52, 0x55, 10, 0, 2, 2];
    let frames = [
        frame(guest, 0x0806, 0),
        frame(guest, 0x0800, 6),
        frame(host, 0x0806, 0),
        frame(new, 0x0806, 0),
    ];
    let frames: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();
    let after = guest_frames_after_tcp(&frames);
    assert_eq!(after.len(), 1);
    assert!(after[0].starts_with("arp ffffffffffff525400123457"));
}

#[test]
fn the_workload_output_leaves_out_timings() {
    let console = "boot\nDIFFTRACE-START\r\n1+0 records in\r\n\
4096 bytes (4.0KB) copied, 0.000681 seconds, 5.7MB/s\n\
64 bytes from 10.0.2.2: seq=0 ttl=255 time=0.760 ms\n\n\
round-trip min/avg/max = 0.459/0.609/0.760 ms\nDIFFTRACE-END\npower off\n";
    assert_eq!(
        workload_output(console),
        [
            "1+0 records in",
            "4096 bytes (4.0KB)",
            "64 bytes from 10.0.2.2: seq=0 ttl=255"
        ]
    );
    assert!(workload_output("no markers").is_empty());
}

#[test]
fn the_intel_card_is_told_through_its_registers() {
    let access = |write: bool, offset: u64, value: u64| {
        format!(
            "memory_region_ops_{} cpu 0 mr 0x55d0 addr {:#x} value {value:#x} size 4 name 'e1000e-mmio'",
            if write { "write" } else { "read" },
            0xfe06_0000u64 + offset,
        )
    };
    let lines = [
        access(true, 0x00000, 0x0400_0000),
        // Polling.
        access(false, 0x00008, 0x80),
        access(false, 0x00008, 0x80),
        access(false, 0x00008, 0x83),
        // The PHY: register 2 of the one at address 1, then 0 is written.
        access(true, 0x00020, 0x0822_0000),
        access(false, 0x00020, 0x0822_0000),
        access(false, 0x00020, 0x1822_0141),
        access(true, 0x00020, 0x0420_1140),
        access(false, 0x00020, 0x1420_1140),
        // A ring's address and its tail, a cause and a counter.
        access(true, 0x02800, 0x1234_5000),
        access(true, 0x02818, 16),
        access(false, 0x000c0, 4),
        access(false, 0x04074, 9),
        access(true, 0x0540c, 0x8000_5634),
    ];
    let trace = parse(&lines.join("\n"));
    assert_eq!(
        trace.nic.lines(),
        [
            "W CTRL 0x4000000",
            "R STATUS 0x80",
            "R STATUS 0x83",
            "R PHY 2 0x0141",
            "W PHY 0 0x1140",
            "W RDBAL <address>",
            "W RAH[1] 0x80005634",
        ]
    );
}

#[test]
fn what_linux_does_with_the_intel_card_beyond_kestrel_does_not_count() {
    let settings = |accesses: &[(u64, u64)]| {
        let lines: Vec<String> = accesses
            .iter()
            .map(|(offset, value)| {
                format!(
                    "memory_region_ops_write cpu 0 mr 0x1 addr {:#x} value {value:#x} size 4 name 'e1000e-mmio'",
                    0xfe06_0000u64 + offset,
                )
            })
            .collect();
        parse(&lines.join("\n")).nic.settings()
    };
    let linux = settings(&[
        // The VLAN filter goes on and off again.
        (0x00100, 0x0404_8002),
        (0x0540c, 0),
        (0x00100, 0x0400_8002),
        (0x00000, 0x4014_0241),
        (0x05c80, 0x1234),
        (0x05818, 0x0037_0000),
        (0x05000, 0x2300),
        (0x03820, 0x8000_0008),
        (0x01000, 0x20),
        // Off.
        (0x00000, 0x1814_0245),
        (0x05800, 0),
        (0x05808, 0),
        (0x00018, 0x0040_0000),
    ]);
    let kestrel = settings(&[
        (0x00100, 0x0404_8002),
        (0x0540c, 0),
        (0x00000, 0x0014_0241),
        (0x05000, 0x100),
        (0x01000, 0x20),
        (0x000dc, 0),
        (0x00018, 0x0040_0000),
    ]);
    assert_eq!(linux, kestrel);
    assert_eq!(linux.len(), 5);
    // What it does differently does.
    assert_ne!(linux, settings(&[(0x00100, 0x0404_8002), (0x01000, 0x30)]));
}
