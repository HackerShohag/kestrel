// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2018, The Linux Foundation. All rights reserved.
// Inspired by dwc3-of-simple.c

// Translated in part from Linux 7.3.5's
// drivers/usb/dwc3/dwc3-qcom-legacy.c, which is GPL-2.0.

//! What Qualcomm puts around the controller, `qcom,dwc3`: its clocks, its
//! reset and a few registers of glue. The controller itself is a child
//! device with a driver of its own ([`dwc3`](crate::dwc3)).
//!
//! The cable's voltage is not connected to the controller. The glue tells
//! it that there is one, always: who watches the cable (Linux's extcon)
//! does not exist yet. Also left out are waking the system up, suspend,
//! and votes for the bandwidth of the interconnect, for which there is no
//! framework; the boot loader's votes stay.

use alloc::vec::Vec;

use kernel::clk::{self, Clk};
use kernel::device::Core;
use kernel::io::Io;
use kernel::io::mem::DevresIoMem;
use kernel::prelude::*;
use kernel::reset::ResetControl;
use kernel::time::{Delta, delay};
use kernel::{of, platform};

const QSCRATCH_SIZE: usize = 0x400;

const QSCRATCH_GENERAL_CFG: usize = 0x08;
const PIPE_UTMI_CLK_SEL: u32 = 1 << 0;
const PIPE3_PHYSTATUS_SW: u32 = 1 << 3;
const PIPE_UTMI_CLK_DIS: u32 = 1 << 8;

const QSCRATCH_HS_PHY_CTRL: usize = 0x10;
const UTMI_OTG_VBUS_VALID: u32 = 1 << 20;
const SW_SESSVLD_SEL: u32 = 1 << 28;

const QSCRATCH_SS_PHY_CTRL: usize = 0x30;
const LANE0_PWR_PRESENT: u32 = 1 << 24;

/// The glue's registers.
struct Qscratch(DevresIoMem<QSCRATCH_SIZE>);

impl Qscratch {
    /// Clear and set bits, and wait until the hardware has them.
    fn update(&self, offset: usize, clear: u32, set: u32) -> Result {
        let io = self.0.try_access().ok_or(ENXIO)?;
        let value = (&*io).try_read32(offset)?;
        (&*io).try_write32(value & !clear | set, offset)?;
        (&*io).try_read32(offset)?;
        Ok(())
    }

    /// Run the controller from the USB 2 PHY's clock, as there is no
    /// SuperSpeed PHY with a clock of its own
    /// (`dwc3_qcom_select_utmi_clk`).
    fn select_utmi_clk(&self) -> Result {
        let settle = Delta::from_micros(100);
        self.update(QSCRATCH_GENERAL_CFG, 0, PIPE_UTMI_CLK_DIS)?;
        delay::fsleep(settle);
        self.update(
            QSCRATCH_GENERAL_CFG,
            0,
            PIPE_UTMI_CLK_SEL | PIPE3_PHYSTATUS_SW,
        )?;
        delay::fsleep(settle);
        self.update(QSCRATCH_GENERAL_CFG, PIPE_UTMI_CLK_DIS, 0)
    }

    /// Say that the cable has voltage (`dwc3_qcom_vbus_override_enable`).
    fn vbus_override(&self) -> Result {
        self.update(QSCRATCH_SS_PHY_CTRL, 0, LANE0_PWR_PRESENT)?;
        self.update(
            QSCRATCH_HS_PHY_CTRL,
            0,
            UTMI_OTG_VBUS_VALID | SW_SESSVLD_SEL,
        )
    }
}

/// Holds the controller in reset when it goes.
struct Reset(Option<ResetControl>);

impl Reset {
    /// Reset the controller and let it run.
    fn cycle(reset: Option<ResetControl>) -> Result<Reset> {
        let reset = Reset(reset);
        if let Some(line) = &reset.0 {
            line.assert()?;
            delay::fsleep(Delta::from_micros(10));
            line.deassert()?;
        }
        Ok(reset)
    }
}

impl Drop for Reset {
    fn drop(&mut self) {
        if let Some(line) = &self.0 {
            let _ = line.assert();
        }
    }
}

/// Clocks that run as long as this exists.
struct Clocks(Vec<Clk>);

impl Clocks {
    fn on(clks: Vec<Clk>) -> Result<Clocks> {
        clk::bulk_prepare_enable(&clks)?;
        Ok(Clocks(clks))
    }
}

impl Drop for Clocks {
    fn drop(&mut self) {
        clk::bulk_disable_unprepare(&self.0);
    }
}

/// A bound glue. The controller's driver is unbound before this goes, then
/// the clocks stop, then the reset is held.
pub struct Dwc3QcomData {
    _clocks: Clocks,
    _reset: Reset,
}

kernel::of_device_table!(
    DWC3_QCOM_OF_MATCH,
    (),
    [(of::DeviceId::new(c"qcom,dwc3"), ())]
);

/// The driver for `qcom,dwc3`.
pub struct Dwc3QcomDriver;

impl platform::Driver for Dwc3QcomDriver {
    type IdInfo = ();
    type Data<'bound> = Dwc3QcomData;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&DWC3_QCOM_OF_MATCH);

    /// `dwc3_qcom_probe`.
    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Dwc3QcomData, Error> + 'bound {
        let dev = pdev.as_ref();
        let node = dev.fwnode().ok_or(ENODEV)?;
        // Before the reset, so that a probe that has to wait has touched
        // nothing.
        let reset = ResetControl::get_optional(dev, None)?;
        let clks = clk::bulk_get_all(dev)?;
        let reset = Reset::cycle(reset)?;
        let clocks = Clocks::on(clks)?;
        let qscratch = Qscratch(
            pdev.io_request_by_index(0)
                .ok_or(ENODEV)?
                .iomap_sized::<QSCRATCH_SIZE>()?
                .into_devres()?,
        );
        if node.property_read_bool(c"qcom,select-utmi-as-pipe-clk") {
            qscratch.select_utmi_clk()?;
        }
        qscratch.vbus_override()?;
        pdev.populate_children()?;
        Ok(Dwc3QcomData {
            _clocks: clocks,
            _reset: reset,
        })
    }
}

kernel::module_platform_driver! {
    type: Dwc3QcomDriver,
    name: "dwc3-qcom",
    authors: ["Andy Gross <andy.gross@linaro.org>"],
    description: "DesignWare DWC3 QCOM legacy glue Driver",
    license: "GPL v2",
}
