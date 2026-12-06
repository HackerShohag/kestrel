// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2013, Sony Mobile Communications AB.
// Copyright (c) 2013, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/pinctrl/qcom/pinctrl-msm.c and
// pinctrl-msm.h (GPL-2.0), onto kestrel-rfl.

//! The Qualcomm Top Level Mode Multiplexer (TLMM): the chip's GPIO pins,
//! their mux functions and configuration, and their interrupts.
//!
//! Each pin group (one pin per GPIO, plus SD card and UFS pads) has a
//! control register (mux, bias, drive strength, output enable), an I/O
//! register (in and out levels) and interrupt configuration and status
//! registers. All GPIO interrupts arrive on one summary interrupt of the
//! GIC, whose handler finds the pending ones.
//!
//! Differences from Linux: GPIOs that can wake the system through the
//! PDC (`wakeup-parent`) are handled through the summary interrupt like
//! the others, as Linux does without a PDC driver; the PS_HOLD restart
//! handler is not registered (Kestrel has no restart handler chain yet);
//! muxing a pin with a requested interrupt away from GPIO masks the
//! interrupt (Linux disables it), and muxing it back unmasks it.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use kernel::device::Core;
use kernel::device::property::FwNode;
use kernel::gpio::{self, Direction, GpioChip, GpioChipOps, GpioDevice};
use kernel::irq::domain::{
    self, IRQ_TYPE_EDGE_BOTH, IRQ_TYPE_EDGE_FALLING, IRQ_TYPE_EDGE_RISING, IRQ_TYPE_LEVEL_HIGH,
    IRQ_TYPE_LEVEL_LOW, IrqChip, IrqDomain, Xlate,
};
use kernel::irq::{self, IrqReturn};
use kernel::pinctrl::pinconf_generic::*;
use kernel::pinctrl::{self, MapType, PinDesc, PinFunction, PinctrlDesc, PinctrlOps};
use kernel::platform;
use kernel::prelude::*;
use kernel::regmap::Regmap;
use kernel::sync::SpinLock;

const MAX_NR_GPIO: u32 = 300;

const IRQ_TYPE_LEVEL_MASK: u32 = IRQ_TYPE_LEVEL_LOW | IRQ_TYPE_LEVEL_HIGH;

/// A Qualcomm pin group, Linux's `struct msm_pingroup`: its pins, the
/// functions it can be muxed to (indices into the controller's
/// functions, in register order) and where its registers and bits are.
/// A bit that does not exist is 31, as Linux's 5-bit fields hold -1.
pub struct MsmPingroup {
    pub name: &'static str,
    pub pins: &'static [u32],
    pub funcs: &'static [u16],
    pub ctl_reg: u32,
    pub io_reg: u32,
    pub intr_cfg_reg: u32,
    pub intr_status_reg: u32,
    pub intr_target_reg: u32,
    pub mux_bit: u8,
    pub pull_bit: u8,
    pub drv_bit: u8,
    pub i2c_pull_bit: u8,
    pub od_bit: u8,
    pub egpio_enable: u8,
    pub egpio_present: u8,
    pub oe_bit: u8,
    pub in_bit: u8,
    pub out_bit: u8,
    pub intr_enable_bit: u8,
    pub intr_status_bit: u8,
    pub intr_ack_high: bool,
    pub intr_wakeup_present_bit: u8,
    pub intr_wakeup_enable_bit: u8,
    pub intr_target_bit: u8,
    pub intr_target_width: u8,
    pub intr_target_kpss_val: u8,
    pub intr_raw_status_bit: u8,
    pub intr_polarity_bit: u8,
    pub intr_detection_bit: u8,
    pub intr_detection_width: u8,
}

/// A SoC's TLMM, Linux's `struct msm_pinctrl_soc_data`.
pub struct MsmPinctrlSocData {
    pub pins: &'static [PinDesc],
    pub functions: &'static [PinFunction],
    pub groups: &'static [MsmPingroup],
    /// How many groups are GPIOs.
    pub ngpios: u32,
    pub pull_no_keeper: bool,
    /// GPIOs the driver knows are reserved (Linux's `reserved_gpios`).
    pub reserved_gpios: &'static [u32],
    pub gpio_func: u32,
    pub egpio_func: u32,
}

