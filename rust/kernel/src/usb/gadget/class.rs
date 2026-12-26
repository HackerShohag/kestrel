// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2010 Texas Instruments Incorporated - https://www.ti.com

// Translated in part from Linux 7.3.5's drivers/usb/gadget/udc/core.c.

//! `/sys/class/udc`: the device controllers, as programs that make gadgets
//! look for them. The names in it are what a gadget's `UDC` file takes.

use rust_alloc::format;
use rust_alloc::string::String;
use rust_alloc::sync::{Arc, Weak};

use super::Gadget;
use crate::prelude::*;
use crate::sysfs::{self, Attribute};

/// One file of a controller.
struct File {
    gadget: Weak<Gadget>,
    show: fn(&Gadget) -> String,
    store: Option<fn(&Gadget, &str) -> Result>,
}

impl Attribute for File {
    fn show(&self) -> String {
        let gadget = self.gadget.upgrade();
        gadget.map_or(String::new(), |gadget| (self.show)(&gadget))
    }

    fn store(&self, text: &str) -> kestrel_vfs::Result<()> {
        let store = self.store.ok_or(kestrel_vfs::Errno::EACCES)?;
        let gadget = self.gadget.upgrade().ok_or(kestrel_vfs::Errno::ENODEV)?;
        // As Linux's `sysfs_streq`, with or without the end of the line.
        store(&gadget, text.strip_suffix('\n').unwrap_or(text))
            .map_err(|error| kestrel_vfs::Errno(u16::try_from(-error.to_errno()).unwrap_or(5)))
    }
}

type Show = fn(&Gadget) -> String;

const READ_ONLY: [(&str, Show); 10] = [
    ("state", |gadget| format!("{}\n", gadget.state().name())),
    ("function", |gadget| {
        let driver = gadget.driver.lock().clone();
        driver.map_or(String::new(), |driver| format!("{}\n", driver.function()))
    }),
    ("current_speed", |gadget| {
        format!("{}\n", gadget.speed().name())
    }),
    ("maximum_speed", |gadget| {
        format!("{}\n", gadget.caps().max_speed.name())
    }),
    // There is no OTG.
    ("is_otg", |_| "0\n".into()),
    ("is_a_peripheral", |_| "0\n".into()),
    ("b_hnp_enable", |_| "0\n".into()),
    ("a_hnp_support", |_| "0\n".into()),
    ("a_alt_hnp_support", |_| "0\n".into()),
    ("is_selfpowered", |gadget| {
        format!("{}\n", u8::from(gadget.status.lock().selfpowered))
    }),
];

type Store = fn(&Gadget, &str) -> Result;

const WRITE_ONLY: [(&str, Store); 2] = [
    // Wake the host.
    ("srp", |gadget, text| {
        if text == "1" {
            let _ = gadget.wakeup();
        }
        Ok(())
    }),
    // Pull the cable without pulling it.
    ("soft_connect", |gadget, text| {
        if gadget.driver.lock().is_none() {
            return Err(EOPNOTSUPP);
        }
        match text {
            "connect" => gadget.connect(),
            "disconnect" => gadget.disconnect(),
            _ => Err(EINVAL),
        }
    }),
];

pub(super) fn add(gadget: &Arc<Gadget>) -> Result {
    let file = |name: &str, mode: u16, show: Show, store: Option<Store>| {
        let attribute = Arc::new(File {
            gadget: Arc::downgrade(gadget),
            show,
            store,
        });
        sysfs::create_file(
            &format!("class/udc/{}/{name}", gadget.name),
            mode,
            attribute,
        )
    };
    for (name, show) in READ_ONLY {
        file(name, 0o444, show, None)?;
    }
    for (name, store) in WRITE_ONLY {
        file(name, 0o200, |_| String::new(), Some(store))?;
    }
    Ok(())
}

pub(super) fn remove(gadget: &Gadget) {
    let _ = sysfs::remove(&format!("class/udc/{}", gadget.name));
}
