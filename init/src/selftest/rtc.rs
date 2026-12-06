// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of the drivers built into the kernel and of the real-time
//! clock: the drivers start, `rtc0` keeps the time the machine gives,
//! the wall clock follows it, and its alarm fires.

use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use kernel::rtc::{self, RtcWkAlrm, events, rtc_time64_to_tm, rtc_tm_to_time64};

/// Whether the machine has a clock Kestrel drives: the CMOS clock of PCs,
/// or a PL031 (QEMU `virt`). The OnePlus 6's is in its PMIC, which has no
/// driver yet.
fn has_clock() -> bool {
    cfg!(target_arch = "x86_64")
        || kestrel_core::boot::device_tree()
            .is_some_and(|tree| tree.compatible("arm,pl031").is_some())
}

/// Whether `rtc0` is a Qualcomm PMIC's clock that may not be set: its
/// counter runs from whenever the PMIC last lost power, and the time of
/// day is an offset Kestrel has nowhere to keep.
pub fn rtc0_is_fixed() -> bool {
    let Some(tree) = kestrel_core::boot::device_tree() else {
        return false;
    };
    let mut fixed = false;
    tree.for_each(&mut |node| {
        if node.is_enabled()
            && [
                "qcom,pm8941-rtc",
                "qcom,pmk8350-rtc",
                "qcom,pm8921-rtc",
                "qcom,pm8058-rtc",
            ]
            .iter()
            .any(|compatible| node.is_compatible(compatible))
            && node.property("allow-set-time").is_none()
        {
            fixed = true;
        }
        !fixed
    });
    fixed
}

/// The built-in drivers start, and bind what the machine has.
pub fn drivers_start() -> Result<(), String> {
    crate::drivers::start();
    if !has_clock() {
        return Ok(());
    }
    let (device, driver) = if cfg!(target_arch = "aarch64") {
        ("9010000.pl031", "rtc-pl031")
    } else {
        ("rtc_cmos", "rtc_cmos")
    };
    let bound = kernel::platform::BUS
        .devices()
        .into_iter()
        .any(|(name, _, bound)| name.to_str() == Ok(device) && bound == Some(driver));
    check!(bound, "{device} has no driver");
    // QEMU virt's PL031 runs from the 24 MHz bus clock its driver enabled.
    if cfg!(target_arch = "aarch64") {
        let pclk = kernel::clk::provider::lookup("clk24mhz").ok_or("no clk24mhz")?;
        check!(
            pclk.get_rate() == 24_000_000,
            "clk24mhz runs at {}",
            pclk.get_rate()
        );
        check!(pclk.is_enabled(), "the PL031's bus clock is off");
    }
    Ok(())
}

/// `rtc0` holds a plausible date, and the wall clock was set from it.
pub fn rtc0_sets_the_wall_clock() -> Result<(), String> {
    let Some(clock) = rtc::get(0) else {
        if has_clock() {
            return Err(String::from("no rtc0"));
        }
        kestrel_core::kprintln!("        (no real-time clock on this machine; not exercised)");
        return Ok(());
    };
    let tm = clock
        .read_time()
        .map_err(|error| alloc::format!("rtc0: {error:?}"))?;
    if rtc0_is_fixed() {
        kestrel_core::kprintln!(
            "        (a PMIC clock without its offset: {:04}-{:02}-{:02})",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        );
    } else {
        check!(
            tm.tm_year + 1900 >= 2025,
            "rtc0 says the year is {}",
            tm.tm_year + 1900
        );
    }
    let rtc = rtc_tm_to_time64(&tm);
    let wall = kestrel_linux::process::wall_clock().as_secs() as i64;
    check!(
        (wall - rtc).abs() <= 2,
        "the wall clock is {wall}, rtc0 {rtc}"
    );
    Ok(())
}

/// An alarm a second ahead fires and is reported.
pub fn rtc0_alarm_fires() -> Result<(), String> {
    let Some(clock) = rtc::get(0) else {
        return Ok(());
    };
    let now = clock
        .read_time()
        .map_err(|error| alloc::format!("{error:?}"))?;
    let _ = clock.take_events();
    let alarm = RtcWkAlrm {
        enabled: true,
        pending: false,
        time: rtc_time64_to_tm(rtc_tm_to_time64(&now) + 1),
    };
    clock
        .set_alarm(&alarm)
        .map_err(|error| alloc::format!("setting the alarm: {error:?}"))?;
    let mut fired = 0;
    for _ in 0..300 {
        fired = clock.take_events();
        if fired != 0 {
            break;
        }
        kestrel_sched::sleep(Duration::from_millis(10));
    }
    let _ = clock.alarm_irq_enable(false);
    check!(
        fired >> 8 == 1 && fired & events::RTC_AF != 0,
        "alarm events {fired:#x}"
    );
    Ok(())
}

