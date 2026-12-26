// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2010-2011 Texas Instruments Incorporated - https://www.ti.com
// Authors: Felipe Balbi <balbi@ti.com>,
//          Sebastian Andrzej Siewior <bigeasy@linutronix.de>

// Translated in part from Linux 7.3.5's drivers/usb/dwc3/core.h and
// gadget.h, which are GPL-2.0.

//! The controller's registers, the commands and the events, as far as the
//! driver uses them.

pub const DWC3_ENDPOINTS_NUM: usize = 32;
pub const DWC3_EVENT_BUFFERS_SIZE: usize = 4096;
/// The size of a SuperSpeed bulk packet.
pub const DWC3_BOUNCE_SIZE: usize = 1024;
pub const DWC3_EP0_SETUP_SIZE: usize = 512;
pub const DWC3_ERR_RECOVERY_MAX: u32 = 3;

// Global registers.
pub const DWC3_GRXTHRCFG: usize = 0xc10c;
pub const DWC3_GCTL: usize = 0xc110;
pub const DWC3_GUCTL1: usize = 0xc11c;
pub const DWC3_GSNPSID: usize = 0xc120;
pub const DWC3_GUID: usize = 0xc128;
pub const DWC3_GHWPARAMS0: usize = 0xc140;
pub const DWC3_GHWPARAMS1: usize = 0xc144;
pub const DWC3_GHWPARAMS3: usize = 0xc14c;
pub const DWC3_GHWPARAMS7: usize = 0xc15c;
pub const DWC3_GUCTL2: usize = 0xc19c;
pub const DWC3_GUSB2PHYCFG: usize = 0xc200;
pub const DWC3_GUSB3PIPECTL: usize = 0xc2c0;
pub const fn dwc3_gtxfifosiz(n: usize) -> usize {
    0xc300 + n * 4
}
pub const DWC3_GRXFIFOSIZ: usize = 0xc380;
pub const DWC3_GEVNTADRLO: usize = 0xc400;
pub const DWC3_GEVNTADRHI: usize = 0xc404;
pub const DWC3_GEVNTSIZ: usize = 0xc408;
pub const DWC3_GEVNTCOUNT: usize = 0xc40c;
pub const DWC3_GFLADJ: usize = 0xc630;

// Device registers.
pub const DWC3_DCFG: usize = 0xc700;
pub const DWC3_DCTL: usize = 0xc704;
pub const DWC3_DEVTEN: usize = 0xc708;
pub const DWC3_DSTS: usize = 0xc70c;
pub const DWC3_DALEPENA: usize = 0xc720;
const fn dep_base(n: usize) -> usize {
    0xc800 + n * 0x10
}
pub const fn dwc3_depcmdpar2(n: usize) -> usize {
    dep_base(n)
}
pub const fn dwc3_depcmdpar1(n: usize) -> usize {
    dep_base(n) + 0x4
}
pub const fn dwc3_depcmdpar0(n: usize) -> usize {
    dep_base(n) + 0x8
}
pub const fn dwc3_depcmd(n: usize) -> usize {
    dep_base(n) + 0xc
}
pub const DWC3_DEV_IMOD: usize = 0xca00;

// Global receive threshold configuration.
pub const DWC3_GRXTHRCFG_PKTCNTSEL: u32 = 1 << 29;

// Global core control.
pub const DWC3_GCTL_PRTCAP_MASK: u32 = 3 << 12;
pub const DWC3_GCTL_PRTCAP_DEVICE: u32 = 2 << 12;
pub const DWC3_GCTL_SCALEDOWN_MASK: u32 = 3 << 4;
pub const DWC3_GCTL_DISSCRAMBLE: u32 = 1 << 3;
pub const DWC3_GCTL_GBLHIBERNATIONEN: u32 = 1 << 1;
pub const DWC3_GCTL_DSBLCLKGTNG: u32 = 1 << 0;

// Global user control 1 and 2.
pub const DWC3_GUCTL1_DEV_DECOUPLE_L1L2_EVT: u32 = 1 << 31;
pub const DWC3_GUCTL1_TX_IPGAP_LINECHECK_DIS: u32 = 1 << 28;
pub const DWC3_GUCTL1_DEV_FORCE_20_CLK_FOR_30_CLK: u32 = 1 << 26;
pub const DWC3_GUCTL1_DEV_L1_EXIT_BY_HW: u32 = 1 << 24;
pub const DWC3_GUCTL1_PARKMODE_DISABLE_SS: u32 = 1 << 17;
pub const DWC3_GUCTL1_PARKMODE_DISABLE_HS: u32 = 1 << 16;
pub const DWC3_GUCTL2_RST_ACTBITLATER: u32 = 1 << 14;
pub const DWC3_GUCTL2_LC_TIMER: u32 = 1 << 19;

