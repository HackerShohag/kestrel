// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 Intel Corp.

// Translated in part from Linux 7.3.5's drivers/usb/host (GPL-2.0-only), onto
// kestrel-rfl.

//! The registers (`xhci.h`, `xhci-caps.h`, `xhci-port.h` and
//! `xhci-ext-caps.h`).
//!
//! The controller itself says where most of them are. [`Layout`] holds that
//! after checking that all of it lies within the mapped registers.

use alloc::vec::Vec;

use kernel::error::code::{EINVAL, ENODEV};
use kernel::io::Io;
use kernel::pci::DevresBar;
use kernel::prelude::*;

/// Operational registers, from [`Layout::operational`].
pub mod op {
    pub const COMMAND: usize = 0x00;
    pub const STATUS: usize = 0x04;
    pub const PAGE_SIZE: usize = 0x08;
    /// Which notifications of devices make events (`dev_notification`).
    pub const NOTIFICATIONS: usize = 0x14;
    pub const COMMAND_RING: usize = 0x18;
    /// Where the device context base address array is.
    pub const CONTEXTS: usize = 0x30;
    pub const CONFIG: usize = 0x38;
    /// The first port's registers.
    pub const PORTS: usize = 0x400;
    /// The registers of a port: `PORTSC`, `PORTPMSC`, `PORTLI`, `PORTHLPMC`.
    pub const PORT_STRIDE: usize = 0x10;
}

/// Registers of an interrupter, from [`Layout::interrupter`].
pub mod ir {
    pub const MANAGEMENT: usize = 0x00;
    pub const MODERATION: usize = 0x04;
    pub const TABLE_SIZE: usize = 0x08;
    pub const TABLE: usize = 0x10;
    pub const DEQUEUE: usize = 0x18;
}

/// Bits of the command register.
pub mod command {
    pub const RUN: u32 = 1 << 0;
    pub const RESET: u32 = 1 << 1;
    /// Interrupts on (`CMD_EIE`).
    pub const INTERRUPTS: u32 = 1 << 2;
    /// Report errors of the bus the controller is on (`CMD_HSEIE`).
    pub const HOST_ERRORS: u32 = 1 << 3;
    /// Events when the frame counter wraps (`CMD_EWE`).
    pub const WRAP_EVENTS: u32 = 1 << 10;
}

/// Bits of the status register.
pub mod status {
    pub const HALTED: u32 = 1 << 0;
    /// An error of the bus the controller is on (`STS_FATAL`).
    pub const FATAL: u32 = 1 << 2;
    pub const INTERRUPT: u32 = 1 << 3;
    pub const PORT: u32 = 1 << 4;
    pub const NOT_READY: u32 = 1 << 11;
    /// The controller failed (`STS_HCE`).
    pub const ERROR: u32 = 1 << 12;
}

/// Bits of the command ring's register.
pub mod command_ring {
    pub const ABORT: u64 = 1 << 2;
    pub const RUNNING: u32 = 1 << 3;
}

/// Bits of the interrupter's registers.
pub mod interrupter {
    pub const PENDING: u32 = 1 << 0;
    pub const ENABLE: u32 = 1 << 1;
    /// Of the dequeue pointer: the handler is busy (`ERST_EHB`).
    pub const HANDLER_BUSY: u64 = 1 << 3;
}

/// Bits of a port's status and control register.
pub mod port {
    pub const CONNECT: u32 = 1 << 0;
    /// Enabled. Writing 1 disables the port.
    pub const ENABLED: u32 = 1 << 1;
    pub const OVER_CURRENT: u32 = 1 << 3;
    pub const RESET: u32 = 1 << 4;
    pub const LINK_MASK: u32 = 0xf << 5;
    pub const LINK_U0: u32 = 0x0 << 5;
    pub const LINK_U3: u32 = 0x3 << 5;
    pub const LINK_RX_DETECT: u32 = 0x5 << 5;
    pub const LINK_INACTIVE: u32 = 0x6 << 5;
    pub const LINK_POLLING: u32 = 0x7 << 5;
    /// A test mode the link falls into if nobody answers.
    pub const LINK_COMPLIANCE: u32 = 0xa << 5;
    pub const LINK_RESUME: u32 = 0xf << 5;
    pub const POWER: u32 = 1 << 9;
    pub const LINK_STROBE: u32 = 1 << 16;
    pub const CONNECT_CHANGE: u32 = 1 << 17;
    pub const ENABLED_CHANGE: u32 = 1 << 18;
    pub const WARM_RESET_CHANGE: u32 = 1 << 19;
    pub const OVER_CURRENT_CHANGE: u32 = 1 << 20;
    pub const RESET_CHANGE: u32 = 1 << 21;
    pub const LINK_CHANGE: u32 = 1 << 22;
    pub const CONFIG_ERROR_CHANGE: u32 = 1 << 23;
    /// All that says something changed; writing 1 to one clears it.
    pub const CHANGES: u32 = CONNECT_CHANGE
        | ENABLED_CHANGE
        | WARM_RESET_CHANGE
        | OVER_CURRENT_CHANGE
        | RESET_CHANGE
        | LINK_CHANGE
        | CONFIG_ERROR_CHANGE;
    pub const WARM_RESET: u32 = 1 << 31;

