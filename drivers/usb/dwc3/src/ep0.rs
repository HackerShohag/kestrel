// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2010-2011 Texas Instruments Incorporated - https://www.ti.com
// Authors: Felipe Balbi <balbi@ti.com>,
//          Sebastian Andrzej Siewior <bigeasy@linutronix.de>

// Translated in part from Linux 7.3.5's drivers/usb/dwc3/ep0.c, which is
// GPL-2.0.

//! Endpoint zero: control transfers.
//!
//! A control transfer has a SETUP stage (eight bytes that say what the
//! host wants), a data stage if there is data, and a status stage. The
//! two directions are two endpoints of the hardware, which share a pair of
//! TRBs. The driver waits in the SETUP stage, answers a few standard
//! requests itself, and leaves the others to the gadget driver.

use alloc::boxed::Box;

use kernel::prelude::*;
use kernel::usb::ch9::*;
use kernel::usb::gadget::{QueueError, Request, SetupStage};

use crate::gadget::*;
use crate::regs::*;

impl Locked<'_> {
    /// `dwc3_ep0_prepare_one_trb`.
    fn ep0_prepare_one_trb(
        &mut self,
        number: usize,
        address: u64,
        length: usize,
        kind: u32,
        chain: bool,
    ) {
        let dep = &mut self.eps[number];
        let index = dep.trb_enqueue;
        let mut ctrl = kind | DWC3_TRB_CTRL_HWO | DWC3_TRB_CTRL_ISP_IMI;
        if chain {
            dep.trb_enqueue += 1;
            ctrl |= DWC3_TRB_CTRL_CHN;
        } else {
            ctrl |= DWC3_TRB_CTRL_IOC | DWC3_TRB_CTRL_LST;
        }
        self.dwc.ep0_trb.write(
            index,
            Trb {
                address,
                size: length as u32,
                ctrl,
            },
        );
    }

    /// `dwc3_ep0_start_trans`.
    fn ep0_start_trans(&mut self, number: usize) -> Result {
        if self.eps[number].flags & EP_TRANSFER_STARTED != 0 {
            return Ok(());
        }
        self.start_transfer(number, self.dwc.ep0_trb.dma_address(0))?;
        self.ep0_next_event = Ep0Next::Complete;
        Ok(())
    }

    /// Queue a request on endpoint zero. If it carries data the caller
    /// gave that to the controller already ([`sync_for_device`]).
    pub(crate) fn ep0_queue(&mut self, mut request: Box<Request>) -> Result<(), QueueError> {
        let error = if self.eps[0].desc.is_none() || !self.pullups_connected || !self.connected {
            Some(ESHUTDOWN)
        } else if !self.eps[0].pending.is_empty() {
            // There is one pair of TRBs.
            Some(EBUSY)
        } else {
            None
        };
        if let Some(error) = error {
            return Err(QueueError { error, request });
        }
        request.actual = 0;
        let direction_in = self.ep0_expect_in;
        self.eps[0]
            .pending
            .push_back(Req::new(request, direction_in));

        if self.eps[0].flags & EP_PENDING_REQUEST != 0 {
            // The host asked for the data already.
            if self.ep0state != Ep0State::Data {
                pr_warn!("{}: Unexpected pending request\n", self.hw().name);
                return Ok(());
            }
            let number = usize::from(self.eps[0].flags & EP0_DIR_IN != 0);
            self.ep0_do_control_data(number);
            self.eps[0].flags &= !(EP_PENDING_REQUEST | EP0_DIR_IN);
        } else if self.delayed_status {
            // The gadget driver is done with what it wanted time for.
            self.delayed_status = false;
            self.dwc.gadget().set_state(DeviceState::Configured);
            if self.ep0state == Ep0State::Status {
                self.ep0_do_control_status(usize::from(!self.ep0_expect_in));
            }
        } else if self.three_stage_setup {
            // The data stage starts now, not when the host asks: it may
            // send another SETUP packet instead, and the controller only
            // says so to a transfer that was started.
            self.ep0state = Ep0State::Data;
            self.ep0_do_control_data(usize::from(self.ep0_expect_in));
            self.eps[0].flags &= !EP0_DIR_IN;
        }
        Ok(())
    }

    /// Refuse the request the host is at and wait for the next one
    /// (`dwc3_ep0_stall_and_restart`).
    pub(crate) fn ep0_stall_and_restart(&mut self) {
        self.eps[1].flags = self.eps[1].flags & EP_RESOURCE_ALLOCATED | EP_ENABLED;
        // The stall is always on the endpoint from the host.
        let _ = self.ep_set_halt(0, true, false);
        self.eps[0].flags =
            self.eps[0].flags & (EP_RESOURCE_ALLOCATED | EP_TRANSFER_STARTED) | EP_ENABLED;
        self.delayed_status = false;
        if let Some(req) = self.eps[0].pending.pop_front() {
            let error = if self.connected {
                ECONNRESET
            } else {
                ESHUTDOWN
            };
            self.give_back(0, req, Err(error));
        }
        self.eps[0].trb_enqueue = 0;
        self.eps[1].trb_enqueue = 0;
        self.ep0state = Ep0State::Setup;
        self.ep0_out_start();
    }

    /// Get out of whatever a control transfer is at
    /// (`dwc3_ep0_reset_state`).
    pub(crate) fn ep0_reset_state(&mut self) {
        let number = match self.ep0state {
            Ep0State::Setup => return,
            Ep0State::Data => usize::from(self.ep0_expect_in),
            Ep0State::Status => usize::from(!self.ep0_expect_in),
        };
        self.ep0_end_control_data(number);
        self.eps[0].trb_enqueue = 0;
        self.eps[1].trb_enqueue = 0;
        self.ep0_stall_and_restart();
    }

    /// Get ready for a SETUP packet (`dwc3_ep0_out_start`).
    pub(crate) fn ep0_out_start(&mut self) {
        self.dwc.ep0_in_setup.complete();
        let address = self.dwc.ep0_trb.dma_address(0);
        self.ep0_prepare_one_trb(0, address, 8, DWC3_TRBCTL_CONTROL_SETUP, false);
        if let Err(error) = self.ep0_start_trans(0) {
            pr_err!(
                "{}: ep0 out start transfer failed: {error:?}\n",
                self.hw().name
            );
        }
        // Now the transfers can be ended that had to wait for this.
        for number in 2..self.eps.len() {
            if self.eps[number].flags & EP_DELAY_STOP == 0 {
                continue;
            }
            self.eps[number].flags &= !EP_DELAY_STOP;
            if self.connected {
                self.stop_active_transfer(number, true);
            } else {
                self.remove_requests(number, ESHUTDOWN);
            }
        }
    }

    /// The endpoint a request is about, if it is on.
    fn ep_of_index(&self, index: u16) -> Option<usize> {
        let number = number_of(index as u8);
        let dep = self.eps.get(number)?;
        (dep.flags & EP_ENABLED != 0).then_some(number)
    }

    /// Ask the gadget driver.
    fn ep0_delegate_req(&mut self, ctrl: &CtrlRequest) -> Result<SetupStage> {
        let driver = self
            .driver
            .clone()
            .filter(|_| self.async_callbacks)
            .ok_or(EINVAL)?;
        let gadget = self.dwc.gadget();
        self.unlocked(|| driver.setup(gadget, ctrl))
    }

    /// `GET_STATUS`, `dwc3_ep0_handle_status`.
    fn ep0_handle_status(&mut self, ctrl: &CtrlRequest) -> Result<SetupStage> {
        if ctrl.wValue != 0 {
            return Err(EINVAL);
        }
        let status = match ctrl.bRequestType & USB_RECIP_MASK {
            USB_RECIP_DEVICE => {
                u16::from(self.selfpowered) << USB_DEVICE_SELF_POWERED
                    | u16::from(self.wakeup_armed) << USB_DEVICE_REMOTE_WAKEUP
            }
            USB_RECIP_INTERFACE => return self.ep0_delegate_req(ctrl),
            USB_RECIP_ENDPOINT => {
                let number = self.ep_of_index(ctrl.wIndex).ok_or(EINVAL)?;
                u16::from(self.eps[number].flags & EP_STALL != 0) << USB_ENDPOINT_HALT
            }
            _ => return Err(EINVAL),
        };
        let mut own = self.own.take().ok_or(EBUSY)?;
        let bytes = status.to_le_bytes();
        own.fill(&bytes[..bytes.len().min(ctrl.wLength.into())]);
        let queued = match sync_for_device(&own) {
            Ok(()) => self.ep0_queue(own),
            Err(error) => Err(QueueError {
                error,
                request: own,
            }),
        };
        queued.map_err(|QueueError { error, request }| {
            self.own = Some(request);
            error
        })?;
        Ok(SetupStage::Queued)
    }

    /// `dwc3_ep0_handle_device`.
    fn ep0_handle_device(&mut self, ctrl: &CtrlRequest, set: bool) -> Result<SetupStage> {
        match ctrl.wValue {
            USB_DEVICE_REMOTE_WAKEUP if self.wakeup_configured => self.wakeup_armed = set,
            USB_DEVICE_TEST_MODE if set && ctrl.wIndex & 0xff == 0 => {
                let mode = (ctrl.wIndex >> 8) as u8;
                match mode {
                    USB_TEST_J
                    | USB_TEST_K
                    | USB_TEST_SE0_NAK
                    | USB_TEST_PACKET
                    | USB_TEST_FORCE_ENABLE => {}
                    _ => return Err(EINVAL),
                }
                // It starts after the status stage.
                self.test_mode = Some(mode);
            }
            _ => return Err(EINVAL),
        }
        Ok(SetupStage::Queued)
    }

    /// `dwc3_ep0_handle_endpoint`.
    fn ep0_handle_endpoint(&mut self, ctrl: &CtrlRequest, set: bool) -> Result<SetupStage> {
        if ctrl.wValue != USB_ENDPOINT_HALT {
            return Err(EINVAL);
        }
        let number = self.ep_of_index(ctrl.wIndex).ok_or(EINVAL)?;
        if !set && self.eps[number].flags & EP_WEDGE != 0 {
            return Ok(SetupStage::Queued);
        }
        self.ep_set_halt(number, set, true).map_err(|_| EINVAL)?;
        // The halt is cleared when the endpoint has stopped.
        if !set && self.eps[number].flags & EP_END_TRANSFER_PENDING != 0 {
            return Ok(SetupStage::Delayed);
        }
        Ok(SetupStage::Queued)
    }

    /// `SET_FEATURE` and `CLEAR_FEATURE`, `dwc3_ep0_handle_feature`.
    fn ep0_handle_feature(&mut self, ctrl: &CtrlRequest, set: bool) -> Result<SetupStage> {
        match ctrl.bRequestType & USB_RECIP_MASK {
            USB_RECIP_DEVICE => self.ep0_handle_device(ctrl, set),
            USB_RECIP_ENDPOINT => self.ep0_handle_endpoint(ctrl, set),
            // An interface's only feature is SuperSpeed's.
            _ => Err(EINVAL),
        }
    }

    /// `dwc3_ep0_set_address`.
    fn ep0_set_address(&mut self, ctrl: &CtrlRequest) -> Result<SetupStage> {
        let gadget = self.dwc.gadget();
        if ctrl.wValue > 127 || gadget.state() == DeviceState::Configured {
            return Err(EINVAL);
        }
        // The controller goes on answering to the old address until the
        // status stage is over.
        self.hw().update(
            DWC3_DCFG,
            DWC3_DCFG_DEVADDR_MASK,
            u32::from(ctrl.wValue) << DWC3_DCFG_DEVADDR_SHIFT,
        );
        gadget.set_state(match ctrl.wValue {
            0 => DeviceState::Default,
            _ => DeviceState::Address,
        });
        Ok(SetupStage::Queued)
    }

    /// `dwc3_ep0_set_config`.
    fn ep0_set_config(&mut self, ctrl: &CtrlRequest) -> Result<SetupStage> {
        let gadget = self.dwc.gadget();
        match gadget.state() {
            DeviceState::Address => {
                let _ = self.start_config(2);
                let stage = self.ep0_delegate_req(ctrl)?;
                // If the driver wants time it is configured when the driver
                // queues its answer.
                if ctrl.wValue != 0 && stage == SetupStage::Queued {
                    gadget.set_state(DeviceState::Configured);
                }
                Ok(stage)
            }
            DeviceState::Configured => {
                let stage = self.ep0_delegate_req(ctrl)?;
                if ctrl.wValue == 0 && stage == SetupStage::Queued {
                    gadget.set_state(DeviceState::Address);
                }
                Ok(stage)
            }
            _ => Err(EINVAL),
        }
    }

    /// `dwc3_ep0_std_request`.
    fn ep0_std_request(&mut self, ctrl: &CtrlRequest) -> Result<SetupStage> {
        match ctrl.bRequest {
            USB_REQ_GET_STATUS => self.ep0_handle_status(ctrl),
            USB_REQ_CLEAR_FEATURE => self.ep0_handle_feature(ctrl, false),
            USB_REQ_SET_FEATURE => self.ep0_handle_feature(ctrl, true),
            USB_REQ_SET_ADDRESS => self.ep0_set_address(ctrl),
            USB_REQ_SET_CONFIGURATION => self.ep0_set_config(ctrl),
            _ => self.ep0_delegate_req(ctrl),
        }
    }

    /// A SETUP packet came (`dwc3_ep0_inspect_setup`).
    fn ep0_inspect_setup(&mut self) {
        let ctrl = CtrlRequest::from_bytes(self.dwc.ep0_trb.bytes(0));
        let result = if self.driver.is_none() || !self.softconnect || !self.connected {
            Err(EINVAL)
        } else {
            self.three_stage_setup = ctrl.wLength != 0;
            self.ep0_expect_in = ctrl.wLength != 0 && ctrl.is_in();
            self.ep0_next_event = if self.three_stage_setup {
                Ep0Next::NotReadyData
            } else {
                Ep0Next::NotReadyStatus
            };
            if ctrl.bRequestType & USB_TYPE_MASK == USB_TYPE_STANDARD {
                self.ep0_std_request(&ctrl)
            } else {
                self.ep0_delegate_req(&ctrl)
            }
        };
        match result {
            Ok(SetupStage::Queued) => {}
            Ok(SetupStage::Delayed) => self.delayed_status = true,
            Err(_) => self.ep0_stall_and_restart(),
        }
    }

    /// The data stage is over (`dwc3_ep0_complete_data`).
    fn ep0_complete_data(&mut self, event: &Depevt) {
        self.ep0_next_event = Ep0Next::NotReadyStatus;
        let maxpacket = self.ep0_maxpacket();
        let trb = self.dwc.ep0_trb.read(0);
        let Some(mut req) = self.eps[0].pending.pop_front() else {
            return;
        };
        if trb.size >> 28 == DWC3_TRBSTS_SETUP_PENDING {
            // The host did not wait for it.
            self.setup_packet_pending = true;
            self.give_back(0, req, Err(ECONNRESET));
            return;
        }
        let length = req.request.length;
        let left = (trb.size & DWC3_TRB_SIZE_MASK) as usize;
        req.request.actual = length.saturating_sub(left);
        let empty_packet = length != 0 && length.is_multiple_of(maxpacket) && req.request.zero;
        if empty_packet || self.ep0_bounced {
            let second = self.dwc.ep0_trb.read(1);
            self.dwc
                .ep0_trb
                .set_ctrl(1, second.ctrl & !DWC3_TRB_CTRL_HWO);
            self.eps[usize::from(req.direction_in)].trb_enqueue = 0;
            self.ep0_bounced = false;
        }
        if event.endpoint_number & 1 != 0 && req.request.actual < length {
            self.eps[0].pending.push_front(req);
            self.ep0_stall_and_restart();
        } else {
            self.give_back(0, req, Ok(()));
        }
    }

    /// The status stage is over, and with it the transfer
    /// (`dwc3_ep0_complete_status`).
    fn ep0_complete_status(&mut self) {
        let trb = self.dwc.ep0_trb.read(0);
        if let Some(req) = self.eps[0].pending.pop_front() {
            self.give_back(0, req, Ok(()));
        }
        if let Some(mode) = self.test_mode {
            self.set_test_mode(mode);
        }
        if trb.size >> 28 == DWC3_TRBSTS_SETUP_PENDING {
            self.setup_packet_pending = true;
        }
        self.ep0state = Ep0State::Setup;
        self.ep0_out_start();
    }

    /// Start the data stage with the queued request
    /// (`__dwc3_ep0_do_control_data`).
    fn ep0_do_control_data(&mut self, number: usize) {
        let maxpacket = self.ep0_maxpacket();
        let bounce = self.dwc.bounce.dma_address();
        let index = self.eps[number].trb_enqueue;
        let is_in = number != 0;
        let Some(req) = self.eps[0].pending.front_mut() else {
            return;
        };
        req.direction_in = is_in;
        let (address, length) = (req.dma_address(), req.request.length);
        let rest = length % maxpacket;
        if length != 0 {
            req.trb = Some(index);
        }
        // A second TRB makes a transfer from the host a whole number of
        // packets, or adds an empty packet at the end.
        let second = if length == 0 {
            None
        } else if !is_in && rest != 0 {
            self.ep0_bounced = true;
            Some(maxpacket - rest)
        } else if rest == 0 && req.request.zero {
            Some(if is_in { 0 } else { maxpacket })
        } else {
            None
        };
        if length == 0 {
            let room = if is_in { 0 } else { maxpacket };
            self.ep0_prepare_one_trb(number, bounce, room, DWC3_TRBCTL_CONTROL_DATA, false);
        } else {
            let chain = second.is_some();
            self.ep0_prepare_one_trb(number, address, length, DWC3_TRBCTL_CONTROL_DATA, chain);
        }
        if let Some(room) = second {
            self.ep0_prepare_one_trb(number, bounce, room, DWC3_TRBCTL_CONTROL_DATA, false);
        }
        if let Err(error) = self.ep0_start_trans(number) {
            pr_err!(
                "{}: ep0 data phase start transfer failed: {error:?}\n",
                self.hw().name
            );
        }
    }

    /// `__dwc3_ep0_do_control_status`.
    fn ep0_do_control_status(&mut self, number: usize) {
        let kind = if self.three_stage_setup {
            DWC3_TRBCTL_CONTROL_STATUS3
        } else {
            DWC3_TRBCTL_CONTROL_STATUS2
        };
        let address = self.dwc.ep0_trb.dma_address(0);
        self.ep0_prepare_one_trb(number, address, 0, kind, false);
        if let Err(error) = self.ep0_start_trans(number) {
            pr_err!(
                "{}: ep0 status phase start transfer failed: {error:?}\n",
                self.hw().name
            );
        }
    }

    /// `dwc3_ep0_send_delayed_status`.
    pub(crate) fn ep0_send_delayed_status(&mut self) {
        self.delayed_status = false;
        self.clear_stall_protocol = 0;
        if self.ep0state == Ep0State::Status {
            self.ep0_do_control_status(usize::from(!self.ep0_expect_in));
        }
    }

    /// `dwc3_ep0_end_control_data`.
    fn ep0_end_control_data(&mut self, number: usize) {
        // Endpoint 0's transfer may well be number zero.
        let index = self.eps[number].resource_index;
        if index == 0 && number != 0 {
            return;
        }
        let cmd = DWC3_DEPCMD_ENDTRANSFER | DWC3_DEPCMD_CMDIOC | index << DWC3_DEPCMD_PARAM_SHIFT;
        if let Err(error) = self.send_ep_cmd(number, cmd, [0; 3]) {
            pr_err!(
                "{}: ep0 data phase end transfer failed: {error:?}\n",
                self.hw().name
            );
        }
        self.eps[number].resource_index = 0;
    }

    /// The host is at a stage there is no TRB for
    /// (`dwc3_ep0_xfernotready`).
    fn ep0_not_ready(&mut self, event: &Depevt) {
        match event.status & 3 {
            DEPEVT_STATUS_CONTROL_DATA => {
                if !self.softconnect || !self.connected {
                    return;
                }
                // The data stage was started when its request was queued.
                // It matters only if the host goes the wrong way.
                let expected = usize::from(self.ep0_expect_in);
                if expected != event.endpoint_number {
                    pr_err!("{}: unexpected direction for Data Phase\n", self.hw().name);
                    self.ep0_end_control_data(expected);
                    self.ep0_stall_and_restart();
                }
            }
            DEPEVT_STATUS_CONTROL_STATUS => {
                if self.ep0_next_event != Ep0Next::NotReadyStatus {
                    return;
                }
                if self.setup_packet_pending {
                    self.ep0_stall_and_restart();
                    return;
                }
                self.ep0state = Ep0State::Status;
                if self.delayed_status {
                    // Unless the gadget driver was done before this event.
                    if self.eps[0].pending.is_empty() {
                        return;
                    }
                    self.delayed_status = false;
                    self.dwc.gadget().set_state(DeviceState::Configured);
                }
                self.ep0_do_control_status(event.endpoint_number);
            }
            _ => {}
        }
    }

    /// `dwc3_ep0_interrupt`.
    pub(crate) fn ep0_event(&mut self, event: &Depevt) {
        let number = event.endpoint_number;
        match event.endpoint_event {
            DWC3_DEPEVT_XFERCOMPLETE => {
                self.eps[number].flags &= !EP_TRANSFER_STARTED;
                self.eps[number].resource_index = 0;
                self.setup_packet_pending = false;
                match self.ep0state {
                    Ep0State::Setup => self.ep0_inspect_setup(),
                    Ep0State::Data => self.ep0_complete_data(event),
                    Ep0State::Status => self.ep0_complete_status(),
                }
            }
            DWC3_DEPEVT_XFERNOTREADY => self.ep0_not_ready(event),
            DWC3_DEPEVT_EPCMDCMPLT => {
                if event.parameters >> 8 & 0xf == DWC3_DEPCMD_ENDTRANSFER {
                    self.eps[number].flags &= !(EP_END_TRANSFER_PENDING | EP_TRANSFER_STARTED);
                }
            }
            DWC3_DEPEVT_XFERINPROGRESS | DWC3_DEPEVT_RXTXFIFOEVT | DWC3_DEPEVT_STREAMEVT => {}
            other => pr_err!("{}: unknown endpoint event {other}\n", self.hw().name),
        }
    }
}
