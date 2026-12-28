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
    // Firmware that drivers ask for is read from the root file system.
    kernel::firmware::set_loader(crate::rootfs::read_firmware);
    // The CPUs' devices, with their nodes for drivers that look at them
    // (cpufreq).
    kernel::cpu::register(boot::device_tree());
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
    // The log of the boot before, and this one's for the next, before any
    // driver that could bring the machine down.
    kernel::module::init(kestrel_pstore::MODULES);
    // Pins first: most devices have a pin state to select before probe.
    kernel::module::init(kestrel_qcom_pinctrl::MODULES);
    kernel::module::init(kestrel_gpio::MODULES);
    kernel::module::init(kestrel_qcom_soc::MODULES);
    kernel::module::init(kestrel_qcom_clk::MODULES);
    kernel::module::init(kestrel_qcom_pmdomain::MODULES);
    kernel::module::init(kestrel_regulator::MODULES);
    // The boot loader's framebuffer holds on to the clocks, supplies and
    // power domains of the display it left on, before anything turns off
    // what nobody uses.
    kernel::module::init(kestrel_fbdev::MODULES);
    // Controllers before the drivers of the chips on their buses.
    kernel::module::init(kestrel_i2c::MODULES);
    // Linux's I2C chip emulator, if the command line gives it chips
    // (`i2c_stub.chip_addr=0x50`), as `modprobe i2c-stub chip_addr=0x50`.
    if let Err(error) =
        kestrel_i2c::i2c_stub::load(|name| crate::option(&alloc::format!("i2c_stub.{name}=")))
    {
        kestrel_core::warn!("i2c-stub: not loaded: {error:?}");
    }
    kernel::module::init(kestrel_serial::MODULES);
    kernel::module::init(kestrel_spmi::MODULES);
    kernel::module::init(kestrel_mfd::MODULES);
    kernel::module::init(kestrel_power_reset::MODULES);
    // Before the input drivers, so that it reports their devices.
    #[cfg(CONFIG_INPUT_EVBUG)]
    kestrel_input::evbug::init();
    kernel::module::init(kestrel_input::MODULES);
    kernel::module::init(kestrel_rtc::MODULES);
    // The battery's fuel gauge and the charger.
    kernel::module::init(kestrel_power_supply::MODULES);
    // Temperature sensors, whose zones the device tree's thermal-zones give.
    kernel::module::init(kestrel_qcom_thermal::MODULES);
    // CPU frequency scaling; its policies cool the thermal zones.
    kernel::module::init(kestrel_cpufreq::MODULES);
    // Fuses, which hold calibration values of the USB PHY.
    kernel::module::init(kestrel_nvmem::MODULES);
    // Storage: UFS host controllers (QEMU's is on PCI, a phone's on the
    // platform bus behind its PHY), and the SCSI disks behind them.
    kernel::module::init(kestrel_qcom_phy::MODULES);
    kernel::module::init(kestrel_ufs::MODULES);
    // USB as a device: the controllers, then what they show a host.
    kernel::module::init(kestrel_dwc3::MODULES);
    crate::usb_gadget::load();
    crate::serial_console::start();
    // Virtio devices on PCI (QEMU's), whose drivers are on the virtio bus.
    kernel::module::init(kestrel_virtio::MODULES);
    kernel::module::init(kestrel_block_drivers::MODULES);
    kernel::module::init(kestrel_nvme::MODULES);
    kernel::module::init(kestrel_net_drivers::MODULES);
    // USB as a host: what drives the devices, then the controllers.
    kernel::module::init(kestrel_usbhid::MODULES);
    kernel::module::init(kestrel_usb_storage::MODULES);
    if let Some(delay) = crate::option("usb-storage.delay_use=").and_then(delay_use) {
        kestrel_usb_storage::set_delay_use(delay);
    }
    kernel::module::init(kestrel_xhci::MODULES);
    if crate::option("driver_domains=") == Some("off") {
        kernel::isolation::domains::set_enabled(false);
    }
    #[cfg(feature = "fault-injection")]
    fail_drivers();
    let functions = kernel::pci::BUS.populate();
    kestrel_core::info!("pci: {functions} functions offered to drivers");
    // A driver that failed right at the start is being restarted.
    if !kernel::isolation::domains::settle() {
        kestrel_core::warn!("a driver keeps failing; its device is not used");
    }
    open_partitions_for_writes();
    // The disks found so far, as block devices under Linux's numbers;
    // those that come later (rnull's) get theirs when they come.
    crate::rootfs::sync_block_devices();
    kestrel_blk::genhd::set_listener(crate::rootfs::sync_block_devices);
    ip_config();
    kestrel_linux::rtcdev::init();
    kestrel_linux::evdev::init();
    crate::rootfs::sync_input_devices();
    kestrel_linux::evdev::set_listener(crate::rootfs::sync_input_devices);
    set_wall_clock();
    for port in kernel::serial::ports() {
        crate::rootfs::add_device_node(
            &port.name(),
            (kestrel_linux::serialtty::TTY_MAJOR, port.minor()),
        );
    }
    for index in kernel::i2c::I2cAdapter::indices() {
        crate::rootfs::add_device_node(
            &alloc::format!("i2c-{index}"),
            (kestrel_linux::i2cdev::I2C_MAJOR, index as u32),
        );
        kestrel_linux::i2cdev::add_class_device(index);
    }
    for index in kernel::rtc::indices() {
        let name = alloc::format!("rtc{index}");
        crate::rootfs::add_device_node(&name, (kestrel_linux::rtcdev::MAJOR, index as u32));
    }
    late_cleanup();
}

