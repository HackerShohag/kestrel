// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What a particular machine needs before the kernel can take its time.
//!
//! Not drivers: single register writes that undo something the boot
//! loader left behind, found through the device tree like everything
//! else, and done through the same checked handles a driver would use.

#[cfg(CONFIG_QCOM_WDT)]
use kestrel_core::io::IoMem;
#[cfg(CONFIG_QCOM_WDT)]
use kestrel_core::{boot, info, warn};

/// Enable register of the Qualcomm watchdog, and its "running" bit.
#[cfg(CONFIG_QCOM_WDT)]
const WATCHDOG_ENABLE: usize = 0x08;
#[cfg(CONFIG_QCOM_WDT)]
const WATCHDOG_RUNNING: u32 = 1;

/// Deal with what the boot loader left running, as far as the
/// configuration asks for it.
pub fn init() {
    #[cfg(CONFIG_QCOM_WDT)]
    stop_boot_watchdog();
}

/// Qualcomm boot loaders can hand over with the watchdog counting. Nobody
/// here feeds it yet, so it would reset the machine in the middle of
/// whatever the kernel is doing. Switch it off (`CONFIG_QCOM_WDT`).
#[cfg(CONFIG_QCOM_WDT)]
fn stop_boot_watchdog() {
    let Some(node) = boot::device_tree().and_then(|tree| tree.compatible("qcom,kpss-wdt")) else {
        return;
    };
    let Some((address, len)) = node.reg().next() else {
        return;
    };
    match IoMem::claim(address as usize, len as usize) {
        Ok(registers) if len as usize > WATCHDOG_ENABLE => {
            if registers.read32(WATCHDOG_ENABLE) & WATCHDOG_RUNNING != 0 {
                registers.write32(WATCHDOG_ENABLE, 0);
                info!("the boot loader left the watchdog running; stopped it");
            }
        }
        Ok(_) => warn!("the watchdog's registers are described too short"),
        Err(error) => warn!("cannot reach the watchdog: {error:?}"),
    }
}
