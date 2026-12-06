// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2012-2014, 2016-2021 The Linux Foundation. All rights reserved.
// Copyright (c) 2021-2022 Qualcomm Innovation Center, Inc. All rights reserved.

// Translated from Linux 7.3.5's drivers/pinctrl/qcom/pinctrl-spmi-gpio.c
// (GPL-2.0), onto kestrel-rfl.

//! The GPIOs of Qualcomm's SPMI PMICs: one peripheral per pin
//! (0x100 bytes from the node's `reg`, `gpio1` first), each a pin
//! controller (mode, power source, pull, drive) and a GPIO line. The
//! OnePlus 6's volume keys are PM8998 GPIOs 5 and 6.
//!
//! A pin's interrupt is its peripheral's, delivered by the PMIC arbiter.
//!
//! Differences from Linux: Linux makes a hierarchical interrupt domain
//! for the pins, whose every operation goes to the arbiter's; here a
//! line's interrupt (`to_irq`) is the arbiter's interrupt for the pin's
//! peripheral, the same hardware without the extra layer. So the chip is
//! not an interrupt controller for `interrupts` properties naming it
//! (nothing on the phones Kestrel runs on does), and lines used as
//! interrupts are not marked as such. There is no debugfs, so the
//! `dbg_show` operations are left out.

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::Core;
use kernel::device::property::FwNode;
use kernel::gpio::{self, Direction, GpioChip, GpioChipOps};
use kernel::irq::{Source, domain};
use kernel::of;
use kernel::pinctrl::{
    self, MapType, PinDesc, PinFunction, PinctrlDesc, PinctrlOps, pinconf_generic::*,
};
use kernel::platform;
use kernel::prelude::*;
use kernel::regmap::{self, Regmap};
use kernel::str::CString;
use kernel::sync::Mutex;

const PMIC_GPIO_ADDRESS_RANGE: u32 = 0x100;

// Type and subtype registers base address offsets.
const PMIC_GPIO_REG_TYPE: u32 = 0x4;
const PMIC_GPIO_REG_SUBTYPE: u32 = 0x5;

// GPIO peripheral type and subtype out_values.
const PMIC_GPIO_TYPE: u32 = 0x10;
const PMIC_GPIO_SUBTYPE_GPIO_4CH: u32 = 0x1;
const PMIC_GPIO_SUBTYPE_GPIOC_4CH: u32 = 0x5;
const PMIC_GPIO_SUBTYPE_GPIO_8CH: u32 = 0x9;
const PMIC_GPIO_SUBTYPE_GPIOC_8CH: u32 = 0xd;
const PMIC_GPIO_SUBTYPE_GPIO_LV: u32 = 0x10;
const PMIC_GPIO_SUBTYPE_GPIO_MV: u32 = 0x11;
const PMIC_GPIO_SUBTYPE_GPIO_LV_VIN2: u32 = 0x12;
const PMIC_GPIO_SUBTYPE_GPIO_MV_VIN3: u32 = 0x13;
const PMIC_GPIO_SUBTYPE_GPIO_LV_VIN2_CLK: u32 = 0x14;
const PMIC_GPIO_SUBTYPE_GPIO_MV_VIN3_CLK: u32 = 0x15;

const PMIC_MPP_REG_RT_STS: u32 = 0x10;
const PMIC_MPP_REG_RT_STS_VAL_MASK: u32 = 0x1;

// Control register base address offsets.
const PMIC_GPIO_REG_MODE_CTL: u32 = 0x40;
const PMIC_GPIO_REG_DIG_VIN_CTL: u32 = 0x41;
const PMIC_GPIO_REG_DIG_PULL_CTL: u32 = 0x42;
const PMIC_GPIO_REG_LV_MV_DIG_OUT_SOURCE_CTL: u32 = 0x44;
const PMIC_GPIO_REG_DIG_IN_CTL: u32 = 0x43;
const PMIC_GPIO_REG_DIG_OUT_CTL: u32 = 0x45;
const PMIC_GPIO_REG_EN_CTL: u32 = 0x46;
const PMIC_GPIO_REG_LV_MV_ANA_PASS_THRU_SEL: u32 = 0x4a;

// PMIC_GPIO_REG_MODE_CTL.
const PMIC_GPIO_REG_MODE_VALUE_SHIFT: u32 = 0x1;
const PMIC_GPIO_REG_MODE_FUNCTION_SHIFT: u32 = 1;
const PMIC_GPIO_REG_MODE_FUNCTION_MASK: u32 = 0x7;
const PMIC_GPIO_REG_MODE_DIR_SHIFT: u32 = 4;
const PMIC_GPIO_REG_MODE_DIR_MASK: u32 = 0x7;

const PMIC_GPIO_MODE_DIGITAL_INPUT: u32 = 0;
const PMIC_GPIO_MODE_DIGITAL_OUTPUT: u32 = 1;
const PMIC_GPIO_MODE_DIGITAL_INPUT_OUTPUT: u32 = 2;
const PMIC_GPIO_MODE_ANALOG_PASS_THRU: u32 = 3;
const PMIC_GPIO_REG_LV_MV_MODE_DIR_MASK: u32 = 0x3;

// PMIC_GPIO_REG_DIG_VIN_CTL.
const PMIC_GPIO_REG_VIN_SHIFT: u32 = 0;
const PMIC_GPIO_REG_VIN_MASK: u32 = 0x7;

// PMIC_GPIO_REG_DIG_PULL_CTL.
const PMIC_GPIO_REG_PULL_SHIFT: u32 = 0;
const PMIC_GPIO_REG_PULL_MASK: u32 = 0x7;