const fn bit(n: u8) -> u32 {
    if n >= 32 { 0 } else { 1 << n }
}

/// What changes, under Linux's `pctrl->lock`.
struct MsmState {
    dual_edge_irqs: Vec<bool>,
    enabled_irqs: Vec<bool>,
    disabled_for_mux: Vec<bool>,
    ever_gpio: Vec<bool>,
    /// The trigger each interrupt was set to (Linux keeps it in the
    /// interrupt's data).
    trigger: Vec<u32>,
    /// Interrupts that are requested.
    requested: Vec<bool>,
}

/// The state of a TLMM, Linux's `struct msm_pinctrl`.
pub struct MsmPinctrl {
    soc: &'static MsmPinctrlSocData,
    regmap: Regmap,
    /// Lines a driver or the device tree reserves, never touched.
    valid: Vec<bool>,
    lock: SpinLock<MsmState>,
    /// The interrupt domain and the GPIO chip, which hold the controller
    /// as their operations: weak, or neither would ever be freed.
    domain: SpinLock<Option<Weak<IrqDomain>>>,
    gdev: SpinLock<Option<Weak<GpioDevice>>>,
}

impl MsmPinctrl {
    fn domain(&self) -> Option<Arc<IrqDomain>> {
        self.domain.lock().as_ref().and_then(Weak::upgrade)
    }

    fn gdev(&self) -> Option<Arc<GpioDevice>> {
        self.gdev.lock().as_ref().and_then(Weak::upgrade)
    }

