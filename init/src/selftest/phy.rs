// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of the PHY layer on the machine: no machine Kestrel runs on
//! has an MDIO bus yet, so Linux's Asix driver (unchanged, started with
//! the other drivers) drives a simulated PHY, with the kernel's sleeping
//! locks and timers under it; and a driver's firmware request reads
//! `/lib/firmware`.

use alloc::string::String;
use alloc::sync::Arc;

use kernel::net::phy::{self, DuplexMode, fake};
use kernel::uapi::*;
use kestrel_vfs::FileType;

use crate::rootfs;

const FIRMWARE: &str = "kestrel/selftest.fw";

/// Put `data` at `/lib/firmware/<FIRMWARE>`.
fn install_firmware(data: &[u8]) -> Result<(), String> {
    let vfs = rootfs::root();
    let top = vfs.root();
    let fail = |what: &str, error: kestrel_vfs::Errno| alloc::format!("{what}: {error:?}");
    for directory in ["/lib", "/lib/firmware", "/lib/firmware/kestrel"] {
        if vfs.stat(&top, directory, true).is_err() {
            vfs.make_node(&top, directory, FileType::Directory, 0o755, (0, 0))
                .map_err(|error| fail(directory, error))?;
        }
    }
    let path = alloc::format!("/lib/firmware/{FIRMWARE}");
    let options = kestrel_vfs::vfs::OpenOptions {
        write: true,
        create: true,
        truncate: true,
        permissions: 0o644,
        ..Default::default()
    };
    let file = vfs
        .open(&top, &path, options)
        .map_err(|error| fail(&path, error))?;
    file.write(data).map_err(|error| fail(&path, error))?;
    Ok(())
}

pub fn an_asix_phy_links_up_and_firmware_loads() -> Result<(), String> {
    let bus = fake::Bus::new(false);
    let model = fake::C22Phy::new(0x003b_1861);
    bus.attach(1, model.clone());
    let _registration =
        phy::mdio::register("selftest-mdio", bus).map_err(|error| alloc::format!("{error:?}"))?;
    let seen = Arc::new(kestrel_core::sync::SpinLock::new(None));
    let kept = seen.clone();
    let connection = phy::connect(
        "selftest-mdio:01",
        Arc::new(move |status: &phy::Status| *kept.lock() = Some(*status)),
    )
    .map_err(|error| alloc::format!("connect: {error:?}"))?;
    let driver = connection.with(|dev| dev.driver_name());
    check!(
        driver == Some(c"Asix Electronics AX88772A"),
        "bound to {:?}",
        driver
    );
    model.plug((LPA_LPACK | LPA_100FULL | LPA_10HALF) as u16);
    connection
        .start()
        .map_err(|error| alloc::format!("start: {error:?}"))?;
    let status = *seen.lock();
    check!(
        status
            .is_some_and(|s| s.link && s.speed == SPEED_100 as i32 && s.duplex == DuplexMode::Full),
        "the link is {:?}",
        status
    );
    let data: alloc::vec::Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    install_firmware(&data)?;
    let name = alloc::ffi::CString::new(FIRMWARE).expect("no NUL");
    let loaded = connection.with(|dev| kernel::firmware::Firmware::request(&name, dev.as_ref()));
    let loaded = loaded.map_err(|error| alloc::format!("firmware: {error:?}"))?;
    check!(loaded.data() == data, "the firmware read back differs");
    Ok(())
}
