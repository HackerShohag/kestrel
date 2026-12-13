// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! CPU frequency scaling, with the API of Linux's `kernel::cpufreq`.
//!
//! Frequency tables: a driver lists the frequencies a policy's CPUs can
//! run at, in kHz ([`TableBuilder`], or an OPP table's
//! [`crate::opp::Table::cpufreq_table`]), and is later asked to switch
//! to an entry of it by index ([`TableIndex`]). Kestrel keeps tables as
//! vectors, so they need no pinning and a [`TableIndex`] is checked where
//! it is used; Linux's `unsafe` constructors (`Table::from_raw`,
//! `TableIndex::new`) are safe here.

use core::ops::Deref;

use rust_alloc::vec::Vec;

use crate::clk::Hertz;
use crate::error::{EINVAL, Result};

/// The transition latency a driver that knows none reports, in
/// nanoseconds (`CPUFREQ_DEFAULT_TRANSITION_LATENCY_NS`).
pub const DEFAULT_TRANSITION_LATENCY_NS: u32 = 1_000_000;

/// Flags of a table entry.
pub const BOOST_FREQ: u32 = 1 << 0;
/// An entry slower and costlier than another (`CPUFREQ_INEFFICIENT_FREQ`).
pub const INEFFICIENT_FREQ: u32 = 1 << 1;
/// The frequency of an entry to skip (`CPUFREQ_ENTRY_INVALID`).
pub const ENTRY_INVALID: u32 = !0;
/// The frequency of the entry that ends a table (`CPUFREQ_TABLE_END`).
pub const TABLE_END: u32 = !1;

/// Driver flags (`CPUFREQ_*`).
pub mod flags {
    /// The driver's `target` is called even when the frequency is
    /// unchanged, when the limits change.
    pub const NEED_UPDATE_LIMITS: u16 = 1 << 0;
    /// `loops_per_jiffy` does not change with the frequency.
    pub const CONST_LOOPS: u16 = 1 << 1;
    /// Register the policy as a cooling device for the thermal core.
    pub const IS_COOLING_DEV: u16 = 1 << 2;
    /// Each policy has its own governor tunables.
    pub const HAVE_GOVERNOR_PER_POLICY: u16 = 1 << 3;
    /// The driver reports finished transitions itself.
    pub const ASYNC_NOTIFICATION: u16 = 1 << 4;
    /// Check at start that the CPU runs at a frequency of the table.
    pub const NEED_INITIAL_FREQ_CHECK: u16 = 1 << 5;
    /// Do not pick a governor that switches frequencies by itself.
    pub const NO_AUTO_DYNAMIC_SWITCHING: u16 = 1 << 6;
}

/// How a target frequency maps to a table entry, each optionally limited
/// to efficient entries (`CPUFREQ_RELATION_*`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Relation {
    /// Select the lowest frequency at or above target.
    Low(bool),
    /// Select the highest frequency below or at target.
    High(bool),
    /// Select the closest frequency to the target.
    Close(bool),
}

/// An index into a [`Table`].
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct TableIndex(usize);

impl TableIndex {
    /// Index `index`; whether the table has it is checked where it is used.
    pub fn new(index: usize) -> Self {
        TableIndex(index)
    }
}

impl From<TableIndex> for usize {
    fn from(index: TableIndex) -> Self {
        index.0
    }
}

/// An entry of a frequency table (`struct cpufreq_frequency_table`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) flags: u32,
    pub(crate) driver_data: u32,
    /// In kHz, or [`ENTRY_INVALID`] or [`TABLE_END`].
    pub(crate) frequency: u32,
}

/// A frequency table, ended by an entry with [`TABLE_END`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    entries: Vec<Entry>,
}

impl Table {
    fn entry(&self, index: TableIndex) -> Result<&Entry> {
        self.entries
            .get(index.0)
            .filter(|entry| entry.frequency != TABLE_END)
            .ok_or(EINVAL)
    }

    /// The frequency at `index`.
    pub fn freq(&self, index: TableIndex) -> Result<Hertz> {
        Ok(Hertz::from_khz(self.entry(index)?.frequency.into()))
    }

    /// The flags at `index` (0 if there is no such entry).
    pub fn flags(&self, index: TableIndex) -> u32 {
        self.entry(index).map_or(0, |entry| entry.flags)
    }

    /// The driver's data at `index` (0 if there is no such entry).
    pub fn data(&self, index: TableIndex) -> u32 {
        self.entry(index).map_or(0, |entry| entry.driver_data)
    }
}

/// A table a driver built.
pub struct TableBox {
    table: Table,
}

impl TableBox {
    fn new(entries: Vec<Entry>) -> Result<Self> {
        if entries.is_empty() {
            return Err(EINVAL);
        }
        Ok(TableBox {
            table: Table { entries },
        })
    }
}

impl Deref for TableBox {
    type Target = Table;

    fn deref(&self) -> &Table {
        &self.table
    }
}

/// Builds a [`TableBox`] entry by entry.
#[derive(Default)]
pub struct TableBuilder {
    entries: Vec<Entry>,
}

impl TableBuilder {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, frequency: u32, flags: u32, driver_data: u32) -> Result {
        self.entries.push(Entry {
            flags,
            driver_data,
            frequency,
        });
        Ok(())
    }

    /// Add an entry for `freq`.
    pub fn add(&mut self, freq: Hertz, flags: u32, driver_data: u32) -> Result {
        self.push(freq.as_khz() as u32, flags, driver_data)
    }

    /// Add an entry that is skipped ([`ENTRY_INVALID`]), as drivers do for
    /// a duplicate frequency to keep their indices.
    pub fn add_invalid(&mut self, flags: u32, driver_data: u32) -> Result {
        self.push(ENTRY_INVALID, flags, driver_data)
    }

    /// End the table.
    pub fn to_table(mut self) -> Result<TableBox> {
        self.push(TABLE_END, 0, 0)?;
        TableBox::new(self.entries)
    }
}
