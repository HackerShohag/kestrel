// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2013-2016, Linux Foundation. All rights reserved.

// Translated in part from Linux 7.3.5's drivers/ufs/host/ufs-qcom.c and
// ufs-qcom.h, which are GPL-2.0-only: the variant init, the PHY's power
// up sequence, the hooks around enabling the controller and starting the
// link, the power mode change and the device quirks, the device reset
// and the PHY's reset controller, for the controllers of version 3
// (SDM845).

//! Qualcomm's UFS host controller (Linux's `ufs-qcom`): a standard
//! UFSHCI with a QMP PHY, vendor registers after the standard ones, and a
//! reset line for the PHY in them, which the host offers to the PHY as a
//! reset controller (the PHY is programmed while it is held).
//!
//! The host is read-only: it holds the phone's storage, which nothing
//! here may change (see [`crate::ufshcd::VariantOps::writable`]).
//!
//! The link goes to HS-G3 rate B on both lanes, as in Linux, with the
//! device's reference clock turned on first and the device quirks of
//! Linux's tables applied.
//!
//! Differences from Linux, all on the side of doing less: only version 3
//! controllers (SDM845) are driven, the others are refused; no inline
//! crypto (ICE stays off after the host reset), no clock gating or
//! scaling, no hibern8, no interconnect votes (no framework: the boot
//! loader's stay), no MCQ, no suspend.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use kernel::clk::{self, Clk};
use kernel::device::Core;
use kernel::device::property::FwNode;
use kernel::gpio::consumer::{GpioDesc, GpiodFlags};
use kernel::of;
use kernel::phy::{Phy, PhyMode};
use kernel::platform;
use kernel::prelude::*;
use kernel::reset::{self, ResetControl, ResetOps};
use kernel::time::Delta;
use kernel::time::delay::fsleep;

use crate::ufs_quirks::{self, DevQuirk, UFS_VENDOR_SAMSUNG, UFS_VENDOR_SKHYNIX, UFS_VENDOR_WDC};
use crate::ufshcd::{Hba, PaLayerAttr, Regs, VariantOps};
use crate::ufshcd_pltfrm::{self, HostParams, UfshcdPltfrm};
use crate::ufshci::{UFS_HS_G2, UFS_HS_G3, uic_arg_mib, uic_arg_mib_sel};

/// Vendor registers (`enum` in `ufs-qcom.h`).
pub const REG_UFS_SYS1CLK_1US: usize = 0xc0;
pub const REG_UFS_PARAM0: usize = 0xd0;
pub const REG_UFS_CFG0: usize = 0xd8;
pub const REG_UFS_CFG1: usize = 0xdc;
pub const REG_UFS_CFG2: usize = 0xe0;
pub const REG_UFS_HW_VERSION: usize = 0xe4;

/// REG_UFS_CFG0.
pub const QUNIPRO_G4_SEL: u32 = 1 << 5;
/// REG_UFS_CFG1.
pub const QUNIPRO_SEL: u32 = 1 << 0;
pub const UFS_PHY_SOFT_RESET: u32 = 1 << 1;

/// The host's own UniPro attributes (DME_SET on the host, not the
/// device).
pub const DME_VS_CORE_CLK_CTRL: u32 = 0xd002;
pub const CLK_1US_CYCLES_MASK: u32 = 0xff;
pub const DME_VS_CORE_CLK_CTRL_CORE_CLK_DIV_EN_BIT: u32 = 1 << 8;

/// M-PHY transmit state machine, and its HIBERN8 state.
pub const MPHY_TX_FSM_STATE: u32 = 0x41;
pub const TX_FSM_HIBERN8: u32 = 0x1;
const HBRN8_POLL_TOUT_MS: i64 = 100;

/// REG_UFS_CFG1: the device's reference clock, which high speed needs
/// (`dev_ref_clk_en_mask`).
pub const DEV_REF_CLK_EN: u32 = 1 << 26;
/// Linux's `UFSHCD_REF_CLK_GATING_WAIT_US`, for devices before UFS 3.0
/// (Kestrel does not read their `bRefClkGatingWaitTime`).
const REF_CLK_GATING_WAIT_US: i64 = 0xff;

