// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! I2C: the two-wire bus between an SoC and its sensors, touch screens,
//! fuel gauges and the like.
//!
//! The client side is Linux's Rust API (`rust/kernel/i2c.rs`): drivers
//! implement [`Driver`] and are declared with
//! [`module_i2c_driver!`](crate::module_i2c_driver); [`I2cAdapter::get`]
//! finds a bus by number; [`Registration`] adds a client by hand.
//!
//! Linux's Rust crate has no adapter side and no transfers yet; those are
//! Kestrel's, shaped like Linux's C ones (`drivers/i2c/i2c-core-base.c`,
//! `i2c-core-of.c`, `i2c-core-smbus.c`) so that translated controller
//! drivers keep their structure. A controller driver registers its
//! [`Algorithm`] with [`AdapterRegistration::add`]; the controller's
//! device tree node lists the chips on the bus (`reg = <address>`), and
//! each becomes an [`I2cClient`] on [`BUS`], named as Linux names them
//! (`10-0055`: bus 10, address 0x55). Clients talk through
//! [`I2cClient::master_send`], [`I2cClient::master_recv`], the
//! `smbus_*` functions, or [`I2cAdapter::transfer`] for several messages
//! in one transaction.

use core::fmt;
use core::marker::PhantomData;
use core::pin::{Pin, pin};
use core::sync::atomic::{AtomicBool, Ordering};

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::property::FwNode;
use crate::device::{self, Bound, Core, DeviceContext, DeviceInner, Family, Normal};
use crate::driver::bus::{AnyDriver, BusType};
use crate::driver::{Binding, report};
use crate::error::{
    EBADMSG, EBUSY, EINVAL, EIO, ENODEV, ENXIO, EOPNOTSUPP, EPROBE_DEFER, EPROTO, Error, Result,
};
use crate::init::PinInit;
use crate::irq::IrqRequest;
use crate::print::Level;
use crate::str::{CStr, CStrExt, CString};
use crate::sync::SpinLock;
use crate::sync::aref::{ARef, AlwaysRefCounted};
use crate::{acpi, of};

#[cfg(test)]
mod tests;

/// Message flags (`struct i2c_msg`'s `flags`): read from the chip.
pub const I2C_M_RD: u16 = 0x0001;
/// A ten-bit chip address.
pub const I2C_M_TEN: u16 = 0x0010;
/// The first byte received is the length of what follows.
pub const I2C_M_RECV_LEN: u16 = 0x0400;
/// No acknowledgement after each byte read.
pub const I2C_M_NO_RD_ACK: u16 = 0x0800;
/// Treat a NACK from the chip as an ACK.
pub const I2C_M_IGNORE_NAK: u16 = 0x1000;
/// Toggle the read/write bit.
pub const I2C_M_REV_DIR_ADDR: u16 = 0x2000;
/// No repeated start before this message.
pub const I2C_M_NOSTART: u16 = 0x4000;
/// A stop after this message.
pub const I2C_M_STOP: u16 = 0x8000;

/// What an adapter can do (`i2c_get_functionality`).
pub const I2C_FUNC_I2C: u32 = 0x0000_0001;
pub const I2C_FUNC_10BIT_ADDR: u32 = 0x0000_0002;
pub const I2C_FUNC_PROTOCOL_MANGLING: u32 = 0x0000_0004;
pub const I2C_FUNC_SMBUS_PEC: u32 = 0x0000_0008;
pub const I2C_FUNC_NOSTART: u32 = 0x0000_0010;
pub const I2C_FUNC_SLAVE: u32 = 0x0000_0020;
pub const I2C_FUNC_SMBUS_BLOCK_PROC_CALL: u32 = 0x0000_8000;
pub const I2C_FUNC_SMBUS_QUICK: u32 = 0x0001_0000;
pub const I2C_FUNC_SMBUS_READ_BYTE: u32 = 0x0002_0000;
pub const I2C_FUNC_SMBUS_WRITE_BYTE: u32 = 0x0004_0000;
pub const I2C_FUNC_SMBUS_READ_BYTE_DATA: u32 = 0x0008_0000;
pub const I2C_FUNC_SMBUS_WRITE_BYTE_DATA: u32 = 0x0010_0000;
pub const I2C_FUNC_SMBUS_READ_WORD_DATA: u32 = 0x0020_0000;
pub const I2C_FUNC_SMBUS_WRITE_WORD_DATA: u32 = 0x0040_0000;
pub const I2C_FUNC_SMBUS_PROC_CALL: u32 = 0x0080_0000;
pub const I2C_FUNC_SMBUS_READ_BLOCK_DATA: u32 = 0x0100_0000;
pub const I2C_FUNC_SMBUS_WRITE_BLOCK_DATA: u32 = 0x0200_0000;
pub const I2C_FUNC_SMBUS_READ_I2C_BLOCK: u32 = 0x0400_0000;
pub const I2C_FUNC_SMBUS_WRITE_I2C_BLOCK: u32 = 0x0800_0000;
pub const I2C_FUNC_SMBUS_HOST_NOTIFY: u32 = 0x1000_0000;
pub const I2C_FUNC_SMBUS_BYTE: u32 = I2C_FUNC_SMBUS_READ_BYTE | I2C_FUNC_SMBUS_WRITE_BYTE;
pub const I2C_FUNC_SMBUS_BYTE_DATA: u32 =
    I2C_FUNC_SMBUS_READ_BYTE_DATA | I2C_FUNC_SMBUS_WRITE_BYTE_DATA;
pub const I2C_FUNC_SMBUS_WORD_DATA: u32 =
    I2C_FUNC_SMBUS_READ_WORD_DATA | I2C_FUNC_SMBUS_WRITE_WORD_DATA;
pub const I2C_FUNC_SMBUS_BLOCK_DATA: u32 =
    I2C_FUNC_SMBUS_READ_BLOCK_DATA | I2C_FUNC_SMBUS_WRITE_BLOCK_DATA;
pub const I2C_FUNC_SMBUS_I2C_BLOCK: u32 =
    I2C_FUNC_SMBUS_READ_I2C_BLOCK | I2C_FUNC_SMBUS_WRITE_I2C_BLOCK;
/// What SMBus emulation over plain I2C messages provides.
pub const I2C_FUNC_SMBUS_EMUL: u32 = I2C_FUNC_SMBUS_QUICK
    | I2C_FUNC_SMBUS_BYTE
    | I2C_FUNC_SMBUS_BYTE_DATA
    | I2C_FUNC_SMBUS_WORD_DATA
    | I2C_FUNC_SMBUS_PROC_CALL
    | I2C_FUNC_SMBUS_WRITE_BLOCK_DATA
    | I2C_FUNC_SMBUS_I2C_BLOCK
    | I2C_FUNC_SMBUS_PEC;
