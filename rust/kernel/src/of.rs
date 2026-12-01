// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Matching devices by their device tree `compatible` strings.

use crate::device::property::FwNode;
use crate::str::CStr;

/// A device tree identifier: one `compatible` string.
#[derive(Clone, Copy)]
pub struct DeviceId {
    compatible: &'static CStr,
}

impl DeviceId {
    /// The identifier for `compatible`.
    pub const fn new(compatible: &'static CStr) -> DeviceId {
        DeviceId { compatible }
    }

    /// The `compatible` string.
    pub fn compatible(&self) -> &'static CStr {
        self.compatible
    }
}

/// A driver's table of device tree identifiers.
pub type IdTable<T> = &'static dyn crate::device_id::IdTable<DeviceId, T>;

/// The entry of `table` that `node` matches best: the one for the
/// earliest string in the node's `compatible` list, as in Linux.
pub fn match_node<T>(table: IdTable<T>, node: &FwNode) -> Option<usize> {
    let list = node.node().property("compatible")?;
    list.split(|&byte| byte == 0)
        .filter(|entry| !entry.is_empty())
        .find_map(|entry| {
            table
                .ids()
                .iter()
                .position(|(id, _)| id.compatible.to_bytes() == entry)
        })
}

/// Declare a table of device tree identifiers, as Linux's
/// `of_device_table!`.
#[macro_export]
macro_rules! of_device_table {
    ($($tokens:tt)*) => {
        $crate::module_device_table!("of", $crate::of::DeviceId, $($tokens)*);
    };
}
