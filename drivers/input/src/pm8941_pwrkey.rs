// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2010-2011, 2020-2021, The Linux Foundation. All rights reserved.
// Copyright (c) 2014, Sony Mobile Communications Inc.

// Translated from Linux 7.3.5's drivers/input/misc/pm8941-pwrkey.c
// (GPL-2.0), onto kestrel-rfl.

//! The power key and the reset input (`resin`, a phone's volume-down key
//! on many boards) of Qualcomm's PMICs, read in their power-on (PON)
//! peripheral.
//!
//! An interrupt on both edges says the key changed; the PON's real-time
//! status register says whether it is down. The PMIC debounces it in
//! hardware, and the driver ignores presses for as long again after a
//! release, because the PMIC can report a bounce as a new press.
//!
//! The driver also decides what PS_HOLD does when the application
//! processor drops it at the end of a restart or power-off: reset the
//! PMIC (warm or hard) or shut it down. Those writes happen only then,
//! from a reboot notifier.
//!
//! Differences from Linux: the input device is registered before the
//! interrupt is requested (its handler holds the registered device); a
//! `linux,code` beyond `KEY_MAX` is refused instead of overrunning the key
//! bitmap; a debounce too short for the register's scale is written as
//! the shortest instead of as `ilog2(0)`. There is no suspend, so the key
//! is not set up as a wake-up source.

use alloc::sync::Arc;

use kernel::device::Core;
use kernel::input::{self, EV_KEY, InputDev, InputDevice, KEY_MAX, KEY_POWER};
use kernel::irq::{self, IrqReturn, ThreadedHandler, ThreadedRegistration};
use kernel::of;
use kernel::platform;
use kernel::prelude::*;
use kernel::reboot::{self, NotifierRegistration, RebootMode, RebootNotifier};
use kernel::regmap::{self, Regmap};
use kernel::sync::SpinLock;
use kernel::time::{Delta, Instant, Monotonic, delay};

const PON_REV2: u32 = 0x01;
const PON_SUBTYPE: u32 = 0x05;

const PON_SUBTYPE_GEN2_PRIMARY: u32 = 0x04;

const PON_RT_STS: u32 = 0x10;
const PON_KPDPWR_N_SET: u32 = 1 << 0;
const PON_RESIN_N_SET: u32 = 1 << 1;
const PON_GEN3_RESIN_N_SET: u32 = 1 << 6;
const PON_GEN3_KPDPWR_N_SET: u32 = 1 << 7;

const PON_PS_HOLD_RST_CTL: u32 = 0x5a;
const PON_PS_HOLD_RST_CTL2: u32 = 0x5b;
const PON_PS_HOLD_ENABLE: u32 = 1 << 7;
const PON_PS_HOLD_TYPE_MASK: u32 = 0x0f;
const PON_PS_HOLD_TYPE_WARM_RESET: u32 = 1;
const PON_PS_HOLD_TYPE_SHUTDOWN: u32 = 4;
const PON_PS_HOLD_TYPE_HARD_RESET: u32 = 7;

const PON_PULL_CTL: u32 = 0x70;
const PON_KPDPWR_PULL_UP: u32 = 1 << 1;
const PON_RESIN_PULL_UP: u32 = 1 << 0;

const PON_DBC_CTL: u32 = 0x71;
const PON_DBC_DELAY_MASK_GEN1: u32 = 0x7;
const PON_DBC_DELAY_MASK_GEN2: u32 = 0xf;
const PON_DBC_SHIFT_GEN1: u32 = 6;
const PON_DBC_SHIFT_GEN2: u32 = 14;

const USEC_PER_SEC: u64 = 1_000_000;

/// What differs between the keys and PON generations, `struct pm8941_data`.
pub struct Pm8941Data {
    pull_up_bit: u32,
    status_bit: u32,
    supports_ps_hold_poff_config: bool,
    supports_debounce_config: bool,
    has_pon_pbs: bool,
    name: &'static CStr,
    phys: &'static CStr,
}

const PWRKEY_DATA: Pm8941Data = Pm8941Data {
    pull_up_bit: PON_KPDPWR_PULL_UP,
    status_bit: PON_KPDPWR_N_SET,
    name: c"pm8941_pwrkey",
    phys: c"pm8941_pwrkey/input0",
    supports_ps_hold_poff_config: true,
    supports_debounce_config: true,
    has_pon_pbs: false,
};