/// On a Qualcomm machine, the command DB the always-on processor filled
/// in is read and answers for the resources RPMh drivers ask about.
pub fn cmd_db_answers() -> Result<(), String> {
    use kestrel_qcom_soc::cmd_db;
    let has = kestrel_core::boot::device_tree()
        .is_some_and(|tree| tree.compatible("qcom,cmd-db").is_some());
    if !has {
        kestrel_core::kprintln!("        (no command DB on this machine; not exercised)");
        return Ok(());
    }
    cmd_db::cmd_db_ready().map_err(|error| alloc::format!("command DB: {error:?}"))?;
    let cx = cmd_db::cmd_db_read_addr("cx.lvl");
    let xo = cmd_db::cmd_db_read_addr("xo.lvl");
    kestrel_core::kprintln!("        (cx.lvl at {cx:#x}, xo.lvl at {xo:#x})");
    check!(cx != 0 && xo != 0, "cx.lvl {cx:#x}, xo.lvl {xo:#x}");
    check!(
        cmd_db::cmd_db_read_slave_id("cx.lvl") == cmd_db::CmdDbHwType::Arc,
        "cx.lvl is not an ARC resource"
    );
    Ok(())
}

/// On a Qualcomm machine, the RSC binds and the RPMh clocks come: the
/// crystal runs at 19.2 MHz, and a vote for it goes through RPMh and is
/// acknowledged. The vote is only ever for on, through the always-on
/// clock, as the boot loader left it: voting the crystal off could stop
/// the clock the whole chip runs from.
pub fn rpmh_votes_for_the_crystal() -> Result<(), String> {
    use kernel::clk::{Clk, Hertz};
    let has = kestrel_core::boot::device_tree()
        .is_some_and(|tree| tree.compatible("qcom,sdm845-rpmh-clk").is_some());
    if !has {
        kestrel_core::kprintln!("        (no RPMh clocks on this machine; not exercised)");
        return Ok(());
    }
    let bound = |driver: &str| {
        kernel::platform::BUS
            .devices()
            .iter()
            .any(|(_, _, bound)| *bound == Some(driver))
    };
    check!(bound("rpmh"), "the RSC has no driver");
    check!(bound("clk-rpmh"), "the RPMh clocks have no driver");
    check!(
        bound("qcom-rpmhpd"),
        "the RPMh power domains have no driver"
    );
    let tcxo = kernel::clk::provider::lookup("bi_tcxo_ao").ok_or("no bi_tcxo_ao")?;
    let clk = Clk::from_hw(&tcxo);
    check!(
        clk.rate() == Hertz::from_khz(19_200),
        "bi_tcxo_ao runs at {} Hz",
        clk.rate().as_hz()
    );
    clk.prepare_enable()
        .map_err(|error| alloc::format!("voting for the crystal: {error:?}"))?;
    // Kept for good: the vote stays on.
    alloc::boxed::Box::leak(alloc::boxed::Box::new(clk));
    Ok(())
}

/// On an SDM845, the global clock controller binds and reads the PLLs
/// as the boot loader set them: GPLL0 at 600 MHz, its even output at
/// half that.
pub fn gcc_sdm845_comes_up() -> Result<(), String> {
    use kernel::clk::provider::lookup;
    use kernel::clk::{Clk, Hertz};
    let Some(tree) = kestrel_core::boot::device_tree() else {
        kestrel_core::kprintln!("        (no device tree; not exercised)");
        return Ok(());
    };
    if tree.compatible("qcom,gcc-sdm845").is_none() {
        kestrel_core::kprintln!("        (no SDM845 GCC on this machine; not exercised)");
        return Ok(());
    }
    check!(
        kernel::platform::BUS
            .devices()
            .iter()
            .any(|(_, _, bound)| *bound == Some("gcc-sdm845")),
        "the GCC has no driver"
    );
    let rate = |name: &str| -> Result<Hertz, String> {
        Ok(Clk::from_hw(&lookup(name).ok_or_else(|| alloc::format!("no {name}"))?).rate())
    };
    let gpll0 = rate("gpll0")?;
    kestrel_core::kprintln!("        (gpll0 at {} Hz)", gpll0.as_hz());
    check!(
        gpll0 == Hertz::from_mhz(600),
        "gpll0 runs at {} Hz",
        gpll0.as_hz()
    );
    check!(
        rate("gpll0_out_even")? == Hertz::from_mhz(300),
        "gpll0_out_even is not GPLL0 / 2"
    );
    Ok(())
}