/// QUniPro attributes of the host, and the device's PA_TX_HSG1_SYNC_LENGTH.
pub const PA_TX_HSG1_SYNC_LENGTH: u32 = 0x1552;
pub const PA_TX_HSG1_SYNC_LENGTH_VAL: u32 = 0x4a;
pub const PA_VS_CONFIG_REG1: u32 = 0x9000;
pub const TX_HS_EQUALIZER: u32 = 0x0037;
const NO_DEEMPHASIS: u32 = 0x0;
const DEEMPHASIS_3_5_DB: u32 = 0x04;

/// Device quirks of this host (`ufs-qcom.h`).
pub const UFS_DEVICE_QUIRK_PA_TX_HSG1_SYNC_LENGTH: u32 = 1 << 16;
pub const UFS_DEVICE_QUIRK_PA_TX_DEEMPHASIS_TUNING: u32 = 1 << 17;

/// Linux's `ufs_qcom_dev_fixups`.
static UFS_QCOM_DEV_FIXUPS: &[DevQuirk] = &[
    DevQuirk {
        wmanufacturerid: UFS_VENDOR_SKHYNIX,
        quirk: ufs_quirks::UFS_DEVICE_QUIRK_DELAY_BEFORE_LPM,
    },
    DevQuirk {
        wmanufacturerid: UFS_VENDOR_WDC,
        quirk: ufs_quirks::UFS_DEVICE_QUIRK_HOST_PA_TACTIVATE,
    },
    DevQuirk {
        wmanufacturerid: UFS_VENDOR_SAMSUNG,
        quirk: UFS_DEVICE_QUIRK_PA_TX_HSG1_SYNC_LENGTH | UFS_DEVICE_QUIRK_PA_TX_DEEMPHASIS_TUNING,
    },
];

/// The unipro core clock's rate Linux assumes without one (in MHz).
const DEFAULT_UNIPRO_CYCLES_PER_US: u32 = 150;

/// `ufs_qcom_get_controller_revision`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HwVersion {
    pub major: u32,
    pub minor: u32,
    pub step: u32,
}

impl HwVersion {
    pub fn from_register(value: u32) -> HwVersion {
        HwVersion {
            major: value >> 28,
            minor: (value >> 16) & 0xfff,
            step: value & 0xffff,
        }
    }
}

/// The PHY's reset line, a bit in the host's registers (Linux's
/// `ufs_qcom_reset_ops` over `ufs_qcom_assert_reset`).
pub struct PhyReset(pub Arc<dyn Regs>);

impl PhyReset {
    fn update(&self, set: bool) -> Result {
        let value = self.0.readl(REG_UFS_CFG1)?;
        let value = if set {
            value | UFS_PHY_SOFT_RESET
        } else {
            value & !UFS_PHY_SOFT_RESET
        };
        self.0.writel(value, REG_UFS_CFG1)?;
        // Make sure the write reached the hardware before the delay.
        self.0.readl(REG_UFS_CFG1).map(|_| ())
    }
}

impl ResetOps for PhyReset {
    fn assert(&self, _id: u64) -> Result {
        self.update(true)?;
        // Let the reset pulse propagate.
        fsleep(Delta::from_micros(1000));
        Ok(())
    }

    fn deassert(&self, _id: u64) -> Result {
        self.update(false)?;
        // The PHY needs its reference clocks, voltage and current to
        // settle before the SerDes starts.
        fsleep(Delta::from_micros(1000));
        Ok(())
    }

    fn status(&self, _id: u64) -> Result<bool> {
        Ok(self.0.readl(REG_UFS_CFG1)? & UFS_PHY_SOFT_RESET != 0)
    }
}

/// The PHY reset offered for the host's node while this lives.
struct ResetProvider(FwNode);

impl Drop for ResetProvider {
    fn drop(&mut self) {
        reset::del_controller(&self.0);
    }
}

