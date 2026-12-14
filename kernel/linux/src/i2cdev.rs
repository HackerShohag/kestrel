// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `/dev/i2c-N`: an I2C bus for programs, as Linux's `i2c-dev` offers it
//! (character major 89, the minor is the adapter's number), so that
//! `i2c-tools` (`i2cdetect`, `i2cget`, `i2cset`, `i2ctransfer`) work.
//!
//! An open file has an address of its own (`I2C_SLAVE`, refused with
//! `EBUSY` where a driver is bound to a chip, unless `I2C_SLAVE_FORCE`)
//! for `read`, `write` and `I2C_SMBUS`; `I2C_RDWR` names its addresses.
//! `I2C_RETRIES` and `I2C_TIMEOUT` are checked and accepted, but adapters
//! keep their own: Kestrel's have no retry count and a timeout per
//! driver. The 32-bit `compat` structures are not needed: every
//! architecture Kestrel runs on is 64-bit.
//!
//! The rules are plain logic over [`Adapter`] and [`UserMemory`], tested
//! on the host; the file and the adapters of `kernel::i2c` are machine
//! only.

use alloc::vec;
use alloc::vec::Vec;

use kestrel_vfs::{Errno, Result};

/// The character device major of `i2c-dev`.
pub const I2C_MAJOR: u32 = 89;

/// The ioctl requests.
pub const I2C_RETRIES: u32 = 0x0701;
pub const I2C_TIMEOUT: u32 = 0x0702;
pub const I2C_SLAVE: u32 = 0x0703;
pub const I2C_TENBIT: u32 = 0x0704;
pub const I2C_FUNCS: u32 = 0x0705;
pub const I2C_SLAVE_FORCE: u32 = 0x0706;
pub const I2C_RDWR: u32 = 0x0707;
pub const I2C_PEC: u32 = 0x0708;
pub const I2C_SMBUS: u32 = 0x0720;

/// At most this many messages in one `I2C_RDWR`.
pub const I2C_RDWR_IOCTL_MAX_MSGS: u32 = 42;
/// At most this many bytes in a message, a `read` or a `write`.
pub const MAX_LEN: usize = 8192;

/// Message flags (`I2C_M_*`) and client flags that matter here.
pub const I2C_M_RD: u16 = 0x0001;
pub const I2C_M_TEN: u16 = 0x0010;
pub const I2C_M_RECV_LEN: u16 = 0x0400;
pub const I2C_CLIENT_PEC: u16 = 0x0004;
/// `I2C_FUNC_I2C`: plain I2C messages.
pub const I2C_FUNC_I2C: u32 = 0x0000_0001;

/// SMBus directions and transaction sizes.
pub const I2C_SMBUS_READ: u8 = 1;
pub const I2C_SMBUS_WRITE: u8 = 0;
pub const I2C_SMBUS_QUICK: u32 = 0;
pub const I2C_SMBUS_BYTE: u32 = 1;
pub const I2C_SMBUS_BYTE_DATA: u32 = 2;
pub const I2C_SMBUS_WORD_DATA: u32 = 3;
pub const I2C_SMBUS_PROC_CALL: u32 = 4;
pub const I2C_SMBUS_BLOCK_DATA: u32 = 5;
pub const I2C_SMBUS_I2C_BLOCK_BROKEN: u32 = 6;
pub const I2C_SMBUS_BLOCK_PROC_CALL: u32 = 7;
pub const I2C_SMBUS_I2C_BLOCK_DATA: u32 = 8;
/// The longest SMBus block.
pub const I2C_SMBUS_BLOCK_MAX: usize = 32;
/// `union i2c_smbus_data`: a byte, a word, or a block with its length
/// first and room for a PEC byte.
pub const SMBUS_DATA_SIZE: usize = I2C_SMBUS_BLOCK_MAX + 2;

/// One message of `I2C_RDWR`, its buffer copied from the program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg {
    pub addr: u16,
    pub flags: u16,
    /// How many bytes go over the wire; with `I2C_M_RECV_LEN` the
    /// adapter sets it to the length the chip sent, plus one.
    pub len: u16,
    /// The program's buffer, `len` bytes or more.
    pub buf: Vec<u8>,
}

/// An I2C bus, as `kernel::i2c` gives it.
pub trait Adapter {
    /// `I2C_FUNC_*`.
    fn functionality(&self) -> u32;
    /// Run `msgs` as one transaction; how many went through.
    fn transfer(&self, msgs: &mut [Msg]) -> Result<usize>;
    /// One SMBus transaction (`i2c_smbus_xfer`).
    fn smbus_xfer(
        &self,
        addr: u16,
        flags: u16,
        read_write: u8,
        command: u8,
        size: u32,
        data: &mut [u8; SMBUS_DATA_SIZE],
    ) -> Result<()>;
    /// Whether a driver is bound to a chip at `addr`.
    fn client_busy(&self, addr: u16) -> bool;
}