/// The same, if the adapter also handles [`I2C_M_RECV_LEN`].
pub const I2C_FUNC_SMBUS_EMUL_ALL: u32 =
    I2C_FUNC_SMBUS_EMUL | I2C_FUNC_SMBUS_READ_BLOCK_DATA | I2C_FUNC_SMBUS_BLOCK_PROC_CALL;

/// The longest SMBus block.
pub const I2C_SMBUS_BLOCK_MAX: usize = 32;
/// SMBus directions.
pub const I2C_SMBUS_READ: u8 = 1;
pub const I2C_SMBUS_WRITE: u8 = 0;
/// SMBus transactions.
pub const I2C_SMBUS_QUICK: u32 = 0;
pub const I2C_SMBUS_BYTE: u32 = 1;
pub const I2C_SMBUS_BYTE_DATA: u32 = 2;
pub const I2C_SMBUS_WORD_DATA: u32 = 3;
pub const I2C_SMBUS_PROC_CALL: u32 = 4;
pub const I2C_SMBUS_BLOCK_DATA: u32 = 5;
pub const I2C_SMBUS_I2C_BLOCK_BROKEN: u32 = 6;
pub const I2C_SMBUS_BLOCK_PROC_CALL: u32 = 7;
pub const I2C_SMBUS_I2C_BLOCK_DATA: u32 = 8;

/// Client flags: use packet error checking.
pub const I2C_CLIENT_PEC: u16 = 0x04;
/// A ten-bit address (the same bit as [`I2C_M_TEN`]).
pub const I2C_CLIENT_TEN: u16 = 0x10;
/// The address is the adapter's own, as a slave.
pub const I2C_CLIENT_SLAVE: u16 = 0x20;

/// Bus speeds.
pub const I2C_MAX_STANDARD_MODE_FREQ: u32 = 100_000;
pub const I2C_MAX_FAST_MODE_FREQ: u32 = 400_000;
pub const I2C_MAX_FAST_MODE_PLUS_FREQ: u32 = 1_000_000;
pub const I2C_MAX_TURBO_MODE_FREQ: u32 = 1_400_000;
pub const I2C_MAX_HIGH_SPEED_MODE_FREQ: u32 = 3_400_000;
pub const I2C_MAX_ULTRA_FAST_MODE_FREQ: u32 = 5_000_000;

/// Flags in a device tree node's `reg`.
const I2C_TEN_BIT_ADDRESS: u32 = 1 << 31;
const I2C_OWN_SLAVE_ADDRESS: u32 = 1 << 30;

/// One message of a transfer, Linux's `struct i2c_msg`: `len` bytes of
/// `buf` sent to, or received from, the chip at `addr`.
pub struct I2cMsg<'a> {
    /// The chip's address.
    pub addr: u16,
    /// `I2C_M_*`.
    pub flags: u16,
    /// How many bytes. With [`I2C_M_RECV_LEN`] the adapter's driver sets
    /// it to the length byte received plus one.
    pub len: u16,
    /// At least `len` bytes; with [`I2C_M_RECV_LEN`], room for
    /// [`I2C_SMBUS_BLOCK_MAX`] + 1 (and one more for a PEC byte).
    pub buf: &'a mut [u8],
}

impl<'a> I2cMsg<'a> {
    /// A message that sends all of `buf` to `addr`.
    pub fn write(addr: u16, flags: u16, buf: &'a mut [u8]) -> I2cMsg<'a> {
        I2cMsg {
            addr,
            flags: flags & !I2C_M_RD,
            len: buf.len() as u16,
            buf,
        }
    }

    /// A message that fills `buf` from `addr`.
    pub fn read(addr: u16, flags: u16, buf: &'a mut [u8]) -> I2cMsg<'a> {
        I2cMsg {
            addr,
            flags: flags | I2C_M_RD,
            len: buf.len() as u16,
            buf,
        }
    }

    /// The bytes of the message: `buf[..len]`.
    pub fn data(&self) -> &[u8] {
        &self.buf[..usize::from(self.len).min(self.buf.len())]
    }

    /// The same, to fill.
    pub fn data_mut(&mut self) -> &mut [u8] {
        let len = usize::from(self.len).min(self.buf.len());
        &mut self.buf[..len]
    }

    /// The address byte on the wire: Linux's `i2c_8bit_addr_from_msg`.
    pub fn addr_8bit(&self) -> u8 {
        ((self.addr << 1) as u8) | u8::from(self.flags & I2C_M_RD != 0)
    }
}

impl fmt::Debug for I2cMsg<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "I2cMsg {{ addr: {:#x}, flags: {:#x}, data: {:02x?} }}",
            self.addr,
            self.flags,
            self.data()
        )
    }
}

