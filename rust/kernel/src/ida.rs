// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Numbers for the devices of a driver, the lowest free one first, as
//! Linux's `ida`.
//!
//! A number that a driver in a domain takes belongs to the life it is
//! taken in ([`Life`]). When the driver fails, nobody gives it back; it
//! stays reserved for the same domain, which gets it again after the
//! restart. So a disk keeps its name when its driver fails, also if
//! another driver starts meanwhile.

use kestrel_core::sync::SpinLock;
use rust_alloc::collections::BTreeMap;

use crate::error::{ENOSPC, Result};
use crate::isolation::{Life, outside};

/// See the module's documentation.
pub struct Ida {
    /// Who has each number: a life, or the kernel proper.
    taken: SpinLock<BTreeMap<u32, Option<Life>>>,
}

impl Ida {
    /// With every number free.
    pub const fn new() -> Ida {
        Ida {
            taken: SpinLock::new(BTreeMap::new()),
        }
    }

    /// Take a number (Linux's `ida_alloc`).
    pub fn alloc(&self) -> Result<u32> {
        let life = Life::current();
        outside(|| {
            let mut taken = self.taken.lock();
            let own = life.as_ref().and_then(|life| {
                taken.iter().find_map(|(&id, owner)| {
                    let owner = owner.as_ref()?;
                    (owner != life && owner.home() == life.home()).then_some(id)
                })
            });
            let id = own
                .or_else(|| (0..=u32::MAX).find(|id| !taken.contains_key(id)))
                .ok_or(ENOSPC)?;
            // The life it replaces is dropped without the lock.
            let previous = taken.insert(id, life);
            drop(taken);
            drop(previous);
            Ok(id)
        })
    }

    /// Give `id` back (Linux's `ida_free`).
    pub fn free(&self, id: u32) {
        outside(|| {
            let owner = self.taken.lock().remove(&id);
            drop(owner);
        });
    }
}

impl Default for Ida {
    fn default() -> Ida {
        Ida::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lowest_free_number_comes_first() {
        let ida = Ida::new();
        assert_eq!(
            [ida.alloc(), ida.alloc(), ida.alloc()],
            [Ok(0), Ok(1), Ok(2)]
        );
        ida.free(1);
        ida.free(0);
        assert_eq!(
            [ida.alloc(), ida.alloc(), ida.alloc()],
            [Ok(0), Ok(1), Ok(3)]
        );
    }
}
