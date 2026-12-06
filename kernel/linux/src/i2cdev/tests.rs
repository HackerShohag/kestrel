// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of `/dev/i2c-N`'s rules, with a bus of register chips and a
//! program's memory as a byte array.

use std::cell::RefCell;
use std::collections::BTreeMap;

use super::*;

/// A chip of 256 registers with a register pointer.
#[derive(Default)]
struct Chip {
    regs: BTreeMap<u8, u8>,
    pointer: u8,
}

/// An SMBus call as the adapter got it: address, flags, direction,
/// command, size, and the first data byte.
type SmbusCall = (u16, u16, u8, u8, u32, u8);

/// A bus of chips; 0x50 has a driver bound.
struct Bus {
    funcs: u32,
    chips: RefCell<BTreeMap<u16, Chip>>,
    log: RefCell<Vec<Msg>>,
    smbus: RefCell<Vec<SmbusCall>>,
}

impl Bus {
    fn new(funcs: u32) -> Bus {
        let mut chips = BTreeMap::new();
        chips.insert(0x50, Chip::default());
        chips.insert(0x10, Chip::default());
        chips.insert(0x2a5, Chip::default());
        Bus {
            funcs,
            chips: RefCell::new(chips),
            log: RefCell::new(Vec::new()),
            smbus: RefCell::new(Vec::new()),
        }
    }
}

impl Adapter for Bus {
    fn functionality(&self) -> u32 {
        self.funcs
    }