/// What a controller driver does, Linux's `struct i2c_algorithm`.
pub trait Algorithm: Send + Sync + 'static {
    /// Run `msgs` as one transaction (a repeated start between them, a
    /// stop at the end). Returns how many messages went through; an
    /// error for the first that did not (`ENXIO` if nobody answered the
    /// address, `ETIMEDOUT`, `EAGAIN` for lost arbitration).
    fn xfer(&self, msgs: &mut [I2cMsg<'_>]) -> Result<usize>;

    /// Whether [`Algorithm::xfer`] does anything (Linux's `master_xfer`
    /// is set): an adapter that only speaks SMBus says no, and its
    /// `xfer` is never called.
    fn has_xfer(&self) -> bool {
        true
    }

    /// An SMBus transaction done by the adapter itself (Linux's
    /// `smbus_xfer`), with the arguments of [`I2cAdapter::smbus_xfer`];
    /// `None` if it has no such thing, and SMBus is emulated over
    /// [`Algorithm::xfer`]. Called with the bus locked.
    fn smbus_xfer(
        &self,
        addr: u16,
        flags: u16,
        read_write: u8,
        command: u8,
        size: u32,
        data: &mut I2cSmbusData,
    ) -> Option<Result> {
        let _ = (addr, flags, read_write, command, size, data);
        None
    }

    /// `I2C_FUNC_*`: what it can do.
    fn functionality(&self) -> u32;
}

/// A registered adapter.
struct AdapterInner {
    nr: i32,
    name: CString,
    algo: Arc<dyn Algorithm>,
    /// The adapter's device, `i2c-N`, below the controller's: the parent
    /// of its clients.
    dev: Arc<DeviceInner>,
    /// Held across a transaction (Linux's bus lock).
    bus_lock: crate::sync::Mutex<()>,
    /// Set when the adapter is deleted: transfers fail from then on.
    removed: AtomicBool,
}

/// The registered adapters.
static ADAPTERS: SpinLock<Vec<Arc<AdapterInner>>> = SpinLock::__new(Vec::new());

/// An I2C bus, Linux's `struct i2c_adapter`.
pub struct I2cAdapter<Ctx: DeviceContext = Normal>(Arc<AdapterInner>, PhantomData<Ctx>);

impl I2cAdapter {
    fn from_inner(inner: Arc<AdapterInner>) -> I2cAdapter {
        I2cAdapter(inner, PhantomData)
    }

    /// The adapter's number.
    pub fn index(&self) -> i32 {
        self.0.nr
    }

    /// The adapter's name, such as `Geni-I2C`.
    pub fn name(&self) -> &CStr {
        &self.0.name
    }

    /// The adapter numbered `index`: `i2c_get_adapter`.
    pub fn get(index: i32) -> Result<ARef<Self>> {
        ADAPTERS
            .lock()
            .iter()
            .find(|adapter| adapter.nr == index)
            .map(|adapter| ARef::from_owned(I2cAdapter::from_inner(adapter.clone())))
            .ok_or(ENODEV)
    }

    /// The numbers of the adapters there are, in order.
    pub fn indices() -> Vec<i32> {
        let mut indices: Vec<i32> = ADAPTERS.lock().iter().map(|adapter| adapter.nr).collect();
        indices.sort_unstable();
        indices
    }

    /// `I2C_FUNC_*`: what the adapter can do (`i2c_get_functionality`).
    pub fn functionality(&self) -> u32 {
        self.0.algo.functionality()
    }

    /// Whether a client at `addr` has a driver bound: an address
    /// `/dev/i2c-N` leaves alone unless forced (Linux's
    /// `i2cdev_check_addr`, without multiplexers). A client without a
    /// driver does not count.
    pub fn client_busy(&self, addr: u16) -> bool {
        let names: Vec<CString> = [addr, addr | 0xa000, addr | 0x1000]
            .iter()
            .filter_map(|&name_addr| {
                CString::try_from_fmt(format_args!("{}-{:04x}", self.0.nr, name_addr)).ok()
            })
            .collect();
        BUS.devices()
            .iter()
            .any(|(name, _, driver)| driver.is_some() && names.iter().any(|busy| **busy == **name))
    }

    /// Run `msgs` as one transaction: `i2c_transfer`. Returns how many
    /// messages went through.
    pub fn transfer(&self, msgs: &mut [I2cMsg<'_>]) -> Result<usize> {
        if !self.0.algo.has_xfer() {
            return Err(EOPNOTSUPP);
        }
        if msgs.is_empty() {
            return Err(EINVAL);
        }
        for msg in msgs.iter() {
            let room = msg.buf.len();
            let needed = if msg.flags & I2C_M_RECV_LEN != 0 && msg.flags & I2C_M_RD != 0 {
                I2C_SMBUS_BLOCK_MAX + 1
            } else {
                usize::from(msg.len)
            };
            if room < needed {
                return Err(EINVAL);
            }
        }
        if self.0.removed.load(Ordering::Acquire) {
            return Err(ENODEV);
        }
        let _bus = self.0.bus_lock.lock();
        let done = self.0.algo.xfer(msgs)?;
        // A driver that claims more than it was given, or grew a message
        // past its buffer, is broken; its callers must not be misled.
        if done > msgs.len() || msgs.iter().any(|msg| usize::from(msg.len) > msg.buf.len()) {
            return Err(EIO);
        }
        Ok(done)
    }

    /// Send `buf` to the chip at `addr`; how many bytes went.
    pub fn master_send(&self, addr: u16, flags: u16, buf: &[u8]) -> Result<usize> {
        let mut data = buf.to_vec();
        let mut msgs = [I2cMsg::write(addr, flags & I2C_M_TEN, &mut data)];
        self.transfer(&mut msgs)?;
        Ok(buf.len())
    }

    /// Fill `buf` from the chip at `addr`; how many bytes came.
    pub fn master_recv(&self, addr: u16, flags: u16, buf: &mut [u8]) -> Result<usize> {
        let len = buf.len();
        let mut msgs = [I2cMsg::read(addr, flags & I2C_M_TEN, buf)];
        self.transfer(&mut msgs)?;
        Ok(len)
    }

    /// An SMBus transaction (`i2c_smbus_xfer`): `size` is the transaction
    /// (`I2C_SMBUS_*`), `data` what it sends and receives. The adapter's
    /// own SMBus if it has one ([`Algorithm::smbus_xfer`]), else (or if
    /// that cannot do this one, and the adapter does I2C) emulated over
    /// I2C messages as Linux's `i2c_smbus_xfer_emulated` does.
    pub fn smbus_xfer(
        &self,
        addr: u16,
        flags: u16,
        read_write: u8,
        command: u8,
        size: u32,
        data: &mut I2cSmbusData,
    ) -> Result {
        // Linux rejects bad lengths before anything else.
        let block_len = usize::from(data.block[0]);
        if (size == I2C_SMBUS_I2C_BLOCK_DATA
            || size == I2C_SMBUS_BLOCK_PROC_CALL
            || (size == I2C_SMBUS_BLOCK_DATA && read_write == I2C_SMBUS_WRITE))
            && (block_len == 0 || block_len > I2C_SMBUS_BLOCK_MAX)
        {
            return Err(EINVAL);
        }
        let flags = flags & (I2C_M_TEN | I2C_CLIENT_PEC);
        {
            if self.0.removed.load(Ordering::Acquire) {
                return Err(ENODEV);
            }
            let _bus = self.0.bus_lock.lock();
            let algo = &self.0.algo;
            if let Some(result) = algo.smbus_xfer(addr, flags, read_write, command, size, data)
                && (result != Err(EOPNOTSUPP) || !algo.has_xfer())
            {
                return result;
            }
        }
        smbus_xfer_emulated(self, addr, flags, read_write, command, size, data)
    }
}

impl Clone for I2cAdapter {
    fn clone(&self) -> I2cAdapter {
        I2cAdapter::from_inner(self.0.clone())
    }
}

impl AlwaysRefCounted for I2cAdapter {}

impl fmt::Debug for I2cAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "I2cAdapter(i2c-{})", self.0.nr)
    }
}

/// The data of an SMBus transaction, Linux's `union i2c_smbus_data`:
/// a byte, a word (in the machine's order), or a block whose first byte
/// is its length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct I2cSmbusData {
    /// The union's bytes.
    pub block: [u8; I2C_SMBUS_BLOCK_MAX + 2],
}

impl Default for I2cSmbusData {
    fn default() -> I2cSmbusData {
        I2cSmbusData {
            block: [0; I2C_SMBUS_BLOCK_MAX + 2],
        }
    }
}