const PMIC_GPIO_PULL_DOWN: u32 = 4;
const PMIC_GPIO_PULL_DISABLE: u32 = 5;

// PMIC_GPIO_REG_LV_MV_DIG_OUT_SOURCE_CTL for LV/MV.
const PMIC_GPIO_LV_MV_OUTPUT_INVERT: u32 = 0x80;
const PMIC_GPIO_LV_MV_OUTPUT_INVERT_SHIFT: u32 = 7;
const PMIC_GPIO_LV_MV_OUTPUT_SOURCE_SEL_MASK: u32 = 0xf;

// PMIC_GPIO_REG_DIG_IN_CTL.
const PMIC_GPIO_LV_MV_DIG_IN_DTEST_EN: u32 = 0x80;
const PMIC_GPIO_LV_MV_DIG_IN_DTEST_SEL_MASK: u32 = 0x7;

// PMIC_GPIO_REG_DIG_OUT_CTL.
const PMIC_GPIO_REG_OUT_STRENGTH_SHIFT: u32 = 0;
const PMIC_GPIO_REG_OUT_STRENGTH_MASK: u32 = 0x3;
const PMIC_GPIO_REG_OUT_TYPE_SHIFT: u32 = 4;
const PMIC_GPIO_REG_OUT_TYPE_MASK: u32 = 0x3;

// Output type - indicates pin should be configured as push-pull, open
// drain or open source.
const PMIC_GPIO_OUT_BUF_CMOS: u32 = 0;
const PMIC_GPIO_OUT_BUF_OPEN_DRAIN_NMOS: u32 = 1;
const PMIC_GPIO_OUT_BUF_OPEN_DRAIN_PMOS: u32 = 2;

const PMIC_GPIO_OUT_STRENGTH_LOW: u32 = 1;
const PMIC_GPIO_OUT_STRENGTH_HIGH: u32 = 3;

// PMIC_GPIO_REG_EN_CTL.
const PMIC_GPIO_REG_MASTER_EN_SHIFT: u32 = 7;

const PMIC_GPIO_PHYSICAL_OFFSET: u32 = 1;

// PMIC_GPIO_REG_LV_MV_ANA_PASS_THRU_SEL.
const PMIC_GPIO_LV_MV_ANA_MUX_SEL_MASK: u32 = 0x3;

// include/dt-bindings/pinctrl/qcom,pmic-gpio.h
const PMIC_GPIO_PULL_UP_30: u32 = 0;
const PMIC_GPIO_PULL_UP_1P5_30: u32 = 3;
const PMIC_GPIO_STRENGTH_HIGH: u32 = 1;
const PMIC_GPIO_STRENGTH_LOW: u32 = 3;

// Qualcomm specific pin configurations.
const PMIC_GPIO_CONF_PULL_UP: u32 = PIN_CONFIG_END + 1;
const PMIC_GPIO_CONF_STRENGTH: u32 = PIN_CONFIG_END + 2;
const PMIC_GPIO_CONF_ATEST: u32 = PIN_CONFIG_END + 3;
const PMIC_GPIO_CONF_ANALOG_PASS: u32 = PIN_CONFIG_END + 4;
const PMIC_GPIO_CONF_DTEST_BUFFER: u32 = PIN_CONFIG_END + 5;

// The index of each function in PMIC_GPIO_FUNCTIONS.
const PMIC_GPIO_FUNC_INDEX_FUNC3: u32 = 4;
const PMIC_GPIO_FUNC_INDEX_FUNC4: u32 = 5;
const PMIC_GPIO_FUNC_INDEX_DTEST1: u32 = 6;
const PMIC_GPIO_FUNC_INDEX_DTEST4: u32 = 9;

/// The pins' state, `struct pmic_gpio_pad`.
#[derive(Clone, Default)]
struct PmicGpioPad {
    /// Address base in SPMI device.
    base: u32,
    /// Set to false when GPIO should be put in high Z state.
    is_enabled: bool,
    /// Cached pin output value.
    out_value: bool,
    /// Set to true if GPIO output could be configured in push-pull,
    /// open-drain or open-source mode.
    have_buffer: bool,
    /// Set to true if GPIO output logic is enabled.
    output_enabled: bool,
    /// Set to true if GPIO input buffer logic is enabled.
    input_enabled: bool,
    /// Set to true if GPIO is in analog-pass-through mode.
    analog_pass: bool,
    /// Set to true if GPIO subtype is GPIO_LV(0x10) or GPIO_MV(0x11).
    lv_mv_type: bool,
    /// Number of power-sources supported by this GPIO.
    num_sources: u32,
    /// Current power-source used.
    power_source: u32,
    /// Push-pull, open-drain or open-source.
    buffer_type: u32,
    /// Constant current which flow trough GPIO output buffer.
    pullup: u32,
    /// No, Low, Medium, High.
    strength: u32,
    /// See PMIC_GPIO_FUNCTIONS.
    function: u32,
    /// The ATEST selection for GPIO analog-pass-through mode.
    atest: u32,
    /// The DTEST buffer selection for digital input mode.
    dtest_buffer: u32,
}

static PMIC_GPIO_BINDINGS: [(&str, u32, u32); 5] = [
    ("qcom,pull-up-strength", PMIC_GPIO_CONF_PULL_UP, 0),
    ("qcom,drive-strength", PMIC_GPIO_CONF_STRENGTH, 0),
    ("qcom,atest", PMIC_GPIO_CONF_ATEST, 0),
    ("qcom,analog-pass", PMIC_GPIO_CONF_ANALOG_PASS, 0),
    ("qcom,dtest-buffer", PMIC_GPIO_CONF_DTEST_BUFFER, 0),
];

