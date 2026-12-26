// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The exit gate of Stage 4: BusyBox's shell, unmodified and static, runs
//! from the initramfs. `cargo xtask busybox` builds it; without it these
//! tests say so and pass.

use alloc::string::String;
use alloc::sync::Arc;

use kestrel_linux::file::{Capture, Console, File, Files, MemoryDevice};
use kestrel_linux::process::{Exit, Process, Program};

use crate::rootfs;

const SHELL: &str = "/bin/sh";
const ENVIRONMENT: [&[u8]; 4] = [
    b"HOME=/",
    b"PATH=/bin:/sbin:/usr/bin:/usr/sbin",
    b"TERM=linux",
    b"PS1=# ",
];

/// Whether the initramfs has BusyBox; says so when not.
pub(super) fn present() -> bool {
    let vfs = rootfs::root();
    let there = vfs.stat(&vfs.root(), "/bin/busybox", true).is_ok();
    if !there {
        kestrel_core::kprintln!("        (no BusyBox in the initramfs; not exercised)");
    }
    there
}

/// Run the shell with `arguments`, standard input from `input`, output and
/// errors captured; how it ended and what it wrote.
pub(super) fn shell(arguments: &[&[u8]], input: Arc<dyn File>) -> Result<(Exit, String), String> {
    let vfs = rootfs::root();
    let output = Arc::new(Capture::default());
    let mut files = Files::default();
    let error = |error: kestrel_vfs::Errno| alloc::format!("{error:?}");
    files.add(input, false).map_err(error)?;
    files.add(output.clone(), false).map_err(error)?;
    files.add(output.clone(), false).map_err(error)?;
    let program = Program {
        path: SHELL,
        arguments,
        environment: &ENVIRONMENT,
        files,
    };
    let process = Process::start(vfs, vfs.root(), program)
        .map_err(|error| alloc::format!("starting {SHELL}: {error:?}"))?;
    if arguments.contains(&b"-i".as_slice()) {
        kestrel_core::kprintln!("KESTREL-TYPE 3");
    }
    let exit = process.run();
    Ok((
        exit,
        String::from_utf8_lossy(&output.contents()).into_owned(),
    ))
}

/// What the script does and what it must print: arithmetic, a command
/// substitution through a pipe, an applet run by `execve`, `||`, a loop, a
/// trap on a signal the shell sends itself, a job in the background, and
/// an exit status.
const SCRIPT: &str = "echo start; echo $((6*7)); x=$(echo piped | cat); echo $x; ls /etc/hostname; \
                      false || echo or; for i in 1 2 3; do printf $i; done; echo; \
                      trap 'echo trapped' USR1; kill -USR1 $$; \
                      sleep 0 & wait $!; echo waited $?; exit 3";
const EXPECTED: &str = "start\n42\npiped\n/etc/hostname\nor\n123\ntrapped\nwaited 0\n";

pub fn a_shell_script_runs() -> Result<(), String> {
    if !present() {
        return Ok(());
    }
    let arguments: [&[u8]; 3] = [b"sh", b"-c", SCRIPT.as_bytes()];
    let (exit, text) = shell(&arguments, Arc::new(MemoryDevice::null()))?;
    if exit != Exit::Code(3) || text != EXPECTED {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("the script ended with {exit:?}"));
    }
    Ok(())
}

pub fn the_shell_reads_the_terminal() -> Result<(), String> {
    if !present() {
        return Ok(());
    }
    if !super::tty::typist() {
        kestrel_core::kprintln!("        (nobody types on this console; not exercised)");
        return Ok(());
    }
    // An interactive shell edits the line itself, in raw mode.
    let arguments: [&[u8]; 2] = [b"sh", b"-i"];
    let (exit, text) = shell(&arguments, Arc::new(Console))?;
    check!(
        exit == Exit::Code(5) && text.contains("typed 42\n"),
        "the shell ended with {:?} after {:?}",
        exit,
        text
    );
    Ok(())
}

