// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Sets of CPUs, with the API of Linux's `kernel::cpumask`. Kestrel has
//! at most 64 CPUs (`kestrel_core::cpu::MAX_CPUS`), so a mask is one word
//! and a [`CpumaskVar`] never allocates. Linux's `unsafe` constructors
//! (`from_raw`, `CpumaskVar::new`) are left out.

use core::ops::{Deref, DerefMut};

use crate::alloc::{AllocError, Flags};
use crate::cpu::{CpuId, nr_cpu_ids};
use crate::error::Result;

/// A set of CPUs (`struct cpumask`).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Cpumask(u64);

impl Cpumask {
    /// Add `cpu`.
    pub fn set(&mut self, cpu: CpuId) {
        self.0 |= 1 << cpu.as_u32();
    }

    /// Remove `cpu`.
    pub fn clear(&mut self, cpu: CpuId) {
        self.0 &= !(1 << cpu.as_u32());
    }

    /// Whether `cpu` is in the set.
    pub fn test(&self, cpu: CpuId) -> bool {
        self.0 & (1 << cpu.as_u32()) != 0
    }

    /// Add every CPU there can be.
    pub fn setall(&mut self) {
        let count = nr_cpu_ids();
        self.0 = if count >= 64 {
            u64::MAX
        } else {
            (1 << count) - 1
        };
    }

    /// Whether the set is empty.
    pub fn empty(&self) -> bool {
        self.0 == 0
    }

    /// Whether the set holds every CPU there can be.
    pub fn full(&self) -> bool {
        self.weight() == nr_cpu_ids()
    }

    /// The number of CPUs in the set.
    pub fn weight(&self) -> u32 {
        self.0.count_ones()
    }

    /// Copy the set into `dstp`.
    pub fn copy(&self, dstp: &mut Self) {
        *dstp = *self;
    }

    /// The CPUs in the set, lowest first (`for_each_cpu`).
    pub fn iter(&self) -> impl Iterator<Item = CpuId> + '_ {
        (0..64u32)
            .filter(|&cpu| self.0 & (1 << cpu) != 0)
            .filter_map(CpuId::from_u32)
    }

    /// The lowest CPU in the set (`cpumask_first`).
    pub fn first(&self) -> Option<CpuId> {
        self.iter().next()
    }
}

/// A set of CPUs of its own (`cpumask_var_t`).
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct CpumaskVar {
    mask: Cpumask,
}

impl CpumaskVar {
    /// An empty set.
    pub fn new_zero(_flags: Flags) -> Result<Self, AllocError> {
        Ok(CpumaskVar {
            mask: Cpumask::default(),
        })
    }

    /// A copy of `cpumask`.
    pub fn try_clone(cpumask: &Cpumask) -> Result<Self> {
        Ok(CpumaskVar { mask: *cpumask })
    }
}

impl Deref for CpumaskVar {
    type Target = Cpumask;

    fn deref(&self) -> &Cpumask {
        &self.mask
    }
}

impl DerefMut for CpumaskVar {
    fn deref_mut(&mut self) -> &mut Cpumask {
        &mut self.mask
    }
}
