// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2010-2011 Texas Instruments Incorporated - https://www.ti.com
// Authors: Felipe Balbi <balbi@ti.com>,
//          Sebastian Andrzej Siewior <bigeasy@linutronix.de>

// Translated in part from Linux 7.3.5's drivers/usb/dwc3/core.c, which is
// GPL-2.0.

//! The controller itself: what it is, how it is started and stopped, and
//! the driver that binds to `snps,dwc3` and makes it a gadget.
//!
//! Endpoints and transfers are in [`gadget`](crate::gadget). The memory
//! the controller reads and writes is its own allocations behind the
//! IOMMU; without an IOMMU there is no DMA and the probe fails.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::clk::{self, Clk};
use kernel::device::Core;
use kernel::device::property::FwNode;
use kernel::dma::{Coherent, DmaDevice};
use kernel::io::Io;
use kernel::io::mem::DevresIoMem;
use kernel::phy::{Phy, PhyMode};
use kernel::prelude::*;
use kernel::reset::ResetControl;
use kernel::str::CString;
use kernel::time::{Delta, delay};
use kernel::usb::ch9::Speed;
use kernel::usb::gadget::{self as udc, GadgetRegistration};
use kernel::{irq, of, platform};

use crate::gadget::{Dwc3, Interrupt};
use crate::regs::*;

/// The registers the driver uses, from the start of the controller's: the
/// first 32 KiB are those of the host side.
const MMIO_SIZE: usize = 0xcc00;

/// The controller's registers. Once the driver is unbound writes do
/// nothing and reads give 0, which ends every wait for a command.
pub trait Regs: Send + Sync {
    fn readl(&self, offset: usize) -> u32;
    fn writel(&self, value: u32, offset: usize);
}

struct MmioRegs(DevresIoMem<MMIO_SIZE>);

impl Regs for MmioRegs {
    fn readl(&self, offset: usize) -> u32 {
        match self.0.try_access() {
            Some(io) => (&*io).try_read32(offset).unwrap_or(0),
            None => 0,
        }
    }

    fn writel(&self, value: u32, offset: usize) {
        if let Some(io) = self.0.try_access() {
            let _ = (&*io).try_write32(value, offset);
        }
    }
}

/// What the device tree says about the controller, `dwc3_get_properties`.
#[derive(Clone, Debug)]
pub struct Properties {
    pub maximum_speed: Speed,
    pub has_lpm_erratum: bool,
    pub lpm_nyet_threshold: u32,
    pub is_utmi_l1_suspend: bool,
    pub hird_threshold: u32,
    pub usb2_gadget_lpm_disable: bool,
    pub dis_u3_susphy: bool,
    pub dis_u2_susphy: bool,
    pub dis_enblslpm: bool,
    pub dis_u2_freeclk_exists: bool,
    pub dis_tx_ipgap_linecheck: bool,
    pub parkmode_disable_ss: bool,
    pub parkmode_disable_hs: bool,
    pub frame_length_adjustment: u32,
}

impl Properties {
    fn read(node: &FwNode) -> Properties {
        let flag = |name: &CStr| node.property_read_bool(name);
        let byte = |name: &CStr, default: u8| {
            u32::from(node.property_read::<u8>(name).optional().unwrap_or(default))
        };
        let maximum_speed = node
            .property_read::<CString>(c"maximum-speed")
            .optional()
            .and_then(|name| Some(Speed::from_name(name.to_str().ok()?)))
            .unwrap_or(Speed::Unknown);
        Properties {
            maximum_speed,
            has_lpm_erratum: flag(c"snps,has-lpm-erratum"),
            lpm_nyet_threshold: byte(c"snps,lpm-nyet-threshold", 0xf),
            is_utmi_l1_suspend: flag(c"snps,is-utmi-l1-suspend"),
            hird_threshold: byte(c"snps,hird-threshold", 12),
            usb2_gadget_lpm_disable: flag(c"snps,usb2-gadget-lpm-disable"),
            dis_u3_susphy: flag(c"snps,dis_u3_susphy_quirk"),
            dis_u2_susphy: flag(c"snps,dis_u2_susphy_quirk"),
            dis_enblslpm: flag(c"snps,dis_enblslpm_quirk"),
            dis_u2_freeclk_exists: flag(c"snps,dis-u2-freeclk-exists-quirk")
                || flag(c"snps,gfladj-refclk-lpm-sel-quirk"),
            dis_tx_ipgap_linecheck: flag(c"snps,dis-tx-ipgap-linecheck-quirk"),
            parkmode_disable_ss: flag(c"snps,parkmode-disable-ss-quirk"),
            parkmode_disable_hs: flag(c"snps,parkmode-disable-hs-quirk"),
            frame_length_adjustment: node
                .property_read::<u32>(c"snps,quirk-frame-length-adjustment")
                .optional()
                .unwrap_or(0),
        }
    }
}