/// What the variant holds (Linux's `struct ufs_qcom_host`).
pub struct UfsQcomHost {
    name: String,
    /// The host controller's reset in the clock controller ("rst").
    core_reset: Option<ResetControl>,
    generic_phy: Phy,
    /// The device's reset pin, active low.
    device_reset: Option<GpioDesc>,
    /// The lane clocks: all the host's clocks, as Linux takes them.
    clks: Vec<Clk>,
    lane_clks_enabled: AtomicBool,
    /// The unipro core clock's cycles per microsecond.
    unipro_cycles_per_us: u32,
    hw_major: AtomicU32,
    /// What the host can do (`ufs_qcom_set_host_params`).
    host_params: HostParams,
    _reset_provider: Option<ResetProvider>,
}

impl UfsQcomHost {
    /// The variant from its parts; the probe gets them from the device
    /// tree.
    pub fn new(
        name: String,
        core_reset: Option<ResetControl>,
        generic_phy: Phy,
        device_reset: Option<GpioDesc>,
        clks: Vec<Clk>,
        unipro_rate_hz: u64,
    ) -> UfsQcomHost {
        // `ufs_qcom_set_core_clk_ctrl`: Linux takes the clock's highest
        // operating point, which it runs at once it scales the clocks up;
        // Kestrel does not scale and uses the rate it runs at.
        let unipro_cycles_per_us = if unipro_rate_hz == 0 {
            DEFAULT_UNIPRO_CYCLES_PER_US
        } else {
            unipro_rate_hz.div_ceil(1_000_000) as u32
        };
        UfsQcomHost {
            name,
            core_reset,
            generic_phy,
            device_reset,
            clks,
            lane_clks_enabled: AtomicBool::new(false),
            unipro_cycles_per_us,
            hw_major: AtomicU32::new(0),
            // `ufs_qcom_get_hs_gear`: HS-G3 before version 4.
            host_params: HostParams {
                hs_rx_gear: UFS_HS_G3,
                hs_tx_gear: UFS_HS_G3,
                ..HostParams::default()
            },
            _reset_provider: None,
        }
    }

    fn enable_lane_clks(&self) -> Result {
        if self.lane_clks_enabled.load(Ordering::Acquire) {
            return Ok(());
        }
        clk::bulk_prepare_enable(&self.clks)?;
        self.lane_clks_enabled.store(true, Ordering::Release);
        Ok(())
    }

    fn disable_lane_clks(&self) {
        if self.lane_clks_enabled.swap(false, Ordering::AcqRel) {
            clk::bulk_disable_unprepare(&self.clks);
        }
    }

    /// `ufs_qcom_host_reset`: the whole controller, by the clock
    /// controller's reset.
    fn host_reset(&self) -> Result {
        let Some(core_reset) = &self.core_reset else {
            return Ok(());
        };
        core_reset.assert().inspect_err(|error| {
            pr_err!("{}: core_reset assert failed, err = {error:?}\n", self.name)
        })?;
        // At least 3-4 sleep clock (32.7 kHz) cycles, about 125 us.
        fsleep(Delta::from_micros(200));
        core_reset.deassert().inspect_err(|error| {
            pr_err!(
                "{}: core_reset deassert failed, err = {error:?}\n",
                self.name
            )
        })?;
        fsleep(Delta::from_micros(1000));
        Ok(())
    }

    /// `ufs_qcom_power_up_sequence`: reset the host, then initialise the
    /// PHY for HS rate B at gear 2 (version 3 controllers have one PHY
    /// init sequence) and calibrate it.
    fn power_up_sequence(&self, hba: &Hba) -> Result {
        self.host_reset()?;
        let phy = &self.generic_phy;
        if phy.power_count() > 0 {
            phy.power_off()?;
        }
        phy.init()
            .inspect_err(|error| pr_err!("{}: phy init failed, ret = {error:?}\n", self.name))?;
        let result = (|| {
            phy.set_mode(PhyMode::UfsHsB, UFS_HS_G2)?;
            phy.power_on().inspect_err(|error| {
                pr_err!("{}: phy power on failed, ret = {error:?}\n", self.name)
            })?;
            phy.calibrate()
                .inspect_err(|error| pr_err!("{}: Failed to calibrate PHY: {error:?}\n", self.name))
        })();
        if let Err(error) = result {
            let _ = phy.exit();
            return Err(error);
        }
        // `ufs_qcom_select_unipro_mode`.
        hba.rmwl(QUNIPRO_SEL, QUNIPRO_SEL, REG_UFS_CFG1)?;
        if self.hw_major.load(Ordering::Acquire) >= 5 {
            hba.rmwl(QUNIPRO_G4_SEL, 0, REG_UFS_CFG0)?;
        }
        Ok(())
    }