/// The milliseconds in a value of Linux's `usb-storage.delay_use`, which is in
/// seconds unless it says `ms`.
fn delay_use(value: &str) -> Option<u32> {
    match value.strip_suffix("ms") {
        Some(millis) => millis.parse().ok(),
        None => value.parse::<u32>().ok()?.checked_mul(1000),
    }
}

/// `driver_faults=N`: every driver in a domain fails at about every Nth
/// point from now on. Choose N well above the points a probe passes (over
/// a thousand for the network card's), or no probe ends.
#[cfg(feature = "fault-injection")]
fn fail_drivers() {
    use core::time::Duration;
    let Some(period) = crate::option("driver_faults=").and_then(|n| n.parse().ok()) else {
        return;
    };
    kernel::isolation::domains::set_policy(kestrel_domain::Policy {
        deadline: Some(Duration::from_millis(500)),
        max_restarts: usize::MAX,
        window: Duration::from_secs(60),
    });
    kestrel_domain::inject::every(period);
    kestrel_core::info!("drivers fail at about every {period}th point");
}

/// Linux's `ip=` (`net/ipv4/ipconfig.c`), once the network drivers have
/// their devices: an address, the default route and the host's name, from
/// the command line or from a DHCP server. BOOTP and RARP are not there.
fn ip_config() {
    use kestrel_net::ipconfig::{self, Config};
    let Some(value) = crate::option("ip=") else {
        return;
    };
    let stack = kestrel_linux::socket::stack();
    let (protocol, config, mtu) = match ipconfig::parse(value) {
        Config::Off => return,
        Config::Dynamic(dynamic) if !dynamic.is_dhcp() => {
            let protocol = dynamic.protocol;
            kestrel_core::warn!("IP-Config: {protocol} is not supported; ip= ignored");
            return;
        }
        Config::Dynamic(dynamic) => {
            let lease = match dhcp(&dynamic) {
                Ok(lease) => lease,
                Err(why) => {
                    kestrel_core::warn!("IP-Config: {why}; no address");
                    return;
                }
            };
            let mtu = lease.mtu;
            (Some("DHCP"), dynamic.with(lease), mtu)
        }
        Config::Static(config) => (None, config, None),
    };
    let dotted = |a: [u8; 4]| alloc::format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]);
    match ipconfig::apply(stack, &config) {
        Ok(interface) => {
            if let Some(mtu) = mtu
                && interface.set_mtu(mtu.into()).is_err()
            {
                kestrel_core::warn!("IP-Config: {}: no MTU of {mtu}", interface.name());
            }
            *kestrel_linux::netdev::PNP.lock() = ipconfig::summary(protocol, &config);
            let own = interface.address().expect("just set");
            kestrel_core::info!(
                "IP-Config: {}: address {}/{}, gateway {}{}",
                interface.name(),
                dotted(own.address),
                own.prefix,
                config.gateway.map_or("none".into(), dotted),
                protocol.map_or("", |_| ", from DHCP")
            );
            if config.hostname.is_some() || config.domain.is_some() {
                kestrel_linux::namespace::Set::initial()
                    .uts
                    .set_names(|names| {
                        names.host = config.hostname.clone().or(names.host.take());
                        names.domain = config.domain.clone().or(names.domain.take());
                    });
            }
        }
        Err(error) => kestrel_core::warn!("IP-Config: {error:?}; ip= ignored"),
    }
}