/// The hardware: the registers, what they say it is, and what it needs.
pub struct Hardware {
    pub(crate) name: String,
    regs: Arc<dyn Regs>,
    /// `GSNPSID`: what it is and which release.
    pub(crate) revision: u32,
    hwparams0: u32,
    hwparams1: u32,
    hwparams3: u32,
    hwparams7: u32,
    pub(crate) properties: Properties,
    phy: Option<Phy>,
    /// Where the controller writes its events.
    pub(crate) events: Coherent<[u8]>,
}

impl Hardware {
    /// Find out what is behind `regs`: `ENODEV` if it is no controller
    /// this driver knows, or one that can only be a host.
    fn new(
        name: String,
        regs: Arc<dyn Regs>,
        properties: Properties,
        phy: Option<Phy>,
        dma: &DmaDevice,
    ) -> Result<Hardware> {
        let revision = regs.readl(DWC3_GSNPSID);
        if revision >> 16 != DWC3_IP {
            pr_err!("{name}: this is not a DesignWare USB3 DRD Core ({revision:#x})\n");
            return Err(ENODEV);
        }
        if revision < DWC3_REVISION_250A {
            pr_err!("{name}: revision {revision:#x} is too old for this driver\n");
            return Err(ENODEV);
        }
        let hardware = Hardware {
            revision,
            hwparams0: regs.readl(DWC3_GHWPARAMS0),
            hwparams1: regs.readl(DWC3_GHWPARAMS1),
            hwparams3: regs.readl(DWC3_GHWPARAMS3),
            hwparams7: regs.readl(DWC3_GHWPARAMS7),
            events: dma.zeroed_slice(DWC3_EVENT_BUFFERS_SIZE)?,
            name,
            regs,
            properties,
            phy,
        };
        if hardware.hwparams0 & DWC3_GHWPARAMS0_MODE_MASK == DWC3_GHWPARAMS0_MODE_HOST {
            pr_err!(
                "{}: Controller does not support device mode.\n",
                hardware.name
            );
            return Err(ENODEV);
        }
        Ok(hardware)
    }

    pub(crate) fn readl(&self, offset: usize) -> u32 {
        self.regs.readl(offset)
    }

    pub(crate) fn writel(&self, value: u32, offset: usize) {
        self.regs.writel(value, offset);
    }

    /// Clear the bits `clear` of a register, then set the bits `set`.
    pub(crate) fn update(&self, offset: usize, clear: u32, set: u32) {
        self.writel(self.readl(offset) & !clear | set, offset);
    }

    /// Change `DCTL` without asking for another state of the link
    /// (`dwc3_gadget_dctl_write_safe`).
    pub(crate) fn update_dctl(&self, clear: u32, set: u32) {
        self.update(DWC3_DCTL, clear | DWC3_DCTL_ULSTCHNGREQ_MASK, set);
    }

    /// How many endpoints it has, counting each direction.
    pub(crate) fn num_eps(&self) -> usize {
        ((self.hwparams3 >> 12 & 0x3f) as usize).clamp(2, DWC3_ENDPOINTS_NUM)
    }

