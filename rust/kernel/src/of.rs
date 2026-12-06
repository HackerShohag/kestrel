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

/// The aliases of the device tree: the properties of `/aliases`, each a
/// name such as `i2c10` and a node's path.
fn aliases(node: &FwNode) -> impl Iterator<Item = (&'static str, &'static [u8])> {
    node.tree()
        .find("/aliases")
        .into_iter()
        .flat_map(|aliases| aliases.properties())
}

/// The number `N` of an alias `<stem>N`, if `name` is one.
fn alias_id(name: &str, stem: &str) -> Option<u32> {
    let digits = name.strip_prefix(stem)?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// The number of the alias `<stem>N` that names `node`, as Linux's
/// `of_alias_get_id`: `i2c10 = "/soc@0/geniqup@ac0000/i2c@a88000"`
/// gives that node the number 10 among the `i2c` aliases.
pub fn alias_get_id(node: &FwNode, stem: &str) -> Option<u32> {
    aliases(node).find_map(|(name, path)| {
        let path = path.strip_suffix(&[0]).unwrap_or(path);
        (path == node.path().as_bytes())
            .then(|| alias_id(name, stem))
            .flatten()
    })
}

/// The highest `N` among the aliases `<stem>N` in the tree `node` is in,
/// as Linux's `of_alias_get_highest_id`.
pub fn alias_get_highest_id(node: &FwNode, stem: &str) -> Option<u32> {
    aliases(node)
        .filter_map(|(name, _)| alias_id(name, stem))
        .max()
}
