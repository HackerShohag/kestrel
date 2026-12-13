// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2011-2013 Samsung India Software Operations

// Translated in part from Linux 7.3.5's drivers/ufs/host/ufshcd-pltfrm.c
// (by Santosh Yaraganavi, Vinayak Holikatti and others) and the platform
// part of drivers/ufs/core/ufshcd.c's ufshcd_init (supplies and clocks),
// which are GPL-2.0-or-later; this translation uses them under version 2,
// as the rest of the tree is.

//! UFS host controllers on the platform bus: what a glue driver (such as
//! `ufs_qcom`) shares. [`init`] maps the registers, gets what the
//! controller and its variant need, turns on the
//! controller's supplies (`vdd-hba`, then `vcc`, `vccq`, `vccq2`, each at
//! its `<name>-max-microamp` load) and every clock its node names, makes
//! the [`Hba`] with the glue's variant, takes its interrupt, brings the
//! link up and adds the SCSI host.
//!
//! The clocks run at the rates the boot loader left: Linux sets them from
//! the operating points only when it scales them (devfreq), and Kestrel
//! does not scale. Left out: clock scaling and the OPP table, the static
//! TX equalisation settings, runtime PM.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::clk::{self, Clk};
use kernel::device::{Core, Device};
use kernel::io::Io;
use kernel::io::mem::DevresIoMem;
use kernel::prelude::*;
use kernel::regulator::{Disabled, Enabled, Regulator};
use kernel::str::CString;
use kernel::{irq, platform, scsi};
use kestrel_core::sync::SpinLock;

use crate::ufshcd::{Hba, Interrupt, Regs, VariantOps};
use crate::ufshci::UFSHCI_REG_SPACE_SIZE;

/// The registers the drivers use: the standard ones and the vendor ones
/// after them (Qualcomm's end at 0xe8).
pub const MMIO_SIZE: usize = 0x100;

/// The controller's registers, in its first memory resource.
pub struct MmioRegs(Arc<DevresIoMem<MMIO_SIZE>>);

impl Regs for MmioRegs {
    fn readl(&self, offset: usize) -> Result<u32> {
        let io = self.0.try_access().ok_or(ENODEV)?;
        (&*io).try_read32(offset)
    }

    fn writel(&self, value: u32, offset: usize) -> Result {
        let io = self.0.try_access().ok_or(ENODEV)?;
        (&*io).try_write32(value, offset)
    }
}

/// Linux's `ufshcd_populate_vreg`: supply `name`, if the node names
/// one, with its maximum load. A device without the supply runs on
/// whatever powers it ("assuming enabled").
fn populate_vreg(dev: &Device, name: &str) -> Result<Option<(Regulator<Disabled>, Option<u32>)>> {
    let node = dev.fwnode().ok_or(ENODEV)?;
    let supply = CString::try_from_str(&format!("{name}-supply"))?;
    if !node.property_present(&supply) {
        return Ok(None);
    }
    let max_ua = if name == "vdd-hba" {
        None
    } else {
        let property = CString::try_from_str(&format!("{name}-max-microamp"))?;
        node.property_read::<u32>(&property).optional()
    };
    let regulator = Regulator::<Disabled>::get(dev, &CString::try_from_str(name)?)?;
    Ok(Some((regulator, max_ua)))
}

/// Linux's `ufshcd_enable_vreg`: at its maximum load, on.
fn enable_vreg(
    dev: &Device,
    (regulator, max_ua): (Regulator<Disabled>, Option<u32>),
) -> Result<Regulator<Enabled>> {
    if let Some(max_ua) = max_ua {
        regulator.set_load(i32::try_from(max_ua).map_err(|_| EINVAL)?)?;
    }
    regulator
        .try_into_enabled()
        .map_err(|error| error.error)
        .inspect_err(|error| pr_err!("{}: supply enable failed, err={error:?}\n", dev.name()))
}

/// A bound controller: its SCSI host until unbind, its interrupt, the
/// core, and the clocks and supplies held on for it.
pub struct UfshcdPltfrm<'bound> {
    host: SpinLock<Option<scsi::Host>>,
    _irq: irq::Registration<'bound, Interrupt>,
    hba: Arc<Hba>,
    _clks: Vec<Clk>,
    /// Last: `vdd-hba` first, so it goes off after the others.
    _vregs: Vec<Regulator<Enabled>>,
}

impl UfshcdPltfrm<'_> {
    /// The core.
    pub fn hba(&self) -> &Arc<Hba> {
        &self.hba
    }

    /// Linux's `ufshcd_pltfrm_remove`: the disks go first, then the
    /// controller stops and the variant lets go of its resources, while
    /// the registers are still mapped.
    pub fn remove(&self) {
        drop(self.host.lock().take());
        self.hba.exit();
    }
}

/// Linux's `ufshcd_pltfrm_init`: bring up the controller of `pdev` with
/// the variant `make_variant` makes from the registers (Linux's
/// `vops->init` getting its resources). The variant may get resources
/// and make the probe wait (`EPROBE_DEFER`), but not touch the hardware:
/// it is made before anything is powered.
pub fn init<'bound>(
    pdev: &'bound platform::Device<Core<'_>>,
    make_variant: impl FnOnce(&Arc<dyn Regs>) -> Result<Arc<dyn VariantOps>>,
) -> Result<UfshcdPltfrm<'bound>> {
    const _: () = assert!(MMIO_SIZE >= UFSHCI_REG_SPACE_SIZE);
    let dev = pdev.as_ref();
    let io = pdev
        .io_request_by_index(0)
        .ok_or(ENODEV)?
        .iomap_sized::<MMIO_SIZE>()?
        .into_devres()?;
    let regs: Arc<dyn Regs> = Arc::new(MmioRegs(Arc::new(io)));
    // Everything that may make the probe wait comes first, so that a
    // probe tried again later has turned nothing off and on: the
    // supplies, the clocks and the variant's resources.
    let supplies = ["vdd-hba", "vcc", "vccq", "vccq2"]
        .into_iter()
        .map(|name| populate_vreg(dev, name))
        .collect::<Result<Vec<_>>>()?;
    let clks = clk::bulk_get_all(dev)?;
    let variant = make_variant(&regs)?;
    // `ufshcd_hba_init`: vdd-hba, the clocks, then the device's supplies.
    let mut supplies = supplies.into_iter();
    let mut vregs = Vec::new();
    if let Some(vdd_hba) = supplies.next().flatten() {
        vregs.push(enable_vreg(dev, vdd_hba)?);
    }
    clk::bulk_prepare_enable(&clks)?;
    for clk in &clks {
        pr_info!(
            "{}: clock {} at {} Hz\n",
            dev.name(),
            clk.name(),
            clk.rate().as_hz()
        );
    }
    for supply in supplies.flatten() {
        vregs.push(enable_vreg(dev, supply)?);
    }
    let name = String::from(dev.name().to_str().map_err(|_| EINVAL)?);
    let hba = Hba::new(dev, name, regs, variant)?;
    let registration = pdev
        .request_irq_by_index(
            irq::Flags::SHARED,
            0,
            c"ufshcd",
            Interrupt { hba: hba.clone() },
        )
        .__pinned_init()?;
    if let Err(error) = hba.init() {
        hba.exit();
        return Err(error);
    }
    let host = match hba.add_scsi_host() {
        Ok(host) => host,
        Err(error) => {
            hba.exit();
            return Err(error);
        }
    };
    Ok(UfshcdPltfrm {
        host: SpinLock::new(Some(host)),
        _irq: registration,
        hba,
        _clks: clks,
        _vregs: vregs,
    })
}