    /// The width of its memory in bytes.
    fn mdwidth(&self) -> u32 {
        (self.hwparams0 >> 8 & 0xff) / 8
    }

    /// Whether it can hold back its interrupt for a while. Release 3.00a
    /// must use that: it cannot mask the interrupt while events are
    /// handled (STAR 9000961433).
    pub(crate) fn has_imod(&self) -> bool {
        self.revision >= DWC3_REVISION_300A
    }

    /// The largest packets endpoint `number` to the host can have, by the
    /// size of its FIFO (`dwc3_gadget_init_in_endpoint`).
    pub(crate) fn in_maxpacket(&self, number: usize) -> u16 {
        let size = self.readl(dwc3_gtxfifosiz(number >> 1)) & DWC3_FIFOSIZ_DEP_MASK;
        let words = if self.revision < DWC3_REVISION_290A {
            size.saturating_sub(1)
        } else {
            size.saturating_sub(3)
        };
        (self.mdwidth() * words).min(1024) as u16
    }

    /// The same for the endpoints from the host, which share one FIFO
    /// (`dwc3_gadget_init_out_endpoint`): it must hold three packets, three
    /// SETUP packets and a margin.
    pub(crate) fn out_maxpacket(&self) -> u16 {
        let size = (self.readl(DWC3_GRXFIFOSIZ) & DWC3_FIFOSIZ_DEP_MASK) * self.mdwidth();
        (size.saturating_sub(3 * 8 + 16) / 3).min(1024) as u16
    }

    /// Say how many packets may come in a burst, by the size of the
    /// receive FIFO (`dwc3_gadget_setup_nump`).
    pub(crate) fn setup_nump(&self) {
        let ram2_depth = self.hwparams7 >> 16;
        let nump = ((ram2_depth * self.mdwidth()).saturating_sub(24 + 16) / 1024).min(16);
        self.update(DWC3_DCFG, DWC3_DCFG_NUMP_MASK, nump << DWC3_DCFG_NUMP_SHIFT);
    }

    /// Let the controller suspend its PHYs, or not
    /// (`dwc3_enable_susphy`).
    pub(crate) fn enable_susphy(&self, enable: bool) {
        let set = |wanted, bit| if wanted { bit } else { 0 };
        self.update(
            DWC3_GUSB3PIPECTL,
            DWC3_GUSB3PIPECTL_SUSPHY,
            set(
                enable && !self.properties.dis_u3_susphy,
                DWC3_GUSB3PIPECTL_SUSPHY,
            ),
        );
        self.update(
            DWC3_GUSB2PHYCFG,
            DWC3_GUSB2PHYCFG_SUSPHY,
            set(
                enable && !self.properties.dis_u2_susphy,
                DWC3_GUSB2PHYCFG_SUSPHY,
            ),
        );
    }

    /// Wake the USB 2 PHY for a command, which may not end while it
    /// sleeps. Returns what [`restore_phy`](Self::restore_phy) wants.
    pub(crate) fn wake_phy(&self) -> u32 {
        let config = self.readl(DWC3_GUSB2PHYCFG);
        let saved = config & (DWC3_GUSB2PHYCFG_SUSPHY | DWC3_GUSB2PHYCFG_ENBLSLPM);
        if saved != 0 {
            self.writel(config & !saved, DWC3_GUSB2PHYCFG);
        }
        saved
    }

    pub(crate) fn restore_phy(&self, saved: u32) {
        if saved != 0 {
            self.update(DWC3_GUSB2PHYCFG, 0, saved);
        }
    }

    /// Reset the device side (`dwc3_core_soft_reset`).
    pub(crate) fn soft_reset(&self) -> Result {
        self.update_dctl(DWC3_DCTL_RUN_STOP, DWC3_DCTL_CSFTRST);
        for _ in 0..1000 {
            if self.readl(DWC3_DCTL) & DWC3_DCTL_CSFTRST == 0 {
                return Ok(());
            }
            delay::udelay(Delta::from_micros(1));
        }
        pr_warn!("{}: DWC3 controller soft reset failed.\n", self.name);
        Err(ETIMEDOUT)
    }

