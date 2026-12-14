// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2004 Mark M. Hoffman <mhoffman@lightlink.com>
// Copyright (C) 2007-2014 Jean Delvare <jdelvare@suse.de>

// Translated from Linux 7.3.5's drivers/i2c/i2c-stub.c (GPL-2.0-or-later,
// used here under GPL-2.0), onto kestrel-rfl.

//! I2C/SMBus chip emulator: an adapter that belongs to no device, with
//! virtual chips of 256 word registers at the addresses it is given, so
//! that `/dev/i2c-N` and the tools on it can be tried without hardware.
//!
//! Linux builds it only as a module and takes the chips as module
//! parameters (`chip_addr`, `functionality`, `bank_reg`, `bank_mask`,
//! `bank_start`, `bank_end`). Here [`Params`] holds them, read by
//! [`Params::from_options`] from the command line's `i2c_stub.NAME=`
//! options as Linux reads a built-in module's, and [`load`] stands for
//! `modprobe i2c-stub`: nothing happens unless a chip address is given.

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::i2c::{
    AdapterRegistration, Algorithm, I2C_FUNC_SMBUS_BLOCK_DATA, I2C_FUNC_SMBUS_BYTE,
    I2C_FUNC_SMBUS_BYTE_DATA, I2C_FUNC_SMBUS_I2C_BLOCK, I2C_FUNC_SMBUS_QUICK,
    I2C_FUNC_SMBUS_WORD_DATA, I2C_SMBUS_BLOCK_DATA, I2C_SMBUS_BLOCK_MAX, I2C_SMBUS_BYTE,
    I2C_SMBUS_BYTE_DATA, I2C_SMBUS_I2C_BLOCK_DATA, I2C_SMBUS_QUICK, I2C_SMBUS_WORD_DATA,
    I2C_SMBUS_WRITE, I2cAdapter, I2cMsg, I2cSmbusData,
};
use kernel::prelude::*;
use kernel::sync::SpinLock;

/// How many chips one stub emulates.
pub const MAX_CHIPS: usize = 10;

/// What the stub does unless told otherwise. SMBus block transfers are
/// left out: they must be asked for in `functionality`.
pub const STUB_FUNC_DEFAULT: u32 = I2C_FUNC_SMBUS_QUICK
    | I2C_FUNC_SMBUS_BYTE
    | I2C_FUNC_SMBUS_BYTE_DATA
    | I2C_FUNC_SMBUS_WORD_DATA
    | I2C_FUNC_SMBUS_I2C_BLOCK;

/// Everything the stub can do.
pub const STUB_FUNC_ALL: u32 = STUB_FUNC_DEFAULT | I2C_FUNC_SMBUS_BLOCK_DATA;

/// The module parameters. The bank arrays go with the chips by position;
/// a chip without a nonzero `bank_mask` has no banks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    /// Chip addresses (up to 10, between 0x03 and 0x77); the list ends
    /// at the first zero.
    pub chip_addr: Vec<u16>,
    /// Override functionality bitfield (anded with [`STUB_FUNC_ALL`]).
    pub functionality: u64,
    /// Bank register.
    pub bank_reg: Vec<u8>,
    /// Bank value mask (its bits contiguous).
    pub bank_mask: Vec<u8>,
    /// First banked register.
    pub bank_start: Vec<u8>,
    /// Last banked register.
    pub bank_end: Vec<u8>,
}

impl Default for Params {
    fn default() -> Params {
        Params {
            chip_addr: Vec::new(),
            functionality: u64::from(STUB_FUNC_DEFAULT),
            bank_reg: Vec::new(),
            bank_mask: Vec::new(),
            bank_start: Vec::new(),
            bank_end: Vec::new(),
        }
    }
}

impl Params {
    /// The parameters given as options: `option(NAME)` is the value of
    /// `i2c_stub.NAME=`, if there is one. Numbers are read as Linux reads
    /// module parameters (`0x` hexadecimal, a leading `0` octal), arrays
    /// as numbers separated by commas, at most [`MAX_CHIPS`] of them.
    pub fn from_options<'a>(option: impl Fn(&str) -> Option<&'a str>) -> Result<Params> {
        let mut params = Params::default();
        if let Some(text) = option("chip_addr") {
            params.chip_addr = parse_array(text)?;
        }
        if let Some(text) = option("functionality") {
            params.functionality = parse_ulong(text)?;
        }
        for (name, array) in [
            ("bank_reg", &mut params.bank_reg),
            ("bank_mask", &mut params.bank_mask),
            ("bank_start", &mut params.bank_start),
            ("bank_end", &mut params.bank_end),
        ] {
            if let Some(text) = option(name) {
                *array = parse_array(text)?;
            }
        }
        Ok(params)
    }

    /// The addresses up to the first zero.
    fn chips(&self) -> &[u16] {
        let end = self
            .chip_addr
            .iter()
            .position(|&addr| addr == 0)
            .unwrap_or(self.chip_addr.len());
        &self.chip_addr[..end.min(MAX_CHIPS)]
    }
}

