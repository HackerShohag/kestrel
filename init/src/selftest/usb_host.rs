// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests of USB as a host, with the devices `cargo xtask` gives QEMU's
//! xHCI controller: a keyboard behind a hub, a mouse and a stick. What a hand
//! would do, xtask does through QEMU's monitor when asked with
//! `KESTREL-MONITOR N`.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;

use kernel::input::{EV_KEY, InputDevice};
use kestrel_blk::{Disk, genhd};
use kestrel_linux::evdev;
use kestrel_vfs::Errno;

/// How long QEMU's devices may take, on a slow computer.
const PATIENCE: Duration = Duration::from_secs(20);

/// Whether the machine has QEMU's controller.
pub fn present() -> bool {
    let present = kestrel_core::pci::find(0x1b36, 0x000d).is_some();
    if !present {
        kestrel_core::kprintln!("        (no xHCI controller on this machine; not exercised)");
    }
    present
}

/// Try until `find` finds it.
pub fn wait_for<T>(what: &str, mut find: impl FnMut() -> Option<T>) -> Result<T, String> {
    let start = kestrel_core::time::now();
    loop {
        if let Some(found) = find() {
            return Ok(found);
        }
        if kestrel_core::time::now() - start > PATIENCE {
            return Err(alloc::format!("waited too long for {what}"));
        }
        kestrel_sched::sleep(Duration::from_millis(10));
    }
}

/// The input devices with this name.
fn inputs(name: &str) -> Vec<Arc<InputDevice>> {
    let mut devices = kernel::input::devices();
    devices.retain(|device| device.name().to_str() == Ok(name));
    devices
}

/// Whether `/dev/input/event<number>` is there.
fn has_node(number: u32) -> bool {
    let vfs = crate::rootfs::root();
    let path = alloc::format!("/dev/input/event{number}");
    vfs.stat(&vfs.root(), &path, true).is_ok()
}

fn ask_monitor(number: u32) {
    kestrel_core::kprintln!("KESTREL-MONITOR {number}");
}

/// The name of the stick's disk: the one behind the SCSI layer that starts
/// as Kestrel's file system does.
pub fn stick() -> Result<Option<String>, String> {
    if !present() {
        return Ok(None);
    }
    wait_for("the stick's disk", || {
        genhd::disks().into_iter().find_map(|entry| {
            let is_disk = entry.parent.is_none() && entry.name.starts_with("sd");
            let first = is_disk.then(|| Disk::new(entry.device).read(0, 1).ok())??;
            first.starts_with(b"KESTRLFS").then_some(entry.name)
        })
    })
    .map(Some)
}

/// The keyboard, once it is there with its node, and the number of its
/// `eventN`.
pub fn keyboard() -> Result<u32, String> {
    wait_for("the keyboard", || {
        let keyboard = inputs("QEMU QEMU USB Keyboard").into_iter().next()?;
        evdev::number(&keyboard).filter(|number| has_node(*number))
    })
}

/// Shift and K are pressed on the keyboard behind the hub, and a program
/// that reads its `/dev/input/eventN` sees them go down and up.
pub fn a_key_reaches_evdev() -> Result<(), String> {
    if !present() {
        return Ok(());
    }
    let number = keyboard()?;
    if !super::tty::typist() {
        kestrel_core::kprintln!("        (nobody presses keys; not exercised)");
        return Ok(());
    }
    let file = evdev::open(number).map_err(|error| alloc::format!("open: {error:?}"))?;
    ask_monitor(0);
    let mut seen = Vec::new();
    wait_for("the keys", || {
        match super::input::read_all(&*file) {
            // A slow machine may hold them long enough to repeat.
            Ok(bytes) => seen.extend(
                super::input::events(&bytes)
                    .into_iter()
                    .filter(|event| event.0 == EV_KEY && event.2 != 2),
            ),
            Err(Errno::EAGAIN) => {}
            Err(error) => return Some(Err(alloc::format!("read: {error:?}"))),
        }
        (seen.len() >= 4).then_some(Ok(()))
    })??;
    let (down, up) = seen.split_at(2);
    // `KEY_LEFTSHIFT` and `KEY_K`; they may go up in any order.
    check!(down == [(EV_KEY, 42, 1), (EV_KEY, 37, 1)], "down: {seen:?}");
    let mut up = up.to_vec();
    up.sort_unstable();
    check!(up == [(EV_KEY, 37, 0), (EV_KEY, 42, 0)], "up: {seen:?}");
    Ok(())
}

/// A second mouse is plugged in while the kernel runs, gets an `eventN`, and
/// loses it when it is pulled out.
pub fn a_mouse_comes_and_goes() -> Result<(), String> {
    const NAME: &str = "QEMU QEMU USB Mouse";
    if !present() {
        return Ok(());
    }
    wait_for("the mouse", || (inputs(NAME).len() == 1).then_some(()))?;
    if !super::tty::typist() {
        kestrel_core::kprintln!("        (nobody plugs anything in; not exercised)");
        return Ok(());
    }
    let first = inputs(NAME)[0].index();
    ask_monitor(1);
    let second = wait_for("a second mouse", || {
        inputs(NAME)
            .into_iter()
            .find(|device| device.index() != first)
    })?;
    let number = evdev::number(&second).ok_or("it has no eventN")?;
    wait_for("its node", || has_node(number).then_some(()))?;
    ask_monitor(2);
    wait_for("it to go", || (inputs(NAME).len() == 1).then_some(()))?;
    wait_for("its node to go", || (!has_node(number)).then_some(()))?;
    check!(inputs(NAME)[0].index() == first, "the first one went");
    Ok(())
}