    /// Bits that keep what they are when written back (`XHCI_PORT_RO` and
    /// `XHCI_PORT_RWS`): the device's speed and whether it is there; the
    /// link's state, power, lights and what wakes the machine.
    const KEEP: u32 =
        CONNECT | OVER_CURRENT | 0xf << 10 | 1 << 30 | LINK_MASK | POWER | 3 << 14 | 7 << 25;

    /// What to write so that nothing changes (`xhci_port_state_to_neutral`):
    /// a plain write back would disable the port and lose its changes.
    pub fn neutral(value: u32) -> u32 {
        value & KEEP
    }

    /// The speed of the device behind it (`DEV_PORT_SPEED`), as a number
    /// the port's protocol gives a meaning.
    pub fn speed(value: u32) -> u8 {
        (value >> 10 & 0xf) as u8
    }
}

/// Extended capabilities.
pub mod capability {
    pub const LEGACY: u8 = 1;
    pub const PROTOCOL: u8 = 2;

    /// In the first word of [`LEGACY`].
    pub const BIOS_OWNED: u32 = 1 << 16;
    pub const OS_OWNED: u32 = 1 << 24;
    /// From [`LEGACY`]: what the firmware is interrupted for.
    pub const LEGACY_CONTROL: usize = 4;
    /// Of that register: all but the firmware's interrupts.
    pub const LEGACY_KEEP: u32 = 0x7 << 1 | 0xff << 5 | 0x7 << 17;
    /// Of that register: events, cleared by writing 1.
    pub const LEGACY_EVENTS: u32 = 0x7 << 29;
}

/// The most extended capabilities to look at: they are a list the
/// controller makes, which might go round in circles (`XHCI_MAX_EXT_CAPS`).
const MAX_CAPABILITIES: usize = 50;

/// An extended capability.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Capability {
    pub id: u8,
    pub offset: usize,
}

/// Ports next to each other that speak the same protocol.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Protocol {
    /// Major and minor revision of USB, as in 3 and 0x10.
    pub major: u8,
    pub minor: u8,
    /// The first port, counted from 1.
    pub first: u8,
    pub count: u8,
}

/// What the controller says about itself (`struct xhci_cap_regs`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Layout {
    /// Interface version, as in 0x100.
    pub version: u16,
    pub slots: u8,
    pub interrupters: u16,
    pub ports: u8,
    /// Pages the controller wants for itself.
    pub scratchpads: usize,
    /// It takes addresses of 64 bits.
    pub wide: bool,
    /// A context takes 64 bytes, not 32.
    pub large_contexts: bool,
    pub operational: usize,
    doorbells: usize,
    runtime: usize,
    /// Where the extended capabilities begin, 0 if there are none.
    capabilities: usize,
}

impl Layout {
    /// The bytes of capability registers this looks at.
    const LEN: usize = 0x20;

    /// Read it from registers of which `len` bytes are mapped.
    pub fn read(mut read: impl FnMut(usize) -> Result<u32>, len: usize) -> Result<Layout> {
        if len < Layout::LEN {
            return Err(ENODEV);
        }
        let base = read(0x00)?;
        if base == !0 {
            return Err(ENODEV);
        }
        let (params1, params2, params) = (read(0x04)?, read(0x08)?, read(0x10)?);
        let layout = Layout {
            version: (base >> 16) as u16,
            slots: params1 as u8,
            interrupters: (params1 >> 8 & 0x7ff) as u16,
            ports: (params1 >> 24) as u8,
            scratchpads: ((params2 >> 21 & 0x1f) << 5 | params2 >> 27) as usize,
            wide: params & 1 != 0,
            large_contexts: params & 1 << 2 != 0,
            operational: (base & 0xff) as usize,
            doorbells: (read(0x14)? & !0x3) as usize,
            runtime: (read(0x18)? & !0x1f) as usize,
            capabilities: (params >> 16) as usize * 4,
        };
        let ports = usize::from(layout.ports) * op::PORT_STRIDE;
        let fits = |start: usize, size: usize| {
            start >= Layout::LEN && start.checked_add(size).is_some_and(|end| end <= len)
        };
        let sound = layout.slots != 0
            && layout.ports != 0
            && layout.interrupters != 0
            && layout.operational.is_multiple_of(4)
            && fits(layout.operational, op::PORTS + ports)
            && fits(layout.doorbells, (usize::from(layout.slots) + 1) * 4)
            && fits(layout.runtime, 0x40);
        sound.then_some(layout).ok_or(ENODEV)
    }