    fn group(&self, group: u32) -> &'static MsmPingroup {
        &self.soc.groups[group as usize]
    }

    fn readl(&self, reg: u32) -> u32 {
        self.regmap.read(reg).unwrap_or(0)
    }

    fn writel(&self, value: u32, reg: u32) {
        let _ = self.regmap.write(reg, value);
    }

    fn intr_target_reg(g: &MsmPingroup) -> u32 {
        if g.intr_target_reg != 0 {
            g.intr_target_reg
        } else {
            g.intr_cfg_reg
        }
    }

    fn ack_intr_status(&self, g: &MsmPingroup) {
        let val = if g.intr_ack_high {
            bit(g.intr_status_bit)
        } else {
            0
        };
        self.writel(val, g.intr_status_reg);
    }

    /// `gpiochip_line_is_valid`; groups past the GPIOs are pads, always
    /// valid.
    fn line_is_valid(&self, offset: u32) -> bool {
        self.valid.get(offset as usize).copied().unwrap_or(true)
    }

    /// `msm_pinmux_set_mux`.
    fn set_mux_locked(&self, function: usize, group: usize) -> Result {
        let g = self.group(group as u32);
        let Some(i) = g.funcs.iter().position(|&f| f as usize == function) else {
            pr_warn!(
                "msm pinctrl: function {} not in group {}\n",
                function,
                g.name
            );
            return Err(EINVAL);
        };
        let i = i as u32;
        let order = g.funcs.len().next_power_of_two().trailing_zeros();
        let mask = ((1u32 << order) - 1) << g.mux_bit;
        let gpio_func = self.soc.gpio_func;
        let egpio_func = self.soc.egpio_func;

        // If a GPIO interrupt is requested on this pin, the detection
        // logic still sees the pin twiddle when muxed away: mask it while
        // the pin is not a GPIO.
        let has_irq = (group as u32) < self.soc.ngpios && self.lock.lock().requested[group];
        if has_irq && i != gpio_func {
            let first = !core::mem::replace(&mut self.lock.lock().disabled_for_mux[group], true);
            if first {
                self.irq_mask(group as u32);
            }
        }

        {
            let mut state = self.lock.lock();
            let mut val = self.readl(g.ctl_reg);

            // If this is the first time muxing to GPIO and the direction
            // is output, make sure that we're not going to be glitching
            // the pin by reading the current state of the pin and
            // setting it as the output.
            if i == gpio_func
                && val & bit(g.oe_bit) != 0
                && (group as u32) < self.soc.ngpios
                && !core::mem::replace(&mut state.ever_gpio[group], true)
            {
                let io_val = self.readl(g.io_reg);
                if io_val & bit(g.in_bit) != 0 {
                    if io_val & bit(g.out_bit) == 0 {
                        self.writel(io_val | bit(g.out_bit), g.io_reg);
                    }
                } else if io_val & bit(g.out_bit) != 0 {
                    self.writel(io_val & !bit(g.out_bit), g.io_reg);
                }
            }

            if egpio_func != 0 && i == egpio_func {
                if val & bit(g.egpio_present) != 0 {
                    val &= !bit(g.egpio_enable);
                }
            } else {
                val &= !mask;
                val |= i << g.mux_bit;
                // Claim ownership of pin if egpio capable.
                if egpio_func != 0 && val & bit(g.egpio_present) != 0 {
                    val |= bit(g.egpio_enable);
                }
            }
            self.writel(val, g.ctl_reg);
        }

        if has_irq && i == gpio_func {
            let was = core::mem::replace(&mut self.lock.lock().disabled_for_mux[group], false);
            if was {
                // Clear interrupts detected while not GPIO since we only
                // masked things.
                self.ack_intr_status(g);
                self.irq_unmask(group as u32);
            }
        }
        Ok(())
    }

    /// `msm_pinmux_request_gpio`.
    fn request_gpio(&self, offset: u32) -> Result {
        let g = self.group(offset);
        // No funcs? Probably ACPI so can't do anything here.
        if g.funcs.is_empty() {
            return Ok(());
        }
        self.set_mux_locked(
            g.funcs[self.soc.gpio_func as usize] as usize,
            offset as usize,
        )
    }

    /// `msm_config_reg`: where parameter `param` lives.
    fn config_reg(g: &MsmPingroup, param: u32) -> Result<(u32, u32)> {
        Ok(match param {
            PIN_CONFIG_BIAS_DISABLE
            | PIN_CONFIG_BIAS_PULL_DOWN
            | PIN_CONFIG_BIAS_BUS_HOLD
            | PIN_CONFIG_BIAS_PULL_UP => {
                let mut mask = 3;
                if g.i2c_pull_bit != 0 {
                    mask |= bit(g.i2c_pull_bit) >> g.pull_bit;
                }
                (mask, g.pull_bit as u32)
            }
            PIN_CONFIG_DRIVE_OPEN_DRAIN => (1, g.od_bit as u32),
            PIN_CONFIG_DRIVE_STRENGTH => (7, g.drv_bit as u32),
            PIN_CONFIG_LEVEL | PIN_CONFIG_INPUT_ENABLE | PIN_CONFIG_OUTPUT_ENABLE => {
                (1, g.oe_bit as u32)
            }
            _ => return Err(ENOTSUPP),
        })
    }

    /// `msm_gpio_update_dual_edge_pos`: flip the polarity until the next
    /// edge of a both-edges interrupt will be caught.
    fn update_dual_edge_pos(&self, g: &MsmPingroup) {
        let mut val = 0;
        let mut val2 = 0;
        for _ in 0..=100 {
            val = self.readl(g.io_reg) & bit(g.in_bit);
            let pol = self.readl(g.intr_cfg_reg) ^ bit(g.intr_polarity_bit);
            self.writel(pol, g.intr_cfg_reg);
            val2 = self.readl(g.io_reg) & bit(g.in_bit);
            let intstat = self.readl(g.intr_status_reg);
            if intstat != 0 || val == val2 {
                return;
            }
        }
        pr_err!(
            "dual-edge irq failed to stabilize, {:#08x} != {:#08x}\n",
            val,
            val2
        );
    }
}

