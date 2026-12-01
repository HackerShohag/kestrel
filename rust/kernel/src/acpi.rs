// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! ACPI identifiers. Kestrel has no ACPI namespace yet (that needs an AML
//! interpreter), so drivers may declare ACPI tables but nothing matches
//! them; they match through the device tree instead.

use crate::str::CStr;

/// An ACPI hardware identifier, such as `LNUXBEEF`.
#[derive(Clone, Copy)]
pub struct DeviceId {
    id: &'static CStr,
}

impl DeviceId {
    /// The identifier `id`.
    pub const fn new(id: &'static CStr) -> DeviceId {
        DeviceId { id }
    }

    /// The identifier.
    pub fn id(&self) -> &'static CStr {
        self.id
    }
}

/// A driver's table of ACPI identifiers.
pub type IdTable<T> = &'static dyn crate::device_id::IdTable<DeviceId, T>;

/// Declare a table of ACPI identifiers, as Linux's `acpi_device_table!`.
#[macro_export]
macro_rules! acpi_device_table {
    ($($tokens:tt)*) => {
        $crate::module_device_table!("acpi", $crate::acpi::DeviceId, $($tokens)*);
    };
}