/// On an SDM845, the TLMM binds and refuses the lines the device tree
/// reserves for the secure world, and every fixed and RPMh regulator
/// registers. The reserved lines are checked in the chip's mask only:
/// touching one would fault the bus.
pub fn tlmm_and_regulators_come_up() -> Result<(), String> {
    let Some(tree) = kestrel_core::boot::device_tree() else {
        kestrel_core::kprintln!("        (no device tree; not exercised)");
        return Ok(());
    };
    let Some(tlmm) = tree.compatible("qcom,sdm845-pinctrl") else {
        kestrel_core::kprintln!("        (no SDM845 TLMM on this machine; not exercised)");
        return Ok(());
    };
    let devices = kernel::platform::BUS.devices();
    let node = devices
        .iter()
        .find(|(_, _, bound)| *bound == Some("sdm845-pinctrl"))
        .and_then(|(_, node, _)| node.clone())
        .ok_or("the TLMM has no driver")?;
    let gdev =
        kernel::gpio::gpio_device_find_by_fwnode(&node).ok_or("the TLMM has no GPIO chip")?;
    let reserved: Vec<u32> = tlmm.cells("gpio-reserved-ranges").collect();
    let mut refused = 0;
    for range in reserved.as_chunks::<2>().0 {
        for line in range[0]..range[0] + range[1] {
            check!(!gdev.line_is_valid(line), "reserved line {line} is valid");
            refused += 1;
        }
    }
    let valid = (0..gdev.chip().ngpio)
        .filter(|&line| gdev.line_is_valid(line))
        .count();
    kestrel_core::kprintln!("        ({valid} GPIOs, {refused} reserved)");

    // Every device the bus made for these nodes is bound. Counted over
    // the bus's devices, not the tree: the phone's boot loader merges
    // its own overlay, whose fragments `xtask bootimg` parks in a node
    // nothing populates, and those hold more fixed regulators.
    let made = |compatibles: &[&str]| {
        devices
            .iter()
            .filter(|(_, node, _)| {
                node.as_ref().is_some_and(|node| {
                    compatibles
                        .iter()
                        .any(|compatible| node.node().is_compatible(compatible))
                })
            })
            .count()
    };
    let fixed = made(&["regulator-fixed"]);
    let pmics = made(&[
        "qcom,pm8998-rpmh-regulators",
        "qcom,pmi8998-rpmh-regulators",
        "qcom,pm8005-rpmh-regulators",
    ]);
    let bound = |driver: &str| {
        devices
            .iter()
            .filter(|(_, _, bound)| *bound == Some(driver))
            .count()
    };
    kestrel_core::kprintln!(
        "        ({} of {fixed} fixed regulators, {} of {pmics} RPMh PMICs)",
        bound("reg-fixed-voltage"),
        bound("qcom-rpmh-regulator")
    );
    check!(fixed > 0 && pmics > 0, "the bus made no regulator devices");
    check!(
        bound("reg-fixed-voltage") == fixed,
        "fixed regulators missing"
    );
    check!(bound("qcom-rpmh-regulator") == pmics, "RPMh PMICs missing");
    Ok(())
}

/// On a Qualcomm SoC, the PMIC arbiter binds and makes a device of each
/// PMIC slave its node lists.
pub fn spmi_arbiter_comes_up() -> Result<(), String> {
    let Some(tree) = kestrel_core::boot::device_tree() else {
        kestrel_core::kprintln!("        (no device tree; not exercised)");
        return Ok(());
    };
    let Some(arbiter) = tree.compatible("qcom,spmi-pmic-arb") else {
        kestrel_core::kprintln!("        (no PMIC arbiter on this machine; not exercised)");
        return Ok(());
    };
    check!(
        kernel::platform::BUS
            .devices()
            .iter()
            .any(|(_, _, bound)| *bound == Some("spmi_pmic_arb")),
        "the arbiter has no driver"
    );
    let slaves = arbiter
        .children()
        .filter(|child| child.is_enabled() && child.property("reg").is_some())
        .count();
    let devices = kernel::spmi::BUS.devices();
    kestrel_core::kprintln!("        ({} of {slaves} PMIC slaves)", devices.len());
    check!(slaves > 0, "the arbiter's node lists no PMICs");
    check!(devices.len() == slaves, "PMIC slaves missing");
    Ok(())
}