/// A number as `kstrtoul(text, 0)` reads it: decimal, `0x` hexadecimal
/// or octal after a leading `0`, perhaps after a `+` and before a
/// newline.
fn parse_ulong(text: &str) -> Result<u64> {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let text = text.strip_prefix('+').unwrap_or(text);
    let (digits, radix) =
        if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            (hex, 16)
        } else if text.len() > 1 && text.starts_with('0') {
            (&text[1..], 8)
        } else {
            (text, 10)
        };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(EINVAL);
    }
    u64::from_str_radix(digits, radix).map_err(|error| match error.kind() {
        core::num::IntErrorKind::PosOverflow => ERANGE,
        _ => EINVAL,
    })
}

/// An array parameter (`param_array_set`): numbers separated by commas,
/// each fitting `T`.
fn parse_array<T: TryFrom<u64>>(text: &str) -> Result<Vec<T>> {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let mut values = Vec::new();
    for part in text.split(',') {
        if values.len() == MAX_CHIPS {
            pr_err!("only {} arguments allowed\n", MAX_CHIPS);
            return Err(EINVAL);
        }
        let value = T::try_from(parse_ulong(part)?).map_err(|_| ERANGE)?;
        values.try_reserve(1).map_err(|_| ENOMEM)?;
        values.push(value);
    }
    Ok(values)
}

/// The data of an SMBus block command.
struct SmbusBlockData {
    command: u8,
    len: u8,
    block: [u8; I2C_SMBUS_BLOCK_MAX],
}

/// A virtual chip.
struct StubChip {
    addr: u16,
    pointer: u8,
    /// Byte operations use the LSB as per SMBus specification.
    words: [u16; 256],
    smbus_blocks: Vec<SmbusBlockData>,

    // For chips with banks, extra registers are allocated dynamically.
    bank_reg: u8,
    bank_shift: u8,
    bank_mask: u8,
    /// Currently selected bank.
    bank_sel: u8,
    bank_start: u8,
    bank_end: u8,
    bank_size: u16,
    /// Room for `bank_mask * bank_size` registers.
    bank_words: Vec<u16>,
}

impl StubChip {
    fn new(addr: u16) -> StubChip {
        StubChip {
            addr,
            pointer: 0,
            words: [0; 256],
            smbus_blocks: Vec::new(),
            bank_reg: 0,
            bank_shift: 0,
            bank_mask: 0,
            bank_sel: 0,
            bank_start: 0,
            bank_end: 0,
            bank_size: 0,
            bank_words: Vec::new(),
        }
    }

    /// `i2c_stub_allocate_banks`.
    fn allocate_banks(&mut self, reg: u8, mask: u8, start: u8, end: u8) -> Result {
        // Linux would compute a negative size and fail to allocate it.
        if end < start {
            pr_err!("Invalid bank range 0x{:02x} to 0x{:02x}\n", start, end);
            return Err(EINVAL);
        }
        self.bank_reg = reg;
        self.bank_start = start;
        self.bank_end = end;
        self.bank_size = u16::from(end - start) + 1;

        // We assume that all bits in the mask are contiguous.
        self.bank_shift = mask.trailing_zeros() as u8;
        self.bank_mask = mask >> self.bank_shift;

        let words = usize::from(self.bank_mask) * usize::from(self.bank_size);
        self.bank_words
            .try_reserve_exact(words)
            .map_err(|_| ENOMEM)?;
        self.bank_words.resize(words, 0);

        pr_debug!(
            "Allocated {} banks of {} words each (registers 0x{:02x} to 0x{:02x})\n",
            self.bank_mask,
            self.bank_size,
            self.bank_start,
            self.bank_end
        );
        Ok(())
    }

    /// `stub_find_block`, without creating: the block's index.
    fn find_block(&self, command: u8) -> Option<usize> {
        self.smbus_blocks
            .iter()
            .position(|block| block.command == command)
    }

    /// `stub_get_wordp`: the register at `offset`, in the selected bank
    /// if it is banked.
    fn word(&mut self, offset: u8) -> &mut u16 {
        if self.bank_sel != 0 && offset >= self.bank_start && offset <= self.bank_end {
            let bank = usize::from(self.bank_sel - 1) * usize::from(self.bank_size);
            &mut self.bank_words[bank + usize::from(offset - self.bank_start)]
        } else {
            &mut self.words[usize::from(offset)]
        }
    }