impl I2cSmbusData {
    /// The byte.
    pub fn byte(&self) -> u8 {
        self.block[0]
    }

    /// Set the byte.
    pub fn set_byte(&mut self, byte: u8) {
        self.block[0] = byte;
    }

    /// The word.
    pub fn word(&self) -> u16 {
        u16::from_ne_bytes([self.block[0], self.block[1]])
    }

    /// Set the word.
    pub fn set_word(&mut self, word: u16) {
        self.block[..2].copy_from_slice(&word.to_ne_bytes());
    }
}

/// The SMBus packet error code: CRC-8, polynomial x^8 + x^2 + x + 1,
/// carried on from `crc` over `bytes` (`i2c_smbus_pec`).
pub fn smbus_pec(mut crc: u8, bytes: &[u8]) -> u8 {
    for &byte in bytes {
        let mut data = u16::from(crc ^ byte) << 8;
        for _ in 0..8 {
            if data & 0x8000 != 0 {
                data ^= 0x1070 << 3;
            }
            data <<= 1;
        }
        crc = (data >> 8) as u8;
    }
    crc
}

/// The PEC of a message: its address byte, then its data.
fn msg_pec(pec: u8, msg: &I2cMsg<'_>) -> u8 {
    smbus_pec(smbus_pec(pec, &[msg.addr_8bit()]), msg.data())
}

/// `i2c_smbus_xfer_emulated`.
fn smbus_xfer_emulated(
    adapter: &I2cAdapter,
    addr: u16,
    flags: u16,
    mut read_write: u8,
    command: u8,
    size: u32,
    data: &mut I2cSmbusData,
) -> Result {
    let mut buf0 = [0u8; I2C_SMBUS_BLOCK_MAX + 3];
    let mut buf1 = [0u8; I2C_SMBUS_BLOCK_MAX + 2];
    let mut nmsgs = if read_write == I2C_SMBUS_READ { 2 } else { 1 };
    let (mut flags0, mut len0) = (flags, 1u16);
    let (mut flags1, mut len1) = (flags | I2C_M_RD, 0u16);
    let wants_pec =
        flags & I2C_CLIENT_PEC != 0 && size != I2C_SMBUS_QUICK && size != I2C_SMBUS_I2C_BLOCK_DATA;
    buf0[0] = command;
    let block_len = usize::from(data.block[0]);
    match size {
        I2C_SMBUS_QUICK => {
            len0 = 0;
            // The read/write bit is the data.
            if read_write == I2C_SMBUS_READ {
                flags0 |= I2C_M_RD;
            }
            nmsgs = 1;
        }
        I2C_SMBUS_BYTE => {
            if read_write == I2C_SMBUS_READ {
                flags0 |= I2C_M_RD;
                nmsgs = 1;
            }
        }
        I2C_SMBUS_BYTE_DATA => {
            if read_write == I2C_SMBUS_READ {
                len1 = 1;
            } else {
                len0 = 2;
                buf0[1] = data.byte();
            }
        }
        I2C_SMBUS_WORD_DATA => {
            if read_write == I2C_SMBUS_READ {
                len1 = 2;
            } else {
                len0 = 3;
                buf0[1..3].copy_from_slice(&data.word().to_le_bytes());
            }
        }
        I2C_SMBUS_PROC_CALL => {
            nmsgs = 2;
            read_write = I2C_SMBUS_READ;
            len0 = 3;
            len1 = 2;
            buf0[1..3].copy_from_slice(&data.word().to_le_bytes());
        }
        I2C_SMBUS_BLOCK_DATA => {
            if read_write == I2C_SMBUS_READ {
                flags1 |= I2C_M_RECV_LEN;
                len1 = 1;
            } else {
                if block_len > I2C_SMBUS_BLOCK_MAX {
                    return Err(EINVAL);
                }
                len0 = block_len as u16 + 2;
                buf0[1..block_len + 2].copy_from_slice(&data.block[..block_len + 1]);
            }
        }
        I2C_SMBUS_BLOCK_PROC_CALL => {
            nmsgs = 2;
            read_write = I2C_SMBUS_READ;
            if block_len > I2C_SMBUS_BLOCK_MAX {
                return Err(EINVAL);
            }
            len0 = block_len as u16 + 2;
            buf0[1..block_len + 2].copy_from_slice(&data.block[..block_len + 1]);
            flags1 |= I2C_M_RECV_LEN;
            len1 = 1;
        }
        I2C_SMBUS_I2C_BLOCK_DATA => {
            if block_len > I2C_SMBUS_BLOCK_MAX {
                return Err(EINVAL);
            }
            if read_write == I2C_SMBUS_READ {
                len1 = block_len as u16;
            } else {
                len0 = block_len as u16 + 1;
                buf0[1..block_len + 1].copy_from_slice(&data.block[1..block_len + 1]);
            }
        }
        _ => return Err(EOPNOTSUPP),
    }

    let mut partial_pec = 0;
    {
        let mut msgs = [
            I2cMsg {
                addr,
                flags: flags0 & !I2C_CLIENT_PEC,
                len: len0,
                buf: &mut buf0,
            },
            I2cMsg {
                addr,
                flags: flags1 & !I2C_CLIENT_PEC,
                len: len1,
                buf: &mut buf1,
            },
        ];
        let msgs = &mut msgs[..nmsgs];
        if wants_pec {
            // A PEC byte after a write that ends the transaction, a
            // partial PEC from a write that a read follows.
            if msgs[0].flags & I2C_M_RD == 0 {
                if nmsgs == 1 {
                    let pec = msg_pec(0, &msgs[0]);
                    let at = usize::from(msgs[0].len);
                    msgs[0].buf[at] = pec;
                    msgs[0].len += 1;
                } else {
                    partial_pec = msg_pec(0, &msgs[0]);
                }
            }
            // Ask for the PEC if the last message is a read.
            if msgs[nmsgs - 1].flags & I2C_M_RD != 0 {
                msgs[nmsgs - 1].len += 1;
            }
        }
        if adapter.transfer(msgs)? != nmsgs {
            return Err(EIO);
        }
        let last = &mut msgs[nmsgs - 1];
        if wants_pec && last.flags & I2C_M_RD != 0 {
            last.len -= 1;
            let received = last.buf[usize::from(last.len)];
            if received != msg_pec(partial_pec, last) {
                return Err(EBADMSG);
            }
        }
    }

    if read_write == I2C_SMBUS_READ {
        match size {
            I2C_SMBUS_BYTE => data.set_byte(buf0[0]),
            I2C_SMBUS_BYTE_DATA => data.set_byte(buf1[0]),
            I2C_SMBUS_WORD_DATA | I2C_SMBUS_PROC_CALL => {
                data.set_word(u16::from_le_bytes([buf1[0], buf1[1]]))
            }
            I2C_SMBUS_I2C_BLOCK_DATA => {
                data.block[1..block_len + 1].copy_from_slice(&buf1[..block_len]);
            }
            I2C_SMBUS_BLOCK_DATA | I2C_SMBUS_BLOCK_PROC_CALL => {
                let count = usize::from(buf1[0]);
                if count > I2C_SMBUS_BLOCK_MAX {
                    return Err(EPROTO);
                }
                data.block[..count + 1].copy_from_slice(&buf1[..count + 1]);
            }
            _ => {}
        }
    }
    Ok(())
}