/// On a Qualcomm SoC, every PMIC binds and its revision ID block, read
/// over SPMI, names the chip its node says it is.
pub fn pmics_report_their_revision() -> Result<(), String> {
    use kestrel_mfd::qcom_spmi_pmic::{PM8005_SUBTYPE, PM8998_SUBTYPE, PMI8998_SUBTYPE, pmics};
    let Some(tree) = kestrel_core::boot::device_tree() else {
        kestrel_core::kprintln!("        (no device tree; not exercised)");
        return Ok(());
    };
    if tree.compatible("qcom,spmi-pmic-arb").is_none() {
        kestrel_core::kprintln!("        (no PMIC arbiter on this machine; not exercised)");
        return Ok(());
    }
    let pmics = pmics();
    let slaves = kernel::spmi::BUS.devices().len();
    check!(
        pmics.len() == slaves,
        "{} of {slaves} PMIC slaves bound",
        pmics.len()
    );
    for (node, pmic) in &pmics {
        kestrel_core::kprintln!(
            "        ({node}: type {:#x} subtype {:#x}, {} v{}.{})",
            pmic.r#type,
            pmic.subtype,
            pmic.name,
            pmic.major,
            pmic.minor
        );
        check!(pmic.r#type == 0x51, "{node} is not a Qualcomm PMIC");
        let expected = match pmic.name {
            "qcom,pm8998" => Some(PM8998_SUBTYPE),
            "qcom,pmi8998" => Some(PMI8998_SUBTYPE),
            "qcom,pm8005" => Some(PM8005_SUBTYPE),
            _ => None,
        };
        if let Some(subtype) = expected {
            check!(pmic.subtype == subtype, "{node} is not a {}", pmic.name);
        }
    }
    Ok(())
}

/// On a Qualcomm SoC, the PMICs' functions that have drivers bind: the
/// power-on peripheral, with its reboot modes, its power key, an input
/// device, the real-time clock, and the GPIOs with the keys on them.
pub fn pmic_functions_bind() -> Result<(), String> {
    let Some(_) = kestrel_core::boot::device_tree() else {
        kestrel_core::kprintln!("        (no device tree; not exercised)");
        return Ok(());
    };
    let devices = kernel::platform::BUS.devices();
    let bound = |driver: &str| {
        devices
            .iter()
            .filter(|(_, _, bound)| *bound == Some(driver))
            .count()
    };
    // Devices, not nodes: the boot loader's overlay fragments, parked in
    // `kestrel,overlay-sink`, have nodes of these kinds too (a third PMIC
    // GPIO block) and never become devices.
    let count = |compatible: &str| {
        devices
            .iter()
            .filter(|(_, node, _)| {
                node.as_ref()
                    .is_some_and(|node| node.node().is_compatible(compatible))
            })
            .count()
    };
    let expected = count("qcom,pm8998-pon");
    if expected == 0 {
        kestrel_core::kprintln!("        (no PMIC power-on peripheral here; not exercised)");
        return Ok(());
    }
    check!(
        bound("qcom-pon") == expected,
        "{} of {expected} PON peripherals bound",
        bound("qcom-pon")
    );
    let clocks = count("qcom,pm8941-rtc");
    check!(
        bound("rtc-pm8xxx") == clocks,
        "{} of {clocks} PMIC clocks bound",
        bound("rtc-pm8xxx")
    );
    let gpios = count("qcom,spmi-gpio");
    check!(
        bound("qcom-spmi-gpio") == gpios,
        "{} of {gpios} PMIC GPIO blocks bound",
        bound("qcom-spmi-gpio")
    );
    let keys = count("qcom,pm8941-pwrkey") + count("qcom,pm8941-resin");
    check!(
        bound("pm8941-pwrkey") == keys,
        "{} of {keys} PON keys bound",
        bound("pm8941-pwrkey")
    );
    // The volume keys: gpio-keys on PMIC GPIOs.
    let gpio_keys = count("gpio-keys");
    check!(
        bound("gpio-keys") == gpio_keys,
        "{} of {gpio_keys} gpio-keys devices bound",
        bound("gpio-keys")
    );
    let inputs = kernel::input::devices()
        .iter()
        .filter(|device| device.name() == c"pm8941_pwrkey" || device.name() == c"pm8941_resin")
        .count();
    check!(
        inputs == keys,
        "{inputs} of {keys} PON keys are input devices"
    );
    Ok(())
}