    fn transfer(&self, msgs: &mut [Msg]) -> Result<usize> {
        let mut chips = self.chips.borrow_mut();
        for msg in msgs.iter_mut() {
            let chip = chips.get_mut(&msg.addr).ok_or(Errno::ENXIO)?;
            let len = usize::from(msg.len);
            if msg.flags & I2C_M_RD != 0 {
                if msg.flags & I2C_M_RECV_LEN != 0 {
                    // The chip answers with a length of 3.
                    msg.buf[0] = 3;
                    msg.len = 4 + msg.len - 1;
                    for at in 1..usize::from(msg.len) {
                        msg.buf[at] = at as u8;
                    }
                } else {
                    for byte in &mut msg.buf[..len] {
                        *byte = chip.regs.get(&chip.pointer).copied().unwrap_or(0xff);
                        chip.pointer = chip.pointer.wrapping_add(1);
                    }
                }
            } else if let Some((&pointer, data)) = msg.buf[..len].split_first() {
                chip.pointer = pointer;
                for &value in data {
                    chip.regs.insert(chip.pointer, value);
                    chip.pointer = chip.pointer.wrapping_add(1);
                }
            }
            self.log.borrow_mut().push(msg.clone());
        }
        Ok(msgs.len())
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
        self.smbus
            .borrow_mut()
            .push((addr, flags, read_write, command, size, data[0]));
        if read_write == I2C_SMBUS_READ {
            match size {
                I2C_SMBUS_BYTE_DATA => data[0] = 0x42,
                I2C_SMBUS_WORD_DATA => data[..2].copy_from_slice(&0xbeefu16.to_le_bytes()),
                I2C_SMBUS_I2C_BLOCK_DATA => {
                    let len = usize::from(data[0]);
                    for (at, byte) in data[1..=len].iter_mut().enumerate() {
                        *byte = at as u8 + 1;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn client_busy(&self, addr: u16) -> bool {
        addr == 0x50
    }
}

/// A program's memory: 64 KiB at 0x10000.
struct Memory(Vec<u8>);

const BASE: u64 = 0x10000;

impl Memory {
    fn new() -> Memory {
        Memory(vec![0; 0x10000])
    }

    fn at(&mut self, address: u64) -> &mut [u8] {
        &mut self.0[(address - BASE) as usize..]
    }

    fn put(&mut self, address: u64, data: &[u8]) {
        self.at(address)[..data.len()].copy_from_slice(data);
    }
}

impl UserMemory for Memory {
    fn read(&mut self, address: u64, buffer: &mut [u8]) -> Result<()> {
        let end = address
            .checked_add(buffer.len() as u64)
            .ok_or(Errno::EFAULT)?;
        if address < BASE || end > BASE + self.0.len() as u64 {
            return Err(Errno::EFAULT);
        }
        buffer.copy_from_slice(&self.at(address)[..buffer.len()]);
        Ok(())
    }

    fn write(&mut self, address: u64, data: &[u8]) -> Result<()> {
        let end = address
            .checked_add(data.len() as u64)
            .ok_or(Errno::EFAULT)?;
        if address < BASE || end > BASE + self.0.len() as u64 {
            return Err(Errno::EFAULT);
        }
        self.put(address, data);
        Ok(())
    }
}

/// A `struct i2c_msg`.
fn msg_struct(addr: u16, flags: u16, len: u16, buf: u64) -> [u8; 16] {
    let mut bytes = [0u8; 16];
    bytes[0..2].copy_from_slice(&addr.to_le_bytes());
    bytes[2..4].copy_from_slice(&flags.to_le_bytes());
    bytes[4..6].copy_from_slice(&len.to_le_bytes());
    bytes[8..16].copy_from_slice(&buf.to_le_bytes());
    bytes
}

/// A `struct i2c_rdwr_ioctl_data` at 0x10000 for `count` messages at
/// 0x10100.
fn rdwr_header(memory: &mut Memory, count: u32) -> u64 {
    let mut header = [0u8; 16];
    header[0..8].copy_from_slice(&0x10100u64.to_le_bytes());
    header[8..12].copy_from_slice(&count.to_le_bytes());
    memory.put(0x10000, &header);
    0x10000
}

/// A `struct i2c_smbus_ioctl_data` at 0x10000 with its data at `data`.
fn smbus_header(memory: &mut Memory, read_write: u8, command: u8, size: u32, data: u64) -> u64 {
    let mut header = [0u8; 16];
    header[0] = read_write;
    header[1] = command;
    header[4..8].copy_from_slice(&size.to_le_bytes());
    header[8..16].copy_from_slice(&data.to_le_bytes());
    memory.put(0x10000, &header);
    0x10000
}

const FUNCS: u32 = I2C_FUNC_I2C | 0x0eff_0000;

#[test]
fn addresses_are_checked_and_busy_ones_need_force() {
    let bus = Bus::new(FUNCS);
    let mut memory = Memory::new();
    let mut client = Client::default();
    let call = |client: &mut Client, memory: &mut Memory, request, argument| {
        ioctl(&bus, client, request, argument, memory)
    };
    let mut call =
        |client: &mut Client, request, argument| call(client, &mut memory, request, argument);
    assert_eq!(call(&mut client, I2C_SLAVE, 0x10), Ok(0));
    assert_eq!(client.addr, 0x10);
    // A driver is bound at 0x50.
    assert_eq!(call(&mut client, I2C_SLAVE, 0x50), Err(Errno::EBUSY));
    assert_eq!(call(&mut client, I2C_SLAVE_FORCE, 0x50), Ok(0));
    assert_eq!(client.addr, 0x50);
    // Ten-bit addresses only in ten-bit mode, and never above 0x3ff.
    assert_eq!(call(&mut client, I2C_SLAVE, 0x2a5), Err(Errno::EINVAL));
    assert_eq!(call(&mut client, I2C_TENBIT, 1), Ok(0));
    assert_eq!(call(&mut client, I2C_SLAVE, 0x2a5), Ok(0));
    assert_eq!(call(&mut client, I2C_SLAVE, 0x400), Err(Errno::EINVAL));
    assert_eq!(client.flags, I2C_M_TEN);
    assert_eq!(call(&mut client, I2C_PEC, 1), Ok(0));
    assert_eq!(client.flags, I2C_M_TEN | I2C_CLIENT_PEC);
    assert_eq!(call(&mut client, I2C_TENBIT, 0), Ok(0));
    assert_eq!(call(&mut client, I2C_PEC, 0), Ok(0));
    assert_eq!(client.flags, 0);

    assert_eq!(call(&mut client, I2C_FUNCS, 0x8), Err(Errno::EFAULT));

    assert_eq!(call(&mut client, I2C_RETRIES, 3), Ok(0));
    assert_eq!(call(&mut client, I2C_TIMEOUT, 100), Ok(0));
    assert_eq!(call(&mut client, I2C_TIMEOUT, 1 << 31), Err(Errno::EINVAL));
    assert_eq!(call(&mut client, 0x0799, 0), Err(Errno::ENOTTY));

    // The functionality, as an unsigned long.
    assert_eq!(
        ioctl(&bus, &mut client, I2C_FUNCS, 0x10008, &mut memory),
        Ok(0)
    );
    assert_eq!(memory.at(0x10008)[..8], u64::from(FUNCS).to_le_bytes());
}

#[test]
fn read_and_write_talk_to_the_files_address() {
    let bus = Bus::new(FUNCS);
    let client = Client {
        addr: 0x10,
        flags: I2C_CLIENT_PEC,
    };
    assert_eq!(write(&bus, client, &[0x20, 7, 8, 9]), Ok(4));
    assert_eq!(write(&bus, client, &[0x20]), Ok(1));
    let mut back = [0u8; 3];
    assert_eq!(read(&bus, client, &mut back), Ok(3));
    assert_eq!(back, [7, 8, 9]);
    // Client flags other than ten-bit stay off the wire.
    assert!(
        bus.log
            .borrow()
            .iter()
            .all(|msg| msg.flags & !I2C_M_RD == 0)
    );
    // A long read is cut to 8192 bytes.
    let mut long = vec![0u8; 10_000];
    assert_eq!(read(&bus, client, &mut long), Ok(MAX_LEN));
    // Nobody there.
    let absent = Client {
        addr: 0x11,
        flags: 0,
    };
    assert_eq!(write(&bus, absent, &[0]), Err(Errno::ENXIO));
    // An adapter that only does SMBus.
    let smbus_only = Bus::new(0x0eff_0000);
    assert_eq!(write(&smbus_only, client, &[0]), Err(Errno::EOPNOTSUPP));
    assert_eq!(read(&smbus_only, client, &mut back), Err(Errno::EOPNOTSUPP));
}

#[test]
fn rdwr_runs_the_programs_messages() {
    let bus = Bus::new(FUNCS);
    let mut memory = Memory::new();
    let mut client = Client::default();
    // Write register 0x30..0x32, then read them back with a repeated
    // start.
    memory.put(0x10200, &[0x30, 0xaa, 0xbb, 0xcc]);
    memory.put(0x10100, &msg_struct(0x10, 0, 4, 0x10200));
    let arg = rdwr_header(&mut memory, 1);
    assert_eq!(ioctl(&bus, &mut client, I2C_RDWR, arg, &mut memory), Ok(1));
    memory.put(0x10200, &[0x30]);
    memory.put(0x10100, &msg_struct(0x10, 0, 1, 0x10200));
    memory.put(0x10110, &msg_struct(0x10, I2C_M_RD, 3, 0x10300));
    let arg = rdwr_header(&mut memory, 2);
    assert_eq!(ioctl(&bus, &mut client, I2C_RDWR, arg, &mut memory), Ok(2));
    assert_eq!(memory.at(0x10300)[..3], [0xaa, 0xbb, 0xcc]);

    // A read whose length the chip gives: the program's first byte is
    // how many follow the length byte at least, and the buffer has room
    // for the longest block.
    memory.put(0x10400, &[1]);
    memory.put(
        0x10100,
        &msg_struct(0x10, I2C_M_RD | I2C_M_RECV_LEN, 33, 0x10400),
    );
    let arg = rdwr_header(&mut memory, 1);
    assert_eq!(ioctl(&bus, &mut client, I2C_RDWR, arg, &mut memory), Ok(1));
    assert_eq!(memory.at(0x10400)[..5], [3, 1, 2, 3, 0]);
    let refused = [
        (I2C_M_RECV_LEN, 33, 1),            // not a read
        (I2C_M_RD | I2C_M_RECV_LEN, 0, 1),  // no room at all
        (I2C_M_RD | I2C_M_RECV_LEN, 33, 0), // no length byte promised
        (I2C_M_RD | I2C_M_RECV_LEN, 33, 2), // too short for 2 + 32
    ];
    for (flags, len, first) in refused {
        memory.put(0x10400, &[first]);
        memory.put(0x10100, &msg_struct(0x10, flags, len, 0x10400));
        let arg = rdwr_header(&mut memory, 1);
        assert_eq!(
            ioctl(&bus, &mut client, I2C_RDWR, arg, &mut memory),
            Err(Errno::EINVAL),
            "{flags:#x} {len} {first}"
        );
    }

    // Counts and lengths out of range, and bad pointers.
    memory.put(0x10100, &msg_struct(0x10, 0, 1, 0x10200));
    for count in [0, I2C_RDWR_IOCTL_MAX_MSGS + 1] {
        let arg = rdwr_header(&mut memory, count);
        assert_eq!(
            ioctl(&bus, &mut client, I2C_RDWR, arg, &mut memory),
            Err(Errno::EINVAL)
        );
    }
    memory.put(0x10100, &msg_struct(0x10, 0, 8193, 0x10200));
    let arg = rdwr_header(&mut memory, 1);
    assert_eq!(
        ioctl(&bus, &mut client, I2C_RDWR, arg, &mut memory),
        Err(Errno::EINVAL)
    );
    memory.put(0x10100, &msg_struct(0x10, 0, 4, 0x20));
    let arg = rdwr_header(&mut memory, 1);
    assert_eq!(
        ioctl(&bus, &mut client, I2C_RDWR, arg, &mut memory),
        Err(Errno::EFAULT)
    );
    assert_eq!(
        ioctl(&bus, &mut client, I2C_RDWR, 0x30, &mut memory),
        Err(Errno::EFAULT)
    );
    // Nothing went out for the refused calls.
    assert_eq!(bus.log.borrow().len(), 4);

    memory.put(0x10100, &msg_struct(0x10, 0, 1, 0x10200));
    let arg = rdwr_header(&mut memory, 1);
    assert_eq!(
        ioctl(
            &Bus::new(0x0eff_0000),
            &mut client,
            I2C_RDWR,
            arg,
            &mut memory
        ),
        Err(Errno::EOPNOTSUPP)
    );
}

#[test]
fn smbus_copies_what_each_size_needs() {
    let bus = Bus::new(FUNCS);
    let mut memory = Memory::new();
    let mut client = Client {
        addr: 0x10,
        flags: I2C_CLIENT_PEC,
    };
    let mut call = |memory: &mut Memory, read_write, command, size, data| {
        let arg = smbus_header(memory, read_write, command, size, data);
        ioctl(&bus, &mut client, I2C_SMBUS, arg, memory)
    };
    // Quick and a byte write need no data, even a null pointer.
    assert_eq!(
        call(&mut memory, I2C_SMBUS_WRITE, 0, I2C_SMBUS_QUICK, 0),
        Ok(0)
    );
    assert_eq!(
        call(&mut memory, I2C_SMBUS_WRITE, 5, I2C_SMBUS_BYTE, 0),
        Ok(0)
    );
    // Everything else does.
    assert_eq!(
        call(&mut memory, I2C_SMBUS_READ, 5, I2C_SMBUS_BYTE_DATA, 0),
        Err(Errno::EINVAL)
    );
    // A byte read writes back one byte, a word read two.
    memory.put(0x10200, &[0xee; 4]);
    assert_eq!(
        call(&mut memory, I2C_SMBUS_READ, 5, I2C_SMBUS_BYTE_DATA, 0x10200),
        Ok(0)
    );
    assert_eq!(memory.at(0x10200)[..4], [0x42, 0xee, 0xee, 0xee]);
    assert_eq!(
        call(&mut memory, I2C_SMBUS_READ, 6, I2C_SMBUS_WORD_DATA, 0x10200),
        Ok(0)
    );
    assert_eq!(memory.at(0x10200)[..4], [0xef, 0xbe, 0xee, 0xee]);
    // An I2C block read reads its length from the program.
    memory.put(0x10300, &[4]);
    assert_eq!(
        call(
            &mut memory,
            I2C_SMBUS_READ,
            7,
            I2C_SMBUS_I2C_BLOCK_DATA,
            0x10300
        ),
        Ok(0)
    );
    assert_eq!(memory.at(0x10300)[..6], [4, 1, 2, 3, 4, 0]);
    // The old size reads 32 bytes whatever the program says.
    memory.put(0x10300, &[4]);
    assert_eq!(
        call(
            &mut memory,
            I2C_SMBUS_READ,
            8,
            I2C_SMBUS_I2C_BLOCK_BROKEN,
            0x10300
        ),
        Ok(0)
    );
    assert_eq!(memory.at(0x10300)[32], 32);
    // Sizes and directions out of range.
    assert_eq!(
        call(&mut memory, I2C_SMBUS_READ, 0, 9, 0x10300),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        call(&mut memory, 2, 0, I2C_SMBUS_BYTE_DATA, 0x10300),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        call(&mut memory, I2C_SMBUS_WRITE, 0, I2C_SMBUS_BYTE_DATA, 0x8),
        Err(Errno::EFAULT)
    );
    let calls = bus.smbus.borrow();
    assert_eq!(
        calls[..2],
        [
            (0x10, I2C_CLIENT_PEC, I2C_SMBUS_WRITE, 0, I2C_SMBUS_QUICK, 0),
            (0x10, I2C_CLIENT_PEC, I2C_SMBUS_WRITE, 5, I2C_SMBUS_BYTE, 0),
        ]
    );
    // What the adapter was given: the program's length for the I2C
    // block, 32 for the old size, which became I2C_SMBUS_I2C_BLOCK_DATA.
    assert_eq!((calls[4].4, calls[4].5), (I2C_SMBUS_I2C_BLOCK_DATA, 4));
    assert_eq!((calls[5].4, calls[5].5), (I2C_SMBUS_I2C_BLOCK_DATA, 32));
    assert_eq!(calls.len(), 6);
}