const MSM_NO_PULL: u32 = 0;
const MSM_PULL_DOWN: u32 = 1;
const MSM_KEEPER: u32 = 2;
const MSM_PULL_UP_NO_KEEPER: u32 = 2;
const MSM_PULL_UP: u32 = 3;
const MSM_I2C_STRONG_PULL_UP: u32 = 2200;

fn msm_regval_to_drive(val: u32) -> u32 {
    (val + 1) * 2
}

impl PinctrlOps for MsmPinctrl {
    fn get_groups_count(&self) -> usize {
        self.soc.groups.len()
    }

    fn get_group_name(&self, selector: usize) -> &str {
        self.soc.groups[selector].name
    }

    fn get_group_pins(&self, selector: usize) -> &[u32] {
        self.soc.groups[selector].pins
    }

    fn request(&self, pin: u32) -> Result {
        if self.line_is_valid(pin) {
            Ok(())
        } else {
            Err(EINVAL)
        }
    }

    fn set_mux(&self, function: usize, group: usize) -> Result {
        self.set_mux_locked(function, group)
    }

    fn gpio_request_enable(&self, pin: u32) -> Result {
        self.request_gpio(pin)
    }

    fn pin_config_group_get(&self, group: usize, config: u64) -> Result<u64> {
        // Pin information can only be requested from valid pin groups.
        if !self.line_is_valid(group as u32) {
            return Err(EINVAL);
        }
        let g = &self.soc.groups[group];
        let param = param(config);
        let (mask, shift) = Self::config_reg(g, param)?;
        let val = self.readl(g.ctl_reg);
        let mut arg = (val >> shift) & mask;

        // Convert register value to pinconf value.
        match param {
            PIN_CONFIG_BIAS_DISABLE => {
                if arg != MSM_NO_PULL {
                    return Err(EINVAL);
                }
                arg = 1;
            }
            PIN_CONFIG_BIAS_PULL_DOWN => {
                if arg != MSM_PULL_DOWN {
                    return Err(EINVAL);
                }
                arg = 1;
            }
            PIN_CONFIG_BIAS_BUS_HOLD => {
                if self.soc.pull_no_keeper {
                    return Err(ENOTSUPP);
                }
                if arg != MSM_KEEPER {
                    return Err(EINVAL);
                }
                arg = 1;
            }
            PIN_CONFIG_BIAS_PULL_UP => {
                arg = if self.soc.pull_no_keeper {
                    u32::from(arg == MSM_PULL_UP_NO_KEEPER)
                } else if g.i2c_pull_bit != 0 && arg & bit(g.i2c_pull_bit) != 0 {
                    MSM_I2C_STRONG_PULL_UP
                } else {
                    u32::from(arg == MSM_PULL_UP)
                };
                if arg == 0 {
                    return Err(EINVAL);
                }
            }
            PIN_CONFIG_DRIVE_OPEN_DRAIN => {
                // Pin is not open-drain.
                if arg == 0 {
                    return Err(EINVAL);
                }
                arg = 1;
            }
            PIN_CONFIG_DRIVE_STRENGTH => arg = msm_regval_to_drive(arg),
            PIN_CONFIG_LEVEL => {
                // Pin is not output.
                if arg == 0 {
                    return Err(EINVAL);
                }
                arg = u32::from(self.readl(g.io_reg) & bit(g.in_bit) != 0);
            }
            PIN_CONFIG_OUTPUT_ENABLE => {
                if arg == 0 {
                    return Err(EINVAL);
                }
            }
            _ => return Err(ENOTSUPP),
        }
        Ok(packed(param, arg))
    }

