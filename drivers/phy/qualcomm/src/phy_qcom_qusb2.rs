// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2017, 2019, The Linux Foundation. All rights reserved.

// Translated in part from Linux 7.3.5's
// drivers/phy/qualcomm/phy-qcom-qusb2.c and
// include/dt-bindings/phy/phy-qcom-qusb2.h, which are GPL-2.0. Only the
// second version of the PHY (SDM845) is translated.

//! The Qualcomm QUSB2 PHY: the analog front end of a USB 2 port.
//!
//! At its init the PHY is reset and programmed from a table; then come
//! the board's own tuning from the device tree and the chip's, which the
//! factory measured and left in a fuse (the drive strength of high-speed
//! signals). It is ready once its PLL has locked.
//!
//! Left out: other versions of the PHY, the clock scheme register in the
//! TCSR (no SDM845 device tree names one; the PHY's single-ended default
//! holds) and runtime suspend, with its wake-up interrupts.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::clk::Clk;
use kernel::device::Core;
use kernel::device::property::FwNode;
use kernel::nvmem::NvmemCell;
use kernel::of;
use kernel::phy::{self, Phy, PhyMode, PhyOps};
use kernel::platform;
use kernel::prelude::*;
use kernel::regulator::{Disabled, Regulator};
use kernel::reset::ResetControl;
use kernel::str::CStr;
use kernel::sync::Mutex;
use kernel::time::{Delta, delay::fsleep};

use crate::common::{MmioRegs, Regs, Supply, bulk_disable, bulk_enable, supplies};

// Registers, version 2 of the PHY.
const PLL_ANALOG_CONTROLS_TWO: usize = 0x04;
const PLL_CMODE: usize = 0x2c;
const PLL_DIGITAL_TIMERS_TWO: usize = 0xb4;
const PLL_LOCK_DELAY: usize = 0x184;
const PLL_CLOCK_INVERTERS: usize = 0x18c;
const PLL_BIAS_CONTROL_1: usize = 0x194;
const PLL_BIAS_CONTROL_2: usize = 0x198;
const PLL_STATUS: usize = 0x1a0;
const PORT_POWERDOWN: usize = 0x210;
const PWR_CTRL2: usize = 0x214;
const IMP_CTRL1: usize = 0x220;
const IMP_CTRL2: usize = 0x224;
const CHG_CTRL2: usize = 0x23c;
const PORT_TUNE1: usize = 0x240;
const PORT_TUNE2: usize = 0x244;
const PORT_TUNE3: usize = 0x248;
const PORT_TUNE4: usize = 0x24c;
const PORT_TUNE5: usize = 0x250;

/// `PLL_STATUS`: the PLL has locked.
const CORE_READY_STATUS: u32 = 1 << 0;

// `PORT_POWERDOWN`, named `PWR_CTRL1` in this version.
const POWER_DOWN: u32 = 1 << 0;
const PWR_CTRL1_CLAMP_N_EN: u32 = 1 << 1;
const PWR_CTRL1_VREF_SUPPLY_TRIM: u32 = 1 << 5;
const DISABLE_CTRL: u32 = PWR_CTRL1_VREF_SUPPLY_TRIM | PWR_CTRL1_CLAMP_N_EN | POWER_DOWN;

// `PORT_TUNE1`.
const HSTX_TRIM_MASK: u32 = 0xf0;
const HSTX_TRIM_SHIFT: u32 = 4;
const PREEMPH_WIDTH_HALF_BIT: u32 = 1 << 2;
/// The value of `qcom,preemphasis-width` that asks for it.
const QUSB2_V2_PREEMPHASIS_WIDTH_HALF_BIT: u32 = 1;

/// `qusb2_v2_init_tbl`.
const QUSB2_V2_INIT_TBL: [(usize, u32); 16] = [
    (PLL_ANALOG_CONTROLS_TWO, 0x03),
    (PLL_CLOCK_INVERTERS, 0x7c),
    (PLL_CMODE, 0x80),
    (PLL_LOCK_DELAY, 0x0a),
    (PLL_DIGITAL_TIMERS_TWO, 0x19),
    (PLL_BIAS_CONTROL_1, 0x40),
    (PLL_BIAS_CONTROL_2, 0x20),
    (PWR_CTRL2, 0x21),
    (IMP_CTRL1, 0x0),
    (IMP_CTRL2, 0x58),
    (PORT_TUNE1, 0x30),
    (PORT_TUNE2, 0x29),
    (PORT_TUNE3, 0xca),
    (PORT_TUNE4, 0x04),
    (PORT_TUNE5, 0x03),
    (CHG_CTRL2, 0x0),
];

/// The board's tuning: a property, and the field of a register it sets.
struct Override {
    property: &'static CStr,
    register: usize,
    shift: u32,
    mask: u32,
}

