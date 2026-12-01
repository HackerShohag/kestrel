// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tables of the devices a driver supports, each with the driver's own
//! information about it.

/// A table of device identifiers, each with information of type `Info`.
pub trait IdTable<Id, Info> {
    /// The identifiers and their information, in order.
    fn ids(&self) -> &[(Id, &'static Info)];
}

/// An array of `N` identifiers: what the table macros make.
pub struct IdArray<Id, Info: 'static, const N: usize> {
    ids: [(Id, &'static Info); N],
}

impl<Id, Info: 'static, const N: usize> IdArray<Id, Info, N> {
    /// A table of `ids`.
    pub const fn new(ids: [(Id, &'static Info); N]) -> IdArray<Id, Info, N> {
        IdArray { ids }
    }
}

impl<Id, Info: 'static, const N: usize> IdTable<Id, Info> for IdArray<Id, Info, N> {
    fn ids(&self) -> &[(Id, &'static Info)] {
        &self.ids
    }
}

/// Declare a table `NAME` of identifiers of type `$id_type`, each with
/// information of type `$info_type`. Linux also exports the table for
/// module loading; Kestrel builds its drivers in.
#[macro_export]
macro_rules! module_device_table {
    (
        $table_type:literal, $id_type:ty,
        $table_name:ident, $info_type:ty,
        [$(($id:expr, $info:expr $(,)?)),* $(,)?]
    ) => {
        static $table_name: $crate::device_id::IdArray<
            $id_type,
            $info_type,
            { <[$id_type]>::len(&[$($id,)*]) },
        > = $crate::device_id::IdArray::new([$(($id, &$info),)*]);
    };
}