    /// `stub_xfer` for this chip.
    fn xfer(&mut self, read_write: u8, command: u8, size: u32, data: &mut I2cSmbusData) -> Result {
        let addr = self.addr;
        match size {
            I2C_SMBUS_QUICK => {
                pr_debug!("smbus quick - addr 0x{:02x}\n", addr);
            }

            I2C_SMBUS_BYTE => {
                if read_write == I2C_SMBUS_WRITE {
                    self.pointer = command;
                    pr_debug!(
                        "smbus byte - addr 0x{:02x}, wrote 0x{:02x}.\n",
                        addr,
                        command
                    );
                } else {
                    let pointer = self.pointer;
                    self.pointer = pointer.wrapping_add(1);
                    let byte = *self.word(pointer) as u8;
                    data.set_byte(byte);
                    pr_debug!("smbus byte - addr 0x{:02x}, read  0x{:02x}.\n", addr, byte);
                }
            }

            I2C_SMBUS_BYTE_DATA => {
                if read_write == I2C_SMBUS_WRITE {
                    let byte = data.byte();
                    let word = self.word(command);
                    *word = (*word & 0xff00) | u16::from(byte);
                    pr_debug!(
                        "smbus byte data - addr 0x{:02x}, wrote 0x{:02x} at 0x{:02x}.\n",
                        addr,
                        byte,
                        command
                    );

                    // Set the bank as needed.
                    if !self.bank_words.is_empty() && command == self.bank_reg {
                        self.bank_sel = (byte >> self.bank_shift) & self.bank_mask;
                        pr_debug!("switching to bank {}.\n", self.bank_sel);
                    }
                } else {
                    let byte = *self.word(command) as u8;
                    data.set_byte(byte);
                    pr_debug!(
                        "smbus byte data - addr 0x{:02x}, read  0x{:02x} at 0x{:02x}.\n",
                        addr,
                        byte,
                        command
                    );
                }
                self.pointer = command.wrapping_add(1);
            }

            I2C_SMBUS_WORD_DATA => {
                if read_write == I2C_SMBUS_WRITE {
                    *self.word(command) = data.word();
                    pr_debug!(
                        "smbus word data - addr 0x{:02x}, wrote 0x{:04x} at 0x{:02x}.\n",
                        addr,
                        data.word(),
                        command
                    );
                } else {
                    let word = *self.word(command);
                    data.set_word(word);
                    pr_debug!(
                        "smbus word data - addr 0x{:02x}, read  0x{:04x} at 0x{:02x}.\n",
                        addr,
                        word,
                        command
                    );
                }
            }

            I2C_SMBUS_I2C_BLOCK_DATA => {
                // We ignore banks here, because banked chips don't use I2C
                // block transfers.
                let asked = usize::from(data.block[0]);
                if asked == 0 || asked > I2C_SMBUS_BLOCK_MAX {
                    return Err(EINVAL);
                }
                let command = usize::from(command);
                // Avoid overrun.
                let len = asked.min(256 - command);
                data.block[0] = len as u8;
                if read_write == I2C_SMBUS_WRITE {
                    for i in 0..len {
                        let word = &mut self.words[command + i];
                        *word = (*word & 0xff00) | u16::from(data.block[1 + i]);
                    }
                    pr_debug!(
                        "i2c block data - addr 0x{:02x}, wrote {} bytes at 0x{:02x}.\n",
                        addr,
                        len,
                        command
                    );
                } else {
                    for i in 0..len {
                        data.block[1 + i] = self.words[command + i] as u8;
                    }
                    pr_debug!(
                        "i2c block data - addr 0x{:02x}, read  {} bytes at 0x{:02x}.\n",
                        addr,
                        len,
                        command
                    );
                }
            }

            I2C_SMBUS_BLOCK_DATA => {
                // We ignore banks here, because chips typically don't use
                // both banks and SMBus block transfers.
                let found = self.find_block(command);
                if read_write == I2C_SMBUS_WRITE {
                    let len = data.block[0];
                    if len == 0 || usize::from(len) > I2C_SMBUS_BLOCK_MAX {
                        return Err(EINVAL);
                    }
                    let index = match found {
                        Some(index) => index,
                        None => {
                            self.smbus_blocks.try_reserve(1).map_err(|_| ENOMEM)?;
                            self.smbus_blocks.push(SmbusBlockData {
                                command,
                                len: 0,
                                block: [0; I2C_SMBUS_BLOCK_MAX],
                            });
                            self.smbus_blocks.len() - 1
                        }
                    };
                    let block = &mut self.smbus_blocks[index];
                    // Largest write sets read block length.
                    block.len = block.len.max(len);
                    let len = usize::from(len);
                    block.block[..len].copy_from_slice(&data.block[1..=len]);
                    // Update for byte and word commands.
                    self.words[usize::from(command)] =
                        (u16::from(block.block[0]) << 8) | u16::from(block.len);
                    pr_debug!(
                        "smbus block data - addr 0x{:02x}, wrote {} bytes at 0x{:02x}.\n",
                        addr,
                        len,
                        command
                    );
                } else {
                    let Some(index) = found else {
                        pr_debug!(
                            "SMBus block read command without prior block write not supported\n"
                        );
                        return Err(EOPNOTSUPP);
                    };
                    let block = &self.smbus_blocks[index];
                    let len = usize::from(block.len);
                    data.block[0] = block.len;
                    data.block[1..=len].copy_from_slice(&block.block[..len]);
                    pr_debug!(
                        "smbus block data - addr 0x{:02x}, read  {} bytes at 0x{:02x}.\n",
                        addr,
                        len,
                        command
                    );
                }
            }

            _ => {
                pr_debug!("Unsupported I2C/SMBus command\n");
                return Err(EOPNOTSUPP);
            }
        }
        Ok(())
    }
}