    /// Tell the controller where to write events
    /// (`dwc3_event_buffers_setup`). The caller starts reading at the
    /// beginning of the buffer.
    pub(crate) fn event_buffers_setup(&self) {
        let address = self.events.dma_address();
        self.writel(address as u32, DWC3_GEVNTADRLO);
        self.writel((address >> 32) as u32, DWC3_GEVNTADRHI);
        self.writel(DWC3_EVENT_BUFFERS_SIZE as u32, DWC3_GEVNTSIZ);
        // Forget old events.
        let stale = self.readl(DWC3_GEVNTCOUNT);
        self.writel(stale, DWC3_GEVNTCOUNT);
    }

    /// `dwc3_event_buffers_cleanup`.
    fn event_buffers_cleanup(&self) {
        // It still uses the buffer, which the IOMMU takes away.
        if self.readl(DWC3_DSTS) & DWC3_DSTS_DEVCTRLHLT == 0 {
            return;
        }
        self.writel(0, DWC3_GEVNTADRLO);
        self.writel(0, DWC3_GEVNTADRHI);
        self.writel(DWC3_GEVNTSIZ_INTMASK, DWC3_GEVNTSIZ);
        let stale = self.readl(DWC3_GEVNTCOUNT);
        self.writel(stale, DWC3_GEVNTCOUNT);
    }

    /// `dwc3_phy_setup`. The PHYs must not be suspended while they are
    /// started.
    fn phy_setup(&self) {
        self.update(
            DWC3_GUSB3PIPECTL,
            DWC3_GUSB3PIPECTL_UX_EXIT_PX | DWC3_GUSB3PIPECTL_SUSPHY,
            0,
        );
        let mut clear = DWC3_GUSB2PHYCFG_SUSPHY | DWC3_GUSB2PHYCFG_ENBLSLPM;
        if self.properties.dis_u2_freeclk_exists {
            clear |= DWC3_GUSB2PHYCFG_U2_FREECLK_EXISTS;
        }
        let set = if self.properties.dis_enblslpm {
            0
        } else {
            DWC3_GUSB2PHYCFG_ENBLSLPM
        };
        self.update(DWC3_GUSB2PHYCFG, clear, set);
    }

    /// `dwc3_core_setup_global_control`.
    fn setup_global_control(&self) {
        let mut clear = DWC3_GCTL_SCALEDOWN_MASK | DWC3_GCTL_DISSCRAMBLE;
        let mut set = 0;
        match self.hwparams1 >> 24 & 3 {
            DWC3_GHWPARAMS1_EN_PWROPT_CLK => clear |= DWC3_GCTL_DSBLCLKGTNG,
            DWC3_GHWPARAMS1_EN_PWROPT_HIB => set |= DWC3_GCTL_GBLHIBERNATIONEN,
            _ => {}
        }
        self.update(DWC3_GCTL, clear, set);
    }

    /// `dwc3_frame_length_adjustment`.
    fn frame_length_adjustment(&self) {
        let wanted = self.properties.frame_length_adjustment;
        if wanted != 0 && self.readl(DWC3_GFLADJ) & DWC3_GFLADJ_30MHZ_MASK != wanted {
            self.update(
                DWC3_GFLADJ,
                DWC3_GFLADJ_30MHZ_MASK,
                DWC3_GFLADJ_30MHZ_SDBND_SEL | wanted,
            );
        }
    }