    /// `ufs_qcom_check_hibern8`: after the controller is enabled, the
    /// PHY's transmitter moves from DISABLED to HIBERN8.
    fn check_hibern8(&self, hba: &Hba) -> Result {
        let attr = uic_arg_mib_sel(MPHY_TX_FSM_STATE, 0);
        let state = kernel::io::poll::read_poll_timeout(
            || hba.dme_get_sel(attr),
            |state| *state == TX_FSM_HIBERN8,
            Delta::from_micros(200),
            Delta::from_millis(HBRN8_POLL_TOUT_MS),
        );
        match state {
            Ok(_) => Ok(()),
            Err(error) if error == ETIMEDOUT => {
                let state = hba.dme_get_sel(attr)?;
                pr_err!("{}: invalid TX_FSM_STATE = {state}\n", self.name);
                Err(EIO)
            }
            Err(error) => {
                pr_err!("{}: unable to get TX_FSM_STATE, err {error:?}\n", self.name);
                Err(error)
            }
        }
    }

    /// `ufs_qcom_dev_ref_clk_ctrl`: the device's reference clock on or
    /// off. Whether it is on is read from the register rather than
    /// remembered, so that a host reset that clears it is seen.
    fn dev_ref_clk_ctrl(&self, hba: &Hba, enable: bool) -> Result {
        let value = hba.readl(REG_UFS_CFG1)?;
        if (value & DEV_REF_CLK_EN != 0) == enable {
            return Ok(());
        }
        if !enable {
            // The device needs the clock for a while after it leaves
            // high speed.
            fsleep(Delta::from_micros(REF_CLK_GATING_WAIT_US + 10));
        }
        let value = if enable {
            value | DEV_REF_CLK_EN
        } else {
            value & !DEV_REF_CLK_EN
        };
        hba.writel(value, REG_UFS_CFG1)?;
        // Make sure the write reached the hardware, then let the clock
        // settle for 1 us before the link uses it.
        hba.readl(REG_UFS_CFG1)?;
        if enable {
            fsleep(Delta::from_micros(1));
        }
        Ok(())
    }

    /// `ufs_qcom_set_core_clk_ctrl` for controllers before version 4:
    /// the unipro clock's cycles per microsecond, and no divider.
    fn set_core_clk_ctrl(&self, hba: &Hba) -> Result {
        let cycles = self.unipro_cycles_per_us;
        if cycles > CLK_1US_CYCLES_MASK {
            return Err(ERANGE);
        }
        let attr = uic_arg_mib_sel(DME_VS_CORE_CLK_CTRL, 0);
        let mut value = hba.dme_get_sel(attr)?;
        value &= !CLK_1US_CYCLES_MASK;
        value |= cycles;
        value &= !DME_VS_CORE_CLK_CTRL_CORE_CLK_DIV_EN_BIT;
        hba.dme_set(attr, value)
    }
}

