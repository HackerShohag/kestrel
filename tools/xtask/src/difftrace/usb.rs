// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What QEMU's xHCI controller and the USB devices behind it are told.
//!
//! The devices are set up at the same time as each other, so what is
//! compared is each device's own story, by the port it is on, not the order
//! among them.

use std::collections::BTreeMap;

use super::{number, opname_of};

/// The events this reads.
pub const EVENTS: &[&str] = &[
    "usb_xhci_reset",
    "usb_xhci_oper_write",
    "usb_xhci_fetch_trb",
    "usb_xhci_slot_address",
    "usb_xhci_slot_disable",
    "usb_xhci_ep_enable",
    "usb_xhci_ep_disable",
    "usb_xhci_ep_kick",
    "usb_msd_cmd_submit",
    "scsi_req_parsed",
    "scsi_req_parsed_lba",
];

/// The slot that a command's control word names.
fn slot_of(control: u64) -> u64 {
    control >> 24
}

#[derive(Default, Debug)]
pub struct UsbTrace {
    /// The controller's operational registers that are not addresses.
    pub controller: Vec<String>,
    /// By port (`1.1`): commands for the device, endpoints, and its control
    /// requests.
    pub devices: BTreeMap<String, Vec<String>>,
    /// The stick's SCSI commands, with their transfer length.
    pub scsi: Vec<String>,
    /// The device in each slot, or what is known of it before it has an
    /// address.
    ports: BTreeMap<u64, String>,
    waiting: BTreeMap<u64, Vec<String>>,
    /// The slot and endpoint the controller works on.
    kicked: (u64, u64),
    /// The next SCSI request is the stick's.
    stick: bool,
    /// What happened before the last reset.
    before: Option<Box<UsbTrace>>,
}

/// What Linux does to a device and Kestrel leaves out, taken from its story:
///
/// - Each endpoint is configured again right after it was, to reset its data
///   toggle. A new endpoint starts with a fresh one.
/// - The BOS descriptor, which matters to power management.
/// - The names of the interfaces, for sysfs.
/// - The LEDs of a keyboard.
pub fn without_extras(linux: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut configured = false;
    let mut rest = linux;
    while let [line, after @ ..] = rest {
        if let ("configure-endpoint", [off, again, on, tail @ ..]) = (line.as_str(), after)
            && let Some(endpoint) = off.strip_prefix("disable endpoint ")
            && off == again
            && on.strip_prefix("enable endpoint ") == Some(endpoint)
            && out.iter().any(|before| before == on)
        {
            rest = tail;
            continue;
        }
        rest = after;
        configured |= line.starts_with("request 00 09 ");
        let extra = line.starts_with("request 80 06 value 0x0f00 ")
            || (configured && line.starts_with("request 80 06 value 0x03"))
            || line.starts_with("request 21 09 value 0x0200 ");
        if !extra {
            out.push(line.clone());
        }
    }
    out
}

/// What Kestrel does to a device and Linux's simple drivers for keyboards and
/// mice leave out: SET_PROTOCOL and SET_IDLE, without which a device need not
/// speak the boot protocol.
pub fn without_boot_protocol(kestrel: &[String]) -> Vec<String> {
    let extra = |line: &&String| {
        !line.starts_with("request 21 0b value 0x0000 ")
            && !line.starts_with("request 21 0a value 0x0000 ")
    };
    kestrel.iter().filter(extra).cloned().collect()
}

/// The value after `key` and a space, without a comma.
fn field(line: &str, key: &str) -> Option<u64> {
    let at = line.find(&format!("{key} "))? + key.len() + 1;
    number(line[at..].split([',', ' ']).next()?)
}

impl UsbTrace {
    fn note(&mut self, slot: u64, what: String) {
        match self.ports.get(&slot) {
            Some(port) => self.devices.entry(port.clone()).or_default().push(what),
            None => self.waiting.entry(slot).or_default().push(what),
        }
    }

    /// The trace is over. A kernel that resets the controller as it shuts
    /// down has done nothing with it since.
    pub fn finish(&mut self) {
        if self.devices.is_empty()
            && let Some(before) = self.before.take()
        {
            *self = *before;
        }
    }