// Global USB2 and USB3 PHY configuration.
pub const DWC3_GUSB2PHYCFG_U2_FREECLK_EXISTS: u32 = 1 << 30;
pub const DWC3_GUSB2PHYCFG_ENBLSLPM: u32 = 1 << 8;
pub const DWC3_GUSB2PHYCFG_SUSPHY: u32 = 1 << 6;
pub const DWC3_GUSB3PIPECTL_UX_EXIT_PX: u32 = 1 << 27;
pub const DWC3_GUSB3PIPECTL_SUSPHY: u32 = 1 << 17;

// FIFO sizes, in units of the memory bus's width.
pub const DWC3_FIFOSIZ_DEP_MASK: u32 = 0xffff;

// Event buffer.
pub const DWC3_GEVNTSIZ_INTMASK: u32 = 1 << 31;
pub const DWC3_GEVNTCOUNT_MASK: u32 = 0xfffc;
pub const DWC3_GEVNTCOUNT_EHB: u32 = 1 << 31;

// Frame length adjustment.
pub const DWC3_GFLADJ_30MHZ_SDBND_SEL: u32 = 1 << 7;
pub const DWC3_GFLADJ_30MHZ_MASK: u32 = 0x3f;

// Identity and what the controller was built with.
pub const DWC3_IP: u32 = 0x5533;
pub const DWC3_REVISION_250A: u32 = 0x5533_250a;
pub const DWC3_REVISION_290A: u32 = 0x5533_290a;
pub const DWC3_REVISION_300A: u32 = 0x5533_300a;
pub const DWC3_REVISION_310A: u32 = 0x5533_310a;
pub const DWC3_REVISION_320A: u32 = 0x5533_320a;
pub const DWC3_GHWPARAMS0_MODE_MASK: u32 = 3;
pub const DWC3_GHWPARAMS0_MODE_HOST: u32 = 1;
pub const DWC3_GHWPARAMS1_EN_PWROPT_CLK: u32 = 1;
pub const DWC3_GHWPARAMS1_EN_PWROPT_HIB: u32 = 2;

// Device configuration.
pub const DWC3_DCFG_IGNSTRMPP: u32 = 1 << 23;
pub const DWC3_DCFG_LPM_CAP: u32 = 1 << 22;
pub const DWC3_DCFG_NUMP_SHIFT: u32 = 17;
pub const DWC3_DCFG_NUMP_MASK: u32 = 0x1f << DWC3_DCFG_NUMP_SHIFT;
pub const DWC3_DCFG_DEVADDR_SHIFT: u32 = 3;
pub const DWC3_DCFG_DEVADDR_MASK: u32 = 0x7f << DWC3_DCFG_DEVADDR_SHIFT;
pub const DWC3_DCFG_SPEED_MASK: u32 = 7;
pub const DWC3_DCFG_HIGHSPEED: u32 = 0;
pub const DWC3_DCFG_FULLSPEED: u32 = 1;

// Device control.
pub const DWC3_DCTL_RUN_STOP: u32 = 1 << 31;
pub const DWC3_DCTL_CSFTRST: u32 = 1 << 30;
pub const DWC3_DCTL_HIRD_THRES_SHIFT: u32 = 24;
pub const DWC3_DCTL_HIRD_THRES_MASK: u32 = 0x1f << DWC3_DCTL_HIRD_THRES_SHIFT;
pub const DWC3_DCTL_NYET_THRES_SHIFT: u32 = 20;
pub const DWC3_DCTL_NYET_THRES_MASK: u32 = 0xf << DWC3_DCTL_NYET_THRES_SHIFT;
pub const DWC3_DCTL_KEEP_CONNECT: u32 = 1 << 19;
pub const DWC3_DCTL_L1_HIBER_EN: u32 = 1 << 18;
pub const DWC3_DCTL_INITU2ENA: u32 = 1 << 12;
pub const DWC3_DCTL_INITU1ENA: u32 = 1 << 10;
pub const DWC3_DCTL_ULSTCHNGREQ_SHIFT: u32 = 5;
pub const DWC3_DCTL_ULSTCHNGREQ_MASK: u32 = 0xf << DWC3_DCTL_ULSTCHNGREQ_SHIFT;
pub const DWC3_DCTL_TSTCTRL_SHIFT: u32 = 1;
pub const DWC3_DCTL_TSTCTRL_MASK: u32 = 0xf << DWC3_DCTL_TSTCTRL_SHIFT;