static PMIC_GPIO_GROUPS: [&str; 36] = [
    "gpio1", "gpio2", "gpio3", "gpio4", "gpio5", "gpio6", "gpio7", "gpio8", "gpio9", "gpio10",
    "gpio11", "gpio12", "gpio13", "gpio14", "gpio15", "gpio16", "gpio17", "gpio18", "gpio19",
    "gpio20", "gpio21", "gpio22", "gpio23", "gpio24", "gpio25", "gpio26", "gpio27", "gpio28",
    "gpio29", "gpio30", "gpio31", "gpio32", "gpio33", "gpio34", "gpio35", "gpio36",
];

/// Every pin is a group; the pins as the pin controller numbers them.
static PMIC_GPIO_PINS: [PinDesc; 36] = {
    let mut pins = [const {
        PinDesc {
            number: 0,
            name: "",
        }
    }; 36];
    let mut i = 0;
    while i < 36 {
        pins[i] = PinDesc {
            number: i as u32,
            name: PMIC_GPIO_GROUPS[i],
        };
        i += 1;
    }
    pins
};

/// Each group (pin) as its own pin list, for `get_group_pins`.
static PMIC_GPIO_GROUP_PINS: [u32; 36] = {
    let mut pins = [0; 36];
    let mut i = 0;
    while i < 36 {
        pins[i] = i as u32;
        i += 1;
    }
    pins
};

const fn function(name: &'static str) -> PinFunction {
    PinFunction {
        name,
        groups: &PMIC_GPIO_GROUPS,
        is_gpio: false,
    }
}

static PMIC_GPIO_FUNCTIONS: [PinFunction; 10] = [
    function("normal"),
    function("paired"),
    function("func1"),
    function("func2"),
    function("func3"),
    function("func4"),
    function("dtest1"),
    function("dtest2"),
    function("dtest3"),
    function("dtest4"),
];

/// The chip, `struct pmic_gpio_state`.
struct PmicGpioState {
    name: CString,
    map: Regmap,
    usid: u8,
    pid_base: u8,
    npins: u32,
    /// Where the pins' interrupts go: the PMIC arbiter.
    irq_parent: FwNode,
    /// The pads, changed only with the lock held: a configuration is a
    /// read-modify-write of the cached state followed by register writes.
    pads: Mutex<Vec<PmicGpioPad>>,
}

impl PmicGpioState {
    /// `pmic_gpio_read`.
    fn read(&self, pad: &PmicGpioPad, addr: u32) -> Result<u32> {
        self.map.read(pad.base + addr).inspect_err(|_| {
            pr_err!("{}: read 0x{:x} failed\n", self.name, addr);
        })
    }

    /// `pmic_gpio_write`.
    fn write(&self, pad: &PmicGpioPad, addr: u32, val: u32) -> Result {
        self.map.write(pad.base + addr, val).inspect_err(|_| {
            pr_err!("{}: write 0x{:x} failed\n", self.name, addr);
        })
    }

    /// The mode registers from the pad's state, the part `set_mux` and
    /// `config_set` share.
    fn write_mode(&self, pad: &PmicGpioPad) -> Result {
        let val = if pad.analog_pass {
            PMIC_GPIO_MODE_ANALOG_PASS_THRU
        } else if pad.output_enabled && pad.input_enabled {
            PMIC_GPIO_MODE_DIGITAL_INPUT_OUTPUT
        } else if pad.output_enabled {
            PMIC_GPIO_MODE_DIGITAL_OUTPUT
        } else {
            PMIC_GPIO_MODE_DIGITAL_INPUT
        };
        if pad.lv_mv_type {
            self.write(pad, PMIC_GPIO_REG_MODE_CTL, val)?;
            let val = pad.atest.wrapping_sub(1);
            self.write(pad, PMIC_GPIO_REG_LV_MV_ANA_PASS_THRU_SEL, val)?;
            let mut val = u32::from(pad.out_value) << PMIC_GPIO_LV_MV_OUTPUT_INVERT_SHIFT;
            val |= pad.function & PMIC_GPIO_LV_MV_OUTPUT_SOURCE_SEL_MASK;
            self.write(pad, PMIC_GPIO_REG_LV_MV_DIG_OUT_SOURCE_CTL, val)?;
        } else {
            let mut val = val << PMIC_GPIO_REG_MODE_DIR_SHIFT;
            val |= pad.function << PMIC_GPIO_REG_MODE_FUNCTION_SHIFT;
            val |= u32::from(pad.out_value) & PMIC_GPIO_REG_MODE_VALUE_SHIFT;
            self.write(pad, PMIC_GPIO_REG_MODE_CTL, val)?;
        }
        let val = u32::from(pad.is_enabled) << PMIC_GPIO_REG_MASTER_EN_SHIFT;
        self.write(pad, PMIC_GPIO_REG_EN_CTL, val)
    }