    fn pin_config_group_set(&self, group: usize, configs: &[u64]) -> Result {
        let g = &self.soc.groups[group];
        for &config in configs {
            let param = param(config);
            let mut arg = argument(config);
            let (mask, shift) = Self::config_reg(g, param)?;

            // Convert pinconf values to register values.
            arg = match param {
                PIN_CONFIG_BIAS_DISABLE => MSM_NO_PULL,
                PIN_CONFIG_BIAS_PULL_DOWN => MSM_PULL_DOWN,
                PIN_CONFIG_BIAS_BUS_HOLD => {
                    if self.soc.pull_no_keeper {
                        return Err(ENOTSUPP);
                    }
                    MSM_KEEPER
                }
                PIN_CONFIG_BIAS_PULL_UP => {
                    if self.soc.pull_no_keeper {
                        MSM_PULL_UP_NO_KEEPER
                    } else if g.i2c_pull_bit != 0 && arg == MSM_I2C_STRONG_PULL_UP {
                        bit(g.i2c_pull_bit) | MSM_PULL_UP
                    } else {
                        MSM_PULL_UP
                    }
                }
                PIN_CONFIG_DRIVE_OPEN_DRAIN => 1,
                PIN_CONFIG_DRIVE_STRENGTH => {
                    // Check for invalid values.
                    if !(2..=16).contains(&arg) || !arg.is_multiple_of(2) {
                        u32::MAX
                    } else {
                        (arg / 2) - 1
                    }
                }
                PIN_CONFIG_LEVEL => {
                    // Set output value.
                    let _state = self.lock.lock();
                    let mut val = self.readl(g.io_reg);
                    if arg != 0 {
                        val |= bit(g.out_bit);
                    } else {
                        val &= !bit(g.out_bit);
                    }
                    self.writel(val, g.io_reg);
                    // Enable output.
                    1
                }
                // TLMM has no input buffer to enable; for historical
                // reasons (old device trees) both input-enable and
                // input-disable clear the output enable, as in Linux.
                PIN_CONFIG_INPUT_ENABLE => 0,
                PIN_CONFIG_OUTPUT_ENABLE => u32::from(arg != 0),
                _ => {
                    pr_err!("msm pinctrl: unsupported config parameter: {:x}\n", param);
                    return Err(EINVAL);
                }
            };

            // Range-check user-supplied value.
            if arg & !mask != 0 {
                pr_err!("msm pinctrl: config {:x}: {:x} is invalid\n", param, arg);
                return Err(EINVAL);
            }

            let _state = self.lock.lock();
            let mut val = self.readl(g.ctl_reg);
            val &= !(mask << shift);
            val |= arg << shift;
            self.writel(val, g.ctl_reg);
        }
        Ok(())
    }
}

impl GpioChipOps for MsmPinctrl {
    fn get_direction(&self, offset: u32) -> Result<Direction> {
        let g = self.group(offset);
        let val = self.readl(g.ctl_reg);
        Ok(if val & bit(g.oe_bit) != 0 {
            Direction::Out
        } else {
            Direction::In
        })
    }

    fn direction_input(&self, offset: u32) -> Result {
        let g = self.group(offset);
        let _state = self.lock.lock();
        let val = self.readl(g.ctl_reg) & !bit(g.oe_bit);
        self.writel(val, g.ctl_reg);
        Ok(())
    }

    fn direction_output(&self, offset: u32, value: bool) -> Result {
        let g = self.group(offset);
        let _state = self.lock.lock();
        let mut val = self.readl(g.io_reg);
        if value {
            val |= bit(g.out_bit);
        } else {
            val &= !bit(g.out_bit);
        }
        self.writel(val, g.io_reg);
        let val = self.readl(g.ctl_reg) | bit(g.oe_bit);
        self.writel(val, g.ctl_reg);
        Ok(())
    }

    fn get(&self, offset: u32) -> Result<bool> {
        let g = self.group(offset);
        Ok(self.readl(g.io_reg) & bit(g.in_bit) != 0)
    }

    fn set(&self, offset: u32, value: bool) -> Result {
        let g = self.group(offset);
        let _state = self.lock.lock();
        let mut val = self.readl(g.io_reg);
        if value {
            val |= bit(g.out_bit);
        } else {
            val &= !bit(g.out_bit);
        }
        self.writel(val, g.io_reg);
        Ok(())
    }

    fn to_irq(&self, offset: u32) -> Result<u32> {
        if !self.line_is_valid(offset) || offset >= self.soc.ngpios {
            return Err(ENXIO);
        }
        let domain = self.domain().ok_or(ENXIO)?;
        domain.create_mapping(offset, domain::IRQ_TYPE_NONE)
    }
}