/// An adapter while it is registered: its clients are removed and its
/// transfers fail once this is dropped (Linux's `i2c_del_adapter`).
pub struct AdapterRegistration {
    inner: Arc<AdapterInner>,
}

impl AdapterRegistration {
    /// Register an adapter for `parent`, the controller's device, whose
    /// device tree node lists the chips on the bus, and make a client of
    /// each: Linux's `i2c_add_adapter` with `of_i2c_register_devices`.
    /// The bus is numbered by its `i2cN` alias if it has one, otherwise
    /// it gets the first number above every alias.
    pub fn add(
        parent: &device::Device<Bound>,
        name: &CStr,
        algo: Arc<dyn Algorithm>,
    ) -> Result<AdapterRegistration> {
        Self::register(Some(parent), name, algo)
    }

    /// Register an adapter that belongs to no device, as Linux's
    /// `i2c_add_adapter` takes one without a parent (`i2c-stub`): the
    /// first free number, and no clients.
    pub fn add_without_parent(
        name: &CStr,
        algo: Arc<dyn Algorithm>,
    ) -> Result<AdapterRegistration> {
        Self::register(None, name, algo)
    }

    fn register(
        parent: Option<&device::Device<Bound>>,
        name: &CStr,
        algo: Arc<dyn Algorithm>,
    ) -> Result<AdapterRegistration> {
        let node = parent.and_then(|parent| parent.fwnode().cloned());
        let alias = match node.as_ref().and_then(|node| of::alias_get_id(node, "i2c")) {
            Some(id) => Some(i32::try_from(id).map_err(|_| EINVAL)?),
            None => None,
        };
        let first = node
            .as_ref()
            .and_then(|node| of::alias_get_highest_id(node, "i2c"))
            .map_or(0, |highest| highest as i32 + 1);
        let inner = loop {
            let nr = {
                let adapters = ADAPTERS.lock();
                let taken = |nr: i32| adapters.iter().any(|adapter| adapter.nr == nr);
                match alias {
                    Some(id) if taken(id) => return Err(EBUSY),
                    Some(id) => id,
                    None => (first..).find(|&nr| !taken(nr)).ok_or(EBUSY)?,
                }
            };
            let dev_name = CString::try_from_fmt(format_args!("i2c-{nr}"))?;
            let inner = Arc::new(AdapterInner {
                nr,
                name: name.to_cstring()?,
                algo: algo.clone(),
                dev: DeviceInner::new_child(
                    dev_name,
                    node.clone(),
                    parent.map(|parent| parent.inner_arc().clone()),
                ),
                bus_lock: crate::sync::Mutex::__new(()),
                removed: AtomicBool::new(false),
            });
            let mut adapters = ADAPTERS.lock();
            // Numbered under the lock above; another adapter may have
            // taken the number since. The alias's number is then busy;
            // a free number is looked for again, as Linux's IDR would
            // have given the next one.
            if !adapters.iter().any(|adapter| adapter.nr == nr) {
                adapters.push(inner.clone());
                break inner;
            }
            if alias.is_some() {
                return Err(EBUSY);
            }
        };
        match parent {
            Some(parent) => crate::print::print(
                Level::Info,
                "i2c",
                format_args!(
                    "{}: {} on {}\n",
                    crate::fmt::Adapter(inner.dev.name()),
                    crate::fmt::Adapter(&inner.name),
                    crate::fmt::Adapter(parent.name())
                ),
            ),
            None => crate::print::print(
                Level::Info,
                "i2c",
                format_args!(
                    "{}: {}\n",
                    crate::fmt::Adapter(inner.dev.name()),
                    crate::fmt::Adapter(&inner.name)
                ),
            ),
        }
        if let Some(node) = node {
            register_of_clients(&inner, &node);
        }
        Ok(AdapterRegistration { inner })
    }

    /// The adapter.
    pub fn adapter(&self) -> I2cAdapter {
        I2cAdapter::from_inner(self.inner.clone())
    }
}

impl Drop for AdapterRegistration {
    fn drop(&mut self) {
        // Clients first: their drivers may still talk to the chips.
        crate::driver::bus::remove_children_everywhere(&self.inner.dev);
        self.inner.removed.store(true, Ordering::Release);
        ADAPTERS
            .lock()
            .retain(|adapter| !Arc::ptr_eq(adapter, &self.inner));
    }
}

/// Report a problem with node `node` of adapter `adapter`.
fn report_node(adapter: &AdapterInner, node: &FwNode, what: fmt::Arguments<'_>) {
    crate::print::print(
        Level::Err,
        "i2c",
        format_args!(
            "{}: of_i2c: {} on {}\n",
            crate::fmt::Adapter(adapter.dev.name()),
            what,
            node.path()
        ),
    );
}

/// The driver name a node's first `compatible` string stands for, its
/// part after the vendor (Linux's `of_alias_from_compatible`).
fn modalias(node: &FwNode) -> Option<CString> {
    let list = node.node().property("compatible")?;
    let first = list.split(|&byte| byte == 0).next()?;
    let name = match first.iter().position(|&byte| byte == b',') {
        Some(comma) => &first[comma + 1..],
        None => first,
    };
    if name.is_empty() {
        return None;
    }
    CString::try_from_fmt(format_args!("{}", core::str::from_utf8(name).ok()?)).ok()
}