/// The calling program's memory.
pub trait UserMemory {
    fn read(&mut self, address: u64, buffer: &mut [u8]) -> Result<()>;
    fn write(&mut self, address: u64, data: &[u8]) -> Result<()>;
}

/// What an open file talks as: Linux's anonymous `i2c_client`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Client {
    pub addr: u16,
    pub flags: u16,
}

/// `read`: receive up to [`MAX_LEN`] bytes from the client's address.
pub fn read(adapter: &dyn Adapter, client: Client, buffer: &mut [u8]) -> Result<usize> {
    if adapter.functionality() & I2C_FUNC_I2C == 0 {
        return Err(Errno::EOPNOTSUPP);
    }
    let count = buffer.len().min(MAX_LEN);
    let mut msgs = [Msg {
        addr: client.addr,
        flags: (client.flags & I2C_M_TEN) | I2C_M_RD,
        len: count as u16,
        buf: vec![0; count],
    }];
    adapter.transfer(&mut msgs)?;
    buffer[..count].copy_from_slice(&msgs[0].buf);
    Ok(count)
}

/// `write`: send up to [`MAX_LEN`] bytes to the client's address.
pub fn write(adapter: &dyn Adapter, client: Client, data: &[u8]) -> Result<usize> {
    if adapter.functionality() & I2C_FUNC_I2C == 0 {
        return Err(Errno::EOPNOTSUPP);
    }
    let count = data.len().min(MAX_LEN);
    let mut msgs = [Msg {
        addr: client.addr,
        flags: client.flags & I2C_M_TEN,
        len: count as u16,
        buf: data[..count].to_vec(),
    }];
    adapter.transfer(&mut msgs)?;
    Ok(count)
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or([0; 4]))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap_or([0; 8]))
}

/// `I2C_RDWR`: `struct i2c_rdwr_ioctl_data` (the messages' address, their
/// count) at `argument`; each `struct i2c_msg` is 16 bytes (address,
/// flags, length, padding, the buffer's address). Returns how many
/// messages went through.
fn rdwr(adapter: &dyn Adapter, argument: u64, user: &mut dyn UserMemory) -> Result<u64> {
    let mut header = [0u8; 16];
    user.read(argument, &mut header)?;
    let (msgs_at, nmsgs) = (u64_at(&header, 0), u32_at(&header, 8));
    if msgs_at == 0 || nmsgs == 0 || nmsgs > I2C_RDWR_IOCTL_MAX_MSGS {
        return Err(Errno::EINVAL);
    }
    let mut raw = vec![0u8; nmsgs as usize * 16];
    user.read(msgs_at, &mut raw)?;
    if adapter.functionality() & I2C_FUNC_I2C == 0 {
        return Err(Errno::EOPNOTSUPP);
    }
    let mut msgs = Vec::with_capacity(nmsgs as usize);
    let mut buffers = Vec::with_capacity(nmsgs as usize);
    for entry in raw.as_chunks::<16>().0 {
        let (addr, flags, len) = (u16_at(entry, 0), u16_at(entry, 2), u16_at(entry, 4));
        let buf_at = u64_at(entry, 8);
        if usize::from(len) > MAX_LEN {
            return Err(Errno::EINVAL);
        }
        let mut buf = vec![0u8; usize::from(len)];
        user.read(buf_at, &mut buf)?;
        let mut msg = Msg {
            addr,
            flags,
            len,
            buf,
        };
        // The chip says how long its answer is: the buffer must hold
        // the longest, and its first byte says how many bytes follow
        // the length byte at least (one, or more for a checksum).
        if flags & I2C_M_RECV_LEN != 0 {
            if flags & I2C_M_RD == 0
                || len < 1
                || msg.buf[0] < 1
                || usize::from(len) < usize::from(msg.buf[0]) + I2C_SMBUS_BLOCK_MAX
            {
                return Err(Errno::EINVAL);
            }
            msg.len = u16::from(msg.buf[0]);
        }
        msgs.push(msg);
        buffers.push(buf_at);
    }
    let done = adapter.transfer(&mut msgs)?;
    for (msg, buf_at) in msgs.iter().zip(buffers) {
        if msg.flags & I2C_M_RD != 0 {
            let len = usize::from(msg.len).min(msg.buf.len());
            user.write(buf_at, &msg.buf[..len])?;
        }
    }
    Ok(done as u64)
}