/// An ext2 image made by BusyBox's `mke2fs` in a file, bound to a loop
/// device, mounted, changed, and mounted again: what was written is there.
const EXT2_SCRIPT: &str = "dd if=/dev/zero of=/tmp/ext2.img bs=1024 count=4096 2>/dev/null; \
                           mke2fs -F /tmp/ext2.img >/dev/null 2>&1 || echo no-mkfs; \
                           losetup /dev/loop1 /tmp/ext2.img || echo no-loop; \
                           mkdir -p /tmp/ext2; mount -t ext2 /dev/loop1 /tmp/ext2 || echo no-mount; \
                           echo hello > /tmp/ext2/f; mkdir /tmp/ext2/d; mv /tmp/ext2/f /tmp/ext2/d/g; \
                           ln -s d/g /tmp/ext2/link; ls /tmp/ext2; \
                           umount /tmp/ext2; mount -t ext2 /dev/loop1 /tmp/ext2; cat /tmp/ext2/link; \
                           rm -r /tmp/ext2/d; ls /tmp/ext2; umount /tmp/ext2; losetup -d /dev/loop1; exit 4";
const EXT2_EXPECTED: &str = "d\nlink\nlost+found\nhello\nlink\nlost+found\n";

pub fn an_ext2_file_system_on_a_loop_device() -> Result<(), String> {
    if !present() {
        return Ok(());
    }
    let arguments: [&[u8]; 3] = [b"sh", b"-c", EXT2_SCRIPT.as_bytes()];
    let (exit, text) = shell(&arguments, Arc::new(MemoryDevice::null()))?;
    if exit != Exit::Code(4) || text != EXT2_EXPECTED {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("the script ended with {exit:?}"));
    }
    Ok(())
}

/// BusyBox's `ip` and `ifconfig` bring loopback up (it is), and `ping`
/// and `ping6` (raw sockets, as root) get their echo replies from it.
const PING_SCRIPT: &str = "ip link set lo up && ifconfig lo 127.0.0.1 up && echo up; \
                           ping -c 1 -W 2 127.0.0.1 >/dev/null && echo four; \
                           ping6 -c 1 -W 2 ::1 >/dev/null && echo six; exit 4";

pub fn ping_over_loopback() -> Result<(), String> {
    if !present() {
        return Ok(());
    }
    let arguments: [&[u8]; 3] = [b"sh", b"-c", PING_SCRIPT.as_bytes()];
    let (exit, text) = shell(&arguments, Arc::new(MemoryDevice::null()))?;
    if exit != Exit::Code(4) || text != "up\nfour\nsix\n" {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("the script ended with {exit:?}"));
    }
    Ok(())
}

/// BusyBox's `hwclock` reads and sets `rtc0` through `/dev/rtc0`
/// (`RTC_RD_TIME`, `RTC_SET_TIME`). A clock that may not be set is only
/// read.
pub fn hwclock_reads_and_sets_rtc0() -> Result<(), String> {
    if !present() || kernel::rtc::get(0).is_none() {
        return Ok(());
    }
    let script = if super::rtc::rtc0_is_fixed() {
        "hwclock -u -r >/dev/null && echo set"
    } else {
        "hwclock -u -r >/dev/null && hwclock -u -w && echo set"
    };
    let arguments: [&[u8]; 3] = [b"sh", b"-c", script.as_bytes()];
    let (exit, text) = shell(&arguments, Arc::new(MemoryDevice::null()))?;
    if exit != Exit::Code(0) || text != "set\n" {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("hwclock ended with {exit:?}"));
    }
    Ok(())
}

/// What the disk script does: `/proc/partitions` lists the first disk,
/// `dd` reads its GPT header (block 1, of 4096 bytes) through `/dev/sda`,
/// `blockdev` asks its block size and whether it is read-only; then a
/// read-only disk refuses to open for writing, and a writable one shows
/// the start of its first partition.
const DISK_SCRIPT: &str = "grep -q ' sda$' /proc/partitions && echo listed; \
                           dd if=/dev/sda bs=4096 skip=1 count=1 2>/dev/null | head -c 8; echo; \
                           blockdev --getss /dev/sda; \
                           if [ \"$(blockdev --getro /dev/sda)\" = 1 ]; then \
                           (echo x > /dev/sda) 2>/dev/null && echo written || echo refused; \
                           else head -c 16 /dev/sda1; echo; fi; exit 4";

/// BusyBox reads the first UFS disk through `/dev/sda`, as a program
/// finds disks on Linux; on a read-only disk (the phone's) it cannot
/// open it for writing.
pub fn a_disk_reads_through_dev_sda() -> Result<(), String> {
    if kestrel_blk::genhd::find("sda").is_none() {
        kestrel_core::kprintln!("        (no sda on this machine; not exercised)");
        return Ok(());
    }
    if !present() {
        return Ok(());
    }
    let arguments: [&[u8]; 3] = [b"sh", b"-c", DISK_SCRIPT.as_bytes()];
    let (exit, text) = shell(&arguments, Arc::new(MemoryDevice::null()))?;
    let expected = [
        "listed\nEFI PART\n4096\nrefused\n",
        "listed\nEFI PART\n4096\nKESTREL-UFS-TEST\n",
    ];
    if exit != Exit::Code(4) || !expected.contains(&text.as_str()) {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("the script ended with {exit:?}"));
    }
    kestrel_core::kprintln!(
        "        (sda: {})",
        if text.ends_with("refused\n") {
            "read-only, refuses to open for writing"
        } else {
            "writable"
        }
    );
    Ok(())
}

