// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2011-2013 Samsung India Software Operations
// Copyright (c) 2013-2016, The Linux Foundation. All rights reserved.

// Translated in part from Linux 7.3.5's drivers/ufs/core/ufshcd.c (by
// Santosh Yaraganavi, Vinayak Holikatti and others), which is
// GPL-2.0-or-later; this translation uses it under version 2, as the rest
// of the tree is: enabling the controller, UIC commands, link startup,
// making the controller operational, NOP OUT and fDeviceInit, queries,
// the device's quirks, the power mode change, building UTP transfer
// requests and reading their responses. The SCSI host is
// Kestrel's `kernel::scsi`.

//! The UFS host controller core (Linux's `ufshcd`), for the glue drivers
//! of particular controllers.
//!
//! A glue driver maps the registers ([`Regs`]), describes the variant
//! ([`VariantOps`]: hooks around enabling the controller and starting the
//! link, and whether the host may write), makes an [`Hba`], routes its
//! interrupt to [`Interrupt`], runs [`Hba::init`] and adds the SCSI host
//! with [`Hba::add_scsi_host`].
//!
//! Differences from Linux, all on the side of doing less:
//! - Single doorbell mode only (no MCQ), no interrupt aggregation, no
//!   power management, no WriteBooster, no crypto. Of task management,
//!   QUERY TASK and ABORT TASK, for a command that times out; if that
//!   fails the host is reset and restored (`ufshcd_reset_and_restore`).
//! - The link changes to the fastest power mode both ends can do, as
//!   in Linux, unless the device's `bRefClkFreq` would have to be
//!   written first; if the change fails the link stays in PWM. No
//!   hibern8, no gear scaling, no TX equalisation training.
//! - Data goes through one DMA buffer per slot, of [`MAX_TRANSFER`]
//!   bytes, described by one PRD entry.
//! - Query requests are limited to reads, and to setting fDeviceInit
//!   ([`query_allowed`]): nothing else the device keeps is changed.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::{Bound, Device};
use kernel::dma::Coherent;
use kernel::irq;
use kernel::prelude::*;
use kernel::scsi::{self, Command, DataDirection, HostConfig, HostTemplate};
use kernel::sync::Mutex;
use kernel::time::Delta;
use kernel::time::delay::fsleep;
use kestrel_core::sync::SpinLock;

use crate::ufs_quirks;
use crate::ufshci::*;

/// The largest transfer of one command: one slot's DMA buffer.
pub const MAX_TRANSFER: usize = 128 * 1024;

/// The most SCSI commands outstanding at once.
pub const MAX_QUEUE: u32 = 8;

/// The slot device management commands (NOP OUT, queries) use; SCSI tag
/// `t` uses slot `t + 1` (Linux's `UFSHCD_NUM_RESERVED` at the low end).
const DEV_SLOT: usize = 0;

/// The bytes of one command descriptor: request and response UPIU and
/// one PRD entry, rounded up to 128 bytes as UFSHCI requires.
const UCD_SIZE: usize = (2 * ALIGNED_UPIU_SIZE + PRDT_ENTRY_SIZE + 127) & !127;

const NOP_OUT_RETRIES: u32 = 10;
const NOP_OUT_TIMEOUT_MS: u32 = 50;
const QUERY_REQ_RETRIES: u32 = 3;
const QUERY_REQ_TIMEOUT_MS: u32 = 1500;
const FDEVICEINIT_COMPL_TIMEOUT_MS: u32 = 1500;
const DME_LINKSTARTUP_RETRIES: u32 = 3;
const UIC_CMD_TIMEOUT_MS: u32 = 500;
/// Linux's `UFS_UIC_COMMAND_RETRIES`, for peer accesses.
const UFS_UIC_COMMAND_RETRIES: u32 = 3;
/// Linux's `TM_CMD_TIMEOUT`.
const TM_CMD_TIMEOUT_MS: u32 = 100;
/// Linux's `MAX_HOST_RESET_RETRIES`.
const MAX_HOST_RESET_RETRIES: u32 = 5;
/// The task management slot this driver uses: one request at a time.
const TM_SLOT: usize = 0;

/// The interrupts the core handles; UIC command completion is polled.
const UFSHCD_ENABLE_INTRS: u32 = UTP_TRANSFER_REQ_COMPL | UTP_TASK_REQ_COMPL | UFSHCD_ERROR_MASK;

/// The controller's registers, as the glue driver maps them. Accesses
/// fail once the driver is unbound.
pub trait Regs: Send + Sync {
    fn readl(&self, offset: usize) -> Result<u32>;
    fn writel(&self, value: u32, offset: usize) -> Result;
}

/// What a controller variant adds (Linux's `ufs_hba_variant_ops`).
pub trait VariantOps: Send + Sync {
    fn name(&self) -> &'static str;

    /// Whether commands that change what the device stores may reach
    /// it. Read-only unless the variant says otherwise.
    fn writable(&self) -> bool {
        false
    }

    /// Once, before the device is reset and the controller enabled.
    fn init(&self, _hba: &Hba) -> Result {
        Ok(())
    }

    /// Undo [`VariantOps::init`], once the controller is stopped.
    fn exit(&self, _hba: &Hba) {}

    /// Reset the device (by its reset pin); `EOPNOTSUPP` without one.
    fn device_reset(&self, _hba: &Hba) -> Result {
        Err(EOPNOTSUPP)
    }

    /// Before (`post == false`) and after the controller is enabled.
    fn hce_enable_notify(&self, _hba: &Hba, _post: bool) -> Result {
        Ok(())
    }

    /// Before and after each link startup.
    fn link_startup_notify(&self, _hba: &Hba, _post: bool) -> Result {
        Ok(())
    }

    /// The power mode to ask for, from the most the link can do
    /// (`negotiate_pwr_mode`); `ENOTSUPP` to take that as it is.
    fn negotiate_pwr_mode(&self, _hba: &Hba, _dev_max: &PaLayerAttr) -> Result<PaLayerAttr> {
        Err(ENOTSUPP)
    }

    /// Before (`post == false`) and after a power mode change to
    /// `params`; [`Hba::pwr_info`] is the mode before the change in the
    /// first call and `params` in the second.
    fn pwr_change_notify(&self, _hba: &Hba, _post: bool, _params: &PaLayerAttr) -> Result {
        Ok(())
    }

    /// The variant's own device quirks, from the manufacturer
    /// (`fixup_dev_quirks`).
    fn fixup_dev_quirks(&self, _manufacturer: u16) -> u32 {
        0
    }

    /// Set the link up for the device's quirks, before the power mode
    /// change (`apply_dev_quirks`).
    fn apply_dev_quirks(&self, _hba: &Hba) -> Result {
        Ok(())
    }
}

/// A link power mode (Linux's `struct ufs_pa_layer_attr`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaLayerAttr {
    pub gear_rx: u32,
    pub gear_tx: u32,
    pub lane_rx: u32,
    pub lane_tx: u32,
    pub pwr_rx: u32,
    pub pwr_tx: u32,
    pub hs_rate: u32,
}

impl PaLayerAttr {
    /// The mode after power on (`ufshcd_init_pwr_info`).
    pub const POWER_ON: PaLayerAttr = PaLayerAttr {
        gear_rx: UFS_PWM_G1,
        gear_tx: UFS_PWM_G1,
        lane_rx: UFS_LANE_1,
        lane_tx: UFS_LANE_1,
        pwr_rx: SLOWAUTO_MODE,
        pwr_tx: SLOWAUTO_MODE,
        hs_rate: 0,
    };

    /// Both directions in high speed (`ufshcd_is_hs_mode`).
    pub fn is_hs(&self) -> bool {
        matches!(self.pwr_rx, FAST_MODE | FASTAUTO_MODE)
            && matches!(self.pwr_tx, FAST_MODE | FASTAUTO_MODE)
    }
}

/// Which query requests may reach the device: reads of descriptors,
/// attributes and flags, and setting fDeviceInit, which starts the
/// device's own initialisation and changes nothing it stores.
pub fn query_allowed(opcode: u8, idn: u8) -> bool {
    match opcode {
        UPIU_QUERY_OPCODE_READ_DESC | UPIU_QUERY_OPCODE_READ_ATTR | UPIU_QUERY_OPCODE_READ_FLAG => {
            true
        }
        UPIU_QUERY_OPCODE_SET_FLAG => idn == QUERY_FLAG_IDN_FDEVICEINIT,
        _ => false,
    }
}