/// The algorithm: SMBus only, done on the chips.
struct Stub {
    chips: SpinLock<Vec<StubChip>>,
    functionality: u64,
}

impl Algorithm for Stub {
    fn xfer(&self, _msgs: &mut [I2cMsg<'_>]) -> Result<usize> {
        Err(EOPNOTSUPP)
    }

    fn has_xfer(&self) -> bool {
        false
    }

    fn smbus_xfer(
        &self,
        addr: u16,
        _flags: u16,
        read_write: u8,
        command: u8,
        size: u32,
        data: &mut I2cSmbusData,
    ) -> Option<Result> {
        // Search for the right chip.
        let mut chips = self.chips.lock();
        Some(match chips.iter_mut().find(|chip| chip.addr == addr) {
            Some(chip) => chip.xfer(read_write, command, size, data),
            None => Err(ENODEV),
        })
    }

    fn functionality(&self) -> u32 {
        (u64::from(STUB_FUNC_ALL) & self.functionality) as u32
    }
}

/// The stub adapter and its chips; dropping it removes them
/// (`i2c_stub_exit`).
pub struct I2cStub {
    registration: AdapterRegistration,
}

impl I2cStub {
    /// `i2c_stub_init`: check the addresses, make the chips (with their
    /// banks) and add the adapter.
    pub fn new(params: &Params) -> Result<I2cStub> {
        let addresses = params.chips();
        if addresses.is_empty() {
            pr_err!("Please specify a chip address\n");
            return Err(ENODEV);
        }
        for &addr in addresses {
            if !(0x03..=0x77).contains(&addr) {
                pr_err!("Invalid chip address 0x{:02x}\n", addr);
                return Err(EINVAL);
            }
            pr_info!("Virtual chip at 0x{:02x}\n", addr);
        }

        let mut chips = Vec::new();
        chips
            .try_reserve_exact(addresses.len())
            .map_err(|_| ENOMEM)?;
        for (i, &addr) in addresses.iter().enumerate() {
            let mut chip = StubChip::new(addr);
            // Allocate extra memory for banked register ranges.
            let bank = |array: &[u8]| array.get(i).copied().unwrap_or(0);
            let mask = bank(&params.bank_mask);
            if mask != 0 {
                chip.allocate_banks(
                    bank(&params.bank_reg),
                    mask,
                    bank(&params.bank_start),
                    bank(&params.bank_end),
                )?;
            }
            chips.push(chip);
        }

        let algo = Arc::new(Stub {
            chips: SpinLock::__new(chips),
            functionality: params.functionality,
        });
        let registration = AdapterRegistration::add_without_parent(c"SMBus stub driver", algo)?;
        Ok(I2cStub { registration })
    }

    /// The adapter.
    pub fn adapter(&self) -> I2cAdapter {
        self.registration.adapter()
    }
}

/// The stub loaded from the command line.
static LOADED: SpinLock<Option<I2cStub>> = SpinLock::__new(None);

/// Load the stub as `modprobe i2c-stub` with the parameters `option`
/// gives (see [`Params::from_options`]), if they name a chip address.
/// The adapter's number if it was loaded; `EBUSY` if it is already.
pub fn load<'a>(option: impl Fn(&str) -> Option<&'a str>) -> Result<Option<i32>> {
    let params = Params::from_options(option)?;
    if params.chips().is_empty() {
        return Ok(None);
    }
    if LOADED.lock().is_some() {
        return Err(EBUSY);
    }
    let stub = I2cStub::new(&params)?;
    let nr = stub.adapter().index();
    let mut loaded = LOADED.lock();
    if loaded.is_some() {
        // Loaded meanwhile: this one goes, outside the lock.
        drop(loaded);
        drop(stub);
        return Err(EBUSY);
    }
    *loaded = Some(stub);
    Ok(Some(nr))
}

/// Unload the stub [`load`] loaded, if it did (`rmmod i2c-stub`).
pub fn unload() {
    let stub = LOADED.lock().take();
    drop(stub);
}
