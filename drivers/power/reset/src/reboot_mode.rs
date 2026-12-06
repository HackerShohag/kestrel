// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2016, Fuzhou Rockchip Electronics Co., Ltd

// Translated from Linux 7.3.5's drivers/power/reset/reboot-mode.c
// (GPL-2.0-or-later, used here under GPL-2.0), onto kestrel-rfl.

//! Reboot modes: the command a restart is given (`reboot bootloader`)
//! turned into a number a driver leaves where the boot loader looks, so
//! that it starts fastboot, recovery or the system.
//!
//! The device tree lists the modes as properties of the driver's node,
//! `mode-<name> = <magic>`; a restart without a command is `normal`. The
//! driver supplies how to store the number ([`RebootModeWrite`]).
//!
//! Differences from Linux: there is no sysfs, so the `reboot-mode` class
//! device that lists the modes is not made; [`RebootMode::modes`] gives
//! the same list.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::{Device, DeviceContext};
use kernel::prelude::*;
use kernel::reboot::{self, NotifierRegistration, RebootNotifier};

const PREFIX: &str = "mode-";

/// How a driver stores a mode's number, `reboot_mode_driver.write`.
pub trait RebootModeWrite: Send + Sync + 'static {
    fn write(&self, magic: u32) -> Result;
}

/// The modes of a device and the driver's way of storing them.
struct Modes {
    modes: Vec<(String, u32)>,
    write: Arc<dyn RebootModeWrite>,
}

impl Modes {
    /// The number for `cmd`, or 0 if it names no mode
    /// (`get_reboot_mode_magic`).
    fn magic(&self, cmd: Option<&str>) -> u32 {
        let cmd = cmd.unwrap_or("normal");
        let find = |cmd: &str| {
            self.modes
                .iter()
                .find(|(mode, _)| mode == cmd)
                .map(|(_, magic)| *magic)
        };
        if let Some(magic) = find(cmd) {
            return magic;
        }
        // Try to match again, replacing characters impossible in DT.
        if cmd.len() >= 110 {
            return 0;
        }
        let cmd: String = cmd
            .chars()
            .map(|c| if matches!(c, ' ' | ',' | '/') { '-' } else { c })
            .collect();
        find(&cmd).unwrap_or(0)
    }
}

impl RebootNotifier for Modes {
    /// `reboot_mode_notify`.
    fn notify(&self, _action: u64, cmd: Option<&str>) {
        let magic = self.magic(cmd);
        if magic != 0 {
            let _ = self.write.write(magic);
        }
    }
}

/// A device's registered reboot modes. Dropping it unregisters them, as
/// `devm_reboot_mode_register`'s release does.
pub struct RebootMode {
    modes: Arc<Modes>,
    _notifier: NotifierRegistration,
}

impl RebootMode {
    /// The modes and their numbers, in the order of the device tree.
    pub fn modes(&self) -> &[(String, u32)] {
        &self.modes.modes
    }
}

/// Read `dev`'s modes from its node and store the one a restart names
/// with `write` (`reboot_mode_register`).
pub fn devm_reboot_mode_register<Ctx: DeviceContext>(
    dev: &Device<Ctx>,
    write: Arc<dyn RebootModeWrite>,
) -> Result<RebootMode> {
    let node = dev.fwnode().ok_or(ENODEV)?;
    let mut modes = Vec::new();
    for (name, value) in node.node().properties() {
        let Some(mode) = name.strip_prefix(PREFIX) else {
            continue;
        };
        let Some(magic) = value.first_chunk::<4>() else {
            dev_dbg!(dev, "reboot mode {} without magic number\n", name);
            continue;
        };
        if mode.is_empty() {
            dev_err!(dev, "invalid mode name({}): too short!\n", name);
            return Err(EINVAL);
        }
        modes.push((String::from(mode), u32::from_be_bytes(*magic)));
    }
    let modes = Arc::new(Modes { modes, write });
    let notifier = reboot::register_reboot_notifier(modes.clone());
    Ok(RebootMode {
        modes,
        _notifier: notifier,
    })
}
