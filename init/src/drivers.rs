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
        // Clocks of a fixed rate first, as Linux's of_clk_init: every
        // other clock and many devices name them.
        if let Some(root) = kernel::device::property::FwNode::root(tree) {
            let clocks = kernel::clk::fixed::register_all(&root);
            kestrel_core::info!("clk: {clocks} fixed clocks");
            // The CPUs' and their cluster's power domains, which devices
            // such as the RPMh controller name.
            let domains = kernel::pm_domain::register_psci_domains(&root);
            if domains > 0 {
                kestrel_core::info!("pm_domain: {domains} PSCI power domains, always on");
            }
        }
        let count = kernel::platform::BUS.populate(tree);
        kestrel_core::info!("platform: {count} devices in the device tree");
    }
    // A PC's CMOS clock, which ACPI would name (PNP0B00); without an AML
    // interpreter it is registered by hand, as Linux's add_rtc_cmos does:
    // ports 0x70 and 0x71, interrupt 8.
    #[cfg(target_arch = "x86_64")]
    kernel::platform::BUS.add_device(
        c"rtc_cmos",
        alloc::vec![kernel::io::Resource::ports(0x70, 2, None)],
        alloc::vec![kernel::irq::Source::Isa(8)],
    );
    kernel::module::init(kestrel_qcom_soc::MODULES);
    kernel::module::init(kestrel_qcom_clk::MODULES);
    kernel::module::init(kestrel_qcom_pmdomain::MODULES);
    #[cfg(CONFIG_USB_CONSOLE)]
    keep_usb_console_clocks();
    kernel::module::init(kestrel_rtc::MODULES);
    kestrel_linux::rtcdev::init();
    set_wall_clock();
    for index in kernel::rtc::indices() {
        let name = alloc::format!("rtc{index}");
        crate::rootfs::add_device_node(&name, (kestrel_linux::rtcdev::MAJOR, index as u32));
    }
}

/// Keep the clocks of the USB debug console (`CONFIG_USB_CONSOLE`) on.
/// The console runs on what the boot loader set up; the GCC's driver
/// parks its shared RCGs at registration, as Linux's does, the USB
/// controller's among them. Taking the console's clocks restores the
/// parked configuration and keeps them on, as Linux's USB driver would.
/// Debugging code: it goes with the console.
#[cfg(CONFIG_USB_CONSOLE)]
fn keep_usb_console_clocks() {
    use kernel::clk::Clk;
    use kernel::clk::provider::lookup;

    const CLOCKS: [&str; 4] = [
        "gcc_cfg_noc_usb3_prim_axi_clk",
        "gcc_aggre_usb3_prim_axi_clk",
        "gcc_usb30_prim_master_clk",
        "gcc_usb30_prim_mock_utmi_clk",
    ];
    for name in CLOCKS {
        let Some(hw) = lookup(name) else {
            return;
        };
        let clk = Clk::from_hw(&hw);
        match clk.prepare_enable() {
            // Kept for good.
            Ok(()) => {
                alloc::boxed::Box::leak(alloc::boxed::Box::new(clk));
            }
            Err(error) => kestrel_core::warn!("usbcon: cannot keep {name} on: {error:?}"),
        }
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
