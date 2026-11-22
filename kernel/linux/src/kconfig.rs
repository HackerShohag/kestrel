// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `/proc/config.gz`: which of Linux's configuration options Kestrel's
//! Linux ABI has, for programs (test suites above all) that read it to
//! know what to expect. Only what is true is set; an option for something
//! Kestrel lacks is "not set", so that what asks for it knows to skip.
//!
//! The file is gzip-compressed, as Linux's is; it is written with stored
//! (uncompressed) deflate blocks, which every reader takes.

use alloc::vec::Vec;

/// The options, as a `.config` has them.
const CONFIG: &str = "\
# Linux's configuration options, as Kestrel's Linux ABI has them
CONFIG_64BIT=y
CONFIG_MMU=y
CONFIG_SMP=y
CONFIG_HZ=250
CONFIG_HIGH_RES_TIMERS=y
CONFIG_PROC_FS=y
CONFIG_SYSFS=y
CONFIG_TMPFS=y
CONFIG_SHMEM=y
CONFIG_FILE_LOCKING=y
CONFIG_FUTEX=y
CONFIG_EPOLL=y
CONFIG_EVENTFD=y
CONFIG_TIMERFD=y
CONFIG_POSIX_TIMERS=y
CONFIG_SIGNALFD=y
CONFIG_SYSVIPC=y
CONFIG_POSIX_MQUEUE=y
CONFIG_ADVISE_SYSCALLS=y
CONFIG_FHANDLE=y
CONFIG_UNIX=y
CONFIG_INET=y
CONFIG_BLOCK=y
CONFIG_BLK_DEV_RAM=y
# CONFIG_MODULES is not set
# CONFIG_SWAP is not set
# CONFIG_AIO is not set
# CONFIG_IO_URING is not set
# CONFIG_INOTIFY_USER is not set
# CONFIG_FANOTIFY is not set
# CONFIG_DNOTIFY is not set
# CONFIG_MEMBARRIER is not set
# CONFIG_SECCOMP is not set
# CONFIG_NAMESPACES is not set
# CONFIG_USER_NS is not set
# CONFIG_NET_NS is not set
# CONFIG_TIME_NS is not set
# CONFIG_UTS_NS is not set
# CONFIG_CHECKPOINT_RESTORE is not set
# CONFIG_MANDATORY_FILE_LOCKING is not set
# CONFIG_HUGETLBFS is not set
# CONFIG_TRANSPARENT_HUGEPAGE is not set
# CONFIG_KSM is not set
# CONFIG_MEMORY_FAILURE is not set
# CONFIG_BSD_PROCESS_ACCT is not set
# CONFIG_IPV6 is not set
# CONFIG_KASAN is not set
# CONFIG_PREEMPT_RT is not set
";

/// The architecture's own option.
#[cfg(not(target_arch = "aarch64"))]
const ARCHITECTURE: &str = "CONFIG_X86_64=y\n";
#[cfg(target_arch = "aarch64")]
const ARCHITECTURE: &str = "CONFIG_ARM64=y\n";

/// The text of the configuration.
pub fn text() -> Vec<u8> {
    let mut out = Vec::from(CONFIG.as_bytes());
    out.extend_from_slice(ARCHITECTURE.as_bytes());
    out
}

/// CRC-32 as gzip has it (the IEEE polynomial, reflected).
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                crc >> 1 ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// `data` as a gzip file, in stored deflate blocks.
pub fn gzip(data: &[u8]) -> Vec<u8> {
    // Magic, deflate, no flags, no time, no extra flags, Unix.
    let mut out = alloc::vec![0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 3];
    let mut chunks = data.chunks(0xFFFF).peekable();
    if chunks.peek().is_none() {
        // An empty file is one empty final block.
        out.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    }
    while let Some(chunk) = chunks.next() {
        let last = chunks.peek().is_none();
        out.push(u8::from(last));
        let len = chunk.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_is_gzips() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn stored_blocks_hold_the_bytes() {
        let data: Vec<u8> = (0..70_000u32).map(|n| n as u8).collect();
        let file = gzip(&data);
        assert_eq!(&file[..3], &[0x1F, 0x8B, 8]);
        // Two blocks: 65535 bytes, then the rest, which is the last.
        assert_eq!(file[10], 0);
        assert_eq!(&file[11..13], &0xFFFFu16.to_le_bytes());
        assert_eq!(&file[15..15 + 65535], &data[..65535]);
        let second = 15 + 65535;
        assert_eq!(file[second], 1);
        let rest = (70_000 - 65535) as u16;
        assert_eq!(&file[second + 1..second + 3], &rest.to_le_bytes());
        assert_eq!(&file[second + 3..second + 5], &(!rest).to_le_bytes());
        let trailer = &file[file.len() - 8..];
        assert_eq!(&trailer[..4], &crc32(&data).to_le_bytes());
        assert_eq!(&trailer[4..], &70_000u32.to_le_bytes());
        // What it says is set and not set.
        let text = alloc::string::String::from_utf8(text()).unwrap();
        assert!(text.contains("CONFIG_SYSVIPC=y\n"));
        assert!(text.contains("# CONFIG_USER_NS is not set\n"));
    }
}
