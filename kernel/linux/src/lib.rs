// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `kestrel-linux`: running unmodified Linux programs.
//!
//! - `elf`: reading static executables.
//! - `stack`: the stack a program starts with.
//! - `abi`: what differs between the architectures: system call numbers,
//!   `struct stat`, `open` flags.
//! - `memory`: a process's regions and pages (machine only).
//! - `file`: what a file descriptor refers to (machine only).
//! - `process`: loading, running, the system calls (machine only).
//! - `signal`: signal numbers, default actions, `struct sigaction`;
//!   `family`: the process table, groups, sessions, `wait` and `kill`;
//!   `pipe`: pipes (both machine only but `signal`).
//! - `poll`: `poll` and `ppoll` (machine only).
//! - `kq`: the format of `kq` queues, Kestrel's own submission and
//!   completion rings; `ring`: the queues; `io`: carrying out an
//!   operation, for a queue or for a POSIX call (both machine only but
//!   `kq`).
//! - `socket`: sockets of `kestrel-net` as files (machine only).
//! - `tty`: the line discipline and terminal settings; `console`: the
//!   console as a terminal (machine only).
//! - `i2cdev`: `/dev/i2c-N` (its rules on the host, its file machine
//!   only); `rtcdev`, `evdev` and `serialtty`: `/dev/rtcN`,
//!   `/dev/input/eventN` and the serial ports' terminals (machine only).
//!
//! All of it is safe code. The formats are tested on the host; the rest by
//! the boot self-test, with programs in the initramfs.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod abi;
#[cfg(target_os = "none")]
pub mod aio;
pub mod blocknum;
pub mod credentials;
pub mod elf;
pub mod i2cdev;
pub mod kconfig;
pub mod kq;
pub mod limits;
pub mod netdev;
pub mod netsysctl;
pub mod packet;
pub mod signal;
pub mod stack;
pub mod tcpinfo;
pub mod tty;