/// `struct override_params`, but for the pre-emphasis width, which is a
/// choice rather than a number. In the order Linux writes them.
const OVERRIDES: [Override; 6] = [
    Override {
        property: c"qcom,imp-res-offset-value",
        register: IMP_CTRL1,
        shift: 0,
        mask: 0x3f,
    },
    Override {
        property: c"qcom,bias-ctrl-value",
        register: PLL_BIAS_CONTROL_2,
        shift: 0,
        mask: 0x3f,
    },
    Override {
        property: c"qcom,charge-ctrl-value",
        register: CHG_CTRL2,
        shift: 4,
        mask: 0x30,
    },
    Override {
        property: c"qcom,hstx-trim-value",
        register: PORT_TUNE1,
        shift: HSTX_TRIM_SHIFT,
        mask: HSTX_TRIM_MASK,
    },
    Override {
        property: c"qcom,preemphasis-level",
        register: PORT_TUNE1,
        shift: 0,
        mask: 0x03,
    },
    Override {
        property: c"qcom,hsdisc-trim-value",
        register: PORT_TUNE2,
        shift: 0,
        mask: 0x03,
    },
];

/// What the PHY needs from the chip around it.
pub struct Resources {
    pub cfg_ahb_clk: Option<Clk>,
    pub iface_clk: Option<Clk>,
    pub vregs: Vec<Regulator<Disabled>>,
    pub reset: ResetControl,
    /// The fuse with the drive strength, if the device tree names one.
    pub cell: Option<NvmemCell>,
}

/// A QUSB2 PHY (Linux's `struct qusb2_phy`).
///
/// Its reference clock stays off: the PHY is wired for a single-ended
/// one, which needs no switch (`se_clk_scheme_default`).
pub struct Qusb2Phy {
    name: String,
    regs: Arc<dyn Regs>,
    clks: Vec<Clk>,
    reset: ResetControl,
    vregs: Mutex<Vec<Option<Supply>>>,
    cell: Option<NvmemCell>,
    /// The values of [`OVERRIDES`] the board gives.
    overrides: [Option<u32>; OVERRIDES.len()],
    preemphasis_width: Option<u32>,
}

impl Qusb2Phy {
    /// The PHY at `regs`, tuned as `node` says.
    pub fn new(name: String, regs: Arc<dyn Regs>, node: &FwNode, res: Resources) -> Qusb2Phy {
        let value = |property| node.property_read::<u32>(property).optional();
        Qusb2Phy {
            name,
            regs,
            // In the order they are turned on.
            clks: [res.iface_clk, res.cfg_ahb_clk]
                .into_iter()
                .flatten()
                .collect(),
            reset: res.reset,
            vregs: Mutex::__new(supplies(res.vregs)),
            cell: res.cell,
            overrides: OVERRIDES.map(|entry| value(entry.property)),
            preemphasis_width: value(c"qcom,preemphasis-width"),
        }
    }

    /// `qusb2_phy_override_phy_params`.
    fn override_phy_params(&self) -> Result {
        for (entry, value) in OVERRIDES.iter().zip(self.overrides) {
            if let Some(value) = value {
                // Linux keeps the values in a byte.
                let value = (value & 0xff) << entry.shift;
                self.regs.write_mask(entry.register, value, entry.mask)?;
            }
        }
        match self.preemphasis_width {
            Some(QUSB2_V2_PREEMPHASIS_WIDTH_HALF_BIT) => {
                self.regs.setbits(PORT_TUNE1, PREEMPH_WIDTH_HALF_BIT)
            }
            Some(_) => self.regs.clrbits(PORT_TUNE1, PREEMPH_WIDTH_HALF_BIT),
            None => Ok(()),
        }
    }

    /// `qusb2_phy_set_tune2_param`: the drive strength from the fuse. A 0
    /// means that the factory left none; then the value set before holds.
    fn set_fused_trim(&self) -> Result {
        let Some(cell) = &self.cell else {
            return Ok(());
        };
        let trim = cell
            .read()
            .ok()
            .and_then(|bytes| bytes.first().copied())
            .unwrap_or(0);
        if trim == 0 {
            pr_debug!("{}: failed to read a valid hs-tx trim value\n", self.name);
            return Ok(());
        }
        self.regs.write_mask(
            PORT_TUNE1,
            u32::from(trim) << HSTX_TRIM_SHIFT,
            HSTX_TRIM_MASK,
        )
    }

    /// The PHY's own part of `qusb2_phy_init`, with its supplies and
    /// clocks on.
    fn start(&self) -> Result {
        self.reset.assert().inspect_err(|error| {
            pr_err!("{}: failed to assert phy_reset, {error:?}\n", self.name)
        })?;
        // 100 us delay to keep PHY in reset mode.
        fsleep(Delta::from_micros(100));
        self.reset.deassert().inspect_err(|error| {
            pr_err!("{}: failed to de-assert phy_reset, {error:?}\n", self.name)
        })?;
        self.program().inspect_err(|_| {
            let _ = self.reset.assert();
        })
    }

