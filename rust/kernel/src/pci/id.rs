// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! PCI vendor and class codes, as Linux's `kernel::pci` names them. Only
//! the codes Kestrel's drivers and tests use are listed; any other value
//! still works through `as_raw` and prints as a number.

use core::fmt;

use crate::error::{EINVAL, Error};

/// A PCI class code: class, subclass and programming interface, 24 bits.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Class(u32);

/// Which parts of a class code a driver matches.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassMask {
    /// Class, subclass and programming interface.
    Full = 0xffffff,
    /// Class and subclass.
    ClassSubclass = 0xffff00,
}

macro_rules! define_pci_classes {
    ($($variant:ident = $value:expr,)+) => {
        impl Class {
            $(
                #[allow(missing_docs)]
                pub const $variant: Self = Self(Self::to_24bit_class($value));
            )+
        }

        impl fmt::Display for Class {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    $(&Self::$variant => write!(f, stringify!($variant)),)+
                    _ => <Self as fmt::Debug>::fmt(self, f),
                }
            }
        }
    };
}

impl Class {
    pub(crate) fn from_raw(class_code: u32) -> Self {
        Self(class_code)
    }

    /// The code as a number.
    pub const fn as_raw(self) -> u32 {
        self.0
    }

    // Linux's constants of 16 bits (class and subclass) are shifted up
    // to 24, so that both kinds compare with a function's full code.
    const fn to_24bit_class(value: u32) -> u32 {
        if value > 0xffff { value } else { value << 8 }
    }
}

impl fmt::Debug for Class {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:06x}", self.0)
    }
}

impl ClassMask {
    /// The mask as a number.
    pub const fn as_raw(self) -> u32 {
        self as u32
    }
}

impl TryFrom<u32> for ClassMask {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            0xffffff => Ok(ClassMask::Full),
            0xffff00 => Ok(ClassMask::ClassSubclass),
            _ => Err(EINVAL),
        }
    }
}

/// A PCI vendor identifier.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Vendor(u16);

macro_rules! define_pci_vendors {
    ($($variant:ident = $value:expr,)+) => {
        impl Vendor {
            $(
                #[allow(missing_docs)]
                pub const $variant: Self = Self($value);
            )+
        }

        impl fmt::Display for Vendor {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    $(&Self::$variant => write!(f, stringify!($variant)),)+
                    _ => <Self as fmt::Debug>::fmt(self, f),
                }
            }
        }
    };
}

impl Vendor {
    pub(crate) fn from_raw(vendor_id: u16) -> Self {
        Self(vendor_id)
    }

    /// The identifier as a number.
    pub const fn as_raw(self) -> u16 {
        self.0
    }
}

impl fmt::Debug for Vendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:04x}", self.0)
    }
}

define_pci_classes! {
    NOT_DEFINED = 0x0000,
    STORAGE_SCSI = 0x0100,
    STORAGE_SATA = 0x0106,
    STORAGE_SATA_AHCI = 0x010601,
    STORAGE_EXPRESS = 0x010802,
    STORAGE_OTHER = 0x0180,
    NETWORK_ETHERNET = 0x0200,
    DISPLAY_VGA = 0x0300,
    BRIDGE_HOST = 0x0600,
    BRIDGE_PCI = 0x0604,
    SERIAL_USB_XHCI = 0x0c0330,
    OTHERS = 0xff,
}

define_pci_vendors! {
    INTEL = 0x8086,
    REDHAT_QUMRANET = 0x1af4,
    REDHAT = 0x1b36,
    QCOM = 0x17cb,
    SAMSUNG = 0x144d,
}