/// Make a client of each chip under `node` (or its `i2c-bus` child):
/// `of_i2c_register_devices`.
fn register_of_clients(adapter: &Arc<AdapterInner>, node: &FwNode) {
    let bus = node
        .get_child_by_name(c"i2c-bus")
        .map(|bus| (*bus).clone())
        .unwrap_or_else(|| node.clone());
    for child in bus.children() {
        if !child.node().is_enabled() {
            continue;
        }
        let Some(kind) = modalias(&child) else {
            report_node(adapter, &child, format_args!("modalias failure"));
            continue;
        };
        let reg: Vec<u32> = child.node().cells("reg").collect();
        let [mut addr] = reg[..] else {
            report_node(adapter, &child, format_args!("invalid reg"));
            continue;
        };
        let mut flags = 0;
        if addr & I2C_TEN_BIT_ADDRESS != 0 {
            addr &= !I2C_TEN_BIT_ADDRESS;
            flags |= I2C_CLIENT_TEN;
        }
        if addr & I2C_OWN_SLAVE_ADDRESS != 0 {
            addr &= !I2C_OWN_SLAVE_ADDRESS;
            flags |= I2C_CLIENT_SLAVE;
        }
        let Ok(addr) = u16::try_from(addr) else {
            report_node(adapter, &child, format_args!("invalid reg"));
            continue;
        };
        if let Err(error) = new_client(adapter, kind, addr, flags, Some((*child).clone())) {
            report_node(
                adapter,
                &child,
                format_args!("failure registering ({error:?})"),
            );
        }
    }
}

/// Whether `addr` is a valid address: Linux's `i2c_check_addr_validity`.
fn check_addr_validity(addr: u16, flags: u16) -> Result {
    if flags & I2C_CLIENT_TEN != 0 {
        if addr > 0x3ff {
            return Err(EINVAL);
        }
    } else if addr == 0x00 || addr > 0x7f {
        return Err(EINVAL);
    }
    Ok(())
}

/// Add a client of `adapter`, as Linux's `i2c_new_client_device`, and
/// offer it to the drivers.
fn new_client(
    adapter: &Arc<AdapterInner>,
    kind: CString,
    addr: u16,
    flags: u16,
    node: Option<FwNode>,
) -> Result<Arc<DeviceInner>> {
    check_addr_validity(addr, flags)?;
    let mut name_addr = addr;
    if flags & I2C_CLIENT_TEN != 0 {
        name_addr |= 0xa000;
    }
    if flags & I2C_CLIENT_SLAVE != 0 {
        name_addr |= 0x1000;
    }
    let name = CString::try_from_fmt(format_args!("{}-{:04x}", adapter.nr, name_addr))?;
    let dev = BUS.add(|adder| {
        // Two clients at one address (`i2c_check_addr_busy`): the name
        // says the address.
        if adder.taken(&name) {
            return Err(EBUSY);
        }
        let dev = DeviceInner::new_child(name, node.clone(), Some(adapter.dev.clone()));
        let base = ClientBase {
            dev: dev.clone(),
            adapter: adapter.clone(),
            addr,
            flags,
            kind,
        };
        adder.push(base, node, Some(adapter.dev.clone()));
        Ok(dev)
    })?;
    BUS.probe_all();
    Ok(dev)
}

/// What every context's client is made of.
#[doc(hidden)]
#[derive(Clone)]
pub struct ClientBase {
    dev: Arc<DeviceInner>,
    adapter: Arc<AdapterInner>,
    addr: u16,
    flags: u16,
    /// The client's type: the driver name it was made for.
    kind: CString,
}

/// The I2C bus type.
#[doc(hidden)]
pub struct I2c;

impl BusType for I2c {
    const NAME: &'static str = "i2c";
    type Base = ClientBase;
    fn device(base: &ClientBase) -> &Arc<DeviceInner> {
        &base.dev
    }
    fn match_name(base: &ClientBase) -> &CStr {
        &base.kind
    }
}

/// An I2C bus as the driver core holds it: every adapter's clients, and
/// the I2C drivers.
pub type Bus = crate::driver::bus::Bus<I2c>;

/// The kernel's I2C clients and drivers.
pub static BUS: Bus = Bus::new();

/// The family of I2C clients.
#[doc(hidden)]
pub struct ClientFamily;

impl Family for ClientFamily {
    type Base = ClientBase;
    type At<C: DeviceContext> = I2cClient<C>;
    fn base_of<C: DeviceContext>(at: &I2cClient<C>) -> &ClientBase {
        C::base::<ClientFamily>(&at.lower)
    }
    fn make<C: DeviceContext>(base: ClientBase) -> I2cClient<C> {
        I2cClient {
            dev: device::Device::from_inner(base.dev.clone()),
            lower: C::make::<ClientFamily>(base),
        }
    }
}

/// A chip on an I2C bus, Linux's `struct i2c_client`.
pub struct I2cClient<Ctx: DeviceContext = Normal> {
    lower: Ctx::Repr<ClientFamily>,
    dev: device::Device<Ctx>,
}

crate::__impl_context_deref!(I2cClient, lower);

impl<Ctx: DeviceContext> I2cClient<Ctx> {
    fn base(&self) -> &ClientBase {
        ClientFamily::base_of::<Ctx>(self)
    }

    /// The chip's address.
    pub fn addr(&self) -> u16 {
        self.base().addr
    }

    /// `I2C_CLIENT_*`.
    pub fn flags(&self) -> u16 {
        self.base().flags
    }

    /// The client's type, the driver name it was made for (`bq27411`).
    pub fn kind(&self) -> &CStr {
        &self.base().kind
    }

    /// The bus the chip is on.
    pub fn adapter(&self) -> I2cAdapter {
        I2cAdapter::from_inner(self.base().adapter.clone())
    }

    /// Send `buf` to the chip: `i2c_master_send`. Returns how many bytes
    /// went.
    pub fn master_send(&self, buf: &[u8]) -> Result<usize> {
        self.adapter().master_send(self.addr(), self.flags(), buf)
    }

    /// Fill `buf` from the chip: `i2c_master_recv`.
    pub fn master_recv(&self, buf: &mut [u8]) -> Result<usize> {
        self.adapter().master_recv(self.addr(), self.flags(), buf)
    }

    fn smbus(&self, read_write: u8, command: u8, size: u32, data: &mut I2cSmbusData) -> Result {
        self.adapter()
            .smbus_xfer(self.addr(), self.flags(), read_write, command, size, data)
    }

    /// Receive a byte: `i2c_smbus_read_byte`.
    pub fn smbus_read_byte(&self) -> Result<u8> {
        let mut data = I2cSmbusData::default();
        self.smbus(I2C_SMBUS_READ, 0, I2C_SMBUS_BYTE, &mut data)?;
        Ok(data.byte())
    }

    /// Send a byte: `i2c_smbus_write_byte`.
    pub fn smbus_write_byte(&self, value: u8) -> Result {
        let mut data = I2cSmbusData::default();
        self.smbus(I2C_SMBUS_WRITE, value, I2C_SMBUS_BYTE, &mut data)
    }

