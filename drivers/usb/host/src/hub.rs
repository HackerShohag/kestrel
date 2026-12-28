// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 Intel Corp.

// Translated in part from Linux 7.3.5's drivers/usb/host/xhci-hub.c
// (GPL-2.0-only), onto kestrel-rfl.

//! The controller's own ports: what is there, and resetting it.
//!
//! A socket of the USB 3 kind is two ports here, one for each of the buses
//! in it. Which bus a port belongs to is in the protocol capabilities.

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::error::code::{EINVAL, ENODEV};
use kernel::prelude::*;
use kernel::sync::SpinLock;
use kernel::usb::ch9::Speed;
use kernel::usb::hcd::{PortStatus, change};

use crate::ctrl::Ctrl;
use crate::regs::{Protocol, port};

/// The bits of a port's register, and what the core calls them.
const CHANGES: [(u32, u16); 7] = [
    (port::CONNECT_CHANGE, change::CONNECTION),
    (port::ENABLED_CHANGE, change::ENABLE),
    (port::OVER_CURRENT_CHANGE, change::OVER_CURRENT),
    (port::RESET_CHANGE, change::RESET),
    (port::WARM_RESET_CHANGE, change::WARM_RESET),
    (port::LINK_CHANGE, change::LINK_STATE),
    (port::CONFIG_ERROR_CHANGE, change::CONFIG_ERROR),
];

/// The ports of a controller (`struct xhci_hub`, both of them).
pub struct Ports {
    ctrl: Arc<Ctrl>,
    protocols: Vec<Protocol>,
    /// Held to change a register: what is written depends on what it was.
    change: SpinLock<()>,
}

impl Ports {
    /// `xhci_setup_port_arrays`.
    pub fn new(ctrl: Arc<Ctrl>) -> Result<Ports> {
        let protocols = ctrl.registers.protocols()?;
        if protocols.is_empty() {
            kernel::dev_err!(ctrl.dev(), "No ports on the roothubs?\n");
            return Err(ENODEV);
        }
        Ok(Ports {
            ctrl,
            protocols,
            change: SpinLock::__new(()),
        })
    }

    pub fn count(&self) -> u8 {
        self.ctrl.registers.layout.ports
    }

    /// Whether port `port` is of the SuperSpeed bus; `None` if no protocol
    /// has it, or more than one: such a port is not used.
    pub fn is_super_speed(&self, port: u8) -> Option<bool> {
        let mut found = self.protocols.iter().filter(|protocol| {
            // Neither sum overflows: `Layout::protocol` checked them.
            port >= protocol.first && port - protocol.first < protocol.count
        });
        match (found.next(), found.next()) {
            (Some(protocol), None) => Some(protocol.major == 3),
            _ => None,
        }
    }

    fn read(&self, port: u8) -> Result<u32> {
        let registers = &self.ctrl.registers;
        match registers.read32(registers.layout.port(port)?)? {
            // The controller is not there any more.
            value if value == !0 => Err(ENODEV),
            value => Ok(value),
        }
    }

    /// Write `value(what does not change anything)` to the port.
    fn change(&self, port: u8, value: impl FnOnce(u32) -> u32) -> Result {
        let _change = self.change.lock();
        let now = port::neutral(self.read(port)?);
        let registers = &self.ctrl.registers;
        registers.write32(registers.layout.port(port)?, value(now))
    }

    /// `xhci_get_port_status`.
    pub fn status(&self, port: u8) -> Result<PortStatus> {
        let super_speed = self.is_super_speed(port).ok_or(EINVAL)?;
        let value = self.read(port)?;
        let link = value & port::LINK_MASK;
        let speed = match (super_speed, port::speed(value)) {
            (false, 1) => Speed::Full,
            (false, 2) => Speed::Low,
            (false, 3) => Speed::High,
            // Faster ones are used at this speed too.
            (true, 4..) => Speed::Super,
            _ => Speed::Unknown,
        };
        let resetting = value & port::RESET != 0;
        Ok(PortStatus {
            device: (value & port::CONNECT != 0).then_some(speed),
            enabled: value & port::ENABLED != 0,
            resetting,
            powered: value & port::POWER != 0,
            over_current: value & port::OVER_CURRENT != 0,
            // The link says nothing during a reset.
            needs_warm_reset: super_speed
                && !resetting
                && matches!(link, port::LINK_INACTIVE | port::LINK_COMPLIANCE),
            changes: CHANGES
                .iter()
                .filter(|(bit, _)| value & bit != 0)
                .fold(0, |changes, (_, change)| changes | change),
        })
    }

    /// The changes in `changes` have been seen (`xhci_clear_port_change_bit`).
    /// The next one is told of only when none is left.
    pub fn acknowledge(&self, port: u8, changes: u16) -> Result {
        let bits = CHANGES
            .iter()
            .filter(|(_, change)| changes & change != 0)
            .fold(0, |bits, (bit, _)| bits | bit);
        self.change(port, |now| now | bits)
    }

    /// `xhci_set_port_power`.
    pub fn set_power(&self, port: u8, on: bool) -> Result {
        self.change(port, |now| match on {
            true => now | port::POWER,
            false => now & !port::POWER,
        })
    }

    /// Begin to reset the port, and the device behind it. A change tells of
    /// the end. `warm` is for SuperSpeed only, and starts the link afresh.
    pub fn reset(&self, port: u8, warm: bool) -> Result {
        if warm && self.is_super_speed(port) != Some(true) {
            return Err(EINVAL);
        }
        let bit = if warm { port::WARM_RESET } else { port::RESET };
        self.change(port, |now| now | bit)
    }

    /// Let nothing more through (`xhci_disable_port`). A SuperSpeed port
    /// would not come back from it, and stays as it is.
    pub fn disable(&self, port: u8) -> Result {
        if self.is_super_speed(port) == Some(true) {
            return Ok(());
        }
        self.change(port, |now| now | port::ENABLED)
    }
}