impl IrqChip for MsmPinctrl {
    fn irq_mask(&self, hwirq: u32) {
        let g = self.group(hwirq);
        let mut state = self.lock.lock();
        let mut val = self.readl(g.intr_cfg_reg);
        // Two bits control interrupt forwarding to the CPU. RAW_STATUS_EN
        // latches the sensed level or edge into the status register;
        // ENABLE asserts the summary interrupt for a latched status.
        // Toggling RAW_STATUS_EN can latch a spurious edge, so it stays
        // set for edge interrupts, which then latch while masked. For
        // level interrupts it is cleared while masked, or the level
        // still on the line latches again after the ack.
        if state.trigger[hwirq as usize] & IRQ_TYPE_LEVEL_MASK != 0 {
            val &= !bit(g.intr_raw_status_bit);
        }
        val &= !bit(g.intr_enable_bit);
        self.writel(val, g.intr_cfg_reg);
        state.enabled_irqs[hwirq as usize] = false;
    }

    fn irq_unmask(&self, hwirq: u32) {
        let g = self.group(hwirq);
        let mut state = self.lock.lock();
        let val = self.readl(g.intr_cfg_reg) | bit(g.intr_raw_status_bit) | bit(g.intr_enable_bit);
        self.writel(val, g.intr_cfg_reg);
        state.enabled_irqs[hwirq as usize] = true;
    }

    fn irq_ack(&self, hwirq: u32) {
        let g = self.group(hwirq);
        let state = self.lock.lock();
        self.ack_intr_status(g);
        if state.dual_edge_irqs[hwirq as usize] {
            self.update_dual_edge_pos(g);
        }
    }

    fn irq_set_type(&self, hwirq: u32, flow_type: u32) -> Result {
        let g = self.group(hwirq);
        let mut state = self.lock.lock();

        // For hw without possibility of detecting both edges.
        state.dual_edge_irqs[hwirq as usize] =
            g.intr_detection_width == 1 && flow_type == IRQ_TYPE_EDGE_BOTH;

        // Route interrupts to application cpu.
        let intr_target_mask = if g.intr_target_width != 0 {
            (1u32 << g.intr_target_width) - 1
        } else {
            0x7
        };
        let target_reg = Self::intr_target_reg(g);
        let mut val = self.readl(target_reg);
        val &= !(intr_target_mask << g.intr_target_bit);
        val |= u32::from(g.intr_target_kpss_val) << g.intr_target_bit;
        self.writel(val, target_reg);

        // Update configuration for gpio. RAW_STATUS_EN is left on for all
        // gpio irqs. Due to the internal circuitry of TLMM, toggling the
        // RAW_STATUS could cause the INTR_STATUS to be set for EDGE
        // interrupts.
        let oldval = self.readl(g.intr_cfg_reg);
        let mut val = oldval | bit(g.intr_raw_status_bit);
        match g.intr_detection_width {
            2 => {
                val &= !(3 << g.intr_detection_bit);
                val &= !(1 << g.intr_polarity_bit);
                match flow_type {
                    IRQ_TYPE_EDGE_RISING => {
                        val |= 1 << g.intr_detection_bit;
                        val |= bit(g.intr_polarity_bit);
                    }
                    IRQ_TYPE_EDGE_FALLING => {
                        val |= 2 << g.intr_detection_bit;
                        val |= bit(g.intr_polarity_bit);
                    }
                    IRQ_TYPE_EDGE_BOTH => {
                        val |= 3 << g.intr_detection_bit;
                        val |= bit(g.intr_polarity_bit);
                    }
                    IRQ_TYPE_LEVEL_HIGH => val |= bit(g.intr_polarity_bit),
                    _ => {}
                }
            }
            1 => {
                val &= !(1 << g.intr_detection_bit);
                val &= !(1 << g.intr_polarity_bit);
                match flow_type {
                    IRQ_TYPE_EDGE_RISING => {
                        val |= bit(g.intr_detection_bit);
                        val |= bit(g.intr_polarity_bit);
                    }
                    IRQ_TYPE_EDGE_FALLING => val |= bit(g.intr_detection_bit),
                    IRQ_TYPE_EDGE_BOTH => {
                        val |= bit(g.intr_detection_bit);
                        val |= bit(g.intr_polarity_bit);
                    }
                    IRQ_TYPE_LEVEL_HIGH => val |= bit(g.intr_polarity_bit),
                    _ => {}
                }
            }
            _ => return Err(EINVAL),
        }
        self.writel(val, g.intr_cfg_reg);

        // The first time we set RAW_STATUS_EN it could trigger an
        // interrupt. Clear the interrupt. When changing the interrupt
        // type, we could also still have a non-matching interrupt latched,
        // so clear whenever making changes to the interrupt configuration.
        if val != oldval {
            self.ack_intr_status(g);
        }
        if state.dual_edge_irqs[hwirq as usize] {
            self.update_dual_edge_pos(g);
        }
        state.trigger[hwirq as usize] = flow_type;
        Ok(())
    }