/// The state the interrupt handler and the submitters share.
struct Slots {
    /// Slots whose doorbell was rung and not yet seen finished.
    outstanding: u32,
    /// The SCSI command in each slot.
    commands: Vec<Option<Arc<Command>>>,
}

/// A UFS host controller (Linux's `struct ufs_hba`).
pub struct Hba {
    name: String,
    regs: Arc<dyn Regs>,
    variant: Arc<dyn VariantOps>,
    can_queue: u32,
    utrdl: Coherent<[u8]>,
    utmrdl: Coherent<[u8]>,
    ucdl: Coherent<[u8]>,
    /// One per SCSI slot (slot 1 on).
    buffers: Vec<Coherent<[u8]>>,
    slots: SpinLock<Slots>,
    /// Error interrupts reported, to bound the messages.
    errors_reported: core::sync::atomic::AtomicU32,
    /// No interrupt reaches the driver: completions are polled.
    polled: core::sync::atomic::AtomicBool,
    /// One task management request at a time.
    tm: Mutex<()>,
    /// A host reset is under way: new commands are told to wait.
    resetting: core::sync::atomic::AtomicBool,
    /// The link's power mode, and the most it can do once known.
    pwr_info: SpinLock<PaLayerAttr>,
    max_pwr_info: SpinLock<Option<PaLayerAttr>>,
    /// The device's quirks (`ufs_quirks`), once its descriptor is read.
    dev_quirks: core::sync::atomic::AtomicU32,
    /// The device reference clock's `bRefClkFreq` value, if the glue
    /// driver knows the clock.
    dev_ref_clk_freq: core::sync::atomic::AtomicU32,
    /// A change to high speed failed: the link stays in PWM.
    hs_refused: core::sync::atomic::AtomicBool,
}

/// The `bRefClkFreq` value of a reference clock rate
/// (`ufs_get_bref_clk_from_hz`), `None` for a rate a device cannot take.
pub fn bref_clk_from_hz(hz: u64) -> Option<u32> {
    match hz {
        19_200_000 => Some(0),
        26_000_000 => Some(1),
        38_400_000 => Some(2),
        52_000_000 => Some(3),
        _ => None,
    }
}

/// No reference clock rate known (`REF_CLK_FREQ_INVAL`).
const REF_CLK_FREQ_INVAL: u32 = u32::MAX;

/// Wait up to `timeout_ms` for `done`, looking every `interval_us`.
fn poll(timeout_ms: u32, interval_us: u32, mut done: impl FnMut() -> Result<bool>) -> Result<bool> {
    let tries = (u64::from(timeout_ms) * 1000 / u64::from(interval_us.max(1))).max(1);
    for _ in 0..tries {
        if done()? {
            return Ok(true);
        }
        fsleep(Delta::from_micros(i64::from(interval_us)));
    }
    done()
}

fn be16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