#[cfg(target_os = "none")]
pub mod alarm;
#[cfg(target_os = "none")]
pub mod blockdev;
#[cfg(target_os = "none")]
pub mod console;
#[cfg(target_os = "none")]
pub mod cpuwatch;
#[cfg(target_os = "none")]
pub mod evdev;
#[cfg(target_os = "none")]
pub mod events;
#[cfg(target_os = "none")]
pub mod family;
#[cfg(target_os = "none")]
pub mod file;
#[cfg(target_os = "none")]
pub mod futex;
#[cfg(target_os = "none")]
pub mod io;
#[cfg(target_os = "none")]
pub mod ipc;
#[cfg(target_os = "none")]
pub mod lease;
#[cfg(target_os = "none")]
pub mod locks;
#[cfg(target_os = "none")]
pub mod loopdev;
#[cfg(target_os = "none")]
pub mod memory;
#[cfg(target_os = "none")]
pub mod mountapi;
#[cfg(target_os = "none")]
pub mod mqueue;
#[cfg(target_os = "none")]
pub mod namespace;
#[cfg(target_os = "none")]
pub mod pagecache;
#[cfg(target_os = "none")]
pub mod pidfd;
#[cfg(target_os = "none")]
pub mod pipe;
#[cfg(target_os = "none")]
pub mod poll;
#[cfg(target_os = "none")]
pub mod posixtimer;
#[cfg(target_os = "none")]
pub mod process;
#[cfg(target_os = "none")]
pub mod procfs;
#[cfg(target_os = "none")]
pub mod ring;
#[cfg(target_os = "none")]
pub mod rtcdev;
#[cfg(target_os = "none")]
pub mod serialtty;
#[cfg(target_os = "none")]
pub mod socket;
#[cfg(target_os = "none")]
pub mod unix;

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// A minimal executable: one header, one code segment at 0x400000.
    fn executable(kind: u16, machine: u16) -> Vec<u8> {
        let mut image = alloc::vec![0u8; 0x1000 + 16];
        image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        image[16..18].copy_from_slice(&kind.to_le_bytes());
        image[18..20].copy_from_slice(&machine.to_le_bytes());
        image[24..32].copy_from_slice(&0x40_1000u64.to_le_bytes());
        image[32..40].copy_from_slice(&64u64.to_le_bytes());
        image[54..56].copy_from_slice(&56u16.to_le_bytes());
        image[56..58].copy_from_slice(&1u16.to_le_bytes());
        let header = 64;
        image[header..header + 4].copy_from_slice(&1u32.to_le_bytes());
        image[header + 4..header + 8].copy_from_slice(&5u32.to_le_bytes());
        image[header + 8..header + 16].copy_from_slice(&0u64.to_le_bytes());
        image[header + 16..header + 24].copy_from_slice(&0x40_0000u64.to_le_bytes());
        image[header + 32..header + 40].copy_from_slice(&0x1010u64.to_le_bytes());
        image[header + 40..header + 48].copy_from_slice(&0x2000u64.to_le_bytes());
        image
    }

    #[test]
    fn executables_are_read() {
        let image = executable(2, 62);
        let parsed = elf::parse(&image, 62, 1 << 47).unwrap();
        assert_eq!(parsed.entry, 0x40_1000);
        assert_eq!(parsed.headers, 0x40_0040);
        assert_eq!(parsed.segments.len(), 1);
        assert!(parsed.segments[0].access.execute && !parsed.segments[0].access.write);
        // Position independent: moved to the PIE base.
        let pie = elf::parse(&executable(3, 62), 62, 1 << 47).unwrap();
        assert_eq!(pie.entry, elf::PIE_BASE + 0x40_1000);
        assert_eq!(
            elf::parse(&image, 183, 1 << 47),
            Err(kestrel_vfs::Errno::ENOEXEC)
        );
        assert_eq!(
            elf::parse(&image, 62, 0x40_1000),
            Err(kestrel_vfs::Errno::ENOEXEC)
        );
        // A damaged image is refused, never a panic, wherever it is cut.
        for cut in 0..image.len().min(200) {
            let _ = elf::parse(&image[..cut], 62, 1 << 47);
        }
        // An interpreter: a second header that points at a path.
        let mut interpreted = image.clone();
        interpreted[56..58].copy_from_slice(&2u16.to_le_bytes());
        let (header, path) = (64 + 56, 0x100);
        interpreted[header..header + 4].copy_from_slice(&3u32.to_le_bytes());
        interpreted[header + 8..header + 16].copy_from_slice(&(path as u64).to_le_bytes());
        interpreted[header + 32..header + 40].copy_from_slice(&8u64.to_le_bytes());
        interpreted[path..path + 8].copy_from_slice(b"/lib/ld\0");
        let parsed = elf::parse(&interpreted, 62, 1 << 47).unwrap();
        assert_eq!(parsed.interpreter.as_deref(), Some(b"/lib/ld".as_slice()));
        // Not ended by a NUL, or past the end of the file: refused.
        interpreted[path + 7] = b'x';
        assert!(elf::parse(&interpreted, 62, 1 << 47).is_err());
        interpreted[header + 32..header + 40].copy_from_slice(&0x10_0000u64.to_le_bytes());
        assert!(elf::parse(&interpreted, 62, 1 << 47).is_err());
        // An interpreter goes where it is asked to.
        let placed = elf::parse_at(&executable(3, 62), 62, 1 << 47, 0x7000_0000_0000).unwrap();
        assert_eq!(placed.entry, 0x7000_0000_0000 + 0x40_1000);
    }

    #[test]
    fn the_start_stack_is_laid_out() {
        let arguments: [&[u8]; 2] = [b"/bin/sh", b"-c"];
        let environment: [&[u8]; 1] = [b"HOME=/"];
        let start = stack::Start {
            arguments: &arguments,
            environment: &environment,
            auxiliary: &[(stack::AT_PAGESZ, 4096)],
            platform: b"x86_64",
            random: [7; 16],
            path: b"/bin/sh",
        };
        let top = 0x7FFF_0000;
        let (image, pointer) = stack::build(top, &start).unwrap();
        assert_eq!(pointer % 16, 0);
        assert_eq!(pointer + image.len() as u64, top);
        let word =
            |index: usize| u64::from_le_bytes(image[8 * index..8 * index + 8].try_into().unwrap());
        let string = |address: u64| {
            let at = (address - pointer) as usize;
            let end = image[at..].iter().position(|&byte| byte == 0).unwrap();
            &image[at..at + end]
        };
        assert_eq!(word(0), 2);
        assert_eq!(string(word(1)), b"/bin/sh");
        assert_eq!(string(word(2)), b"-c");
        assert_eq!(word(3), 0);
        assert_eq!(string(word(4)), b"HOME=/");
        assert_eq!(word(5), 0);
        assert_eq!((word(6), word(7)), (stack::AT_PAGESZ, 4096));
        assert_eq!(word(8), stack::AT_RANDOM);
        let random = (word(9) - pointer) as usize;
        assert_eq!(&image[random..random + 16], &[7; 16]);
        assert_eq!(word(10), stack::AT_PLATFORM);
        assert_eq!(string(word(11)), b"x86_64");
        assert_eq!(word(12), stack::AT_EXECFN);
        assert_eq!((word(14), word(15)), (stack::AT_NULL, 0));
        // Too much is refused.
        let huge = alloc::vec![b'x'; 200 * 1024];
        let big: [&[u8]; 1] = [&huge];
        let too_much = stack::Start {
            arguments: &big,
            ..start
        };
        assert_eq!(
            stack::build(top, &too_much).err(),
            Some(kestrel_vfs::Errno::E2BIG)
        );
    }

    #[test]
    fn stat_and_flags_follow_the_architecture() {
        let metadata = kestrel_vfs::Metadata {
            device: 3,
            inode: 42,
            kind: kestrel_vfs::FileType::Regular,
            permissions: 0o755,
            links: 1,
            uid: 0,
            gid: 0,
            size: 1000,
            rdev: (0, 0),
            times: kestrel_vfs::Times::default(),
        };
        let stat = abi::stat(&metadata);
        assert_eq!(stat.len(), abi::STAT_SIZE);
        let at = |offset: usize, len: usize| &stat[offset..offset + len];
        assert_eq!(at(8, 8), &42u64.to_le_bytes());
        assert_eq!(at(48, 8), &1000u64.to_le_bytes());
        let mode_at = if cfg!(target_arch = "aarch64") {
            16
        } else {
            24
        };
        assert_eq!(at(mode_at, 4), &0o100755u32.to_le_bytes());
        assert_eq!(abi::device_number(5, 1), 0x501);
        let options = abi::open_options(abi::O_CREAT | abi::O_TRUNC | 1, 0o644);
        assert!(options.create && options.truncate && options.write && !options.read);
        assert_eq!(
            abi::call(0),
            if cfg!(target_arch = "aarch64") {
                None
            } else {
                Some(abi::Call::Read)
            }
        );
    }
}