    /// Workarounds and features by release, the second half of
    /// `dwc3_core_init`.
    fn setup_features(&self) {
        // End Transfer can be waited for by polling.
        if self.revision >= DWC3_REVISION_310A {
            self.update(DWC3_GUCTL2, 0, DWC3_GUCTL2_RST_ACTBITLATER);
        }
        // STAR 9001285599.
        if self.revision == DWC3_REVISION_320A {
            self.update(DWC3_GUCTL2, DWC3_GUCTL2_LC_TIMER, 0);
        }
        let mut set = 0;
        if self.revision >= DWC3_REVISION_290A {
            // Remote wakeup from the light sleep (L1) by the hardware, and
            // a slower clock, which is enough without SuperSpeed.
            set |= DWC3_GUCTL1_DEV_L1_EXIT_BY_HW | DWC3_GUCTL1_DEV_FORCE_20_CLK_FOR_30_CLK;
        }
        if self.revision >= DWC3_REVISION_300A {
            // Suspend events for the deep sleep (L2) only.
            set |= DWC3_GUCTL1_DEV_DECOUPLE_L1L2_EVT;
        }
        if self.properties.dis_tx_ipgap_linecheck {
            set |= DWC3_GUCTL1_TX_IPGAP_LINECHECK_DIS;
        }
        if self.properties.parkmode_disable_ss {
            set |= DWC3_GUCTL1_PARKMODE_DISABLE_SS;
        }
        if self.properties.parkmode_disable_hs {
            set |= DWC3_GUCTL1_PARKMODE_DISABLE_HS;
        }
        self.update(DWC3_GUCTL1, 0, set);
    }

    /// Start the PHY and the controller, as a device
    /// (`dwc3_core_init` and `dwc3_core_init_mode`).
    fn init(&self) -> Result {
        self.phy_setup();
        if let Some(phy) = &self.phy {
            phy.init()?;
        }
        self.init_with_phy().inspect_err(|_| {
            if let Some(phy) = &self.phy {
                let _ = phy.exit();
            }
        })
    }

    fn init_with_phy(&self) -> Result {
        self.enable_susphy(true);
        self.soft_reset()?;
        // Linux writes its version here, for whoever reads a dump.
        self.writel(u32::from_be_bytes(*b"KSTR"), DWC3_GUID);
        self.setup_global_control();
        self.frame_length_adjustment();
        if let Some(phy) = &self.phy {
            phy.power_on()?;
        }
        self.event_buffers_setup();
        self.setup_features();
        // `dwc3_set_prtcap`: be a device. The PHYs must be awake for that.
        if self.readl(DWC3_GCTL) & DWC3_GCTL_PRTCAP_MASK != DWC3_GCTL_PRTCAP_DEVICE {
            self.enable_susphy(false);
        }
        self.update(DWC3_GCTL, DWC3_GCTL_PRTCAP_MASK, DWC3_GCTL_PRTCAP_DEVICE);
        if let Some(phy) = &self.phy {
            phy.set_mode(PhyMode::UsbDevice, 0).inspect_err(|_| {
                let _ = phy.power_off();
            })?;
        }
        Ok(())
    }

    /// `dwc3_core_exit`.
    fn exit(&self) {
        self.enable_susphy(true);
        self.event_buffers_cleanup();
        if let Some(phy) = &self.phy {
            let _ = phy.power_off();
            let _ = phy.exit();
        }
    }
}

/// The controller's own clocks and reset, where the device tree gives
/// them to it and not to what surrounds it.
struct Supplies {
    clks: Vec<Clk>,
    reset: Option<ResetControl>,
}

impl Supplies {
    fn on(clks: Vec<Clk>, reset: Option<ResetControl>) -> Result<Supplies> {
        if let Some(reset) = &reset {
            reset.deassert()?;
        }
        if let Err(error) = clk::bulk_prepare_enable(&clks) {
            if let Some(reset) = &reset {
                let _ = reset.assert();
            }
            return Err(error);
        }
        Ok(Supplies { clks, reset })
    }
}

impl Drop for Supplies {
    fn drop(&mut self) {
        clk::bulk_disable_unprepare(&self.clks);
        if let Some(reset) = &self.reset {
            let _ = reset.assert();
        }
    }
}

/// Stops the hardware when it goes.
struct Started(Arc<Hardware>);

impl Drop for Started {
    fn drop(&mut self) {
        self.0.exit();
    }
}