/// `I2C_SMBUS`: `struct i2c_smbus_ioctl_data` (direction, command, size,
/// the data's address) at `argument`.
fn smbus(
    adapter: &dyn Adapter,
    client: Client,
    argument: u64,
    user: &mut dyn UserMemory,
) -> Result<u64> {
    let mut header = [0u8; 16];
    user.read(argument, &mut header)?;
    let (read_write, command, mut size) = (header[0], header[1], u32_at(&header, 4));
    let data_at = u64_at(&header, 8);
    if size > I2C_SMBUS_I2C_BLOCK_DATA {
        return Err(Errno::EINVAL);
    }
    if read_write != I2C_SMBUS_READ && read_write != I2C_SMBUS_WRITE {
        return Err(Errno::EINVAL);
    }
    let mut temp = [0u8; SMBUS_DATA_SIZE];
    // These use no data.
    if size == I2C_SMBUS_QUICK || (size == I2C_SMBUS_BYTE && read_write == I2C_SMBUS_WRITE) {
        adapter.smbus_xfer(
            client.addr,
            client.flags,
            read_write,
            command,
            size,
            &mut temp,
        )?;
        return Ok(0);
    }
    if data_at == 0 {
        return Err(Errno::EINVAL);
    }
    let datasize = match size {
        I2C_SMBUS_BYTE_DATA | I2C_SMBUS_BYTE => 1,
        I2C_SMBUS_WORD_DATA | I2C_SMBUS_PROC_CALL => 2,
        _ => SMBUS_DATA_SIZE,
    };
    let calls = size == I2C_SMBUS_PROC_CALL || size == I2C_SMBUS_BLOCK_PROC_CALL;
    if calls || size == I2C_SMBUS_I2C_BLOCK_DATA || read_write == I2C_SMBUS_WRITE {
        user.read(data_at, &mut temp[..datasize])?;
    }
    // The old I2C block size: a read of 32 bytes.
    if size == I2C_SMBUS_I2C_BLOCK_BROKEN {
        size = I2C_SMBUS_I2C_BLOCK_DATA;
        if read_write == I2C_SMBUS_READ {
            temp[0] = I2C_SMBUS_BLOCK_MAX as u8;
        }
    }
    adapter.smbus_xfer(
        client.addr,
        client.flags,
        read_write,
        command,
        size,
        &mut temp,
    )?;
    if calls || read_write == I2C_SMBUS_READ {
        user.write(data_at, &temp[..datasize])?;
    }
    Ok(0)
}

/// Answer `request` for a file talking as `client`.
pub fn ioctl(
    adapter: &dyn Adapter,
    client: &mut Client,
    request: u32,
    argument: u64,
    user: &mut dyn UserMemory,
) -> Result<u64> {
    match request {
        I2C_SLAVE | I2C_SLAVE_FORCE => {
            if argument > 0x3ff || (client.flags & I2C_M_TEN == 0 && argument > 0x7f) {
                return Err(Errno::EINVAL);
            }
            if request == I2C_SLAVE && adapter.client_busy(argument as u16) {
                return Err(Errno::EBUSY);
            }
            client.addr = argument as u16;
            Ok(0)
        }
        I2C_TENBIT => {
            if argument != 0 {
                client.flags |= I2C_M_TEN;
            } else {
                client.flags &= !I2C_M_TEN;
            }
            Ok(0)
        }
        I2C_PEC => {
            if argument != 0 {
                client.flags |= I2C_CLIENT_PEC;
            } else {
                client.flags &= !I2C_CLIENT_PEC;
            }
            Ok(0)
        }
        I2C_FUNCS => {
            let funcs = u64::from(adapter.functionality());
            user.write(argument, &funcs.to_le_bytes())?;
            Ok(0)
        }
        I2C_RDWR => rdwr(adapter, argument, user),
        I2C_SMBUS => smbus(adapter, *client, argument, user),
        I2C_RETRIES if argument > i32::MAX as u64 => Err(Errno::EINVAL),
        I2C_TIMEOUT if argument > (i32::MAX / 10) as u64 => Err(Errno::EINVAL),
        I2C_RETRIES | I2C_TIMEOUT => Ok(0),
        _ => Err(Errno::ENOTTY),
    }
}

/// The open file and the adapters of `kernel::i2c`.
#[cfg(target_os = "none")]
mod file {
    use alloc::string::String;
    use alloc::sync::Arc;

    use kernel::i2c::{I2cAdapter, I2cMsg, I2cSmbusData};
    use kestrel_core::sync::SpinLock;
    use kestrel_vfs::{Errno, Metadata, Result};

    use super::{Client, I2C_MAJOR, Msg, SMBUS_DATA_SIZE, UserMemory};
    use crate::file::{File, Readiness};

    fn errno(error: kernel::error::Error) -> Errno {
        Errno((-error.to_errno()) as u16)
    }

    impl super::Adapter for I2cAdapter {
        fn functionality(&self) -> u32 {
            I2cAdapter::functionality(self)
        }