// Device event enable.
pub const DWC3_DEVTEN_EVNTOVERFLOWEN: u32 = 1 << 11;
pub const DWC3_DEVTEN_CMDCMPLTEN: u32 = 1 << 10;
pub const DWC3_DEVTEN_ERRTICERREN: u32 = 1 << 9;
pub const DWC3_DEVTEN_U3L2L1SUSPEN: u32 = 1 << 6;
pub const DWC3_DEVTEN_WKUPEVTEN: u32 = 1 << 4;
pub const DWC3_DEVTEN_ULSTCNGEN: u32 = 1 << 3;
pub const DWC3_DEVTEN_CONNECTDONEEN: u32 = 1 << 2;
pub const DWC3_DEVTEN_USBRSTEN: u32 = 1 << 1;
pub const DWC3_DEVTEN_DISCONNEVTEN: u32 = 1 << 0;

// Device status.
pub const DWC3_DSTS_DCNRD: u32 = 1 << 29;
pub const DWC3_DSTS_DEVCTRLHLT: u32 = 1 << 22;
pub const DWC3_DSTS_USBLNKST_SHIFT: u32 = 18;
pub const DWC3_DSTS_SOFFN_SHIFT: u32 = 3;
pub const DWC3_DSTS_SOFFN_MASK: u32 = 0x3fff;
pub const DWC3_DSTS_CONNECTSPD: u32 = 7;
pub const DWC3_DSTS_HIGHSPEED: u32 = 0;
pub const DWC3_DSTS_FULLSPEED: u32 = 1;

// States of the link; at high speed U0 is on, U2 sleep, U3 suspended.
pub const DWC3_LINK_STATE_U0: u32 = 0x0;
pub const DWC3_LINK_STATE_U1: u32 = 0x1;
pub const DWC3_LINK_STATE_U2: u32 = 0x2;
pub const DWC3_LINK_STATE_U3: u32 = 0x3;
pub const DWC3_LINK_STATE_SS_DIS: u32 = 0x4;
pub const DWC3_LINK_STATE_RX_DET: u32 = 0x5;
pub const DWC3_LINK_STATE_RECOV: u32 = 0x8;
pub const DWC3_LINK_STATE_RESET: u32 = 0xe;
pub const DWC3_LINK_STATE_RESUME: u32 = 0xf;
pub const DWC3_LINK_STATE_MASK: u32 = 0xf;

// Endpoint commands.
pub const DWC3_DEPCMD_PARAM_SHIFT: u32 = 16;
pub const DWC3_DEPCMD_CMDACT: u32 = 1 << 10;
pub const DWC3_DEPCMD_CMDIOC: u32 = 1 << 8;
pub const DWC3_DEPCMD_CMD_MASK: u32 = 0xf;
pub const DWC3_DEPCMD_DEPSTARTCFG: u32 = 0x9;
pub const DWC3_DEPCMD_ENDTRANSFER: u32 = 0x8;
pub const DWC3_DEPCMD_UPDATETRANSFER: u32 = 0x7;
pub const DWC3_DEPCMD_STARTTRANSFER: u32 = 0x6;
pub const DWC3_DEPCMD_CLEARSTALL: u32 = 0x5;
pub const DWC3_DEPCMD_SETSTALL: u32 = 0x4;
pub const DWC3_DEPCMD_SETTRANSFRESOURCE: u32 = 0x2;
pub const DWC3_DEPCMD_SETEPCONFIG: u32 = 0x1;

// The parameters of `SETEPCONFIG`.
pub const DWC3_DEPCFG_EP_TYPE_SHIFT: u32 = 1;
pub const DWC3_DEPCFG_MAX_PACKET_SIZE_SHIFT: u32 = 3;
pub const DWC3_DEPCFG_FIFO_NUMBER_SHIFT: u32 = 17;
pub const DWC3_DEPCFG_ACTION_INIT: u32 = 0;
pub const DWC3_DEPCFG_ACTION_MODIFY: u32 = 2 << 30;
pub const DWC3_DEPCFG_XFER_COMPLETE_EN: u32 = 1 << 8;
pub const DWC3_DEPCFG_XFER_IN_PROGRESS_EN: u32 = 1 << 9;
pub const DWC3_DEPCFG_XFER_NOT_READY_EN: u32 = 1 << 10;
pub const DWC3_DEPCFG_BINTERVAL_M1_SHIFT: u32 = 16;
pub const DWC3_DEPCFG_EP_NUMBER_SHIFT: u32 = 25;

