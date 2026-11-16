// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Capabilities: how code outside the kernel names kernel objects.
//!
//! A [`Capability`] is a reference to a kernel object together with the
//! [`Rights`] its holder has on it. A [`CapTable`] belongs to one holder (a
//! process, later) and maps small integer [`Handle`]s to capabilities. The
//! holder can only name what is in its table, and can only do what the
//! rights of that entry allow.
//!
//! The rules that make this a security boundary:
//!
//! - Rights are only ever reduced. Duplicating or transferring a capability
//!   yields the intersection of the old rights and the requested ones.
//! - Giving a capability to another table needs the [`Rights::GRANT`] right.
//! - A handle names one entry for that entry's lifetime. When a slot is
//!   reused, old handles to it are refused (each slot counts its uses).
//!
//! Looking a handle up is the hot path and takes no lock: the table is read
//! under RCU. Changes copy the table and publish the copy.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::ops::{BitAnd, BitOr};

use kestrel_core::sync::Mutex;
use kestrel_core::sync::rcu::{Rcu, RcuGuard};

/// What the holder of a capability may do with the object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rights(u32);

impl Rights {
    /// No rights at all. A capability with none can still be held and
    /// dropped.
    pub const NONE: Rights = Rights(0);
    /// Observe the object's state.
    pub const READ: Rights = Rights(1 << 0);
    /// Change the object's state.
    pub const WRITE: Rights = Rights(1 << 1);
    /// Run what the object contains.
    pub const EXECUTE: Rights = Rights(1 << 2);
    /// Map the object into an address space.
    pub const MAP: Rights = Rights(1 << 3);
    /// Give a copy of the capability to another table.
    pub const GRANT: Rights = Rights(1 << 4);
    /// Every right.
    pub const ALL: Rights = Rights(0b1_1111);

    /// Whether every right in `other` is present.
    pub const fn contains(self, other: Rights) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for Rights {
    type Output = Rights;

    fn bitor(self, other: Rights) -> Rights {
        Rights(self.0 | other.0)
    }
}

impl BitAnd for Rights {
    type Output = Rights;

    fn bitand(self, other: Rights) -> Rights {
        Rights(self.0 & other.0)
    }
}

/// A reference to a kernel object with the rights of its holder.
#[derive(Clone)]
pub struct Capability {
    object: Arc<dyn Any + Send + Sync>,
    rights: Rights,
}

impl Capability {
    /// A capability for `object` with `rights`. This is where authority
    /// starts: only code that already has the object can make one.
    pub fn new<T: Any + Send + Sync>(object: Arc<T>, rights: Rights) -> Capability {
        Capability { object, rights }
    }

    /// The rights this capability carries.
    pub fn rights(&self) -> Rights {
        self.rights
    }

    /// The object, if it is a `T`.
    pub fn object<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.object.clone().downcast::<T>().ok()
    }

    /// A capability for the same object with at most `rights`: the result
    /// has the rights that are both requested and already held.
    pub fn reduced(&self, rights: Rights) -> Capability {
        Capability {
            object: self.object.clone(),
            rights: self.rights & rights,
        }
    }
}

/// A name for an entry of a [`CapTable`]. Only meaningful for the table
/// that issued it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Handle(u64);

impl Handle {
    fn new(index: usize, generation: u32) -> Handle {
        Handle((generation as u64) << 32 | index as u64)
    }

    fn index(self) -> usize {
        (self.0 & 0xFFFF_FFFF) as usize
    }

    fn generation(self) -> u32 {
        (self.0 >> 32) as u32
    }

    /// The handle as a number, for passing across the system-call boundary.
    pub fn to_raw(self) -> u64 {
        self.0
    }

    /// A handle from a number supplied from outside. Any value is safe to
    /// construct; the table decides whether it names anything.
    pub fn from_raw(raw: u64) -> Handle {
        Handle(raw)
    }
}

/// Why a capability operation was refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CapError {
    /// The handle names no entry: never issued, already removed, or issued
    /// for an earlier use of its slot.
    BadHandle,
    /// The entry lacks a right the operation needs.
    MissingRights,
    /// The object is not of the requested type.
    WrongType,
    /// The table has reached its limit.
    TableFull,
}

#[derive(Clone)]
struct Slot {
    /// How many times the slot has been filled. Part of every handle to it.
    generation: u32,
    capability: Option<Capability>,
}

