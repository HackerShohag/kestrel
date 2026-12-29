// SPDX-License-Identifier: GPL-2.0-only

// Copyright(c) 1999 - 2018 Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/net/ethernet/intel/e1000e/{nvm,82571}.c
// (GPL-2.0-only), onto kestrel-rfl.

//! The non-volatile memory: the card's address and settings, as 16 bit
//! words, read through the card (`EERD`).
//!
//! It is only read. Linux writes it in one case besides ethtool's: when the
//! firmware of a card with flash memory changed words 10h to 12h and left
//! the checksum to the driver. Such a card is used as it is here.

use alloc::string::String;

use kernel::error::code::EIO;
use kernel::prelude::*;

use super::hw::{Hw, MacType, delay_us};
use super::regs::{eecd, nvm, nvm_rw, reg};

/// The least shift that gives the number of words
/// (`NVM_WORD_SIZE_BASE_SHIFT`).
const WORD_SIZE_BASE_SHIFT: u32 = 6;

impl Hw {
    /// `e1000_init_nvm_params_82571`.
    pub fn init_nvm_params(&mut self) {
        let eecd = self.read(reg::EECD);
        if self.mac >= MacType::M82573 && (eecd >> 15) & 3 == 3 {
            self.nvm.flash = true;
            self.nvm.word_size = 2048;
            // Flash must not be updated by the card on its own: an erratum.
            self.write(reg::EECD, eecd & !eecd::AUPDEN);
            return;
        }
        let size = (eecd & eecd::SIZE_EX_MASK) >> eecd::SIZE_EX_SHIFT;
        self.nvm.flash = false;
        // More than 16 Ki words cannot be reached.
        self.nvm.word_size = 1 << (size + WORD_SIZE_BASE_SHIFT).min(14);
    }

    /// Read a word (`e1000e_read_nvm_eerd`).
    pub fn read_nvm(&self, offset: u16) -> Result<u16> {
        if offset >= self.nvm.word_size {
            return Err(EIO);
        }
        let command = u32::from(offset) << nvm_rw::ADDR_SHIFT | nvm_rw::START;
        self.write(reg::EERD, command);
        // e1000e_poll_eerd_eewr_done.
        for _ in 0..100_000 {
            let value = self.read(reg::EERD);
            // All ones is a card that is gone.
            if value == !0 {
                break;
            }
            if value & nvm_rw::DONE != 0 {
                return Ok((value >> nvm_rw::DATA_SHIFT) as u16);
            }
            delay_us(5);
        }
        Err(EIO)
    }

    /// Whether the firmware left the checksum for the driver to finish
    /// (`e1000_fix_nvm_checksum_82571`, which would write it).
    fn nvm_checksum_unfinished(&self) -> Result<bool> {
        Ok(
            self.nvm.flash
                && self.read_nvm(0x10)? & 0x10 == 0
                && self.read_nvm(0x23)? & 0x8000 == 0,
        )
    }

    /// `e1000_validate_nvm_checksum_82571`.
    pub fn validate_nvm_checksum(&self) -> Result {
        let mut sum = 0u16;
        for offset in 0..=nvm::CHECKSUM_REG {
            sum = sum.wrapping_add(self.read_nvm(offset)?);
        }
        if sum == nvm::SUM {
            return Ok(());
        }
        if self.nvm_checksum_unfinished()? {
            kernel::dev_warn!(
                &*self.dev,
                "The firmware did not finish the NVM checksum; the NVM is used as it is\n"
            );
            return Ok(());
        }
        Err(EIO)
    }

    /// The number of the board (`e1000_read_pba_string_generic`), at most
    /// ten characters.
    pub fn read_pba_string(&self) -> Result<String> {
        const LEN: usize = 10;
        let word = self.read_nvm(nvm::PBA_OFFSET_0)?;
        let pointer = self.read_nvm(nvm::PBA_OFFSET_1)?;
        let mut text = String::new();
        if word != nvm::PBA_PTR_GUARD {
            // Two words of digits: 123456-0AB.
            let digits = u32::from(word) << 16 | u32::from(pointer);
            for at in (0..8).rev() {
                if at == 1 {
                    text.push_str("-0");
                }
                let digit = digits >> (4 * at) & 0xf;
                text.push(
                    char::from_digit(digit, 16)
                        .unwrap_or('?')
                        .to_ascii_uppercase(),
                );
            }
            return Ok(text);
        }
        let length = self.read_nvm(pointer)?;
        if length == 0 || length == 0xffff || usize::from(length) * 2 - 1 > LEN + 1 {
            return Err(EIO);
        }
        for offset in 1..length {
            let word = self.read_nvm(pointer.checked_add(offset).ok_or(EIO)?)?;
            for byte in word.to_be_bytes() {
                if byte.is_ascii_graphic() {
                    text.push(char::from(byte));
                }
            }
        }
        Ok(text)
    }
}