// Transfer request blocks: what to move, sixteen bytes each.
pub const DWC3_TRB_SIZE: usize = 16;
/// How many a ring has. The last one leads back to the first.
pub const DWC3_TRB_NUM: usize = 256;
pub const DWC3_TRB_SIZE_MASK: u32 = 0x00ff_ffff;
pub const DWC3_TRBSTS_SETUP_PENDING: u32 = 2;
pub const DWC3_TRB_CTRL_HWO: u32 = 1 << 0;
pub const DWC3_TRB_CTRL_LST: u32 = 1 << 1;
pub const DWC3_TRB_CTRL_CHN: u32 = 1 << 2;
pub const DWC3_TRB_CTRL_CSP: u32 = 1 << 3;
pub const DWC3_TRB_CTRL_ISP_IMI: u32 = 1 << 10;
pub const DWC3_TRB_CTRL_IOC: u32 = 1 << 11;
pub const DWC3_TRBCTL_NORMAL: u32 = 1 << 4;
pub const DWC3_TRBCTL_CONTROL_SETUP: u32 = 2 << 4;
pub const DWC3_TRBCTL_CONTROL_STATUS2: u32 = 3 << 4;
pub const DWC3_TRBCTL_CONTROL_STATUS3: u32 = 4 << 4;
pub const DWC3_TRBCTL_CONTROL_DATA: u32 = 5 << 4;
pub const DWC3_TRBCTL_LINK_TRB: u32 = 8 << 4;

// Events of the device.
pub const DWC3_DEVICE_EVENT_DISCONNECT: u32 = 0;
pub const DWC3_DEVICE_EVENT_RESET: u32 = 1;
pub const DWC3_DEVICE_EVENT_CONNECT_DONE: u32 = 2;
pub const DWC3_DEVICE_EVENT_LINK_STATUS_CHANGE: u32 = 3;
pub const DWC3_DEVICE_EVENT_WAKEUP: u32 = 4;
pub const DWC3_DEVICE_EVENT_SUSPEND: u32 = 6;
pub const DWC3_DEVICE_EVENT_SOF: u32 = 7;
pub const DWC3_DEVICE_EVENT_ERRATIC_ERROR: u32 = 9;
pub const DWC3_DEVICE_EVENT_CMD_CMPL: u32 = 10;
pub const DWC3_DEVICE_EVENT_OVERFLOW: u32 = 11;

// Events of an endpoint.
pub const DWC3_DEPEVT_XFERCOMPLETE: u32 = 0x1;
pub const DWC3_DEPEVT_XFERINPROGRESS: u32 = 0x2;
pub const DWC3_DEPEVT_XFERNOTREADY: u32 = 0x3;
pub const DWC3_DEPEVT_RXTXFIFOEVT: u32 = 0x4;
pub const DWC3_DEPEVT_STREAMEVT: u32 = 0x6;
pub const DWC3_DEPEVT_EPCMDCMPLT: u32 = 0x7;
pub const DEPEVT_STATUS_BUSERR: u32 = 1 << 0;
pub const DEPEVT_STATUS_SHORT: u32 = 1 << 1;
pub const DEPEVT_STATUS_CONTROL_DATA: u32 = 1;
pub const DEPEVT_STATUS_CONTROL_STATUS: u32 = 2;

/// What the controller says about an endpoint, `struct
/// dwc3_event_depevt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Depevt {
    pub endpoint_number: usize,
    pub endpoint_event: u32,
    pub status: u32,
    pub parameters: u32,
}

/// An event, `union dwc3_event`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Endpoint(Depevt),
    /// Of the device: which, and more about it.
    Device(u32, u32),
    /// Of something this controller does not have.
    Other(u32),
}

impl Event {
    pub fn from_raw(raw: u32) -> Event {
        if raw & 1 == 0 {
            Event::Endpoint(Depevt {
                endpoint_number: (raw >> 1 & 0x1f) as usize,
                endpoint_event: raw >> 6 & 0xf,
                status: raw >> 12 & 0xf,
                parameters: raw >> 16,
            })
        } else if raw >> 1 & 0x7f == 0 {
            Event::Device(raw >> 8 & 0xf, raw >> 16 & 0x1ff)
        } else {
            Event::Other(raw)
        }
    }
}