impl Hba {
    /// Read the capabilities and allocate the request lists, command
    /// descriptors and buffers on `dev`, which must be able to do DMA.
    pub fn new(
        dev: &Device<Bound>,
        name: String,
        regs: Arc<dyn Regs>,
        variant: Arc<dyn VariantOps>,
    ) -> Result<Arc<Hba>> {
        let capabilities = regs.readl(REG_CONTROLLER_CAPABILITIES)?;
        let nutrs = (capabilities & MASK_TRANSFER_REQUESTS_SLOTS_SDB) as usize + 1;
        let nutmrs = ((capabilities & MASK_TASK_MANAGEMENT_REQUEST_SLOTS) >> 16) as usize + 1;
        if nutrs < 2 {
            pr_err!("{name}: {nutrs} transfer request slot: too few\n");
            return Err(ENODEV);
        }
        let can_queue = (nutrs as u32 - 1).min(MAX_QUEUE);
        let used = can_queue as usize + 1;
        let utrdl = Coherent::<u8>::zeroed_slice(dev, nutrs * UTRD_SIZE, GFP_KERNEL)?;
        let utmrdl = Coherent::<u8>::zeroed_slice(dev, nutmrs * 80, GFP_KERNEL)?;
        let ucdl = Coherent::<u8>::zeroed_slice(dev, used * UCD_SIZE, GFP_KERNEL)?;
        let mut buffers = Vec::new();
        for _ in 0..can_queue {
            buffers.push(Coherent::<u8>::zeroed_slice(dev, MAX_TRANSFER, GFP_KERNEL)?);
        }
        let version = regs.readl(REG_UFS_VERSION)?;
        pr_info!(
            "{name}: UFSHCI {}.{}, {nutrs} transfer slots ({can_queue} used for SCSI), {}\n",
            (version >> 8) & 0xff,
            (version >> 4) & 0xf,
            variant.name()
        );
        let hba = Hba {
            name,
            regs,
            variant,
            can_queue,
            utrdl,
            utmrdl,
            ucdl,
            buffers,
            slots: SpinLock::new(Slots {
                outstanding: 0,
                commands: (0..used).map(|_| None).collect(),
            }),
            errors_reported: core::sync::atomic::AtomicU32::new(0),
            polled: core::sync::atomic::AtomicBool::new(false),
            tm: Mutex::__new(()),
            resetting: core::sync::atomic::AtomicBool::new(false),
            pwr_info: SpinLock::new(PaLayerAttr::POWER_ON),
            max_pwr_info: SpinLock::new(None),
            dev_quirks: core::sync::atomic::AtomicU32::new(0),
            dev_ref_clk_freq: core::sync::atomic::AtomicU32::new(REF_CLK_FREQ_INVAL),
            hs_refused: core::sync::atomic::AtomicBool::new(false),
        };
        hba.host_memory_configure()?;
        Ok(Arc::new(hba))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn readl(&self, offset: usize) -> Result<u32> {
        self.regs.readl(offset)
    }

    pub fn writel(&self, value: u32, offset: usize) -> Result {
        self.regs.writel(value, offset)
    }

    /// Linux's `ufshcd_host_memory_configure`: point each used slot's
    /// descriptor at its command descriptor.
    fn host_memory_configure(&self) -> Result {
        for slot in 0..=self.can_queue as usize {
            let at = slot * UTRD_SIZE;
            let ucd = self.ucdl.dma_address() + (slot * UCD_SIZE) as u64;
            self.utrdl
                .write_slice(at + UTRD_UCD_BASE, &ucd.to_le_bytes())?;
            let response = ((ALIGNED_UPIU_SIZE >> 2) as u16).to_le_bytes();
            self.utrdl
                .write_slice(at + UTRD_RESPONSE_LENGTH, &response)?;
            self.utrdl
                .write_slice(at + UTRD_RESPONSE_OFFSET, &response)?;
            let prdt = (((2 * ALIGNED_UPIU_SIZE) >> 2) as u16).to_le_bytes();
            self.utrdl.write_slice(at + UTRD_PRDT_OFFSET, &prdt)?;
        }
        Ok(())
    }

    /// Wait until `(register & mask) == value` (`ufshcd_wait_for_register`).
    fn wait_for_register(
        &self,
        register: usize,
        mask: u32,
        value: u32,
        interval_us: u32,
        timeout_ms: u32,
    ) -> Result {
        if poll(timeout_ms, interval_us, || {
            Ok(self.readl(register)? & mask == value)
        })? {
            Ok(())
        } else {
            Err(ETIMEDOUT)
        }
    }

    fn is_hba_active(&self) -> Result<bool> {
        Ok(self.readl(REG_CONTROLLER_ENABLE)? & CONTROLLER_ENABLE != 0)
    }

    /// Linux's `ufshcd_hba_stop`: put the controller in reset.
    pub fn stop(&self) -> Result {
        self.writel(CONTROLLER_DISABLE, REG_CONTROLLER_ENABLE)?;
        let result = self.wait_for_register(
            REG_CONTROLLER_ENABLE,
            CONTROLLER_ENABLE,
            CONTROLLER_DISABLE,
            10,
            1,
        );
        if result.is_err() {
            pr_err!("{}: Controller disable failed\n", self.name);
        }
        result
    }

    /// Linux's `ufshcd_hba_exit`: stop the controller and undo the
    /// variant's [`VariantOps::init`].
    pub fn exit(&self) {
        let _ = self.stop();
        self.variant.exit(self);
    }

    /// Linux's `ufshcd_hba_execute_hce`: reset and enable the controller.
    pub fn enable(&self) -> Result {
        for _ in 0..3 {
            if self.is_hba_active()? {
                // The stop is retried below if it did not take.
                let _ = self.stop();
            }
            self.variant.hce_enable_notify(self, false)?;
            self.writel(CONTROLLER_ENABLE, REG_CONTROLLER_ENABLE)?;
            // HCE reads 1, 0, then 1 again when the controller is done.
            fsleep(Delta::from_micros(100));
            if self
                .wait_for_register(
                    REG_CONTROLLER_ENABLE,
                    CONTROLLER_ENABLE,
                    CONTROLLER_ENABLE,
                    1000,
                    50,
                )
                .is_ok()
            {
                return self.variant.hce_enable_notify(self, true);
            }
            pr_err!("{}: Enabling the controller failed\n", self.name);
        }
        Err(EIO)
    }

    /// Send a UIC command and wait for it (`ufshcd_send_uic_cmd`), polling
    /// its completion. Returns argument 3, which DME_GET fills.
    pub fn send_uic_cmd(&self, command: u32, arg1: u32, arg2: u32, arg3: u32) -> Result<u32> {
        self.wait_for_register(
            REG_CONTROLLER_STATUS,
            UIC_COMMAND_READY,
            UIC_COMMAND_READY,
            100,
            UIC_CMD_TIMEOUT_MS,
        )
        .inspect_err(|_| {
            pr_err!(
                "{}: Controller not ready to accept UIC commands\n",
                self.name
            )
        })?;
        self.writel(UIC_COMMAND_COMPL, REG_INTERRUPT_STATUS)?;
        self.writel(arg1, REG_UIC_COMMAND_ARG_1)?;
        self.writel(arg2, REG_UIC_COMMAND_ARG_2)?;
        self.writel(arg3, REG_UIC_COMMAND_ARG_3)?;
        self.writel(command, REG_UIC_COMMAND)?;
        let finished = poll(UIC_CMD_TIMEOUT_MS, 100, || {
            Ok(self.readl(REG_INTERRUPT_STATUS)? & UIC_COMMAND_COMPL != 0)
        })?;
        if !finished {
            pr_err!("{}: UIC command {command:#x} timed out\n", self.name);
            return Err(ETIMEDOUT);
        }
        self.writel(UIC_COMMAND_COMPL, REG_INTERRUPT_STATUS)?;
        let result = self.readl(REG_UIC_COMMAND_ARG_2)? & MASK_UIC_COMMAND_RESULT;
        if result != UIC_CMD_RESULT_SUCCESS {
            pr_err!(
                "{}: UIC command {command:#x} failed: result {result:#x}\n",
                self.name
            );
            return Err(EIO);
        }
        self.readl(REG_UIC_COMMAND_ARG_3)
    }

    /// DME_GET of a local attribute.
    pub fn dme_get(&self, attr: u32) -> Result<u32> {
        self.dme_get_sel(uic_arg_mib(attr))
    }

    /// DME_GET of a local attribute by its selector argument
    /// ([`uic_arg_mib_sel`]).
    pub fn dme_get_sel(&self, attr_sel: u32) -> Result<u32> {
        self.send_uic_cmd(UIC_CMD_DME_GET, attr_sel, 0, 0)
    }

    /// DME_SET of a local attribute (`ufshcd_dme_set`): the host's own
    /// UniPro and M-PHY settings, nothing the device stores.
    pub fn dme_set(&self, attr_sel: u32, value: u32) -> Result {
        self.send_uic_cmd(UIC_CMD_DME_SET, attr_sel, 0, value)
            .map(|_| ())
    }

    /// DME_PEER_GET of an attribute of the device's end of the link
    /// (`ufshcd_dme_peer_get`, tried up to three times).
    pub fn dme_peer_get(&self, attr_sel: u32) -> Result<u32> {
        let mut last = Err(EIO);
        for _ in 0..UFS_UIC_COMMAND_RETRIES {
            last = self.send_uic_cmd(UIC_CMD_DME_PEER_GET, attr_sel, 0, 0);
            if last.is_ok() {
                break;
            }
        }
        last
    }

    /// DME_PEER_SET (`ufshcd_dme_peer_set`): a UniPro setting of the
    /// device's end of the link, which the device forgets at its next
    /// reset; nothing it stores.
    pub fn dme_peer_set(&self, attr_sel: u32, value: u32) -> Result {
        let mut last = Err(EIO);
        for _ in 0..UFS_UIC_COMMAND_RETRIES {
            last = self
                .send_uic_cmd(UIC_CMD_DME_PEER_SET, attr_sel, 0, value)
                .map(|_| ());
            if last.is_ok() {
                break;
            }
        }
        last
    }

    /// Read, change the bits in `mask` to `value`, write
    /// (`ufshcd_rmwl`).
    pub fn rmwl(&self, mask: u32, value: u32, offset: usize) -> Result {
        let old = self.readl(offset)?;
        self.writel(old & !mask | value & mask, offset)
    }

    /// Linux's `ufshcd_disable_host_tx_lcc`: no line control commands on
    /// the host's transmit lanes.
    pub fn disable_host_tx_lcc(&self) -> Result {
        let lanes = self.dme_get(PA_CONNECTEDTXDATALANES)?;
        for lane in 0..lanes {
            self.dme_set(
                uic_arg_mib_sel(TX_LCC_ENABLE, uic_arg_mphy_tx_gen_sel_index(lane)),
                0,
            )
            .inspect_err(|error| {
                pr_err!(
                    "{}: TX LCC Disable failed, peer = 0, lane = {lane}, err = {error:?}\n",
                    self.name
                )
            })?;
        }
        Ok(())
    }

    fn is_device_present(&self) -> Result<bool> {
        Ok(self.readl(REG_CONTROLLER_STATUS)? & DEVICE_PRESENT != 0)
    }

    /// Linux's `ufshcd_link_startup`, then `ufshcd_make_hba_operational`.
    fn link_startup(&self) -> Result {
        let mut retries = DME_LINKSTARTUP_RETRIES;
        loop {
            self.variant.link_startup_notify(self, false)?;
            let result = self
                .send_uic_cmd(UIC_CMD_DME_LINK_STARTUP, 0, 0, 0)
                .map(|_| ());
            if result.is_ok() && !self.is_device_present()? {
                pr_err!("{}: Device not present\n", self.name);
                return Err(ENXIO);
            }
            match result {
                Ok(()) => break,
                Err(error) if retries == 0 => {
                    pr_err!("{}: link startup failed {error:?}\n", self.name);
                    return Err(error);
                }
                // The link may have been lost: reset the local UniPro
                // and try again.
                Err(_) => self.enable()?,
            }
            retries -= 1;
        }
        self.variant.link_startup_notify(self, true)?;
        // LINERESET during link startup set UECPA; reading clears it.
        self.readl(REG_UIC_ERROR_CODE_PHY_ADAPTER_LAYER)?;
        self.make_operational()
    }

    /// Linux's `ufshcd_make_hba_operational`.
    fn make_operational(&self) -> Result {
        self.writel(UFSHCD_ENABLE_INTRS, REG_INTERRUPT_ENABLE)?;
        self.writel(0, REG_UTP_TRANSFER_REQ_INT_AGG_CONTROL)?;
        let utrdl = self.utrdl.dma_address();
        let utmrdl = self.utmrdl.dma_address();
        self.writel(utrdl as u32, REG_UTP_TRANSFER_REQ_LIST_BASE_L)?;
        self.writel((utrdl >> 32) as u32, REG_UTP_TRANSFER_REQ_LIST_BASE_H)?;
        self.writel(utmrdl as u32, REG_UTP_TASK_REQ_LIST_BASE_L)?;
        self.writel((utmrdl >> 32) as u32, REG_UTP_TASK_REQ_LIST_BASE_H)?;
        if self.readl(REG_CONTROLLER_STATUS)? & UFSHCD_STATUS_READY != UFSHCD_STATUS_READY {
            pr_err!(
                "{}: Host controller not ready to process requests\n",
                self.name
            );
            return Err(EIO);
        }
        self.writel(
            UTP_TASK_REQ_LIST_RUN_STOP_BIT,
            REG_UTP_TASK_REQ_LIST_RUN_STOP,
        )?;
        self.writel(
            UTP_TRANSFER_REQ_LIST_RUN_STOP_BIT,
            REG_UTP_TRANSFER_REQ_LIST_RUN_STOP,
        )
    }

    /// The probe sequence of `ufshcd_init` and `ufshcd_probe_hba`, up to
    /// the SCSI host: enable, start the link, wait for the device, change
    /// to the fastest mode both ends can do.
    pub fn init(&self) -> Result {
        self.variant.init(self)?;
        self.device_reset();
        self.bring_up()?;
        self.print_pwr_info();
        Ok(())
    }

    /// Linux's `ufshcd_device_reset`: a variant without a reset pin
    /// leaves the device as it is.
    fn device_reset(&self) {
        match self.variant.device_reset(self) {
            Err(error) if error != EOPNOTSUPP => {
                pr_err!("{}: device reset failed: {error:?}\n", self.name)
            }
            _ => {}
        }
    }

    /// Enable the controller, start the link and wait for the device
    /// (`ufshcd_device_init` before the power mode): the link is in its
    /// power-on mode again.
    fn device_init(&self) -> Result {
        *self.pwr_info.lock() = PaLayerAttr::POWER_ON;
        self.enable()?;
        self.link_startup()?;
        self.verify_dev_init()?;
        self.complete_dev_init()
    }

    /// [`Hba::device_init`], then the change to high speed. If that
    /// fails, Linux's error handler resets the host and tries again; here
    /// the device is reset and the link brought up once more, to stay in
    /// PWM for good: slow, but the disks work.
    fn bring_up(&self) -> Result {
        self.device_init()?;
        if let Err(error) = self.gear_up() {
            pr_err!(
                "{}: Failed setting power mode, err = {error:?}; the link stays in PWM\n",
                self.name
            );
            self.hs_refused
                .store(true, core::sync::atomic::Ordering::Relaxed);
            let _ = self.stop();
            self.device_reset();
            self.device_init()?;
        }
        Ok(())
    }

    /// The link's power mode.
    pub fn pwr_info(&self) -> PaLayerAttr {
        *self.pwr_info.lock()
    }

    /// The device's quirks ([`crate::ufs_quirks`]).
    pub fn dev_quirks(&self) -> u32 {
        self.dev_quirks.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// The device reference clock's rate (`ufshcd_parse_dev_ref_clk_freq`),
    /// before [`Hba::init`].
    pub fn set_dev_ref_clk_hz(&self, hz: u64) {
        match bref_clk_from_hz(hz) {
            Some(value) => self
                .dev_ref_clk_freq
                .store(value, core::sync::atomic::Ordering::Relaxed),
            None => pr_err!("{}: invalid ref_clk setting = {hz}\n", self.name),
        }
    }

    /// The device descriptor's manufacturer, and the quirks the tables
    /// give it (`ufs_get_device_desc`, `ufs_fixup_device_setup`).
    fn get_device_desc(&self) -> Result {
        let desc = self
            .read_desc(QUERY_DESC_IDN_DEVICE, 0)
            .inspect_err(|error| {
                pr_err!(
                    "{}: Failed reading Device Desc. err = {error:?}\n",
                    self.name
                )
            })?;
        if desc.len() < DEVICE_DESC_PARAM_MANF_ID + 2 {
            return Err(EINVAL);
        }
        let manufacturer = be16(&desc[DEVICE_DESC_PARAM_MANF_ID..]);
        let quirks = ufs_quirks::fixup_dev_quirks(ufs_quirks::UFS_FIXUPS, manufacturer)
            | self.variant.fixup_dev_quirks(manufacturer);
        self.dev_quirks
            .store(quirks, core::sync::atomic::Ordering::Relaxed);
        pr_info!(
            "{}: device of manufacturer {manufacturer:#06x}, quirks {quirks:#x}\n",
            self.name
        );
        Ok(())
    }

    /// Linux's `ufshcd_get_max_pwr_mode`: the lanes connected and the
    /// fastest gear each end receives in.
    fn get_max_pwr_mode(&self) -> Result<PaLayerAttr> {
        let lane_rx = self.dme_get(PA_CONNECTEDRXDATALANES)?;
        let lane_tx = self.dme_get(PA_CONNECTEDTXDATALANES)?;
        if lane_rx == 0 || lane_tx == 0 || lane_rx > UFS_MAX_LANES || lane_tx > UFS_MAX_LANES {
            pr_err!(
                "{}: invalid connected lanes value. rx={lane_rx}, tx={lane_tx}\n",
                self.name
            );
            return Err(EINVAL);
        }
        if lane_rx != lane_tx {
            pr_err!(
                "{}: asymmetric connected lanes. rx={lane_rx}, tx={lane_tx}\n",
                self.name
            );
            return Err(EINVAL);
        }
        let mut info = PaLayerAttr {
            lane_rx,
            lane_tx,
            pwr_rx: FAST_MODE,
            pwr_tx: FAST_MODE,
            hs_rate: PA_HS_MODE_B,
            ..PaLayerAttr::default()
        };
        // The host's receive gears, then the device's, which are the
        // host's transmit gears; a zero HS gear means PWM only.
        info.gear_rx = self.dme_get(PA_MAXRXHSGEAR)?;
        if info.gear_rx == 0 {
            info.gear_rx = self.dme_get(PA_MAXRXPWMGEAR)?;
            info.pwr_rx = SLOW_MODE;
        }
        info.gear_tx = self.dme_peer_get(uic_arg_mib(PA_MAXRXHSGEAR))?;
        if info.gear_tx == 0 {
            info.gear_tx = self.dme_peer_get(uic_arg_mib(PA_MAXRXPWMGEAR))?;
            info.pwr_tx = SLOW_MODE;
        }
        if info.gear_rx == 0 || info.gear_tx == 0 {
            pr_err!(
                "{}: invalid max gears read: rx {}, tx {}\n",
                self.name,
                info.gear_rx,
                info.gear_tx
            );
            return Err(EINVAL);
        }
        Ok(info)
    }

    /// Linux's `ufshcd_quirk_tune_host_pa_tactivate`: make the device's
    /// PA_TACTIVATE longer than the host's.
    fn quirk_tune_host_pa_tactivate(&self) -> Result {
        const GRAN_TO_US: [u32; 6] = [1, 4, 8, 16, 32, 100];
        let granularity = self.dme_get(PA_GRANULARITY)?;
        let peer_granularity = self.dme_peer_get(uic_arg_mib(PA_GRANULARITY))?;
        for (who, value) in [("host", granularity), ("device", peer_granularity)] {
            if !(PA_GRANULARITY_MIN_VAL..=PA_GRANULARITY_MAX_VAL).contains(&value) {
                pr_err!("{}: invalid {who} PA_GRANULARITY {value}\n", self.name);
                return Err(EINVAL);
            }
        }
        let pa_tactivate = self.dme_get(PA_TACTIVATE)?;
        let peer_pa_tactivate = self.dme_peer_get(uic_arg_mib(PA_TACTIVATE))?;
        let unit = GRAN_TO_US[granularity as usize - 1];
        let peer_unit = GRAN_TO_US[peer_granularity as usize - 1];
        let pa_tactivate_us = pa_tactivate.saturating_mul(unit);
        if pa_tactivate_us >= peer_pa_tactivate.saturating_mul(peer_unit) {
            self.dme_peer_set(uic_arg_mib(PA_TACTIVATE), pa_tactivate_us / peer_unit + 1)?;
        }
        Ok(())
    }

    /// Linux's `ufshcd_tune_unipro_params`: the variant's settings for
    /// the device, then the general ones its quirks ask for.
    fn tune_unipro_params(&self) {
        if let Err(error) = self.variant.apply_dev_quirks(self) {
            pr_err!("{}: applying device quirks failed: {error:?}\n", self.name);
        }
        let quirks = self.dev_quirks();
        if quirks & ufs_quirks::UFS_DEVICE_QUIRK_PA_TACTIVATE != 0 {
            // 1 ms.
            let _ = self.dme_set(uic_arg_mib(PA_TACTIVATE), 10);
        }
        if quirks & ufs_quirks::UFS_DEVICE_QUIRK_HOST_PA_TACTIVATE != 0 {
            let _ = self.quirk_tune_host_pa_tactivate();
        }
        if quirks & ufs_quirks::UFS_DEVICE_QUIRK_PA_HIBER8TIME != 0 {
            // `ufshcd_quirk_override_pa_h8time`: 100 us longer.
            match self.dme_get(PA_HIBERN8TIME) {
                Ok(time) => {
                    if let Err(error) = self.dme_set(uic_arg_mib(PA_HIBERN8TIME), time + 1) {
                        pr_err!("{}: Failed updating PA_HIBERN8TIME: {error:?}\n", self.name);
                    }
                }
                Err(error) => {
                    pr_err!("{}: Failed to get PA_HIBERN8TIME: {error:?}\n", self.name)
                }
            }
        }
    }

    /// Linux's `ufshcd_set_dev_ref_clk` without its write: the device's
    /// `bRefClkFreq` must already match the clock. Kestrel changes
    /// nothing a device stores, so a device that expects another rate
    /// stays in PWM (`EROFS`).
    fn check_dev_ref_clk(&self) -> Result {
        let freq = self
            .dev_ref_clk_freq
            .load(core::sync::atomic::Ordering::Relaxed);
        if freq == REF_CLK_FREQ_INVAL {
            return Ok(());
        }
        let current = self
            .query_attr_read(QUERY_ATTR_IDN_REF_CLK_FREQ)
            .inspect_err(|error| {
                pr_err!(
                    "{}: failed reading bRefClkFreq. err = {error:?}\n",
                    self.name
                )
            })?;
        if current != freq {
            pr_err!(
                "{}: bRefClkFreq is {current}, the clock needs {freq}; not written\n",
                self.name
            );
            return Err(EROFS);
        }
        Ok(())
    }

    /// Linux's `ufshcd_device_params_init` (its part for the link) and
    /// `ufshcd_post_device_init`: the device's quirks and the fastest
    /// mode, once; the settings for the quirks and the change, at every
    /// bring-up.
    fn gear_up(&self) -> Result {
        if self.hs_refused.load(core::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        let known = *self.max_pwr_info.lock();
        let max = match known {
            Some(max) => max,
            None => {
                self.get_device_desc()?;
                let max = self.get_max_pwr_mode().inspect_err(|_| {
                    pr_err!("{}: Failed getting max supported power mode\n", self.name)
                })?;
                *self.max_pwr_info.lock() = Some(max);
                max
            }
        };
        self.tune_unipro_params();
        if !self.pwr_info().is_hs() {
            self.check_dev_ref_clk()?;
        }
        self.config_pwr_mode(&max)
    }

    /// Linux's `ufshcd_config_pwr_mode`: agree with the variant on a mode
    /// no faster than `desired`, and change to it.
    pub fn config_pwr_mode(&self, desired: &PaLayerAttr) -> Result {
        let params = match self.variant.negotiate_pwr_mode(self, desired) {
            Ok(params) => params,
            Err(error) => {
                if error != ENOTSUPP {
                    pr_err!(
                        "{}: Failed to negotiate power mode: {error:?}, use desired as is\n",
                        self.name
                    );
                }
                *desired
            }
        };
        // `ufshcd_change_power_mode`; Linux goes on when a notification
        // fails, as here.
        let _ = self.variant.pwr_change_notify(self, false, &params);
        self.dme_change_power_mode(&params)?;
        let _ = self.variant.pwr_change_notify(self, true, &params);
        Ok(())
    }

    /// Linux's `ufshcd_dme_change_power_mode`: set the gears, lanes,
    /// termination, HS series and the data link layer's timeouts, then
    /// start the change.
    fn dme_change_power_mode(&self, mode: &PaLayerAttr) -> Result {
        if *mode == self.pwr_info() {
            return Ok(());
        }
        let set = |attr, value| self.dme_set(uic_arg_mib(attr), value);
        let fast = |pwr| matches!(pwr, FAST_MODE | FASTAUTO_MODE);
        set(PA_RXGEAR, mode.gear_rx)?;
        set(PA_ACTIVERXDATALANES, mode.lane_rx)?;
        set(PA_RXTERMINATION, u32::from(fast(mode.pwr_rx)))?;
        set(PA_TXGEAR, mode.gear_tx)?;
        set(PA_ACTIVETXDATALANES, mode.lane_tx)?;
        set(PA_TXTERMINATION, u32::from(fast(mode.pwr_tx)))?;
        if fast(mode.pwr_rx) || fast(mode.pwr_tx) {
            set(PA_HSSERIES, mode.hs_rate)?;
        }
        for (attr, value) in [
            (PA_PWRMODEUSERDATA0, DL_FC0_PROTECTION_TIMEOUT_VAL_DEFAULT),
            (PA_PWRMODEUSERDATA1, DL_TC0_REPLAY_TIMEOUT_VAL_DEFAULT),
            (PA_PWRMODEUSERDATA2, DL_AFC0_REQ_TIMEOUT_VAL_DEFAULT),
            (PA_PWRMODEUSERDATA3, DL_FC1_PROTECTION_TIMEOUT_VAL_DEFAULT),
            (PA_PWRMODEUSERDATA4, DL_TC1_REPLAY_TIMEOUT_VAL_DEFAULT),
            (PA_PWRMODEUSERDATA5, DL_AFC1_REQ_TIMEOUT_VAL_DEFAULT),
            (
                DME_LOCAL_FC0_PROTECTION_TIMEOUT_VAL,
                DL_FC0_PROTECTION_TIMEOUT_VAL_DEFAULT,
            ),
            (
                DME_LOCAL_TC0_REPLAY_TIMEOUT_VAL,
                DL_TC0_REPLAY_TIMEOUT_VAL_DEFAULT,
            ),
            (
                DME_LOCAL_AFC0_REQ_TIMEOUT_VAL,
                DL_AFC0_REQ_TIMEOUT_VAL_DEFAULT,
            ),
        ] {
            set(attr, value)?;
        }
        self.uic_change_pwr_mode(mode.pwr_rx << 4 | mode.pwr_tx)
            .inspect_err(|error| pr_err!("{}: power mode change failed {error:?}\n", self.name))?;
        *self.pwr_info.lock() = *mode;
        Ok(())
    }

    /// Linux's `ufshcd_uic_change_pwr_mode` and `ufshcd_uic_pwr_ctrl`:
    /// setting PA_PWRMODE starts the change; when it ends the controller
    /// says how it went (UPMCRS), `PWR_LOCAL` if it worked.
    fn uic_change_pwr_mode(&self, mode: u32) -> Result {
        self.writel(UIC_POWER_MODE, REG_INTERRUPT_STATUS)?;
        self.send_uic_cmd(UIC_CMD_DME_SET, uic_arg_mib(PA_PWRMODE), 0, mode)?;
        let finished = poll(UIC_CMD_TIMEOUT_MS, 100, || {
            Ok(self.readl(REG_INTERRUPT_STATUS)? & UIC_POWER_MODE != 0)
        })?;
        if finished {
            self.writel(UIC_POWER_MODE, REG_INTERRUPT_STATUS)?;
        } else {
            // As Linux: the command itself completed, so the status may
            // still say how the change went.
            pr_err!(
                "{}: pwr ctrl cmd with mode {mode:#x} completion timeout, go check UPMCRS\n",
                self.name
            );
        }
        let status =
            (self.readl(REG_CONTROLLER_STATUS)? & UIC_POWER_MODE_CHANGE_REQ_STATUS_MASK) >> 8;
        if status != PWR_LOCAL {
            pr_err!(
                "{}: pwr ctrl cmd with mode {mode:#x} failed, host upmcrs:{status:#x}\n",
                self.name
            );
            return Err(EIO);
        }
        Ok(())
    }

    /// The link as link startup left it (`ufshcd_print_pwr_info`).
    fn print_pwr_info(&self) {
        let get = |attr| self.dme_get(attr).unwrap_or(u32::MAX);
        let (rx, tx) = (get(PA_RXGEAR), get(PA_TXGEAR));
        let (rx_lanes, tx_lanes) = (get(PA_CONNECTEDRXDATALANES), get(PA_CONNECTEDTXDATALANES));
        let mode = get(PA_PWRMODE);
        pr_info!(
            "{}: link up: gear rx {rx} tx {tx}, lanes rx {rx_lanes} tx {tx_lanes}, pwr mode {mode:#x}\n",
            self.name
        );
    }

    /// Fill `slot`'s descriptor header (`ufshcd_prepare_req_desc_hdr`)
    /// and PRD table, for `len` bytes in `direction` at `buffer`.
    fn prepare_slot(&self, slot: usize, direction: u8, buffer: u64, len: usize) -> Result {
        let at = slot * UTRD_SIZE;
        let header = [
            0,
            0,
            0,
            (UTP_CMD_TYPE_UFS_STORAGE << 4) | (direction << 1) | 1,
        ];
        self.utrdl.write_slice(at, &header)?;
        self.utrdl.write_slice(at + 4, &[0; 4])?;
        self.utrdl
            .write_slice(at + UTRD_OCS, &[OCS_INVALID_COMMAND_STATUS, 0, 0, 0])?;
        self.utrdl.write_slice(at + 12, &[0; 4])?;
        let entries: u16 = if len == 0 { 0 } else { 1 };
        self.utrdl
            .write_slice(at + UTRD_PRDT_LENGTH, &entries.to_le_bytes())?;
        if len > 0 {
            let mut entry = [0u8; PRDT_ENTRY_SIZE];
            entry[0..8].copy_from_slice(&buffer.to_le_bytes());
            entry[12..16].copy_from_slice(&((len - 1) as u32).to_le_bytes());
            self.ucdl
                .write_slice(slot * UCD_SIZE + 2 * ALIGNED_UPIU_SIZE, &entry)?;
        }
        Ok(())
    }

    /// Write a request UPIU to `slot` and clear its response.
    fn write_upiu(&self, slot: usize, upiu: &[u8; UPIU_SIZE]) -> Result {
        let ucd = slot * UCD_SIZE;
        self.ucdl.write_slice(ucd, upiu)?;
        self.ucdl
            .write_slice(ucd + ALIGNED_UPIU_SIZE, &[0; UPIU_SIZE])
    }

    fn response(&self, slot: usize) -> Result<[u8; UPIU_SIZE]> {
        let mut response = [0u8; UPIU_SIZE];
        self.ucdl
            .read_slice(slot * UCD_SIZE + ALIGNED_UPIU_SIZE, &mut response)?;
        Ok(response)
    }

    fn ocs(&self, slot: usize) -> Result<u8> {
        let mut ocs = [0u8];
        self.utrdl
            .read_slice(slot * UTRD_SIZE + UTRD_OCS, &mut ocs)?;
        Ok(ocs[0] & MASK_OCS)
    }

    /// Ring `slot`'s doorbell, with `command` recorded for it.
    fn ring(&self, slot: usize, command: Option<Arc<Command>>) -> Result {
        let mut slots = self.slots.lock();
        if slots.outstanding & (1 << slot) != 0 {
            return Err(EBUSY);
        }
        slots.commands[slot] = command;
        slots.outstanding |= 1 << slot;
        if let Err(error) = self.writel(1 << slot, REG_UTP_TRANSFER_REQ_DOOR_BELL) {
            slots.outstanding &= !(1 << slot);
            slots.commands[slot] = None;
            return Err(error);
        }
        Ok(())
    }

    /// Clear `slot` from the list (`ufshcd_clear_cmd`) and wait for the
    /// controller to let it go.
    fn clear_slot(&self, slot: usize) -> Result {
        self.writel(!(1u32 << slot), REG_UTP_TRANSFER_REQ_LIST_CLEAR)?;
        self.wait_for_register(REG_UTP_TRANSFER_REQ_DOOR_BELL, 1 << slot, 0, 1000, 1000)?;
        let mut slots = self.slots.lock();
        slots.outstanding &= !(1 << slot);
        slots.commands[slot] = None;
        Ok(())
    }

    /// Run a device management request in the reserved slot and return
    /// the response (`ufshcd_exec_dev_cmd`). Completion is polled.
    fn exec_dev_cmd(&self, upiu: &[u8; UPIU_SIZE], timeout_ms: u32) -> Result<[u8; UPIU_SIZE]> {
        self.write_upiu(DEV_SLOT, upiu)?;
        self.prepare_slot(DEV_SLOT, UTP_NO_DATA_TRANSFER, 0, 0)?;
        self.ring(DEV_SLOT, None)?;
        let finished = poll(timeout_ms, 100, || {
            let mut slots = self.slots.lock();
            if slots.outstanding & (1 << DEV_SLOT) == 0 {
                return Ok(true);
            }
            if self.readl(REG_UTP_TRANSFER_REQ_DOOR_BELL)? & (1 << DEV_SLOT) == 0 {
                slots.outstanding &= !(1 << DEV_SLOT);
                return Ok(true);
            }
            Ok(false)
        })?;
        if !finished {
            // Best effort: a slot that cannot be cleared stays outstanding
            // and every later device command fails with EBUSY.
            let _ = self.clear_slot(DEV_SLOT);
            return Err(ETIMEDOUT);
        }
        let ocs = self.ocs(DEV_SLOT)?;
        if ocs != OCS_SUCCESS {
            pr_err!("{}: device management request: OCS {ocs:#x}\n", self.name);
            return Err(EIO);
        }
        self.response(DEV_SLOT)
    }

    /// Linux's `ufshcd_verify_dev_init`: NOP OUT until a NOP IN comes.
    fn verify_dev_init(&self) -> Result {
        let mut upiu = [0u8; UPIU_SIZE];
        upiu[UPIU_TRANSACTION_CODE] = UPIU_TRANSACTION_NOP_OUT;
        upiu[UPIU_TASK_TAG] = DEV_SLOT as u8;
        let mut last = Err(ETIMEDOUT);
        for _ in 0..NOP_OUT_RETRIES {
            last = self
                .exec_dev_cmd(&upiu, NOP_OUT_TIMEOUT_MS)
                .and_then(|response| {
                    if response[UPIU_TRANSACTION_CODE] == UPIU_TRANSACTION_NOP_IN {
                        Ok(())
                    } else {
                        Err(EIO)
                    }
                });
            if last.is_ok() || last == Err(ETIMEDOUT) {
                break;
            }
        }
        if let Err(error) = last {
            pr_err!("{}: NOP OUT failed {error:?}\n", self.name);
        }
        last
    }

    /// Send a query request and wait for its response UPIU
    /// (`ufshcd_exec_dev_cmd` of a query): `length` bytes of descriptor
    /// for a descriptor read. Refused with `EROFS` unless
    /// [`query_allowed`].
    fn query(&self, opcode: u8, idn: u8, index: u8, length: u16) -> Result<[u8; UPIU_SIZE]> {
        if !query_allowed(opcode, idn) {
            pr_warn!(
                "{}: query opcode {opcode:#x} idn {idn:#x} refused\n",
                self.name
            );
            return Err(EROFS);
        }
        let function = match opcode {
            UPIU_QUERY_OPCODE_READ_DESC
            | UPIU_QUERY_OPCODE_READ_ATTR
            | UPIU_QUERY_OPCODE_READ_FLAG => UPIU_QUERY_FUNC_STANDARD_READ_REQUEST,
            _ => UPIU_QUERY_FUNC_STANDARD_WRITE_REQUEST,
        };
        let mut upiu = [0u8; UPIU_SIZE];
        upiu[UPIU_TRANSACTION_CODE] = UPIU_TRANSACTION_QUERY_REQ;
        upiu[UPIU_TASK_TAG] = DEV_SLOT as u8;
        upiu[UPIU_QUERY_FUNCTION] = function;
        upiu[UPIU_QUERY_OPCODE] = opcode;
        upiu[UPIU_QUERY_IDN] = idn;
        upiu[UPIU_QUERY_INDEX] = index;
        upiu[UPIU_QUERY_LENGTH..UPIU_QUERY_LENGTH + 2].copy_from_slice(&length.to_be_bytes());
        let response = self.exec_dev_cmd(&upiu, QUERY_REQ_TIMEOUT_MS)?;
        if response[UPIU_TRANSACTION_CODE] != UPIU_TRANSACTION_QUERY_RSP {
            return Err(EIO);
        }
        if response[UPIU_RESPONSE] != QUERY_RESULT_SUCCESS {
            pr_err!(
                "{}: query opcode {opcode:#x} idn {idn:#x} failed: response {:#x}\n",
                self.name,
                response[UPIU_RESPONSE]
            );
            return Err(EINVAL);
        }
        Ok(response)
    }

    fn query_value(response: &[u8; UPIU_SIZE]) -> u32 {
        u32::from_be_bytes(
            response[UPIU_QUERY_VALUE..UPIU_QUERY_VALUE + 4]
                .try_into()
                .expect("four bytes"),
        )
    }

    /// A query request for a flag (`ufshcd_query_flag`): its value for a
    /// read, `false` otherwise.
    pub fn query_flag(&self, opcode: u8, idn: u8) -> Result<bool> {
        let response = self.query(opcode, idn, 0, 0)?;
        Ok(Self::query_value(&response) & 0x1 != 0)
    }

    /// Read attribute `idn` (`ufshcd_query_attr_retry`).
    pub fn query_attr_read(&self, idn: u8) -> Result<u32> {
        let mut last = Err(EIO);
        for _ in 0..QUERY_REQ_RETRIES {
            last = self
                .query(UPIU_QUERY_OPCODE_READ_ATTR, idn, 0, 0)
                .map(|response| Self::query_value(&response));
            if last.is_ok() {
                break;
            }
        }
        last
    }

    /// Read descriptor `idn` number `index` (`ufshcd_read_desc_param` of
    /// all of it).
    pub fn read_desc(&self, idn: u8, index: u8) -> Result<Vec<u8>> {
        let response = self.query(
            UPIU_QUERY_OPCODE_READ_DESC,
            idn,
            index,
            QUERY_DESC_MAX_SIZE as u16,
        )?;
        let length = usize::from(be16(&response[UPIU_QUERY_LENGTH..])).min(QUERY_DESC_MAX_SIZE);
        let mut data = alloc::vec![0u8; length];
        self.ucdl.read_slice(
            DEV_SLOT * UCD_SIZE + ALIGNED_UPIU_SIZE + UPIU_HEADER_SIZE,
            &mut data,
        )?;
        Ok(data)
    }

    /// Linux's `ufshcd_complete_dev_init`: set fDeviceInit and wait for
    /// the device to clear it.
    fn complete_dev_init(&self) -> Result {
        let mut set = Err(EIO);
        for _ in 0..QUERY_REQ_RETRIES {
            set = self.query_flag(UPIU_QUERY_OPCODE_SET_FLAG, QUERY_FLAG_IDN_FDEVICEINIT);
            if set.is_ok() {
                break;
            }
        }
        if let Err(error) = set {
            pr_err!(
                "{}: setting fDeviceInit flag failed with error {error:?}\n",
                self.name
            );
            return Err(error);
        }
        let cleared = poll(FDEVICEINIT_COMPL_TIMEOUT_MS, 1000, || {
            Ok(!self.query_flag(UPIU_QUERY_OPCODE_READ_FLAG, QUERY_FLAG_IDN_FDEVICEINIT)?)
        })?;
        if !cleared {
            pr_err!("{}: fDeviceInit was not cleared by the device\n", self.name);
            return Err(EBUSY);
        }
        Ok(())
    }

    /// Run a task management request (`__ufshcd_issue_tm_cmd`): `function`
    /// for task `task_tag` of logical unit `lun` (its UPIU number).
    /// Returns the device's service response.
    fn issue_tm_cmd(&self, lun: u8, task_tag: u8, function: u8) -> Result<u8> {
        let _one = self.tm.lock();
        let at = TM_SLOT * UTMRD_SIZE;
        let mut desc = [0u8; UTMRD_SIZE];
        // The interrupt bit of the header's first word.
        desc[UTRD_FLAGS] = 1;
        desc[UTRD_OCS] = OCS_INVALID_COMMAND_STATUS;
        let request = &mut desc[UTMRD_REQUEST..UTMRD_RESPONSE];
        request[UPIU_TRANSACTION_CODE] = UPIU_TRANSACTION_TASK_REQ;
        request[UPIU_LUN] = lun;
        request[UPIU_TASK_TAG] = TM_SLOT as u8;
        request[UPIU_TM_FUNCTION] = function;
        request[UPIU_TM_INPUT_PARAM1..UPIU_TM_INPUT_PARAM1 + 4]
            .copy_from_slice(&u32::from(lun).to_be_bytes());
        request[UPIU_TM_INPUT_PARAM2..UPIU_TM_INPUT_PARAM2 + 4]
            .copy_from_slice(&u32::from(task_tag).to_be_bytes());
        self.utmrdl.write_slice(at, &desc)?;
        self.writel(1 << TM_SLOT, REG_UTP_TASK_REQ_DOOR_BELL)?;
        let done = poll(TM_CMD_TIMEOUT_MS, 100, || {
            Ok(self.readl(REG_UTP_TASK_REQ_DOOR_BELL)? & (1 << TM_SLOT) == 0)
        })?;
        if !done {
            pr_err!(
                "{}: task management function {function:#x} timed out\n",
                self.name
            );
            // `ufshcd_clear_tm_cmd`.
            self.writel(!(1u32 << TM_SLOT), REG_UTP_TASK_REQ_LIST_CLEAR)?;
            self.wait_for_register(REG_UTP_TASK_REQ_DOOR_BELL, 1 << TM_SLOT, 0, 1000, 1000)?;
            return Err(ETIMEDOUT);
        }
        let mut ocs = [0u8];
        self.utmrdl.read_slice(at + UTRD_OCS, &mut ocs)?;
        if ocs[0] & MASK_OCS != OCS_SUCCESS {
            pr_err!(
                "{}: task management function {function:#x}: OCS {:#x}\n",
                self.name,
                ocs[0]
            );
            return Err(EIO);
        }
        let mut output = [0u8; 4];
        self.utmrdl
            .read_slice(at + UTMRD_RESPONSE + UPIU_TM_OUTPUT_PARAM1, &mut output)?;
        Ok(output[3])
    }

    /// Linux's `ufshcd_try_to_abort_task`: ask the device whether it
    /// holds the task in `slot` (whose task tag is the slot) until it
    /// says so or the controller lets the slot go, then abort it in the
    /// device and clear the slot.
    fn try_to_abort_task(&self, lun: u8, slot: usize) -> Result {
        let mut pending = false;
        for _ in 0..100 {
            match self.issue_tm_cmd(lun, slot as u8, UFS_QUERY_TASK)? {
                UPIU_TASK_MANAGEMENT_FUNC_SUCCEEDED => {
                    pending = true;
                    break;
                }
                UPIU_TASK_MANAGEMENT_FUNC_COMPL => {
                    // Not in the device. If the controller has let it go
                    // too, it finished; otherwise it may yet reach the
                    // device: ask again.
                    let mut slots = self.slots.lock();
                    if self.readl(REG_UTP_TRANSFER_REQ_DOOR_BELL)? & (1 << slot) == 0 {
                        let _ = self.complete_finished(&mut slots);
                        return Ok(());
                    }
                    drop(slots);
                    fsleep(Delta::from_micros(200));
                }
                response => {
                    pr_err!(
                        "{}: QUERY TASK of slot {slot}: service response {response:#x}\n",
                        self.name
                    );
                    return Err(EIO);
                }
            }
        }
        if !pending {
            return Err(EBUSY);
        }
        match self.issue_tm_cmd(lun, slot as u8, UFS_ABORT_TASK)? {
            UPIU_TASK_MANAGEMENT_FUNC_COMPL => self.clear_slot(slot),
            response => {
                pr_err!(
                    "{}: ABORT TASK of slot {slot}: service response {response:#x}\n",
                    self.name
                );
                Err(EIO)
            }
        }
    }

    /// Linux's `ufshcd_reset_and_restore`: reset the controller and the
    /// device and bring the link up again, failing every command that
    /// was outstanding. The link comes back in the mode it had.
    pub fn reset_and_restore(&self) -> Result {
        use core::sync::atomic::Ordering;
        self.resetting.store(true, Ordering::Release);
        let mut result = Err(EIO);
        for _ in 0..MAX_HOST_RESET_RETRIES {
            // `ufshcd_host_reset_and_restore`: the controller lets go of
            // every list in reset; then what was outstanding is failed.
            let _ = self.stop();
            let lost: Vec<Arc<Command>> = {
                let mut slots = self.slots.lock();
                slots.outstanding = 0;
                slots.commands.iter_mut().filter_map(Option::take).collect()
            };
            for cmd in lost {
                cmd.done(Err(EIO));
            }
            self.device_reset();
            result = self.bring_up();
            if result.is_ok() {
                break;
            }
        }
        self.resetting.store(false, Ordering::Release);
        match result {
            Ok(()) => pr_info!("{}: host reset and restored\n", self.name),
            Err(error) => pr_err!("{}: host reset failed: {error:?}\n", self.name),
        }
        result
    }

    /// Have commands finish by polling ([`HostTemplate::mq_poll`]), for a
    /// controller whose interrupt does not reach the driver. Before
    /// [`add_scsi_host`](Hba::add_scsi_host).
    pub fn set_polled(&self) {
        pr_info!("{}: no interrupt; completions are polled\n", self.name);
        self.polled
            .store(true, core::sync::atomic::Ordering::Relaxed);
    }

    /// Add the SCSI host and scan it (`scsi_add_host`, `scsi_scan_host`).
    pub fn add_scsi_host(self: &Arc<Self>) -> Result<scsi::Host> {
        let config = HostConfig {
            name: "ufshcd",
            can_queue: self.can_queue,
            max_lun: UFS_MAX_LUNS,
            max_sectors: (MAX_TRANSFER / 512) as u32,
            max_cmd_len: UFS_CDB_SIZE,
            use_10_for_ms: true,
            read_only: !self.variant.writable(),
            polled: self.polled.load(core::sync::atomic::Ordering::Relaxed),
            ..HostConfig::default()
        };
        let host = scsi::Host::new(self.clone(), config)?;
        host.scan()?;
        Ok(host)
    }

    /// Linux's `ufshcd_transfer_rsp_status` for the command in `slot`.
    fn transfer_rsp_status(&self, slot: usize, cmd: &Command) -> Result<u8> {
        let ocs = self.ocs(slot)?;
        if ocs != OCS_SUCCESS {
            pr_warn!(
                "{}: OCS {ocs:#x} from controller for tag {}\n",
                self.name,
                cmd.tag()
            );
            return Err(EIO);
        }
        let response = self.response(slot)?;
        match response[UPIU_TRANSACTION_CODE] {
            UPIU_TRANSACTION_RESPONSE => {}
            UPIU_TRANSACTION_REJECT_UPIU => {
                pr_err!("{}: Reject UPIU not fully implemented\n", self.name);
                return Err(EIO);
            }
            code => {
                pr_err!(
                    "{}: Unexpected request response code = {code:x}\n",
                    self.name
                );
                return Err(EIO);
            }
        }
        let status = response[UPIU_STATUS];
        match status {
            scsi::status::GOOD => {}
            scsi::status::CHECK_CONDITION
            | scsi::status::BUSY
            | scsi::status::TASK_SET_FULL
            | scsi::status::TASK_ABORTED => {
                let len = usize::from(be16(&response[UPIU_SENSE_DATA_LEN..])).min(UFS_SENSE_SIZE);
                cmd.set_sense(&response[UPIU_SENSE_DATA..UPIU_SENSE_DATA + len]);
            }
            _ => return Err(EIO),
        }
        if cmd.data_direction() == DataDirection::FromDevice {
            let buffer = &self.buffers[slot - 1];
            let mut data = cmd.data();
            buffer.read_slice(0, &mut data)?;
        }
        Ok(status)
    }

    /// Finish the commands whose doorbell bits the controller cleared
    /// (`ufshcd_transfer_req_compl`). Called with the slots locked;
    /// returns how many SCSI commands it finished.
    fn complete_finished(&self, slots: &mut Slots) -> Result<usize> {
        let doorbell = self.readl(REG_UTP_TRANSFER_REQ_DOOR_BELL)?;
        let finished = slots.outstanding & !doorbell;
        let mut count = 0;
        for slot in 0..slots.commands.len() {
            if finished & (1 << slot) == 0 {
                continue;
            }
            slots.outstanding &= !(1 << slot);
            if let Some(cmd) = slots.commands[slot].take() {
                cmd.done(self.transfer_rsp_status(slot, &cmd));
                count += 1;
            }
        }
        Ok(count)
    }

    /// Linux's `ufshcd_check_errors` and `ufshcd_update_uic_error`, as
    /// far as reporting goes: the UIC error code registers are read
    /// (which clears them); a UIC error interrupt none of them explains
    /// (a line reset during link startup leaves one) is no error.
    fn report_errors(&self, status: u32) {
        let codes = [
            REG_UIC_ERROR_CODE_PHY_ADAPTER_LAYER,
            REG_UIC_ERROR_CODE_DATA_LINK_LAYER,
            REG_UIC_ERROR_CODE_NETWORK_LAYER,
            REG_UIC_ERROR_CODE_TRANSPORT_LAYER,
            REG_UIC_ERROR_CODE_DME,
        ]
        .map(|register| self.readl(register).unwrap_or(0));
        let uic = codes.iter().any(|code| code & UIC_LAYER_ERROR != 0);
        if status & INT_FATAL_ERRORS == 0 && !uic {
            return;
        }
        let count = self
            .errors_reported
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if count < 8 {
            pr_err!(
                "{}: error interrupt: status {status:#x}, UIC error codes {codes:#x?}\n",
                self.name
            );
        }
    }

    /// The interrupt (`ufshcd_intr`): `true` if it was this controller's.
    fn interrupt(&self) -> bool {
        let Ok(status) = self.readl(REG_INTERRUPT_STATUS) else {
            return false;
        };
        let handled = status & UFSHCD_ENABLE_INTRS;
        if handled == 0 {
            return false;
        }
        // UIC command completion is left for its poller.
        let _ = self.writel(handled, REG_INTERRUPT_STATUS);
        if handled & UFSHCD_ERROR_MASK != 0 {
            self.report_errors(status);
        }
        if handled & UTP_TRANSFER_REQ_COMPL != 0 {
            let mut slots = self.slots.lock();
            let _ = self.complete_finished(&mut slots);
        }
        true
    }
}

impl HostTemplate for Hba {
    /// Linux's `ufshcd_queuecommand`.
    fn queuecommand(&self, cmd: Arc<Command>) -> Result {
        if self.resetting.load(core::sync::atomic::Ordering::Acquire) {
            return Err(EBUSY);
        }
        let tag = cmd.tag() as usize;
        if tag >= self.can_queue as usize {
            return Err(EINVAL);
        }
        let slot = tag + 1;
        let len = cmd.transfer_len();
        if len > MAX_TRANSFER || cmd.cdb().len() > UFS_CDB_SIZE {
            return Err(EINVAL);
        }
        let buffer = &self.buffers[tag];
        let (direction, flags) = match cmd.data_direction() {
            DataDirection::None => (UTP_NO_DATA_TRANSFER, UPIU_CMD_FLAGS_NONE),
            DataDirection::ToDevice => {
                buffer.write_slice(0, &cmd.data()[..])?;
                (UTP_HOST_TO_DEVICE, UPIU_CMD_FLAGS_WRITE)
            }
            DataDirection::FromDevice => (UTP_DEVICE_TO_HOST, UPIU_CMD_FLAGS_READ),
        };
        let mut upiu = [0u8; UPIU_SIZE];
        upiu[UPIU_TRANSACTION_CODE] = UPIU_TRANSACTION_COMMAND;
        upiu[UPIU_FLAGS] = flags;
        upiu[UPIU_LUN] = scsi_to_upiu_lun(cmd.lun());
        upiu[UPIU_TASK_TAG] = slot as u8;
        upiu[UPIU_EXP_DATA_TRANSFER_LEN..UPIU_EXP_DATA_TRANSFER_LEN + 4]
            .copy_from_slice(&(len as u32).to_be_bytes());
        upiu[UPIU_CDB..UPIU_CDB + cmd.cdb().len()].copy_from_slice(cmd.cdb());
        self.write_upiu(slot, &upiu)?;
        let data = if len == 0 { 0 } else { buffer.dma_address() };
        self.prepare_slot(slot, direction, data, len)?;
        self.ring(slot, Some(cmd))
    }

    /// Linux's `ufshcd_poll`: finish what the controller has finished.
    fn mq_poll(&self) -> usize {
        let mut slots = self.slots.lock();
        if slots.outstanding & !(1 << DEV_SLOT) == 0 {
            return 0;
        }
        self.complete_finished(&mut slots).unwrap_or(0)
    }

    /// Abort a command that timed out (Linux's `ufshcd_abort`): a
    /// command that had finished without an interrupt is completed
    /// instead; otherwise the device is asked to drop it and the slot is
    /// cleared.
    fn eh_abort_handler(&self, cmd: &Command) -> Result {
        let slot = cmd.tag() as usize + 1;
        {
            let mut slots = self.slots.lock();
            let _ = self.complete_finished(&mut slots);
            if slots.outstanding & (1 << slot) == 0 {
                return Ok(());
            }
        }
        pr_warn!(
            "{}: aborting tag {} (opcode {:#x})\n",
            self.name,
            cmd.tag(),
            cmd.cdb()[0]
        );
        let result = self.try_to_abort_task(scsi_to_upiu_lun(cmd.lun()), slot);
        if let Err(error) = result {
            pr_err!(
                "{}: abort of tag {} failed: {error:?}\n",
                self.name,
                cmd.tag()
            );
        }
        result
    }

    /// Linux's `eh_host_reset_handler` for UFS (`ufshcd_eh_host_reset_handler`).
    fn eh_host_reset_handler(&self) -> Result {
        self.reset_and_restore()
    }
}

/// The interrupt handler a glue driver registers.
pub struct Interrupt {
    pub hba: Arc<Hba>,
}

impl irq::Handler for Interrupt {
    fn handle(&self) -> irq::IrqReturn {
        if self.hba.interrupt() {
            irq::IrqReturn::Handled
        } else {
            irq::IrqReturn::None
        }
    }
}

impl Drop for Hba {
    fn drop(&mut self) {
        // The controller stops using the lists before they are freed.
        let _ = self.stop();
    }
}