    fn irq_request_resources(&self, hwirq: u32) -> Result {
        // gpiochip_irq_map refuses lines that are not valid.
        if !self.line_is_valid(hwirq) || hwirq >= self.soc.ngpios {
            return Err(ENXIO);
        }
        self.request_gpio(hwirq)?;
        self.direction_input(hwirq)?;
        let gdev = self.gdev().ok_or(ENODEV)?;
        if gdev.lock_as_irq(hwirq).is_err() {
            pr_err!("msm pinctrl: unable to lock HW IRQ {} for IRQ\n", hwirq);
            return Err(EINVAL);
        }
        let g = self.group(hwirq);
        // The wakeup_enable bit is needed for the interrupt event to reach
        // the PDC/MPM where present.
        if g.intr_wakeup_present_bit != 0 {
            let _state = self.lock.lock();
            let intr_cfg = self.readl(g.intr_cfg_reg);
            if intr_cfg & bit(g.intr_wakeup_present_bit) != 0 {
                self.writel(intr_cfg | bit(g.intr_wakeup_enable_bit), g.intr_cfg_reg);
            }
        }
        self.lock.lock().requested[hwirq as usize] = true;
        Ok(())
    }

    fn irq_release_resources(&self, hwirq: u32) {
        let g = self.group(hwirq);
        if g.intr_wakeup_present_bit != 0 {
            let _state = self.lock.lock();
            let intr_cfg = self.readl(g.intr_cfg_reg);
            if intr_cfg & bit(g.intr_wakeup_present_bit) != 0 {
                self.writel(intr_cfg & !bit(g.intr_wakeup_enable_bit), g.intr_cfg_reg);
            }
        }
        if let Some(gdev) = self.gdev() {
            gdev.unlock_as_irq(hwirq);
        }
        let mut state = self.lock.lock();
        state.requested[hwirq as usize] = false;
        state.disabled_for_mux[hwirq as usize] = false;
    }
}

/// The summary interrupt, Linux's `msm_gpio_irq_handler`.
pub struct Summary(Arc<MsmPinctrl>);

impl irq::Handler for Summary {
    fn handle(&self) -> IrqReturn {
        let pctrl = &self.0;
        let Some(domain) = pctrl.domain() else {
            return IrqReturn::None;
        };
        // Each pin has its own status register: read only the enabled.
        let enabled: Vec<u32> = {
            let state = pctrl.lock.lock();
            (0..pctrl.soc.ngpios)
                .filter(|&i| state.enabled_irqs[i as usize])
                .collect()
        };
        let mut handled = 0;
        for i in enabled {
            let g = pctrl.group(i);
            if pctrl.readl(g.intr_status_reg) & bit(g.intr_status_bit) != 0 {
                domain.handle(i);
                handled += 1;
            }
        }
        if handled == 0 {
            IrqReturn::None
        } else {
            IrqReturn::Handled
        }
    }
}