/// The capabilities of one holder.
pub struct CapTable {
    /// Read without locking by lookups; replaced as a whole by changes.
    slots: Rcu<Vec<Slot>>,
    /// Serialises changes.
    writer: Mutex<()>,
    limit: usize,
}

impl CapTable {
    /// Most entries a table holds unless told otherwise.
    pub const DEFAULT_LIMIT: usize = 1024;

    /// An empty table.
    pub fn new() -> CapTable {
        CapTable::with_limit(Self::DEFAULT_LIMIT)
    }

    /// An empty table that holds at most `limit` entries.
    pub fn with_limit(limit: usize) -> CapTable {
        CapTable {
            slots: Rcu::new(Vec::new()),
            writer: Mutex::new(()),
            limit,
        }
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        let guard = RcuGuard::new();
        self.slots
            .read(&guard)
            .iter()
            .filter(|slot| slot.capability.is_some())
            .count()
    }

    /// Whether the table has no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The capability `handle` names, if it carries all of `required`.
    pub fn get(&self, handle: Handle, required: Rights) -> Result<Capability, CapError> {
        let guard = RcuGuard::new();
        let slot = self
            .slots
            .read(&guard)
            .get(handle.index())
            .ok_or(CapError::BadHandle)?;
        if slot.generation != handle.generation() {
            return Err(CapError::BadHandle);
        }
        let capability = slot.capability.as_ref().ok_or(CapError::BadHandle)?;
        if !capability.rights.contains(required) {
            return Err(CapError::MissingRights);
        }
        Ok(capability.clone())
    }

    /// The object `handle` names, if it is a `T` and the entry carries all
    /// of `required`.
    pub fn object<T: Any + Send + Sync>(
        &self,
        handle: Handle,
        required: Rights,
    ) -> Result<Arc<T>, CapError> {
        self.get(handle, required)?
            .object::<T>()
            .ok_or(CapError::WrongType)
    }

    /// Apply `change` to a copy of the table and publish the copy.
    fn update<R>(
        &self,
        change: impl FnOnce(&mut Vec<Slot>) -> Result<R, CapError>,
    ) -> Result<R, CapError> {
        let _writer = self.writer.lock();
        let mut slots = {
            let guard = RcuGuard::new();
            self.slots.read(&guard).clone()
        };
        let result = change(&mut slots)?;
        // Waits until no lookup can still be reading the old table, then
        // frees it. That may drop the last reference to removed objects.
        self.slots.replace(slots);
        Ok(result)
    }

    /// Add `capability` and return the handle that names it.
    pub fn insert(&self, capability: Capability) -> Result<Handle, CapError> {
        let limit = self.limit;
        self.update(|slots| {
            let index = match slots.iter().position(|slot| slot.capability.is_none()) {
                Some(index) => index,
                None if slots.len() < limit => {
                    slots.push(Slot {
                        generation: 0,
                        capability: None,
                    });
                    slots.len() - 1
                }
                None => return Err(CapError::TableFull),
            };
            let slot = &mut slots[index];
            // A new generation for every use: handles to earlier contents
            // of the slot stop matching.
            slot.generation = slot.generation.wrapping_add(1);
            slot.capability = Some(capability);
            Ok(Handle::new(index, slot.generation))
        })
    }

    /// Remove the entry `handle` names and return its capability.
    pub fn remove(&self, handle: Handle) -> Result<Capability, CapError> {
        self.update(|slots| {
            let slot = slots
                .get_mut(handle.index())
                .filter(|slot| slot.generation == handle.generation())
                .ok_or(CapError::BadHandle)?;
            slot.capability.take().ok_or(CapError::BadHandle)
        })
    }

    /// Add a second entry for the object `handle` names, with at most
    /// `rights`, and return its handle.
    pub fn duplicate(&self, handle: Handle, rights: Rights) -> Result<Handle, CapError> {
        let copy = self.get(handle, Rights::NONE)?.reduced(rights);
        self.insert(copy)
    }

    /// Give `target` a capability for the object `handle` names, with at
    /// most `rights`. Needs [`Rights::GRANT`] on the entry. This table
    /// keeps its entry.
    pub fn grant(
        &self,
        handle: Handle,
        target: &CapTable,
        rights: Rights,
    ) -> Result<Handle, CapError> {
        let copy = self.get(handle, Rights::GRANT)?.reduced(rights);
        target.insert(copy)
    }
}

impl Default for CapTable {
    fn default() -> Self {
        Self::new()
    }
}