/// A bound controller. The order matters when it goes: the gadget first,
/// so that the controller stops while its interrupt is still handled.
pub struct Dwc3Data<'bound> {
    gadget: Option<GadgetRegistration>,
    dwc: Arc<Dwc3>,
    _irq: irq::ThreadedRegistration<'bound, Interrupt>,
    _started: Started,
    _supplies: Supplies,
}

impl Dwc3Data<'_> {
    /// The controller, for tests.
    pub fn dwc(&self) -> &Arc<Dwc3> {
        &self.dwc
    }
}

impl Drop for Dwc3Data<'_> {
    fn drop(&mut self) {
        drop(self.gadget.take());
        self.dwc.exit();
    }
}

kernel::of_device_table!(DWC3_OF_MATCH, (), [(of::DeviceId::new(c"snps,dwc3"), ())]);

/// The driver for `snps,dwc3`.
pub struct Dwc3Driver;

impl platform::Driver for Dwc3Driver {
    type IdInfo = ();
    type Data<'bound> = Dwc3Data<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&DWC3_OF_MATCH);

    /// `dwc3_probe`.
    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Dwc3Data<'bound>, Error> + 'bound {
        let dev = pdev.as_ref();
        let node = dev.fwnode().ok_or(ENODEV)?;
        // What another driver provides comes first, so that a probe that
        // has to wait has touched nothing.
        let phy = Phy::get_optional(dev, c"usb2-phy")?;
        let clks = clk::bulk_get_all(dev)?;
        let reset = ResetControl::get_optional(dev, None)?;
        let mut properties = Properties::read(node);
        // Nothing here has SuperSpeed descriptors.
        properties.maximum_speed = match properties.maximum_speed {
            Speed::Full => Speed::Full,
            _ => Speed::High,
        };
        let dr_mode = node.property_read::<CString>(c"dr_mode").optional();
        if dr_mode.is_none_or(|mode| &*mode != c"peripheral") {
            dev_warn!(dev, "Configuration mismatch. dr_mode forced to gadget\n");
        }
        let io = pdev
            .io_request_by_index(0)
            .ok_or(ENODEV)?
            .iomap_sized::<MMIO_SIZE>()?
            .into_devres()?;
        let supplies = Supplies::on(clks, reset)?;
        let dma = DmaDevice::new(dev)?;
        let name = String::from(dev.name().to_str().map_err(|_| EINVAL)?);
        let hardware = Arc::new(Hardware::new(
            name,
            Arc::new(MmioRegs(io)),
            properties,
            phy,
            &dma,
        )?);
        hardware
            .init()
            .inspect_err(|error| dev_err!(dev, "failed to initialize core: {error:?}\n"))?;
        let started = Started(hardware.clone());
        let dwc = Dwc3::new(hardware.clone(), dma)?;
        // `dwc3_gadget_get_irq`.
        let request = pdev
            .optional_irq_by_name(c"peripheral")
            .or_else(|_| pdev.optional_irq_by_name(c"dwc_usb3"))
            .or_else(|_| pdev.irq_by_index(0))?;
        let irq = irq::ThreadedRegistration::new(
            request,
            irq::Flags::SHARED,
            c"dwc3",
            Interrupt(dwc.clone()),
        )
        .__pinned_init()?;
        dev_info!(
            dev,
            "DWC_usb3 {:x}, {} endpoints, {}\n",
            hardware.revision & 0xffff,
            hardware.num_eps(),
            hardware.properties.maximum_speed.name()
        );
        let gadget = udc::add_gadget(dwc.gadget().clone())
            .inspect_err(|error| dev_err!(dev, "failed to add gadget: {error:?}\n"))?;
        Ok(Dwc3Data {
            gadget: Some(gadget),
            dwc,
            _irq: irq,
            _started: started,
            _supplies: supplies,
        })
    }
}

kernel::module_platform_driver! {
    type: Dwc3Driver,
    name: "dwc3",
    authors: ["Felipe Balbi <balbi@ti.com>"],
    description: "DesignWare USB3 DRD Controller Driver",
    license: "GPL v2",
}