/// What a bound TLMM keeps: dropped in reverse order of registration.
pub struct MsmPinctrlData<'bound> {
    _irq: irq::Registration<'bound, Summary>,
    _domain: domain::Registration,
    _gpio: gpio::Registration,
    _pinctrl: pinctrl::Registration,
}

/// `msm_pinctrl_probe`.
pub fn msm_pinctrl_probe<'bound>(
    pdev: &'bound platform::Device<Core<'_>>,
    soc: &'static MsmPinctrlSocData,
) -> Result<MsmPinctrlData<'bound>> {
    let dev = pdev.as_ref();
    let node: FwNode = dev.fwnode().ok_or(ENODEV)?.clone();
    if soc.ngpios > MAX_NR_GPIO {
        return Err(EINVAL);
    }

    let base = pdev.io_request_by_index(0).ok_or(EINVAL)?.iomap()?;
    let max_register = base.maxsize().saturating_sub(4) as u32;
    let regmap = Regmap::init_mmio(base.into_devres()?, max_register);

    // The lines this driver may touch: those the device tree reserves for
    // other processors are never muxed, configured or read, even before
    // the GPIO chip registers.
    let mut valid = gpio::of_valid_mask(&node, soc.ngpios);
    for &reserved in soc.reserved_gpios {
        if let Some(line) = valid.get_mut(reserved as usize) {
            *line = false;
        }
    }

    let n = soc.groups.len();
    let falses = || {
        let mut v = Vec::new();
        v.resize(n, false);
        v
    };
    let mut trigger = Vec::new();
    trigger.resize(n, domain::IRQ_TYPE_NONE);
    let pctrl = Arc::new(MsmPinctrl {
        soc,
        regmap,
        valid,
        lock: SpinLock::__new(MsmState {
            dual_edge_irqs: falses(),
            enabled_irqs: falses(),
            disabled_for_mux: falses(),
            ever_gpio: falses(),
            trigger,
            requested: falses(),
        }),
        domain: SpinLock::__new(None),
        gdev: SpinLock::__new(None),
    });

    let irq_request = pdev.irq_by_index(0)?;

    let pinctrl = pinctrl::register(
        &node,
        PinctrlDesc {
            name: CString::try_from_fmt(fmt!("{}", dev.name()))?,
            pins: soc.pins,
            functions: soc.functions,
            strict: true,
            dt_map_type: MapType::ConfigsGroup,
            custom_params: &[],
        },
        pctrl.clone(),
    )
    .inspect_err(|error| dev_err!(dev, "Couldn't register pinctrl driver ({:?})\n", error))?;

    // msm_gpio_init.
    let invalid: Vec<u32> = soc.reserved_gpios.to_vec();
    let gpio = gpio::add(
        GpioChip {
            label: CString::try_from_fmt(fmt!("{}", dev.name()))?,
            ngpio: soc.ngpios,
            node: node.clone(),
            invalid,
        },
        pctrl.clone(),
    )
    .inspect_err(|_| dev_err!(dev, "Failed register gpiochip\n"))?;
    // For older device trees without gpio-ranges.
    if !node.property_present(c"gpio-ranges") {
        gpio.add_pin_range(&node, 0, 0, soc.ngpios);
    }
    *pctrl.gdev.lock() = Some(Arc::downgrade(gpio.device()));

    let domain = domain::add_linear(&node, soc.ngpios, pctrl.clone(), Xlate::TwoCell)?;
    *pctrl.domain.lock() = Some(Arc::downgrade(domain.domain()));

    let irq = irq::Registration::new(
        irq_request,
        irq::Flags::TRIGGER_NONE,
        c"msmgpio",
        Summary(pctrl.clone()),
    )
    .__pinned_init()?;

    dev_dbg!(dev, "Probed Qualcomm pinctrl driver\n");
    Ok(MsmPinctrlData {
        _irq: irq,
        _domain: domain,
        _gpio: gpio,
        _pinctrl: pinctrl,
    })
}