    /// Take in one event.
    pub fn event(&mut self, event: &str, line: &str) -> Option<()> {
        match event {
            // Whoever had it before (the firmware) is done, unless it is the
            // kernel that leaves.
            "usb_xhci_reset" => {
                let mut before = std::mem::take(self);
                if before.devices.is_empty() {
                    before = before.before.take().map_or(before, |older| *older);
                }
                before.before = None;
                self.before = Some(Box::new(before));
            }
            "usb_xhci_oper_write" => {
                let (offset, value) = (field(line, "off")?, field(line, "val")?);
                let name = match offset {
                    0x00 => "USBCMD",
                    0x14 => "DNCTRL",
                    0x38 => "CONFIG",
                    _ => return None,
                };
                self.controller.push(format!("{name} {value:#x}"));
            }
            "usb_xhci_slot_address" => {
                let slot = field(line, "slotid")?;
                let port = line.rsplit("port ").next()?.trim().to_string();
                let before = self.waiting.remove(&slot).unwrap_or_default();
                let list = self.devices.entry(port.clone()).or_default();
                list.extend(before);
                self.ports.insert(slot, port);
            }
            "usb_xhci_slot_disable" => {
                // A reset disables the slots of whoever was there before.
                let slot = field(line, "slotid")?;
                if self.ports.contains_key(&slot) {
                    self.note(slot, "disable slot".into());
                    self.ports.remove(&slot);
                }
            }
            "usb_xhci_ep_enable" | "usb_xhci_ep_disable" => {
                let what = event.rsplit('_').next()?;
                let (slot, endpoint) = (field(line, "slotid")?, field(line, "epid")?);
                if what == "enable" || self.ports.contains_key(&slot) {
                    self.note(slot, format!("{what} endpoint {endpoint}"));
                }
            }
            "usb_xhci_ep_kick" => {
                self.kicked = (field(line, "slotid")?, field(line, "epid")?);
            }
            "usb_xhci_fetch_trb" => {
                let name = line.split(", ").nth(1)?;
                let (param, control) = (field(line, ", p")?, field(line, ", c")?);
                match name {
                    // `CR_ENABLE_SLOT` names no slot yet.
                    "CR_ADDRESS_DEVICE" => {
                        let block = control >> 9 & 1;
                        self.note(
                            slot_of(control),
                            format!("address device, block set-address {block}"),
                        );
                    }
                    "CR_CONFIGURE_ENDPOINT"
                    | "CR_EVALUATE_CONTEXT"
                    | "CR_RESET_DEVICE"
                    | "CR_RESET_ENDPOINT" => {
                        self.note(slot_of(control), opname_of(name));
                    }
                    "TR_SETUP" => {
                        let bytes = param.to_le_bytes();
                        let half = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
                        self.note(
                            self.kicked.0,
                            format!(
                                "request {:02x} {:02x} value {:#06x} index {:#x} length {}",
                                bytes[0],
                                bytes[1],
                                half(2),
                                half(4),
                                half(6)
                            ),
                        );
                    }
                    _ => {}
                }
            }
            "usb_msd_cmd_submit" => self.stick = true,
            "scsi_req_parsed" if self.stick => {
                self.stick = false;
                let (command, length) = (field(line, "command")?, field(line, "length")?);
                self.scsi.push(format!("{command:#04x} length {length}"));
            }
            "scsi_req_parsed_lba" => {}
            _ => {}
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_is_known_is_taken_out() {
        let lines = |text: &str| -> Vec<String> { text.lines().map(str::to_string).collect() };
        let linux = lines(
            "request 80 06 value 0x0f00 index 0x0 length 5
request 80 06 value 0x0302 index 0x409 length 255
configure-endpoint
disable endpoint 3
enable endpoint 3
configure-endpoint
disable endpoint 3
disable endpoint 3
enable endpoint 3
request 00 09 value 0x0001 index 0x0 length 0
request 80 06 value 0x0306 index 0x409 length 255
request 21 09 value 0x0200 index 0x0 length 1
configure-endpoint
disable endpoint 4
disable endpoint 4
enable endpoint 5",
        );
        let kept = [1, 2, 3, 4, 9, 12, 13, 14, 15].map(|at| linux[at].clone());
        assert_eq!(without_extras(&linux), kept);
        let kestrel = lines(
            "request 21 0b value 0x0000 index 0x0 length 0
request 21 0b value 0x0001 index 0x0 length 0",
        );
        assert_eq!(without_boot_protocol(&kestrel), kestrel[1..]);
    }

    #[test]
    fn a_devices_story_is_told_by_its_port() {
        let text = "\
usb_xhci_oper_write off 0x0038, val 0x00000010
usb_xhci_reset 
usb_xhci_oper_write off 0x0038, val 0x00000040
usb_xhci_oper_write off 0x0030, val 0x00001000
usb_xhci_fetch_trb addr 0x0000000000001000, CR_ENABLE_SLOT, p 0x0000000000000000, s 0x00000000, c 0x00002401
usb_xhci_fetch_trb addr 0x0000000000001010, CR_ADDRESS_DEVICE, p 0x0000000000002000, s 0x00000000, c 0x01002e01
usb_xhci_slot_address slotid 1, port 1.1
usb_xhci_ep_enable slotid 1, epid 1
usb_xhci_ep_kick slotid 1, epid 1, streamid 0
usb_xhci_fetch_trb addr 0x0000000000003000, TR_SETUP, p 0x0040000001000680, s 0x00000008, c 0x00030841
usb_xhci_slot_disable slotid 1
usb_msd_cmd_submit lun 0, tag 0x1, flags 0x00000080, len 6, data-len 36
scsi_req_parsed target 0 lun 0 tag 1 command 18 dir 1 length 36
scsi_req_parsed target 0 lun 0 tag 1 command 40 dir 1 length 4096
";
        let mut trace = UsbTrace::default();
        for line in text
            .lines()
            .chain(["usb_xhci_reset ", "usb_xhci_slot_disable slotid 1"])
        {
            trace.event(line.split(' ').next().unwrap(), line);
        }
        assert!(trace.devices.is_empty());
        trace.finish();
        assert_eq!(trace.controller, ["CONFIG 0x40"]);
        assert_eq!(
            trace.devices["1.1"],
            [
                "address device, block set-address 1",
                "enable endpoint 1",
                "request 80 06 value 0x0100 index 0x0 length 64",
                "disable slot"
            ]
        );
        assert_eq!(trace.scsi, ["0x12 length 36"]);
    }
}