        fn transfer(&self, msgs: &mut [Msg]) -> Result<usize> {
            let mut wire: alloc::vec::Vec<I2cMsg<'_>> = msgs
                .iter_mut()
                .map(|msg| I2cMsg {
                    addr: msg.addr,
                    flags: msg.flags,
                    len: msg.len,
                    buf: &mut msg.buf,
                })
                .collect();
            let done = I2cAdapter::transfer(self, &mut wire).map_err(errno)?;
            let lens: alloc::vec::Vec<u16> = wire.iter().map(|wire| wire.len).collect();
            drop(wire);
            for (msg, len) in msgs.iter_mut().zip(lens) {
                msg.len = len;
            }
            Ok(done)
        }

        fn smbus_xfer(
            &self,
            addr: u16,
            flags: u16,
            read_write: u8,
            command: u8,
            size: u32,
            data: &mut [u8; SMBUS_DATA_SIZE],
        ) -> Result<()> {
            let mut smbus = I2cSmbusData { block: *data };
            I2cAdapter::smbus_xfer(self, addr, flags, read_write, command, size, &mut smbus)
                .map_err(errno)?;
            *data = smbus.block;
            Ok(())
        }

        fn client_busy(&self, addr: u16) -> bool {
            I2cAdapter::client_busy(self, addr)
        }
    }

    /// An open `/dev/i2c-N`.
    pub struct I2cDevFile {
        adapter: I2cAdapter,
        client: SpinLock<Client>,
    }

    /// Open `/dev/i2c-<minor>`.
    pub fn open(minor: u32) -> Result<Arc<dyn File>> {
        let adapter = I2cAdapter::get(minor as i32).map_err(|_| Errno::ENODEV)?;
        Ok(Arc::new(I2cDevFile {
            adapter: (*adapter).clone(),
            client: SpinLock::new(Client::default()),
        }))
    }

    impl I2cDevFile {
        /// Answer `request`, copying through `user`.
        pub fn ioctl(&self, request: u32, argument: u64, user: &mut dyn UserMemory) -> Result<u64> {
            let mut client = *self.client.lock();
            let answer = super::ioctl(&self.adapter, &mut client, request, argument, user);
            // Only the address and flags change, and only here.
            *self.client.lock() = client;
            answer
        }
    }

    impl File for I2cDevFile {
        fn read(&self, buffer: &mut [u8]) -> Result<usize> {
            super::read(&self.adapter, *self.client.lock(), buffer)
        }

        fn write(&self, data: &[u8]) -> Result<usize> {
            super::write(&self.adapter, *self.client.lock(), data)
        }

        fn metadata(&self) -> Metadata {
            crate::file::device_metadata(I2C_MAJOR, self.adapter.index() as u32)
        }

        fn readiness(&self) -> Readiness {
            Readiness {
                readable: true,
                writable: true,
                hangup: false,
            }
        }

        fn i2c_dev(&self) -> Option<&I2cDevFile> {
            Some(self)
        }

        fn describe(&self, _vfs: &kestrel_vfs::Vfs) -> String {
            alloc::format!("/dev/i2c-{}", self.adapter.index())
        }
    }
}

#[cfg(target_os = "none")]
pub use file::{I2cDevFile, open};

/// Make `/sys/class/i2c-dev/i2c-N`, the class device Linux's i2c-dev
/// makes with `/dev/i2c-N`: its `name` (the adapter's, `name_show`) and
/// its `dev` (major and minor). `i2cdetect -l` lists the buses from it.
#[cfg(target_os = "none")]
pub fn add_class_device(index: i32) {
    use alloc::sync::Arc;
    use kernel::sysfs::{self, ShowFn};

    let dir = alloc::format!("class/i2c-dev/i2c-{index}");
    let name = ShowFn(move || {
        kernel::i2c::I2cAdapter::get(index)
            .ok()
            .and_then(|adapter| adapter.name().to_str().ok().map(|name| name.into()))
            .map(|name: alloc::string::String| name + "\n")
            .unwrap_or_default()
    });
    let dev = ShowFn(move || alloc::format!("{I2C_MAJOR}:{index}\n"));
    for (file, attribute) in [
        ("name", Arc::new(name) as Arc<dyn sysfs::Attribute>),
        ("dev", Arc::new(dev)),
    ] {
        if let Err(error) = sysfs::create_file(&alloc::format!("{dir}/{file}"), 0o444, attribute) {
            kestrel_core::warn!("i2c-dev: {dir}/{file}: {error:?}");
        }
    }
}

/// Remove what [`add_class_device`] made, when the adapter goes.
#[cfg(target_os = "none")]
pub fn remove_class_device(index: i32) {
    let _ = kernel::sysfs::remove(&alloc::format!("class/i2c-dev/i2c-{index}"));
}

#[cfg(test)]
mod tests;