impl VariantOps for UfsQcomHost {
    fn name(&self) -> &'static str {
        "qcom"
    }

    /// `ufs_qcom_init`, after its resources are got: the controller's
    /// version, and the PHY powered (`ufs_qcom_setup_clocks`).
    fn init(&self, hba: &Hba) -> Result {
        let version = HwVersion::from_register(hba.readl(REG_UFS_HW_VERSION)?);
        pr_info!(
            "{}: Qualcomm UFS controller {}.{}.{}\n",
            self.name,
            version.major,
            version.minor,
            version.step
        );
        if version.major != 3 {
            pr_err!(
                "{}: controller version {} is not supported\n",
                self.name,
                version.major
            );
            return Err(ENODEV);
        }
        self.hw_major.store(version.major, Ordering::Release);
        self.generic_phy
            .power_on()
            .inspect_err(|error| pr_err!("{}: phy power on failed, ret = {error:?}\n", self.name))
    }

    /// `ufs_qcom_exit`.
    fn exit(&self, _hba: &Hba) {
        self.disable_lane_clks();
        let _ = self.generic_phy.power_off();
        let _ = self.generic_phy.exit();
    }

    /// `ufs_qcom_device_reset`: a pulse on the reset pin. The device
    /// detects pulses of 1 us.
    fn device_reset(&self, _hba: &Hba) -> Result {
        let Some(pin) = &self.device_reset else {
            return Err(EOPNOTSUPP);
        };
        pin.set_value(true)?;
        fsleep(Delta::from_micros(10));
        pin.set_value(false)?;
        fsleep(Delta::from_micros(10));
        Ok(())
    }

    /// `ufs_qcom_hce_enable_notify`. Before: power up the PHY, then the
    /// lane clocks, which come from its PLL. After: the PHY reached
    /// HIBERN8 (Linux reports a failure and goes on, as here).
    fn hce_enable_notify(&self, hba: &Hba, post: bool) -> Result {
        if !post {
            self.power_up_sequence(hba)?;
            return self.enable_lane_clks();
        }
        let _ = self.check_hibern8(hba);
        Ok(())
    }

    /// `ufs_qcom_link_startup_notify`, before: the unipro clock's cycles
    /// (`ufs_qcom_cfg_timers` changes nothing on version 3 without
    /// interrupt aggregation), and no line control commands on the
    /// host's lanes.
    fn link_startup_notify(&self, hba: &Hba, post: bool) -> Result {
        if post {
            return Ok(());
        }
        if self.set_core_clk_ctrl(hba).is_err() {
            pr_err!("{}: cfg core clk ctrl failed\n", self.name);
        }
        hba.disable_host_tx_lcc()
    }

    /// `ufs_qcom_negotiate_pwr_mode`.
    fn negotiate_pwr_mode(&self, _hba: &Hba, dev_max: &PaLayerAttr) -> Result<PaLayerAttr> {
        ufshcd_pltfrm::negotiate_pwr_params(&self.host_params, dev_max)
    }

    /// `ufs_qcom_pwr_change_notify`. Before: the device's reference
    /// clock on when going to high speed, and the transmitter's
    /// de-emphasis for devices that need it. After: the clock off when
    /// leaving high speed. (Linux's interconnect votes are left out:
    /// the boot loader's stay.)
    fn pwr_change_notify(&self, hba: &Hba, post: bool, params: &PaLayerAttr) -> Result {
        let current = hba.pwr_info();
        if !post {
            if !current.is_hs() && params.is_hs() {
                self.dev_ref_clk_ctrl(hba, true)?;
            }
            if hba.dev_quirks() & UFS_DEVICE_QUIRK_PA_TX_DEEMPHASIS_TUNING != 0 {
                // `ufs_qcom_set_tx_hs_equalizer`.
                let value = if params.gear_tx == 5 {
                    DEEMPHASIS_3_5_DB
                } else {
                    NO_DEEMPHASIS
                };
                for lane in 0..params.lane_tx {
                    if hba
                        .dme_set(uic_arg_mib_sel(TX_HS_EQUALIZER, lane), value)
                        .is_err()
                    {
                        pr_err!("{}: failed equalizer lane {lane}\n", self.name);
                    }
                }
            }
        } else if current.is_hs() && !params.is_hs() {
            self.dev_ref_clk_ctrl(hba, false)?;
        }
        Ok(())
    }

    /// `ufs_qcom_fixup_dev_quirks`.
    fn fixup_dev_quirks(&self, manufacturer: u16) -> u32 {
        ufs_quirks::fixup_dev_quirks(UFS_QCOM_DEV_FIXUPS, manufacturer)
    }

    /// `ufs_qcom_apply_dev_quirks` (the TX adapt fix-up is for version 7
    /// only).
    fn apply_dev_quirks(&self, hba: &Hba) -> Result {
        let quirks = hba.dev_quirks();
        let mut result = Ok(());
        if quirks & ufs_quirks::UFS_DEVICE_QUIRK_HOST_PA_SAVECONFIGTIME != 0 {
            // `ufs_qcom_quirk_host_pa_saveconfigtime`: let the MSBs of
            // PA_SaveConfigTime extend it.
            result = hba
                .dme_get(PA_VS_CONFIG_REG1)
                .and_then(|value| hba.dme_set(uic_arg_mib(PA_VS_CONFIG_REG1), value | 1 << 12));
        }
        if quirks & UFS_DEVICE_QUIRK_PA_TX_HSG1_SYNC_LENGTH != 0 {
            // `ufs_qcom_override_pa_tx_hsg1_sync_len`.
            if let Err(error) = hba.dme_peer_set(
                uic_arg_mib(PA_TX_HSG1_SYNC_LENGTH),
                PA_TX_HSG1_SYNC_LENGTH_VAL,
            ) {
                pr_err!(
                    "{}: Failed ({error:?}) set PA_TX_HSG1_SYNC_LENGTH\n",
                    self.name
                );
            }
        }
        result
    }
}