/// Linux's rnull, as its users drive it: a disk made through configfs
/// gets its node in `/dev` when powered on, takes writes and reads, and
/// goes when powered off; the device's directory is then removed.
const RNULL_SCRIPT: &str = "cd /sys/kernel/config/rnull && cat features && mkdir nullb0 && cd nullb0 && \
                            echo 16 > size && echo 512 > blocksize && echo 1 > irqmode && \
                            echo 1 > power && cat power; \
                            grep -q ' nullb0$' /proc/partitions && echo listed; \
                            blockdev --getss /dev/nullb0; blockdev --getsize64 /dev/nullb0; \
                            dd if=/dev/zero of=/dev/nullb0 bs=4096 count=4 2>/dev/null && echo written; \
                            dd if=/dev/nullb0 of=/dev/null bs=4096 count=4 2>/dev/null && echo read; \
                            (echo 2 > irqmode) 2>/dev/null || echo busy; echo 0 > power; \
                            [ -e /dev/nullb0 ] || echo gone; cd .. && rmdir nullb0 && echo removed; \
                            grep -c nullb0 /proc/partitions; exit 6";
const RNULL_EXPECTED: &str = "blocksize,size,rotational,irqmode\n1\nlisted\n512\n16777216\n\
                              written\nread\nbusy\ngone\nremoved\n0\n";

/// A USB gadget made as Linux's documentation says, up to its controller,
/// whose name is that of none: what is linked stays, and all of it goes in
/// the end.
const GADGET_SCRIPT: &str = "cd /sys/kernel/config/usb_gadget && mkdir selftest && cd selftest && \
                             echo 0x1d6b > idVendor && cat idVendor; \
                             mkdir strings/0x409 && echo Kestrel > strings/0x409/manufacturer; \
                             cat strings/0x409/manufacturer; \
                             mkdir functions/ncm.a functions/acm.a configs/c.1 && \
                             ln -s functions/ncm.a functions/acm.a configs/c.1 && ls configs/c.1; \
                             readlink configs/c.1/acm.a; cat configs/c.1/acm.a/protocol; \
                             (echo none > UDC) 2>/dev/null || echo busy; \
                             rmdir functions/acm.a 2>/dev/null || echo linked; \
                             rm configs/c.1/acm.a configs/c.1/ncm.a; \
                             rmdir configs/c.1 functions/ncm.a functions/acm.a strings/0x409 && \
                             cd .. && rmdir selftest && echo removed; ls; exit 6";
const GADGET_EXPECTED: &str = "0x1d6b\nKestrel\nMaxPower\nacm.a\nbmAttributes\nncm.a\nstrings\n\
                               ../../../../usb_gadget/selftest/functions/acm.a\n1\nbusy\nlinked\n\
                               removed\n";

/// BusyBox makes a USB gadget and takes it apart.
pub fn a_usb_gadget_is_made_through_configfs() -> Result<(), String> {
    if !cfg!(CONFIG_USB_CONFIGFS) {
        kestrel_core::kprintln!("        (no gadgets in configfs; not exercised)");
        return Ok(());
    }
    configfs_script(GADGET_SCRIPT, GADGET_EXPECTED)
}

/// BusyBox makes, uses and removes a disk of Linux's rnull.
pub fn rnull_makes_a_disk_through_configfs() -> Result<(), String> {
    configfs_script(RNULL_SCRIPT, RNULL_EXPECTED)
}

/// Run `script`, which ends with status 6 after printing `expected`.
fn configfs_script(script: &str, expected: &str) -> Result<(), String> {
    if !present() {
        return Ok(());
    }
    let arguments: [&[u8]; 3] = [b"sh", b"-c", script.as_bytes()];
    let (exit, text) = shell(&arguments, Arc::new(MemoryDevice::null()))?;
    if exit != Exit::Code(6) || text != expected {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("the script ended with {exit:?}"));
    }
    Ok(())
}
