// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 Intel Corp.

// Translated in part from Linux 7.3.5's drivers/usb/host (GPL-2.0-only), onto
// kestrel-rfl.

//! Transfer request blocks: 16 bytes that ask the controller for something
//! or tell what became of it (`union xhci_trb`).

/// The size of one.
pub const TRB_LEN: usize = 16;

/// The kind of a TRB (`TRB_NORMAL` and so on).
pub mod kind {
    pub const NORMAL: u8 = 1;
    pub const SETUP: u8 = 2;
    pub const DATA: u8 = 3;
    pub const STATUS: u8 = 4;
    pub const LINK: u8 = 6;
    pub const NOOP: u8 = 8;
    pub const ENABLE_SLOT: u8 = 9;
    pub const DISABLE_SLOT: u8 = 10;
    pub const ADDRESS_DEVICE: u8 = 11;
    pub const CONFIGURE_ENDPOINT: u8 = 12;
    pub const EVALUATE_CONTEXT: u8 = 13;
    pub const RESET_ENDPOINT: u8 = 14;
    pub const STOP_ENDPOINT: u8 = 15;
    pub const SET_DEQUEUE: u8 = 16;
    pub const RESET_DEVICE: u8 = 17;
    pub const NOOP_COMMAND: u8 = 23;
    pub const TRANSFER_EVENT: u8 = 32;
    pub const COMMAND_COMPLETION: u8 = 33;
    pub const PORT_STATUS: u8 = 34;
    pub const CONTROLLER_EVENT: u8 = 37;
    pub const DEVICE_NOTIFICATION: u8 = 38;
}

/// Bits of the control word.
pub mod flag {
    /// Whose the TRB is; what it means changes with each round of a ring.
    pub const CYCLE: u32 = 1 << 0;
    /// Of a link: the next round begins (`LINK_TOGGLE`).
    pub const TOGGLE: u32 = 1 << 1;
    /// An event for a short packet, too (`TRB_ISP`).
    pub const SHORT_PACKET: u32 = 1 << 2;
    /// The transfer goes on in the next TRB (`TRB_CHAIN`).
    pub const CHAIN: u32 = 1 << 4;
    /// An event when it is done (`TRB_IOC`).
    pub const COMPLETION: u32 = 1 << 5;
    /// The data is in the TRB itself (`TRB_IDT`).
    pub const IMMEDIATE: u32 = 1 << 6;
    /// Of a reset of an endpoint: the transfer goes on where it was
    /// (`TRB_TSP`).
    pub const KEEP_STATE: u32 = 1 << 9;
    /// Of an address command: the device gets none (`BSR`).
    pub const NO_ADDRESS: u32 = 1 << 9;
    /// Data or status stage from the device (`TRB_DIR_IN`).
    pub const DIRECTION_IN: u32 = 1 << 16;
}

/// How a transfer or a command ended (`COMP_SUCCESS` and so on).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Code(pub u8);

impl Code {
    pub const SUCCESS: Code = Code(1);
    pub const DATA_BUFFER_ERROR: Code = Code(2);
    pub const BABBLE: Code = Code(3);
    pub const TRANSACTION_ERROR: Code = Code(4);
    pub const TRB_ERROR: Code = Code(5);
    pub const STALL: Code = Code(6);
    pub const RESOURCE_ERROR: Code = Code(7);
    pub const BANDWIDTH_ERROR: Code = Code(8);
    pub const NO_SLOTS: Code = Code(9);
    pub const SLOT_NOT_ENABLED: Code = Code(11);
    pub const SHORT_PACKET: Code = Code(13);
    pub const CONTEXT_STATE_ERROR: Code = Code(19);
    pub const INCOMPATIBLE_DEVICE: Code = Code(22);
    pub const RING_STOPPED: Code = Code(24);
    pub const ABORTED: Code = Code(25);
    pub const STOPPED: Code = Code(26);
    pub const STOPPED_LENGTH_INVALID: Code = Code(27);
    pub const STOPPED_SHORT_PACKET: Code = Code(28);
    pub const SECONDARY_BANDWIDTH_ERROR: Code = Code(35);
    pub const SPLIT_ERROR: Code = Code(36);
}

/// A transfer request block.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Trb {
    /// An address, or up to 8 bytes of data.
    pub parameter: u64,
    pub status: u32,
    pub control: u32,
}

impl Trb {
    /// One of kind `kind` with nothing else in it.
    pub const fn new(kind: u8) -> Trb {
        Trb {
            parameter: 0,
            status: 0,
            control: (kind as u32) << 10,
        }
    }

    /// A command about endpoint `endpoint` of slot `slot`; 0 where it is
    /// about none.
    pub const fn command(kind: u8, slot: u8, endpoint: u8) -> Trb {
        let mut trb = Trb::new(kind);
        trb.control |= (slot as u32) << 24 | (endpoint as u32) << 16;
        trb
    }

    /// Its kind (`TRB_FIELD_TO_TYPE`).
    pub fn kind(&self) -> u8 {
        (self.control >> 10 & 0x3f) as u8
    }

    pub fn has(&self, flag: u32) -> bool {
        self.control & flag != 0
    }

    /// Of an event: how what it is about ended (`GET_COMP_CODE`).
    pub fn code(&self) -> Code {
        Code((self.status >> 24) as u8)
    }

    /// Of a transfer event: how many bytes were not moved
    /// (`EVENT_TRB_LEN`).
    pub fn residue(&self) -> u32 {
        self.status & 0xff_ffff
    }

    /// Of an event: the device slot it is about (`TRB_TO_SLOT_ID`).
    pub fn slot(&self) -> u8 {
        (self.control >> 24) as u8
    }

    /// Of a transfer event: the endpoint's identifier, 1 to 31
    /// (`TRB_TO_EP_ID`).
    pub fn endpoint(&self) -> u8 {
        (self.control >> 16 & 0x1f) as u8
    }

    /// Of a port status event: the port, counted from 1.
    pub fn port(&self) -> u8 {
        (self.parameter >> 24) as u8
    }

    pub fn to_bytes(&self) -> [u8; TRB_LEN] {
        let mut bytes = [0; TRB_LEN];
        bytes[..8].copy_from_slice(&self.parameter.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.status.to_le_bytes());
        bytes[12..].copy_from_slice(&self.control.to_le_bytes());
        bytes
    }

    pub fn from_bytes(bytes: &[u8; TRB_LEN]) -> Trb {
        let word = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        Trb {
            parameter: u64::from(word(0)) | u64::from(word(4)) << 32,
            status: word(8),
            control: word(12),
        }
    }
}