pub struct UfsQcomDriver;

kernel::of_device_table!(
    UFS_QCOM_OF_MATCH,
    <UfsQcomDriver as platform::Driver>::IdInfo,
    [(of::DeviceId::new(c"qcom,ufshc"), ())]
);

/// A bound controller.
pub struct UfsQcom<'bound>(UfshcdPltfrm<'bound>);

impl platform::Driver for UfsQcomDriver {
    type IdInfo = ();
    type Data<'bound> = UfsQcom<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&UFS_QCOM_OF_MATCH);

    /// `ufs_qcom_probe`: the platform glue with this variant, whose
    /// resources `ufs_qcom_init` gets here.
    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<UfsQcom<'bound>, Error> + 'bound {
        let dev = pdev.as_ref();
        let pltfrm = ufshcd_pltfrm::init(pdev, |regs| {
            let node = dev.fwnode().ok_or(ENODEV)?.clone();
            let name = String::from(dev.name().to_str().map_err(|_| EINVAL)?);
            let core_reset = ResetControl::get_optional(dev, Some(c"rst"))?;
            // The PHY's reset; failing to offer it is not fatal in Linux,
            // and cannot fail here.
            reset::add_controller(&node, Arc::new(PhyReset(regs.clone())), 1);
            let provider = ResetProvider(node);
            let generic_phy = Phy::get(dev, c"ufsphy")?;
            let clks = clk::bulk_get_all(dev)?;
            let unipro = kernel::clk::OptionalClk::get(dev, Some(c"core_clk_unipro"))?;
            // Last: getting the pin drives it, holding the device in
            // reset until `device_reset`, as in Linux.
            let device_reset = GpioDesc::get_optional(dev, Some(c"reset"), GpiodFlags::OutHigh)
                .inspect_err(|error| {
                    pr_err!("{name}: Failed to acquire device reset gpio: {error:?}\n")
                })?;
            let mut host = UfsQcomHost::new(
                name,
                core_reset,
                generic_phy,
                device_reset,
                clks,
                unipro.rate().as_hz(),
            );
            host._reset_provider = Some(provider);
            Ok(Arc::new(host) as Arc<dyn VariantOps>)
        })?;
        Ok(UfsQcom(pltfrm))
    }

    /// `ufs_qcom_remove`.
    fn unbind<'bound>(
        _dev: &'bound platform::Device<Core<'_>>,
        this: core::pin::Pin<&UfsQcom<'bound>>,
    ) {
        this.0.remove();
    }
}

kernel::module_platform_driver! {
    type: UfsQcomDriver,
    name: "ufshcd-qcom",
    authors: ["The Linux Foundation"],
    description: "Qualcomm UFS host controller driver",
    license: "GPL v2",
}