/// Ask for an address for the interface `dynamic` is for, once it has a
/// carrier. The boot waits, as Linux's does: for two minutes for the
/// carrier, for some 70 seconds for the server.
fn dhcp(
    dynamic: &kestrel_net::ipconfig::Dynamic,
) -> Result<kestrel_net::dhcp::Lease, alloc::string::String> {
    use core::time::Duration;
    use kestrel_core::time::now;
    use kestrel_net::dhcp::{Attempt, Progress};
    const CARRIER: Duration = Duration::from_secs(120);
    let stack = kestrel_linux::socket::stack();
    let interface = kestrel_net::ipconfig::interface(stack, &dynamic.given)
        .map_err(|error| alloc::format!("{error:?}"))?;
    let name = interface.name();
    let failed = |error| alloc::format!("{name}: {error:?}");
    let was_up = interface.is_up();
    interface.set_up(true).map_err(failed)?;
    let step = || kestrel_sched::sleep(Duration::from_millis(10));
    let start = now();
    let result = loop {
        if interface.is_running() {
            let [a, b, c, d, ..] = kernel::net::eth_random_addr();
            let random = now().subsec_nanos() ^ u32::from_be_bytes([a, b, c, d]);
            let mut attempt = Attempt::new(stack, &interface, random).map_err(failed)?;
            break loop {
                match attempt.poll(now()) {
                    Progress::Waiting => step(),
                    Progress::Done(lease) => break Ok(lease),
                    Progress::Failed => {
                        break Err(alloc::format!("{name}: no DHCP server answers"));
                    }
                }
            };
        }
        if now().saturating_sub(start) > CARRIER {
            break Err(alloc::format!("{name} has no carrier"));
        }
        step();
    };
    if result.is_err() && !was_up {
        let _ = interface.set_up(false);
    }
    result
}

/// What Linux does in its late initcalls, once the drivers built in have
/// probed: suppliers whose consumers all have drivers get their
/// `sync_state` (those still waiting say for whom); then the clocks and
/// power domains the boot loader left on that nobody holds are turned
/// off, and the regulators 30 s later. `clk_ignore_unused`,
/// `pd_ignore_unused` and `regulator_ignore_unused` on the command line
/// keep them on, as in Linux; unused clocks are listed then.
fn late_cleanup() {
    let flag = |name: &str| {
        kestrel_core::boot::cmdline()
            .split_whitespace()
            .any(|word| word == name)
    };
    kernel::driver::sync_state::resume();
    let ignore = flag("clk_ignore_unused");
    let names = kernel::clk::disable_unused(ignore);
    if ignore {
        for name in &names {
            kestrel_core::info!("clk: {} is on and unused", kernel::fmt::Adapter(name));
        }
    } else if !names.is_empty() {
        kestrel_core::info!("clk: {} unused clocks turned off", names.len());
    }
    for name in kernel::pm_domain::power_off_unused(flag("pd_ignore_unused")) {
        kestrel_core::info!("genpd: {} powered off", kernel::fmt::Adapter(&name));
    }
    // Regulators 30 s later, as Linux's regulator_init_complete: drivers
    // loaded from user space get theirs first.
    let ignore = flag("regulator_ignore_unused");
    let started = kestrel_sched::spawn("regulator cleanup", move || {
        kestrel_sched::sleep(Duration::from_secs(30));
        kernel::regulator::late_cleanup(ignore);
    });
    if started.is_none() {
        kestrel_core::warn!("regulator: unused regulators stay on: no task to turn them off");
    }
}

/// The partitions that may be written, though their disk is read-only (a
/// phone's): those `rw_partitions=NAME,...` names. Only `userdata` may be
/// named: the boot loader recreates it (`fastboot -w`), while the other
/// partitions hold the boot loaders, the modem's firmware and the
/// phone's calibration, which nothing here can restore.
fn open_partitions_for_writes() {
    const MAY_BE_WRITTEN: &[&str] = &["userdata"];
    let Some(names) = crate::option("rw_partitions=") else {
        return;
    };
    for name in names.split(',').filter(|name| !name.is_empty()) {
        if !MAY_BE_WRITTEN.contains(&name) {
            kestrel_core::warn!(
                "rw_partitions: {name} stays read-only: only {MAY_BE_WRITTEN:?} may be opened"
            );
            continue;
        }
        if let Err(error) = kernel::scsi::sd::allow_partition_writes(name) {
            kestrel_core::warn!("rw_partitions: {name} stays read-only: {error:?}");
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