const RESIN_DATA: Pm8941Data = Pm8941Data {
    pull_up_bit: PON_RESIN_PULL_UP,
    status_bit: PON_RESIN_N_SET,
    name: c"pm8941_resin",
    phys: c"pm8941_resin/input0",
    supports_ps_hold_poff_config: true,
    supports_debounce_config: true,
    has_pon_pbs: false,
};

const PON_GEN3_PWRKEY_DATA: Pm8941Data = Pm8941Data {
    pull_up_bit: 0,
    status_bit: PON_GEN3_KPDPWR_N_SET,
    name: c"pmic_pwrkey",
    phys: c"pmic_pwrkey/input0",
    supports_ps_hold_poff_config: false,
    supports_debounce_config: false,
    has_pon_pbs: true,
};

const PON_GEN3_RESIN_DATA: Pm8941Data = Pm8941Data {
    pull_up_bit: 0,
    status_bit: PON_GEN3_RESIN_N_SET,
    name: c"pmic_resin",
    phys: c"pmic_resin/input0",
    supports_ps_hold_poff_config: false,
    supports_debounce_config: false,
    has_pon_pbs: true,
};

/// Sets what PS_HOLD does before the machine goes down,
/// `pm8941_reboot_notify`.
struct PsHold {
    regmap: Regmap,
    baseaddr: u32,
    revision: u32,
}

impl RebootNotifier for PsHold {
    fn notify(&self, action: u64, _cmd: Option<&str>) {
        // PMICs with revision 0 have the enable bit in same register as ctrl.
        let enable_reg = if self.revision == 0 {
            PON_PS_HOLD_RST_CTL
        } else {
            PON_PS_HOLD_RST_CTL2
        };
        if let Err(error) =
            self.regmap
                .update_bits(self.baseaddr + enable_reg, PON_PS_HOLD_ENABLE, 0)
        {
            pr_err!("unable to clear ps hold reset enable: {:?}\n", error);
        }
        // Updates of PON_PS_HOLD_ENABLE requires 3 sleep cycles between
        // writes.
        delay::fsleep(Delta::from_micros(100));
        let reset_type = match action {
            reboot::SYS_HALT | reboot::SYS_POWER_OFF => PON_PS_HOLD_TYPE_SHUTDOWN,
            _ if reboot::reboot_mode() == RebootMode::Warm => PON_PS_HOLD_TYPE_WARM_RESET,
            _ => PON_PS_HOLD_TYPE_HARD_RESET,
        };
        if let Err(error) = self.regmap.update_bits(
            self.baseaddr + PON_PS_HOLD_RST_CTL,
            PON_PS_HOLD_TYPE_MASK,
            reset_type,
        ) {
            pr_err!("unable to set ps hold reset type: {:?}\n", error);
        }
        if let Err(error) = self.regmap.update_bits(
            self.baseaddr + enable_reg,
            PON_PS_HOLD_ENABLE,
            PON_PS_HOLD_ENABLE,
        ) {
            pr_err!("unable to re-set enable: {:?}\n", error);
        }
    }
}

/// What the interrupt handler changes. Linux keeps the end of the
/// debounce time; the release it is counted from says the same.
struct KeyState {
    last_release: Option<Instant<Monotonic>>,
    last_status: bool,
}

/// The interrupt handler, `pm8941_pwrkey_irq`.
struct PwrkeyIrq {
    regmap: Regmap,
    baseaddr: u32,
    status_bit: u32,
    code: u16,
    input: Arc<InputDevice>,
    sw_debounce_time_us: u32,
    state: SpinLock<KeyState>,
}

impl ThreadedHandler for PwrkeyIrq {
    fn handle_threaded(&self) -> IrqReturn {
        let mut state = self.state.lock();
        if self.sw_debounce_time_us != 0
            && let Some(release) = state.last_release
            && release.elapsed().as_nanos() < i64::from(self.sw_debounce_time_us) * 1000
        {
            return IrqReturn::Handled;
        }
        let Ok(sts) = self.regmap.read(self.baseaddr + PON_RT_STS) else {
            return IrqReturn::Handled;
        };
        let sts = sts & self.status_bit != 0;
        if self.sw_debounce_time_us != 0 && !sts {
            state.last_release = Some(Instant::now());
        }
        // Simulate a press event in case a release event occurred without
        // a corresponding press event.
        if !state.last_status && !sts {
            self.input.report_key(self.code, 1);
            self.input.sync();
        }
        state.last_status = sts;
        self.input.report_key(self.code, i32::from(sts));
        self.input.sync();
        IrqReturn::Handled
    }
}