    /// `pmic_gpio_config_set`.
    fn config_set(&self, pin: u32, configs: &[u64]) -> Result {
        let mut pads = self.pads.lock();
        let pad = pads.get_mut(pin as usize).ok_or(EINVAL)?;
        pad.is_enabled = true;
        for &config in configs {
            let arg = argument(config);
            match param(config) {
                PIN_CONFIG_DRIVE_PUSH_PULL => pad.buffer_type = PMIC_GPIO_OUT_BUF_CMOS,
                PIN_CONFIG_DRIVE_OPEN_DRAIN => {
                    if !pad.have_buffer {
                        return Err(EINVAL);
                    }
                    pad.buffer_type = PMIC_GPIO_OUT_BUF_OPEN_DRAIN_NMOS;
                }
                PIN_CONFIG_DRIVE_OPEN_SOURCE => {
                    if !pad.have_buffer {
                        return Err(EINVAL);
                    }
                    pad.buffer_type = PMIC_GPIO_OUT_BUF_OPEN_DRAIN_PMOS;
                }
                PIN_CONFIG_BIAS_DISABLE => pad.pullup = PMIC_GPIO_PULL_DISABLE,
                PIN_CONFIG_BIAS_PULL_UP => pad.pullup = PMIC_GPIO_PULL_UP_30,
                PIN_CONFIG_BIAS_PULL_DOWN => {
                    pad.pullup = if arg != 0 {
                        PMIC_GPIO_PULL_DOWN
                    } else {
                        PMIC_GPIO_PULL_DISABLE
                    };
                }
                PIN_CONFIG_BIAS_HIGH_IMPEDANCE => pad.is_enabled = false,
                PIN_CONFIG_POWER_SOURCE => {
                    if arg >= pad.num_sources {
                        return Err(EINVAL);
                    }
                    pad.power_source = arg;
                }
                PIN_CONFIG_INPUT_ENABLE => pad.input_enabled = arg != 0,
                PIN_CONFIG_OUTPUT_ENABLE => pad.output_enabled = arg != 0,
                PIN_CONFIG_LEVEL => {
                    pad.output_enabled = true;
                    pad.out_value = arg != 0;
                }
                PMIC_GPIO_CONF_PULL_UP => {
                    if arg > PMIC_GPIO_PULL_UP_1P5_30 {
                        return Err(EINVAL);
                    }
                    pad.pullup = arg;
                }
                PMIC_GPIO_CONF_STRENGTH => {
                    if arg > PMIC_GPIO_STRENGTH_LOW {
                        return Err(EINVAL);
                    }
                    pad.strength = match arg {
                        PMIC_GPIO_STRENGTH_HIGH => PMIC_GPIO_OUT_STRENGTH_HIGH,
                        PMIC_GPIO_STRENGTH_LOW => PMIC_GPIO_OUT_STRENGTH_LOW,
                        _ => arg,
                    };
                }
                PMIC_GPIO_CONF_ATEST => {
                    if !pad.lv_mv_type || arg > 4 {
                        return Err(EINVAL);
                    }
                    pad.atest = arg;
                }
                PMIC_GPIO_CONF_ANALOG_PASS => {
                    if !pad.lv_mv_type {
                        return Err(EINVAL);
                    }
                    pad.analog_pass = true;
                }
                PMIC_GPIO_CONF_DTEST_BUFFER => {
                    if arg > 4 {
                        return Err(EINVAL);
                    }
                    pad.dtest_buffer = arg;
                }
                _ => return Err(EINVAL),
            }
        }
        let pad = pad.clone();

        let val = pad.power_source << PMIC_GPIO_REG_VIN_SHIFT;
        self.write(&pad, PMIC_GPIO_REG_DIG_VIN_CTL, val)?;
        let val = pad.pullup << PMIC_GPIO_REG_PULL_SHIFT;
        self.write(&pad, PMIC_GPIO_REG_DIG_PULL_CTL, val)?;
        let mut val = pad.buffer_type << PMIC_GPIO_REG_OUT_TYPE_SHIFT;
        val |= pad.strength << PMIC_GPIO_REG_OUT_STRENGTH_SHIFT;
        self.write(&pad, PMIC_GPIO_REG_DIG_OUT_CTL, val)?;
        let val = if pad.dtest_buffer == 0 {
            0
        } else if pad.lv_mv_type {
            (pad.dtest_buffer - 1) | PMIC_GPIO_LV_MV_DIG_IN_DTEST_EN
        } else {
            1 << (pad.dtest_buffer - 1)
        };
        self.write(&pad, PMIC_GPIO_REG_DIG_IN_CTL, val)?;
        self.write_mode(&pad)
    }

