// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Every input event on the console, for debugging drivers: an input
//! handler that prints what it is given, as Linux's `evbug` did
//! (`CONFIG_INPUT_EVBUG`, removed from Linux in 6.5). Same messages, with
//! the device's name added to each event and the key and switch names
//! this kernel knows, so that a key pressed on a phone with no shell can
//! be seen on its screen.
//!
//! Linux printed at debug level, shown only with `loglevel=8`; Kestrel
//! does not print debug messages, so these are informational: whoever
//! builds the handler in wants to see them.

use alloc::sync::Arc;
use core::time::Duration;

use kernel::input::{
    self, ABS_SND_PROFILE, EV_ABS, EV_KEY, EV_SW, EV_SYN, InputDevice, InputValue, KEY_POWER,
    KEY_VOLUMEDOWN, KEY_VOLUMEUP, SW_LID,
};
use kernel::prelude::*;

/// The handler.
struct Evbug;

static EVBUG: Evbug = Evbug;

/// A name for the codes this kernel's drivers send, if it has one.
fn code_name(r#type: u16, code: u16) -> Option<&'static str> {
    Some(match (r#type, code) {
        (EV_KEY, KEY_POWER) => "KEY_POWER",
        (EV_KEY, KEY_VOLUMEUP) => "KEY_VOLUMEUP",
        (EV_KEY, KEY_VOLUMEDOWN) => "KEY_VOLUMEDOWN",
        (EV_SW, SW_LID) => "SW_LID",
        (EV_ABS, ABS_SND_PROFILE) => "ABS_SND_PROFILE",
        _ => return None,
    })
}

impl input::Handler for Evbug {
    fn connect(&self, device: &Arc<InputDevice>) {
        pr_info!(
            "Connected device: input{} ({} at {})\n",
            device.index(),
            device.name().to_str().unwrap_or("unknown"),
            device
                .phys()
                .and_then(|phys| phys.to_str().ok())
                .unwrap_or("unknown")
        );
    }

    fn disconnect(&self, device: &Arc<InputDevice>) {
        pr_info!("Disconnected device: input{}\n", device.index());
    }

    fn events(&self, device: &InputDevice, frame: &[InputValue], _time: Duration) {
        for value in frame {
            // The frame's end says nothing a reader needs.
            if value.r#type == EV_SYN {
                continue;
            }
            pr_info!(
                "Event. Dev: input{} ({}), Type: {}, Code: {}{}, Value: {}\n",
                device.index(),
                device.name().to_str().unwrap_or("unknown"),
                value.r#type,
                value.code,
                match code_name(value.r#type, value.code) {
                    Some(name) => alloc::format!(" ({name})"),
                    None => alloc::string::String::new(),
                },
                value.value
            );
        }
    }
}

/// Register the handler: it reports the devices there now and those to
/// come, and every event after.
pub fn init() {
    input::register_handler(&EVBUG);
}