/// How long to ignore presses after a release: as long as the PMIC
/// debounces, `pm8941_pwrkey_sw_debounce_init`.
fn sw_debounce_init(
    dev: &kernel::device::Device<Core<'_>>,
    data: &Pm8941Data,
    regmap: &Regmap,
    baseaddr: u32,
    pon_pbs_baseaddr: u32,
    subtype: u32,
) -> Result<u32> {
    if data.has_pon_pbs && pon_pbs_baseaddr == 0 {
        dev_err!(
            dev,
            "PON_PBS address missing, can't read HW debounce time\n"
        );
        return Ok(0);
    }
    let addr = if pon_pbs_baseaddr != 0 {
        pon_pbs_baseaddr + PON_DBC_CTL
    } else {
        baseaddr + PON_DBC_CTL
    };
    let val = regmap.read(addr)?;
    let mask = if subtype >= PON_SUBTYPE_GEN2_PRIMARY {
        0xf
    } else {
        0x7
    };
    let time = 2 * USEC_PER_SEC / (1 << (mask - (val & mask)));
    dev_dbg!(dev, "SW debounce time = {} us\n", time);
    Ok(time as u32)
}

/// A bound key. Dropped in this order: the notifier, the interrupt, the
/// input device.
pub struct Pm8941Pwrkey<'bound> {
    _reboot_notifier: Option<NotifierRegistration>,
    _irq: ThreadedRegistration<'bound, PwrkeyIrq>,
    input: input::Registration,
}

impl Pm8941Pwrkey<'_> {
    /// The key's input device.
    pub fn input(&self) -> &Arc<InputDevice> {
        self.input.device()
    }
}

/// The address in entry `index` of `node`'s `reg`, `of_get_address`.
fn reg_address(node: &kernel::device::property::FwNode, index: usize) -> Option<u32> {
    node.node()
        .reg()
        .nth(index)
        .and_then(|(address, _)| u32::try_from(address).ok())
}