    /// Read register `command`: `i2c_smbus_read_byte_data`.
    pub fn smbus_read_byte_data(&self, command: u8) -> Result<u8> {
        let mut data = I2cSmbusData::default();
        self.smbus(I2C_SMBUS_READ, command, I2C_SMBUS_BYTE_DATA, &mut data)?;
        Ok(data.byte())
    }

    /// Write register `command`: `i2c_smbus_write_byte_data`.
    pub fn smbus_write_byte_data(&self, command: u8, value: u8) -> Result {
        let mut data = I2cSmbusData::default();
        data.set_byte(value);
        self.smbus(I2C_SMBUS_WRITE, command, I2C_SMBUS_BYTE_DATA, &mut data)
    }

    /// Read the 16-bit register `command` (little-endian on the wire):
    /// `i2c_smbus_read_word_data`.
    pub fn smbus_read_word_data(&self, command: u8) -> Result<u16> {
        let mut data = I2cSmbusData::default();
        self.smbus(I2C_SMBUS_READ, command, I2C_SMBUS_WORD_DATA, &mut data)?;
        Ok(data.word())
    }

    /// Write the 16-bit register `command`: `i2c_smbus_write_word_data`.
    pub fn smbus_write_word_data(&self, command: u8, value: u16) -> Result {
        let mut data = I2cSmbusData::default();
        data.set_word(value);
        self.smbus(I2C_SMBUS_WRITE, command, I2C_SMBUS_WORD_DATA, &mut data)
    }

    /// Read a block whose length the chip sends first:
    /// `i2c_smbus_read_block_data`. Returns its length.
    pub fn smbus_read_block_data(&self, command: u8, values: &mut [u8]) -> Result<usize> {
        let mut data = I2cSmbusData::default();
        self.smbus(I2C_SMBUS_READ, command, I2C_SMBUS_BLOCK_DATA, &mut data)?;
        let len = usize::from(data.block[0]);
        let copied = len.min(values.len());
        values[..copied].copy_from_slice(&data.block[1..copied + 1]);
        Ok(len)
    }

    /// Write a block with its length first: `i2c_smbus_write_block_data`.
    pub fn smbus_write_block_data(&self, command: u8, values: &[u8]) -> Result {
        if values.is_empty() || values.len() > I2C_SMBUS_BLOCK_MAX {
            return Err(EINVAL);
        }
        let mut data = I2cSmbusData::default();
        data.block[0] = values.len() as u8;
        data.block[1..values.len() + 1].copy_from_slice(values);
        self.smbus(I2C_SMBUS_WRITE, command, I2C_SMBUS_BLOCK_DATA, &mut data)
    }

    /// Read `values.len()` bytes (at most 32) from register `command` on:
    /// `i2c_smbus_read_i2c_block_data`. Returns how many came.
    pub fn smbus_read_i2c_block_data(&self, command: u8, values: &mut [u8]) -> Result<usize> {
        if values.is_empty() || values.len() > I2C_SMBUS_BLOCK_MAX {
            return Err(EINVAL);
        }
        let mut data = I2cSmbusData::default();
        data.block[0] = values.len() as u8;
        self.smbus(I2C_SMBUS_READ, command, I2C_SMBUS_I2C_BLOCK_DATA, &mut data)?;
        let len = values.len();
        values.copy_from_slice(&data.block[1..len + 1]);
        Ok(len)
    }

    /// Write `values` (at most 32 bytes) to register `command` on:
    /// `i2c_smbus_write_i2c_block_data`.
    pub fn smbus_write_i2c_block_data(&self, command: u8, values: &[u8]) -> Result {
        if values.is_empty() || values.len() > I2C_SMBUS_BLOCK_MAX {
            return Err(EINVAL);
        }
        let mut data = I2cSmbusData::default();
        data.block[0] = values.len() as u8;
        data.block[1..values.len() + 1].copy_from_slice(values);
        self.smbus(
            I2C_SMBUS_WRITE,
            command,
            I2C_SMBUS_I2C_BLOCK_DATA,
            &mut data,
        )
    }
}

impl I2cClient<Bound> {
    /// The chip's interrupt line, Linux's `client->irq`: the one called
    /// `irq` in the device tree, or else the first. `ENXIO` if it has none,
    /// `EPROBE_DEFER` while its controller has no domain (Linux asks before
    /// it calls the driver's probe, whether the driver uses it or not).
    pub fn irq(&self) -> Result<IrqRequest<'_>> {
        let dev: &device::Device<Bound> = self.as_ref();
        let node = dev.fwnode().ok_or(ENXIO)?;
        match IrqRequest::of_irq_get_byname(dev, node, c"irq") {
            Err(error) if error != EPROBE_DEFER => IrqRequest::of_irq_get(dev, node, 0),
            result => result,
        }
    }
}

impl<Ctx: DeviceContext> AsRef<device::Device<Ctx>> for I2cClient<Ctx> {
    fn as_ref(&self) -> &device::Device<Ctx> {
        &self.dev
    }
}

impl Clone for I2cClient {
    fn clone(&self) -> I2cClient {
        ClientFamily::make::<Normal>(self.base().clone())
    }
}

impl AlwaysRefCounted for I2cClient {}

impl<Ctx: DeviceContext> From<&I2cClient<Ctx>> for ARef<I2cClient> {
    fn from(client: &I2cClient<Ctx>) -> ARef<I2cClient> {
        ARef::from_owned(ClientFamily::make::<Normal>(client.base().clone()))
    }
}

impl fmt::Debug for I2cClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "I2cClient({:?})", self.dev.name())
    }
}

/// An I2C device identifier: a driver name, at most 19 bytes.
#[derive(Clone, Copy)]
pub struct DeviceId {
    name: &'static CStr,
}

impl DeviceId {
    const I2C_NAME_SIZE: usize = 20;

    /// The identifier for `id`.
    pub const fn new(id: &'static CStr) -> DeviceId {
        assert!(
            id.count_bytes() < Self::I2C_NAME_SIZE,
            "ID exceeds 20 bytes"
        );
        DeviceId { name: id }
    }

    /// The name.
    pub fn name(&self) -> &'static CStr {
        self.name
    }
}

/// A driver's table of I2C device identifiers.
pub type IdTable<T> = &'static dyn crate::device_id::IdTable<DeviceId, T>;

/// Declare a table of I2C device identifiers, as Linux's
/// `i2c_device_table!`.
#[macro_export]
macro_rules! i2c_device_table {
    ($($tokens:tt)*) => {
        $crate::module_device_table!("i2c", $crate::i2c::DeviceId, $($tokens)*);
    };
}

/// What a client is made of by hand, Linux's `struct i2c_board_info`.
pub struct I2cBoardInfo {
    kind: &'static CStr,
    addr: u16,
}

impl I2cBoardInfo {
    const I2C_TYPE_SIZE: usize = 20;

