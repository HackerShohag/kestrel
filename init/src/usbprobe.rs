// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! How the boot loader left the USB controller (`CONFIG_QCOM_USB_PROBE`).
//!
//! Temporary, for bringing up a console over USB: it goes once that
//! works. It only reads. On this chip, reading a block whose clock is off
//! hangs the bus, so the USB controller is read only if the clock
//! controller says its power domain and clocks are on.

use alloc::string::String;
use core::fmt::Write;

use kestrel_core::boot;
use kestrel_core::io::IoMem;

/// Power domain of the primary USB controller: bit 31 set when powered.
const USB30_PRIM_GDSC: usize = 0xF004;
/// Branch control registers of the clocks the controller needs, from
/// Linux's `drivers/clk/qcom/gcc-sdm845.c`: bit 31 set when the clock is
/// off.
const CLOCKS: &[(&str, usize)] = &[
    ("master", 0xF00C),
    ("sleep", 0xF010),
    ("mock_utmi", 0xF014),
    ("phy_aux", 0xF04C),
    ("phy_com_aux", 0xF050),
    ("phy_pipe", 0xF054),
    ("cfg_noc_axi", 0x502C),
    ("aggre_axi", 0x8201C),
    ("ahb2phy", 0x6A004),
];
/// The clocks without which the controller's registers cannot be read.
const NEEDED: &[&str] = &["master", "cfg_noc_axi", "aggre_axi"];

/// Registers of the DWC3 core, by name.
const CONTROLLER: &[(&str, usize)] = &[
    ("GSNPSID", 0xC120),
    ("GCTL", 0xC110),
    ("GSTS", 0xC118),
    ("GUSB2PHYCFG", 0xC200),
    ("GUSB3PIPECTL", 0xC2C0),
    ("GEVNTADRLO", 0xC400),
    ("GEVNTADRHI", 0xC404),
    ("GEVNTSIZ", 0xC408),
    ("GEVNTCOUNT", 0xC40C),
    ("DCFG", 0xC700),
    ("DCTL", 0xC704),
    ("DEVTEN", 0xC708),
    ("DSTS", 0xC70C),
    ("DALEPENA", 0xC720),
];
/// Registers of Qualcomm's glue around it.
const GLUE: &[(&str, usize)] = &[
    ("GENERAL_CFG", 0x08),
    ("HS_PHY_CTRL", 0x10),
    ("SS_PHY_CTRL", 0x30),
];

fn claim(compatible: &str) -> Result<IoMem, String> {
    let node = boot::device_tree()
        .and_then(|tree| tree.compatible(compatible))
        .ok_or_else(|| alloc::format!("no {compatible} in the device tree"))?;
    let (address, len) = node.reg().next().ok_or("no reg")?;
    IoMem::claim(address as usize, len as usize)
        .map_err(|error| alloc::format!("{compatible} at {address:#x}: {error:?}"))
}

/// Read what there is to read, and say it in a few lines.
pub fn report() -> String {
    let mut text = String::new();
    if let Err(error) = gather(&mut text) {
        let _ = writeln!(text, "usb probe: {error}");
    }
    text
}

fn gather(text: &mut String) -> Result<(), String> {
    let clocks = claim("qcom,gcc-sdm845")?;
    let powered = clocks.read32(USB30_PRIM_GDSC) & 1 << 31 != 0;
    let _ = write!(
        text,
        "usb probe: gdsc {}",
        if powered { "on" } else { "OFF" }
    );
    let mut running = alloc::vec::Vec::new();
    for &(name, offset) in CLOCKS {
        let on = clocks.read32(offset) & 1 << 31 == 0;
        let _ = write!(text, " {name}:{}", if on { "on" } else { "off" });
        if on {
            running.push(name);
        }
    }
    let _ = writeln!(text);
    if !powered || !NEEDED.iter().all(|name| running.contains(name)) {
        let _ = writeln!(text, "usb probe: controller not clocked; not read");
        return Ok(());
    }
    let core = claim("snps,dwc3")?;
    let _ = write!(text, "usb probe: dwc3");
    for &(name, offset) in CONTROLLER {
        let _ = write!(text, " {name}={:#x}", core.read32(offset));
    }
    let _ = writeln!(text);
    let glue = claim("qcom,dwc3")?;
    let _ = write!(text, "usb probe: glue");
    for &(name, offset) in GLUE {
        let _ = write!(text, " {name}={:#x}", glue.read32(offset));
    }
    let _ = writeln!(text);
    Ok(())
}