    /// The status and control register of port `port`, counted from 1.
    pub fn port(&self, port: u8) -> Result<usize> {
        if port == 0 || port > self.ports {
            return Err(EINVAL);
        }
        Ok(self.operational + op::PORTS + usize::from(port - 1) * op::PORT_STRIDE)
    }

    /// The doorbell of slot `slot`; 0 is the command ring's.
    pub fn doorbell(&self, slot: u8) -> Result<usize> {
        if slot > self.slots {
            return Err(EINVAL);
        }
        Ok(self.doorbells + usize::from(slot) * 4)
    }

    /// The registers of the first interrupter, the only one used.
    pub fn interrupter(&self) -> usize {
        self.runtime + 0x20
    }

    /// The extended capabilities (`xhci_find_next_ext_cap`). The list ends
    /// where it leaves the registers.
    pub fn capabilities(
        &self,
        mut read: impl FnMut(usize) -> Result<u32>,
        len: usize,
    ) -> Result<Vec<Capability>> {
        let mut found = Vec::new();
        let mut offset = self.capabilities;
        while offset != 0 && offset + 4 <= len && found.len() < MAX_CAPABILITIES {
            let word = read(offset)?;
            if word == !0 {
                break;
            }
            found.push(Capability {
                id: word as u8,
                offset,
            });
            offset = match (word >> 8 & 0xff) as usize {
                0 => 0,
                next => offset + next * 4,
            };
        }
        Ok(found)
    }

    /// The protocol a capability tells of (`xhci_add_in_port`); `None` if
    /// it makes no sense for this controller.
    pub fn protocol(
        &self,
        at: Capability,
        mut read: impl FnMut(usize) -> Result<u32>,
        len: usize,
    ) -> Result<Option<Protocol>> {
        if at.id != capability::PROTOCOL || at.offset + 12 > len {
            return Ok(None);
        }
        let (revision, ports) = (read(at.offset)?, read(at.offset + 8)?);
        let (major, mut minor) = ((revision >> 24) as u8, (revision >> 16) as u8);
        // Some controllers give 0x01 for USB 3.1 where 0x10 is meant.
        if major == 3 && minor < 0x10 {
            minor <<= 4;
        }
        let (first, count) = (ports as u8, (ports >> 8) as u8);
        let sound = major <= 3
            && first != 0
            && count != 0
            && u16::from(first) + u16::from(count) - 1 <= u16::from(self.ports);
        Ok(sound.then_some(Protocol {
            major,
            minor,
            first,
            count,
        }))
    }
}

/// The controller's registers.
pub struct Registers {
    bar: DevresBar,
    len: usize,
    pub layout: Layout,
}

impl Registers {
    /// The registers in `bar`.
    pub fn new(bar: DevresBar) -> Result<Registers> {
        let len = bar.try_access().ok_or(ENODEV)?.maxsize();
        let layout = Layout::read(|offset| read(&bar, offset), len)?;
        Ok(Registers { bar, len, layout })
    }

    /// Read a register; `ENODEV` if the driver is unbound.
    pub fn read32(&self, offset: usize) -> Result<u32> {
        read(&self.bar, offset)
    }

    /// Write a register.
    pub fn write32(&self, offset: usize, value: u32) -> Result {
        let bar = self.bar.try_access().ok_or(ENODEV)?;
        (&*bar).try_write32(value, offset)
    }

    /// Write a long register, its lower half first (`lo_hi_writeq`).
    pub fn write64(&self, offset: usize, value: u64) -> Result {
        self.write32(offset, value as u32)?;
        self.write32(offset + 4, (value >> 32) as u32)
    }

    /// Read operational register `register`.
    pub fn read_op(&self, register: usize) -> Result<u32> {
        self.read32(self.layout.operational + register)
    }

    /// Write operational register `register`.
    pub fn write_op(&self, register: usize, value: u32) -> Result {
        self.write32(self.layout.operational + register, value)
    }

    pub fn capabilities(&self) -> Result<Vec<Capability>> {
        self.layout
            .capabilities(|offset| self.read32(offset), self.len)
    }

    /// Which ports speak what.
    pub fn protocols(&self) -> Result<Vec<Protocol>> {
        let mut protocols = Vec::new();
        for at in self.capabilities()? {
            let read = |offset| self.read32(offset);
            protocols.extend(self.layout.protocol(at, read, self.len)?);
        }
        Ok(protocols)
    }
}

fn read(bar: &DevresBar, offset: usize) -> Result<u32> {
    let bar = bar.try_access().ok_or(ENODEV)?;
    (&*bar).try_read32(offset)
}