    /// `pmic_gpio_populate`: read a pad's state from its registers.
    fn populate(&self, pad: &mut PmicGpioPad) -> Result {
        let type_ = self.read(pad, PMIC_GPIO_REG_TYPE)?;
        if type_ != PMIC_GPIO_TYPE {
            pr_err!(
                "{}: incorrect block type 0x{:x} at 0x{:x}\n",
                self.name,
                type_,
                pad.base
            );
            return Err(ENODEV);
        }
        let subtype = self.read(pad, PMIC_GPIO_REG_SUBTYPE)?;
        match subtype {
            PMIC_GPIO_SUBTYPE_GPIO_4CH => {
                pad.have_buffer = true;
                pad.num_sources = 4;
            }
            PMIC_GPIO_SUBTYPE_GPIOC_4CH => pad.num_sources = 4,
            PMIC_GPIO_SUBTYPE_GPIO_8CH => {
                pad.have_buffer = true;
                pad.num_sources = 8;
            }
            PMIC_GPIO_SUBTYPE_GPIOC_8CH => pad.num_sources = 8,
            PMIC_GPIO_SUBTYPE_GPIO_LV => {
                pad.num_sources = 1;
                pad.have_buffer = true;
                pad.lv_mv_type = true;
            }
            PMIC_GPIO_SUBTYPE_GPIO_MV
            | PMIC_GPIO_SUBTYPE_GPIO_LV_VIN2
            | PMIC_GPIO_SUBTYPE_GPIO_LV_VIN2_CLK => {
                pad.num_sources = 2;
                pad.have_buffer = true;
                pad.lv_mv_type = true;
            }
            PMIC_GPIO_SUBTYPE_GPIO_MV_VIN3 | PMIC_GPIO_SUBTYPE_GPIO_MV_VIN3_CLK => {
                pad.num_sources = 3;
                pad.have_buffer = true;
                pad.lv_mv_type = true;
            }
            _ => {
                pr_err!("{}: unknown GPIO type 0x{:x}\n", self.name, subtype);
                return Err(ENODEV);
            }
        }

        let dir = if pad.lv_mv_type {
            let val = self.read(pad, PMIC_GPIO_REG_LV_MV_DIG_OUT_SOURCE_CTL)?;
            pad.out_value = val & PMIC_GPIO_LV_MV_OUTPUT_INVERT != 0;
            pad.function = val & PMIC_GPIO_LV_MV_OUTPUT_SOURCE_SEL_MASK;
            let val = self.read(pad, PMIC_GPIO_REG_MODE_CTL)?;
            val & PMIC_GPIO_REG_LV_MV_MODE_DIR_MASK
        } else {
            let val = self.read(pad, PMIC_GPIO_REG_MODE_CTL)?;
            pad.out_value = val & PMIC_GPIO_REG_MODE_VALUE_SHIFT != 0;
            pad.function =
                (val >> PMIC_GPIO_REG_MODE_FUNCTION_SHIFT) & PMIC_GPIO_REG_MODE_FUNCTION_MASK;
            (val >> PMIC_GPIO_REG_MODE_DIR_SHIFT) & PMIC_GPIO_REG_MODE_DIR_MASK
        };
        match dir {
            PMIC_GPIO_MODE_DIGITAL_INPUT => {
                pad.input_enabled = true;
                pad.output_enabled = false;
            }
            PMIC_GPIO_MODE_DIGITAL_OUTPUT => {
                pad.input_enabled = false;
                pad.output_enabled = true;
            }
            PMIC_GPIO_MODE_DIGITAL_INPUT_OUTPUT => {
                pad.input_enabled = true;
                pad.output_enabled = true;
            }
            PMIC_GPIO_MODE_ANALOG_PASS_THRU => {
                if !pad.lv_mv_type {
                    return Err(ENODEV);
                }
                pad.analog_pass = true;
            }
            _ => {
                pr_err!("{}: unknown GPIO direction\n", self.name);
                return Err(ENODEV);
            }
        }

        let val = self.read(pad, PMIC_GPIO_REG_DIG_VIN_CTL)?;
        pad.power_source = (val >> PMIC_GPIO_REG_VIN_SHIFT) & PMIC_GPIO_REG_VIN_MASK;
        let val = self.read(pad, PMIC_GPIO_REG_DIG_PULL_CTL)?;
        pad.pullup = (val >> PMIC_GPIO_REG_PULL_SHIFT) & PMIC_GPIO_REG_PULL_MASK;
        let val = self.read(pad, PMIC_GPIO_REG_DIG_IN_CTL)?;
        pad.dtest_buffer = if pad.lv_mv_type && val & PMIC_GPIO_LV_MV_DIG_IN_DTEST_EN != 0 {
            (val & PMIC_GPIO_LV_MV_DIG_IN_DTEST_SEL_MASK) + 1
        } else if !pad.lv_mv_type {
            // ffs.
            if val == 0 {
                0
            } else {
                val.trailing_zeros() + 1
            }
        } else {
            0
        };
        let val = self.read(pad, PMIC_GPIO_REG_DIG_OUT_CTL)?;
        pad.strength = (val >> PMIC_GPIO_REG_OUT_STRENGTH_SHIFT) & PMIC_GPIO_REG_OUT_STRENGTH_MASK;
        pad.buffer_type = (val >> PMIC_GPIO_REG_OUT_TYPE_SHIFT) & PMIC_GPIO_REG_OUT_TYPE_MASK;
        if pad.lv_mv_type {
            let val = self.read(pad, PMIC_GPIO_REG_LV_MV_ANA_PASS_THRU_SEL)?;
            pad.atest = (val & PMIC_GPIO_LV_MV_ANA_MUX_SEL_MASK) + 1;
        }
        // Pin could be disabled with PIN_CONFIG_BIAS_HIGH_IMPEDANCE.
        pad.is_enabled = true;
        Ok(())
    }
}

impl PinctrlOps for PmicGpioState {
    // Every pin is a group.
    fn get_groups_count(&self) -> usize {
        self.npins as usize
    }

    fn get_group_name(&self, selector: usize) -> &str {
        PMIC_GPIO_GROUPS.get(selector).copied().unwrap_or("")
    }

    fn get_group_pins(&self, selector: usize) -> &[u32] {
        PMIC_GPIO_GROUP_PINS
            .get(selector..selector + 1)
            .unwrap_or(&[])
    }

    /// `pmic_gpio_set_mux`.
    fn set_mux(&self, function: usize, pin: usize) -> Result {
        let mut function = function as u32;
        if function > PMIC_GPIO_FUNC_INDEX_DTEST4 {
            pr_err!("function: {} is not defined\n", function);
            return Err(EINVAL);
        }
        let mut pads = self.pads.lock();
        let pad = pads.get_mut(pin).ok_or(EINVAL)?;
        // Non-LV/MV subtypes only support 2 special functions, offsetting
        // the dtestx function values by 2.
        if !pad.lv_mv_type {
            if function == PMIC_GPIO_FUNC_INDEX_FUNC3 || function == PMIC_GPIO_FUNC_INDEX_FUNC4 {
                pr_err!("LV/MV subtype doesn't have func3/func4\n");
                return Err(EINVAL);
            }
            if function >= PMIC_GPIO_FUNC_INDEX_DTEST1 {
                function -= PMIC_GPIO_FUNC_INDEX_DTEST1 - PMIC_GPIO_FUNC_INDEX_FUNC3;
            }
        }
        pad.function = function;
        let pad = pad.clone();
        self.write_mode(&pad)
    }