    fn program(&self) -> Result {
        // Disable the PHY.
        self.regs.setbits(PORT_POWERDOWN, DISABLE_CTRL)?;
        for (offset, value) in QUSB2_V2_INIT_TBL {
            self.regs.writel(value, offset)?;
        }
        self.override_phy_params()?;
        self.set_fused_trim()?;
        // Enable it.
        self.regs.clrbits(PORT_POWERDOWN, POWER_DOWN)?;
        // Both waits are required to get phy pll lock successfully.
        fsleep(Delta::from_micros(150));
        fsleep(Delta::from_micros(100));
        let status = self.regs.readl(PLL_STATUS)? & 0xff;
        if status & CORE_READY_STATUS == 0 {
            pr_err!(
                "{}: QUSB2PHY pll lock failed: status reg = {status:x}\n",
                self.name
            );
            return Err(EBUSY);
        }
        Ok(())
    }
}

impl PhyOps for Qusb2Phy {
    /// `qusb2_phy_init`.
    fn init(&self) -> Result {
        bulk_enable(&mut self.vregs.lock())?;
        let result = kernel::clk::bulk_prepare_enable(&self.clks)
            .inspect_err(|error| pr_err!("{}: failed to enable clocks, {error:?}\n", self.name))
            .and_then(|()| {
                self.start()
                    .inspect_err(|_| kernel::clk::bulk_disable_unprepare(&self.clks))
            });
        if result.is_err() {
            bulk_disable(&mut self.vregs.lock());
        }
        result
    }

    /// `qusb2_phy_exit`.
    fn exit(&self) -> Result {
        let result = self.regs.setbits(PORT_POWERDOWN, DISABLE_CTRL);
        let _ = self.reset.assert();
        kernel::clk::bulk_disable_unprepare(&self.clks);
        bulk_disable(&mut self.vregs.lock());
        result
    }

    /// `qusb2_phy_set_mode`: both USB modes run the same; the mode matters
    /// to what wakes a suspended PHY, which there is not.
    fn set_mode(&self, mode: PhyMode, _submode: u32) -> Result {
        match mode {
            PhyMode::UsbHost | PhyMode::UsbDevice => Ok(()),
            _ => Err(EINVAL),
        }
    }
}

/// `qusb2_phy_vreg_names`.
const VREG_NAMES: [&CStr; 3] = [c"vdd", c"vdda-pll", c"vdda-phy-dpdm"];

/// The registers the driver uses, all inside the PHY's 1 KiB.
const SIZE: usize = 0x400;

pub struct Qusb2Driver;

/// A bound PHY: offered to its controller until unbind.
pub struct Qusb2Data {
    node: FwNode,
}

impl Drop for Qusb2Data {
    fn drop(&mut self) {
        phy::del_provider(&self.node);
    }
}

kernel::of_device_table!(
    QUSB2_PHY_OF_MATCH_TABLE,
    <Qusb2Driver as platform::Driver>::IdInfo,
    [
        (of::DeviceId::new(c"qcom,sdm845-qusb2-phy"), ()),
        (of::DeviceId::new(c"qcom,qusb2-v2-phy"), ())
    ]
);

impl platform::Driver for Qusb2Driver {
    type IdInfo = ();
    type Data<'bound> = Qusb2Data;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&QUSB2_PHY_OF_MATCH_TABLE);

    /// `qusb2_phy_probe`. Nothing is written yet: a boot loader may have
    /// left the PHY running.
    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Qusb2Data, Error> + 'bound {
        let dev = pdev.as_ref();
        let node = dev.fwnode().ok_or(ENODEV)?.clone();
        let mut vregs = Vec::new();
        for name in VREG_NAMES {
            vregs.push(Regulator::<Disabled>::get(dev, name)?);
        }
        let cell = match NvmemCell::get(dev, None) {
            Ok(cell) => Some(cell),
            Err(error) if error == EPROBE_DEFER => return Err(error),
            Err(_) => {
                dev_dbg!(dev, "failed to lookup tune2 hstx trim value\n");
                None
            }
        };
        let resources = Resources {
            cfg_ahb_clk: Some(Clk::get(dev, Some(c"cfg_ahb"))?),
            iface_clk: match Clk::get(dev, Some(c"iface")) {
                Ok(clk) => Some(clk),
                Err(error) if error == ENOENT => None,
                Err(error) => return Err(error),
            },
            vregs,
            reset: ResetControl::get(dev, None)
                .inspect_err(|_| dev_err!(dev, "failed to get phy core reset\n"))?,
            cell,
        };
        let io = pdev
            .io_request_by_index(0)
            .ok_or(ENODEV)?
            .iomap_sized::<SIZE>()?
            .into_devres()?;
        let name = String::from(dev.name().to_str().map_err(|_| EINVAL)?);
        let qphy = Qusb2Phy::new(name, Arc::new(MmioRegs(io)), &node, resources);
        phy::add_provider(&node, Phy::new(Arc::new(qphy)));
        Ok(Qusb2Data { node })
    }
}

kernel::module_platform_driver! {
    type: Qusb2Driver,
    name: "qcom-qusb2-phy",
    authors: ["Vivek Gautam <vivek.gautam@codeaurora.org>"],
    description: "Qualcomm QUSB2 PHY driver",
    license: "GPL v2",
}

#[cfg(test)]
mod tests;