/// `pm8941_pwrkey_probe`.
fn pm8941_pwrkey_probe<'bound>(
    pdev: &'bound platform::Device<Core<'_>>,
    data: &'static Pm8941Data,
) -> Result<Pm8941Pwrkey<'bound>> {
    let dev = pdev.as_ref();
    let node = dev.fwnode().ok_or(ENODEV)?;
    let req_delay = node.property_read::<u32>(c"debounce").or(15625);
    if req_delay > 2_000_000 || req_delay == 0 {
        dev_err!(dev, "invalid debounce time: {}\n", req_delay);
        return Err(EINVAL);
    }
    let pull_up = node.property_read_bool(c"bias-pull-up");

    let parent = dev.parent().ok_or(ENODEV)?;
    // Either the PMIC's function itself, or a child of its PON node, whose
    // map and address are the PON's.
    let (regmap, regmap_node) = match regmap::dev_get_regmap(&*parent) {
        Some(regmap) => (regmap, node.clone()),
        None => {
            let grandparent = parent.parent().ok_or(ENODEV)?;
            let regmap = regmap::dev_get_regmap(&*grandparent).ok_or_else(|| {
                dev_err!(dev, "failed to locate regmap\n");
                ENODEV
            })?;
            (regmap, parent.fwnode().ok_or(ENODEV)?.clone())
        }
    };
    let baseaddr = reg_address(&regmap_node, 0).ok_or_else(|| {
        dev_err!(dev, "reg property missing\n");
        EINVAL
    })?;
    // The PON_PBS base address is optional.
    let pon_pbs_baseaddr = if data.has_pon_pbs {
        reg_address(&regmap_node, 1).unwrap_or(0)
    } else {
        0
    };
    let irq_request = pdev.irq_by_index(0)?;

    let revision = regmap.read(baseaddr + PON_REV2).inspect_err(|error| {
        dev_err!(dev, "failed to read revision: {:?}\n", error);
    })?;
    let subtype = regmap.read(baseaddr + PON_SUBTYPE).inspect_err(|error| {
        dev_err!(dev, "failed to read subtype: {:?}\n", error);
    })?;
    let code = match node.property_read::<u32>(c"linux,code").optional() {
        Some(code) => u16::try_from(code)
            .ok()
            .filter(|&code| code <= KEY_MAX)
            .ok_or(EINVAL)?,
        None => {
            dev_dbg!(dev, "no linux,code assuming power\n");
            KEY_POWER
        }
    };

    let mut input = InputDev::new();
    input.set_capability(EV_KEY, code);
    input.set_name(data.name)?;
    input.set_phys(data.phys)?;

    if data.supports_debounce_config {
        let (mask, delay_shift) = if subtype >= PON_SUBTYPE_GEN2_PRIMARY {
            (PON_DBC_DELAY_MASK_GEN2, PON_DBC_SHIFT_GEN2)
        } else {
            (PON_DBC_DELAY_MASK_GEN1, PON_DBC_SHIFT_GEN1)
        };
        let delay = (u64::from(req_delay) << delay_shift) / USEC_PER_SEC;
        let delay = delay.checked_ilog2().unwrap_or(0);
        regmap
            .update_bits(baseaddr + PON_DBC_CTL, mask, delay)
            .inspect_err(|error| {
                dev_err!(dev, "failed to set debounce: {:?}\n", error);
            })?;
    }
    let sw_debounce_time_us =
        sw_debounce_init(dev, data, &regmap, baseaddr, pon_pbs_baseaddr, subtype)?;

    if data.pull_up_bit != 0 {
        regmap
            .update_bits(
                baseaddr + PON_PULL_CTL,
                data.pull_up_bit,
                if pull_up { data.pull_up_bit } else { 0 },
            )
            .inspect_err(|error| {
                dev_err!(dev, "failed to set pull: {:?}\n", error);
            })?;
    }

    let input = input.register().inspect_err(|error| {
        dev_err!(dev, "failed to register input device: {:?}\n", error);
    })?;
    let handler = PwrkeyIrq {
        regmap: regmap.clone(),
        baseaddr,
        status_bit: data.status_bit,
        code,
        input: input.device().clone(),
        sw_debounce_time_us,
        state: SpinLock::__new(KeyState {
            last_release: None,
            last_status: false,
        }),
    };
    let irq = ThreadedRegistration::new(irq_request, irq::Flags::ONESHOT, data.name, handler)
        .__pinned_init()
        .inspect_err(|error| {
            dev_err!(dev, "failed requesting IRQ: {:?}\n", error);
        })?;

    let reboot_notifier = data.supports_ps_hold_poff_config.then(|| {
        reboot::register_reboot_notifier(Arc::new(PsHold {
            regmap,
            baseaddr,
            revision,
        }))
    });
    Ok(Pm8941Pwrkey {
        _reboot_notifier: reboot_notifier,
        _irq: irq,
        input,
    })
}

kernel::of_device_table!(
    PM8941_PWR_KEY_ID_TABLE,
    &'static Pm8941Data,
    [
        (of::DeviceId::new(c"qcom,pm8941-pwrkey"), &PWRKEY_DATA),
        (of::DeviceId::new(c"qcom,pm8941-resin"), &RESIN_DATA),
        (
            of::DeviceId::new(c"qcom,pmk8350-pwrkey"),
            &PON_GEN3_PWRKEY_DATA
        ),
        (
            of::DeviceId::new(c"qcom,pmk8350-resin"),
            &PON_GEN3_RESIN_DATA
        ),
    ]
);

struct Pm8941PwrkeyDriver;

impl platform::Driver for Pm8941PwrkeyDriver {
    type IdInfo = &'static Pm8941Data;
    type Data<'bound> = Pm8941Pwrkey<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<&'static Pm8941Data>> = Some(&PM8941_PWR_KEY_ID_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        info: Option<&'bound &'static Pm8941Data>,
    ) -> impl PinInit<Pm8941Pwrkey<'bound>, Error> + 'bound {
        pm8941_pwrkey_probe(pdev, info.copied().ok_or(EINVAL)?)
    }
}

kernel::module_platform_driver! {
    type: Pm8941PwrkeyDriver,
    name: "pm8941-pwrkey",
    authors: ["The Linux Foundation", "Sony Mobile Communications Inc."],
    description: "PM8941 Power Key driver",
    license: "GPL v2",
}