    /// `pmic_gpio_config_get`.
    fn pin_config_group_get(&self, pin: usize, config: u64) -> Result<u64> {
        let pads = self.pads.lock();
        let pad = pads.get(pin).ok_or(EINVAL)?;
        let param = param(config);
        let arg = match param {
            PIN_CONFIG_DRIVE_PUSH_PULL if pad.buffer_type == PMIC_GPIO_OUT_BUF_CMOS => 1,
            PIN_CONFIG_DRIVE_OPEN_DRAIN if pad.buffer_type == PMIC_GPIO_OUT_BUF_OPEN_DRAIN_NMOS => {
                1
            }
            PIN_CONFIG_DRIVE_OPEN_SOURCE
                if pad.buffer_type == PMIC_GPIO_OUT_BUF_OPEN_DRAIN_PMOS =>
            {
                1
            }
            PIN_CONFIG_BIAS_PULL_DOWN if pad.pullup == PMIC_GPIO_PULL_DOWN => 1,
            PIN_CONFIG_BIAS_DISABLE if pad.pullup == PMIC_GPIO_PULL_DISABLE => 1,
            PIN_CONFIG_BIAS_PULL_UP if pad.pullup == PMIC_GPIO_PULL_UP_30 => 1,
            PIN_CONFIG_BIAS_HIGH_IMPEDANCE if !pad.is_enabled => 1,
            PIN_CONFIG_POWER_SOURCE => pad.power_source,
            PIN_CONFIG_INPUT_ENABLE if pad.input_enabled => 1,
            PIN_CONFIG_OUTPUT_ENABLE => u32::from(pad.output_enabled),
            PIN_CONFIG_LEVEL => u32::from(pad.out_value),
            PMIC_GPIO_CONF_PULL_UP => pad.pullup,
            PMIC_GPIO_CONF_STRENGTH => match pad.strength {
                PMIC_GPIO_OUT_STRENGTH_HIGH => PMIC_GPIO_STRENGTH_HIGH,
                PMIC_GPIO_OUT_STRENGTH_LOW => PMIC_GPIO_STRENGTH_LOW,
                strength => strength,
            },
            PMIC_GPIO_CONF_ATEST => pad.atest,
            PMIC_GPIO_CONF_ANALOG_PASS => u32::from(pad.analog_pass),
            PMIC_GPIO_CONF_DTEST_BUFFER => pad.dtest_buffer,
            _ => return Err(EINVAL),
        };
        Ok(packed(param, arg))
    }

    fn pin_config_group_set(&self, pin: usize, configs: &[u64]) -> Result {
        self.config_set(pin as u32, configs)
    }

    fn pin_config_get(&self, pin: u32, config: u64) -> Result<u64> {
        self.pin_config_group_get(pin as usize, config)
    }

    fn pin_config_set(&self, pin: u32, configs: &[u64]) -> Result {
        self.config_set(pin, configs)
    }
}

impl GpioChipOps for PmicGpioState {
    /// `pmic_gpio_get_direction`.
    fn get_direction(&self, pin: u32) -> Result<Direction> {
        let pads = self.pads.lock();
        let pad = pads.get(pin as usize).ok_or(EINVAL)?;
        if !pad.is_enabled || pad.analog_pass || (!pad.input_enabled && !pad.output_enabled) {
            return Err(EINVAL);
        }
        // An open-drain or open-source pad keeps its input buffer enabled
        // while driving, so the output buffer is what tells the direction.
        Ok(if pad.output_enabled {
            Direction::Out
        } else {
            Direction::In
        })
    }

    /// `pmic_gpio_direction_input`.
    fn direction_input(&self, pin: u32) -> Result {
        self.config_set(
            pin,
            &[
                packed(PIN_CONFIG_OUTPUT_ENABLE, 0),
                packed(PIN_CONFIG_INPUT_ENABLE, 1),
            ],
        )
    }

    /// `pmic_gpio_direction_output`.
    fn direction_output(&self, pin: u32, val: bool) -> Result {
        let buffer_type = self
            .pads
            .lock()
            .get(pin as usize)
            .ok_or(EINVAL)?
            .buffer_type;
        // An open-drain or open-source pad only ever drives one rail, so
        // the line can still be sampled while the pad is an output. Keep
        // the input buffer enabled for those, so that get() reports what
        // is on the wire rather than the value last written, and disable
        // it for a CMOS pad, so that the pad ends up in DIGITAL_OUTPUT
        // rather than DIGITAL_INPUT_OUTPUT.
        self.config_set(
            pin,
            &[
                packed(
                    PIN_CONFIG_INPUT_ENABLE,
                    u32::from(buffer_type != PMIC_GPIO_OUT_BUF_CMOS),
                ),
                packed(PIN_CONFIG_LEVEL, u32::from(val)),
            ],
        )
    }

    /// `pmic_gpio_get`.
    fn get(&self, pin: u32) -> Result<bool> {
        let mut pads = self.pads.lock();
        let pad = pads.get_mut(pin as usize).ok_or(EINVAL)?;
        if !pad.is_enabled {
            return Err(EINVAL);
        }
        if pad.input_enabled {
            let ret = self.read(pad, PMIC_MPP_REG_RT_STS)?;
            pad.out_value = ret & PMIC_MPP_REG_RT_STS_VAL_MASK != 0;
        }
        Ok(pad.out_value)
    }

