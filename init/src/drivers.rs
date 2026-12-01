// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Starting the drivers built into the kernel.

use core::time::Duration;

use kestrel_core::boot;

/// Make the platform devices the device tree describes, start the driver
/// modules, and set the wall clock from the first real-time clock. Needs
/// the scheduler and the executors: drivers sleep, and interrupt
/// handlers run on the executors.
pub fn start() {
    if let Some(tree) = boot::device_tree() {
        let count = kernel::platform::BUS.populate(tree);
        kestrel_core::info!("platform: {count} devices in the device tree");
    }
    kernel::module::init(kestrel_rtc::MODULES);
    kestrel_linux::rtcdev::init();
    set_wall_clock();
    for index in kernel::rtc::indices() {
        let name = alloc::format!("rtc{index}");
        crate::rootfs::add_device_node(&name, (kestrel_linux::rtcdev::MAJOR, index as u32));
    }
}

/// The wall clock from `rtc0`, if there is one; otherwise it keeps
/// counting from the fixed date it starts at.
pub fn set_wall_clock() {
    let Some(clock) = kernel::rtc::get(0) else {
        return;
    };
    match clock.read_time() {
        Ok(tm) => {
            let seconds = kernel::rtc::rtc_tm_to_time64(&tm);
            let seconds = u64::try_from(seconds).unwrap_or(0);
            kestrel_linux::process::set_wall_clock(Duration::from_secs(seconds));
            kestrel_core::info!(
                "rtc0: {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            );
        }
        Err(error) => kestrel_core::warn!("rtc0: cannot read the time: {error:?}"),
    }
}