    /// A client of type `type_` at address `addr`.
    pub const fn new(type_: &'static CStr, addr: u16) -> Self {
        assert!(
            type_.count_bytes() < Self::I2C_TYPE_SIZE,
            "Type exceeds 20 bytes"
        );
        I2cBoardInfo { kind: type_, addr }
    }
}

/// A client added by hand (`i2c_new_client_device`); it is removed when
/// this is dropped (`i2c_unregister_device`).
pub struct Registration(Arc<DeviceInner>);

impl Registration {
    /// Add a client of `i2c_adapter` as `i2c_board_info` describes it,
    /// for as long as `parent_dev`'s driver is bound.
    pub fn new<'a>(
        i2c_adapter: &I2cAdapter,
        i2c_board_info: &I2cBoardInfo,
        parent_dev: &'a device::Device<Bound>,
    ) -> impl PinInit<crate::devres::Devres<Self>, Error> + 'a {
        crate::devres::Devres::new(parent_dev, Self::try_new(i2c_adapter, i2c_board_info))
    }

    fn try_new(i2c_adapter: &I2cAdapter, i2c_board_info: &I2cBoardInfo) -> Result<Self> {
        if i2c_adapter.0.removed.load(Ordering::Acquire) {
            return Err(ENODEV);
        }
        let kind = i2c_board_info.kind.to_cstring()?;
        new_client(&i2c_adapter.0, kind, i2c_board_info.addr, 0, None).map(Registration)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        BUS.remove(&self.0);
    }
}

/// An I2C driver, Linux's `struct i2c_driver`.
pub trait Driver {
    /// What the driver knows about each device it supports.
    type IdInfo: 'static;

    /// The driver's data for a bound client, which may borrow from the
    /// client for as long as it is bound.
    type Data<'bound>: Send + 'bound;

    /// The I2C identifiers (driver names) the driver supports.
    const I2C_ID_TABLE: Option<IdTable<Self::IdInfo>> = None;

    /// The device tree identifiers the driver supports.
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = None;

    /// The ACPI identifiers the driver supports (unused: Kestrel's
    /// machines describe their I2C chips in device trees).
    const ACPI_ID_TABLE: Option<acpi::IdTable<Self::IdInfo>> = None;

    /// Take over `dev`, which matched the entry with `id_info`.
    fn probe<'bound>(
        dev: &'bound I2cClient<Core<'_>>,
        id_info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound;

    /// Bring the chip into a safe state before the machine restarts or
    /// powers off. Kestrel does not call device shutdown hooks yet.
    fn shutdown<'bound>(dev: &'bound I2cClient<Core<'_>>, this: Pin<&Self::Data<'bound>>) {
        let _ = (dev, this);
    }

    /// Called before the driver's data is dropped when the client is
    /// unbound, while the chip can still be used.
    fn unbind<'bound>(dev: &'bound I2cClient<Core<'_>>, this: Pin<&Self::Data<'bound>>) {
        let _ = (dev, this);
    }
}

/// Turns a [`Driver`] into a driver the bus can hold.
pub struct Adapter<T: Driver> {
    name: &'static str,
    _driver: PhantomData<fn() -> T>,
}

/// What `match_node` returns for a client matched by its type alone.
const MATCHED_BY_TYPE: usize = usize::MAX;

impl<T: Driver> Adapter<T> {
    /// The adapter for driver `T` called `name`.
    pub const fn new(name: &'static str) -> Adapter<T> {
        Adapter {
            name,
            _driver: PhantomData,
        }
    }

    /// The entry of the I2C table for a client of type `kind`
    /// (`i2c_match_id`).
    fn i2c_id_info(kind: &CStr) -> Option<&'static T::IdInfo> {
        T::I2C_ID_TABLE?
            .ids()
            .iter()
            .find(|(id, _)| id.name == kind)
            .map(|(_, info)| *info)
    }
}

impl<T: Driver + 'static> AnyDriver<I2c> for Adapter<T> {
    fn name(&self) -> &'static str {
        self.name
    }

    /// The device tree table first, then the client's type in the I2C
    /// table, as Linux's `i2c_device_match`.
    fn match_node(&self, node: &FwNode) -> Option<usize> {
        if let Some(index) = T::OF_ID_TABLE.and_then(|table| of::match_node(table, node)) {
            return Some(index);
        }
        let kind = modalias(node)?;
        Self::i2c_id_info(&kind).map(|_| MATCHED_BY_TYPE)
    }

    fn match_name(&self, name: &CStr) -> bool {
        Self::i2c_id_info(name).is_some()
    }

    fn bind(&self, base: ClientBase, id: Option<usize>) -> Result<Binding> {
        let name = self.name;
        Binding::start(move |unbound, outcome| async move {
            base.dev.bind(name);
            let client: I2cClient<Core<'static>> = ClientFamily::make(base.clone());
            let pins = match crate::pinctrl::bind_pins(client.as_ref()) {
                Ok(pins) => pins,
                Err(error) => {
                    report::<()>(&outcome, Err(error));
                    base.dev.unbind();
                    return;
                }
            };
            let data = {
                // The I2C table's entry for the client's type first, then
                // the device tree's, as Linux's probe callback.
                let info = Self::i2c_id_info(&base.kind).or_else(|| {
                    let index = id.filter(|&index| index != MATCHED_BY_TYPE)?;
                    Some(T::OF_ID_TABLE?.ids().get(index)?.1)
                });
                report(&outcome, T::probe(&client, info).__pinned_init())
            };
            let Some(data) = data else {
                drop(pins);
                base.dev.unbind();
                return;
            };
            if let Some(pins) = &pins
                && let Err(error) = crate::pinctrl::init_done(pins)
            {
                crate::pr_err!(
                    "{}: failed to select the default pin state: {:?}\n",
                    client.as_ref().name(),
                    error
                );
            }
            {
                // The data lives in this block: dropped at its end, after
                // `unbind`, before the client is marked unbound.
                let data = pin!(data);
                unbound.await;
                T::unbind(&client, data.as_ref());
            }
            drop(pins);
            base.dev.unbind();
        })
    }
}

/// Declare an I2C driver module: `module_i2c_driver!` in Linux.
#[macro_export]
macro_rules! module_i2c_driver {
    (type: $type:ty, name: $name:literal, $($rest:tt)*) => {
        static __I2C_DRIVER: $crate::i2c::Adapter<$type> = $crate::i2c::Adapter::new($name);

        /// This module, for the kernel to start.
        pub static THIS_MODULE: $crate::ThisModule =
            $crate::ThisModule::new($name, $crate::module::ModuleDriver::I2c(&__I2C_DRIVER));
    };
}