    /// `pmic_gpio_set`.
    fn set(&self, pin: u32, value: bool) -> Result {
        self.config_set(pin, &[packed(PIN_CONFIG_LEVEL, u32::from(value))])
    }

    /// The arbiter's interrupt for the pin's peripheral: what Linux's
    /// `pmic_gpio_child_to_parent_hwirq` and
    /// `pmic_gpio_populate_parent_fwspec` ask the arbiter for.
    fn to_irq(&self, pin: u32) -> Result<u32> {
        if pin >= self.npins {
            return Err(ENXIO);
        }
        let parent_hwirq = pin + u32::from(self.pid_base);
        // param[2] must be left as 0.
        let spec = [u32::from(self.usid), parent_hwirq, 0, domain::IRQ_TYPE_NONE];
        match domain::of_map(&self.irq_parent, &spec)? {
            Source::Virtual(virq) => Ok(virq),
            _ => Err(ENXIO),
        }
    }

    /// `pmic_gpio_of_xlate`: lines are numbered from 1.
    fn of_xlate(&self, args: &[u32]) -> Result<(u32, u32)> {
        let [pin, flags, ..] = args else {
            return Err(EINVAL);
        };
        let offset = pin.checked_sub(PMIC_GPIO_PHYSICAL_OFFSET).ok_or(EINVAL)?;
        Ok((offset, *flags))
    }
}

/// A bound chip: the GPIO chip goes before the pin controller.
struct PmicGpio {
    _gpio: gpio::Registration,
    _pinctrl: pinctrl::Registration,
}

/// `pmic_gpio_probe`.
fn pmic_gpio_probe(pdev: &platform::Device<Core<'_>>, npins: u32) -> Result<PmicGpio> {
    let dev = pdev.as_ref();
    let node = dev.fwnode().ok_or(ENODEV)?;
    let reg = node
        .property_read::<u32>(c"reg")
        .optional()
        .ok_or_else(|| {
            dev_err!(dev, "missing base address");
            EINVAL
        })?;
    let parent = dev.parent().ok_or(ENODEV)?;
    let map = regmap::dev_get_regmap(&*parent).ok_or(ENODEV)?;
    // The PMIC's slave ID: the first cell of its `reg`.
    let usid = parent
        .fwnode()
        .and_then(|parent| parent.node().cells("reg").next())
        .and_then(|usid| u8::try_from(usid).ok())
        .ok_or(ENODEV)?;
    if npins as usize > PMIC_GPIO_PINS.len() {
        return Err(EINVAL);
    }
    let irq_parent = domain::of_irq_find_parent(node).ok_or(ENXIO)?;

    let mut state = PmicGpioState {
        name: CString::try_from_fmt(fmt!("{}", dev.name()))?,
        map,
        usid,
        pid_base: (reg >> 8) as u8,
        npins,
        irq_parent,
        pads: Mutex::__new(Vec::new()),
    };
    let mut pads = Vec::new();
    for i in 0..npins {
        let mut pad = PmicGpioPad {
            base: reg + i * PMIC_GPIO_ADDRESS_RANGE,
            ..PmicGpioPad::default()
        };
        state.populate(&mut pad)?;
        pads.push(pad);
    }
    state.pads = Mutex::__new(pads);
    let state = Arc::new(state);

    let pctrldesc = PinctrlDesc {
        name: CString::try_from_fmt(fmt!("{}", dev.name()))?,
        pins: &PMIC_GPIO_PINS[..npins as usize],
        functions: &PMIC_GPIO_FUNCTIONS,
        strict: false,
        dt_map_type: MapType::ConfigsGroup,
        custom_params: &PMIC_GPIO_BINDINGS,
    };
    let pinctrl = pinctrl::register(node, pctrldesc, state.clone())?;

    let chip = GpioChip {
        label: CString::try_from_fmt(fmt!("{}", dev.name()))?,
        ngpio: npins,
        node: node.clone(),
        invalid: Vec::new(),
    };
    let gpio = gpio::add(chip, state).inspect_err(|_| {
        dev_err!(dev, "can't add gpio chip\n");
    })?;
    // Older device trees have no gpio-ranges: the lines are the pins.
    if !node.property_present(c"gpio-ranges") {
        gpio.add_pin_range(node, 0, 0, npins);
    }
    Ok(PmicGpio {
        _gpio: gpio,
        _pinctrl: pinctrl,
    })
}

kernel::of_device_table!(
    PMIC_GPIO_OF_MATCH,
    u32,
    [
        (of::DeviceId::new(c"qcom,pm2250-gpio"), 10),
        // pm660 has 13 GPIOs with holes on 1, 5, 6, 7, 8 and 10.
        (of::DeviceId::new(c"qcom,pm660-gpio"), 13),
        // pm660l has 12 GPIOs with holes on 1, 2, 10, 11 and 12.
        (of::DeviceId::new(c"qcom,pm660l-gpio"), 12),
        (of::DeviceId::new(c"qcom,pm6125-gpio"), 9),
        (of::DeviceId::new(c"qcom,pm6150-gpio"), 10),
        (of::DeviceId::new(c"qcom,pm6150l-gpio"), 12),
        (of::DeviceId::new(c"qcom,pm6350-gpio"), 9),
        (of::DeviceId::new(c"qcom,pm6450-gpio"), 9),
        (of::DeviceId::new(c"qcom,pm7250b-gpio"), 12),
        (of::DeviceId::new(c"qcom,pm7325-gpio"), 10),
        (of::DeviceId::new(c"qcom,pm7550-gpio"), 12),
        (of::DeviceId::new(c"qcom,pm7550ba-gpio"), 8),
        (of::DeviceId::new(c"qcom,pm8005-gpio"), 4),
        (of::DeviceId::new(c"qcom,pm8010-gpio"), 2),
        (of::DeviceId::new(c"qcom,pm8019-gpio"), 6),
        // pm8150 has 10 GPIOs with holes on 2, 5, 7 and 8.
        (of::DeviceId::new(c"qcom,pm8150-gpio"), 10),
        (of::DeviceId::new(c"qcom,pmc8180-gpio"), 10),
        // pm8150b has 12 GPIOs with holes on 3, r and 7.
        (of::DeviceId::new(c"qcom,pm8150b-gpio"), 12),
        // pm8150l has 12 GPIOs with holes on 7.
        (of::DeviceId::new(c"qcom,pm8150l-gpio"), 12),
        (of::DeviceId::new(c"qcom,pmc8180c-gpio"), 12),
        (of::DeviceId::new(c"qcom,pm8226-gpio"), 8),
        (of::DeviceId::new(c"qcom,pm8350-gpio"), 10),
        (of::DeviceId::new(c"qcom,pm8350b-gpio"), 8),
        (of::DeviceId::new(c"qcom,pm8350c-gpio"), 9),
        (of::DeviceId::new(c"qcom,pm8450-gpio"), 4),
        (of::DeviceId::new(c"qcom,pm8550-gpio"), 12),
        (of::DeviceId::new(c"qcom,pm8550b-gpio"), 12),
        (of::DeviceId::new(c"qcom,pm8550ve-gpio"), 8),
        (of::DeviceId::new(c"qcom,pm8550vs-gpio"), 6),
        (of::DeviceId::new(c"qcom,pm8916-gpio"), 4),
        // pm8937 has 8 GPIOs with holes on 3, 4 and 6.
        (of::DeviceId::new(c"qcom,pm8937-gpio"), 8),
        (of::DeviceId::new(c"qcom,pm8941-gpio"), 36),
        // pm8950 has 8 GPIOs with holes on 3.
        (of::DeviceId::new(c"qcom,pm8950-gpio"), 8),
        // pm8953 has 8 GPIOs with holes on 3 and 6.
        (of::DeviceId::new(c"qcom,pm8953-gpio"), 8),
        (of::DeviceId::new(c"qcom,pm8994-gpio"), 22),
        (of::DeviceId::new(c"qcom,pm8998-gpio"), 26),
        (of::DeviceId::new(c"qcom,pma8084-gpio"), 22),
        (of::DeviceId::new(c"qcom,pmc8380-gpio"), 10),
        (of::DeviceId::new(c"qcom,pmcx0102-gpio"), 14),
        (of::DeviceId::new(c"qcom,pmd8028-gpio"), 4),
        (of::DeviceId::new(c"qcom,pmg1110-gpio"), 4),
        (of::DeviceId::new(c"qcom,pmh0101-gpio"), 18),
        (of::DeviceId::new(c"qcom,pmh0104-gpio"), 8),
        (of::DeviceId::new(c"qcom,pmh0110-gpio"), 14),
        (of::DeviceId::new(c"qcom,pmi632-gpio"), 8),
        (of::DeviceId::new(c"qcom,pmi8950-gpio"), 2),
        (of::DeviceId::new(c"qcom,pmi8994-gpio"), 10),
        (of::DeviceId::new(c"qcom,pmi8998-gpio"), 14),
        (of::DeviceId::new(c"qcom,pmih0108-gpio"), 18),
        (of::DeviceId::new(c"qcom,pmiv0104-gpio"), 10),
        (of::DeviceId::new(c"qcom,pmk8350-gpio"), 4),
        (of::DeviceId::new(c"qcom,pmk8550-gpio"), 6),
        (of::DeviceId::new(c"qcom,pmk8850-gpio"), 8),
        (of::DeviceId::new(c"qcom,pmm8155au-gpio"), 10),
        (of::DeviceId::new(c"qcom,pmm8654au-gpio"), 12),
        // pmp8074 has 12 GPIOs with holes on 1 and 12.
        (of::DeviceId::new(c"qcom,pmp8074-gpio"), 12),
        (of::DeviceId::new(c"qcom,pmr735a-gpio"), 4),
        (of::DeviceId::new(c"qcom,pmr735b-gpio"), 4),
        (of::DeviceId::new(c"qcom,pmr735d-gpio"), 2),
        // pms405 has 12 GPIOs with holes on 1, 9, and 10.
        (of::DeviceId::new(c"qcom,pms405-gpio"), 12),
        // pmx55 has 11 GPIOs with holes on 3, 7, 10, 11.
        (of::DeviceId::new(c"qcom,pmx55-gpio"), 11),
        (of::DeviceId::new(c"qcom,pmx65-gpio"), 16),
        (of::DeviceId::new(c"qcom,pmx75-gpio"), 16),
        (of::DeviceId::new(c"qcom,pmxr2230-gpio"), 12),
    ]
);

struct PmicGpioDriver;

impl platform::Driver for PmicGpioDriver {
    type IdInfo = u32;
    type Data<'bound> = PmicGpio;
    const OF_ID_TABLE: Option<of::IdTable<u32>> = Some(&PMIC_GPIO_OF_MATCH);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        info: Option<&'bound u32>,
    ) -> impl PinInit<PmicGpio, Error> + 'bound {
        pmic_gpio_probe(pdev, info.copied().ok_or(EINVAL)?)
    }
}

kernel::module_platform_driver! {
    type: PmicGpioDriver,
    name: "qcom-spmi-gpio",
    authors: ["Ivan T. Ivanov <iivanov@mm-sol.com>"],
    description: "Qualcomm SPMI PMIC GPIO pin control driver",
    license: "GPL v2",
}
