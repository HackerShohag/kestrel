// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the SMBus chip emulator: its parameters are read as
//! Linux reads a module's, and its chips answer SMBus transactions as
//! Linux's i2c-stub does (registers, the pointer, blocks, banks).

use kernel::i2c::{
    I2C_FUNC_SMBUS_BLOCK_DATA, I2C_SMBUS_BLOCK_DATA, I2C_SMBUS_BYTE, I2C_SMBUS_BYTE_DATA,
    I2C_SMBUS_I2C_BLOCK_DATA, I2C_SMBUS_PROC_CALL, I2C_SMBUS_QUICK, I2C_SMBUS_READ,
    I2C_SMBUS_WORD_DATA, I2C_SMBUS_WRITE, I2cAdapter, I2cSmbusData,
};
use kernel::prelude::*;

use crate::i2c_stub::{self, I2cStub, Params, STUB_FUNC_ALL, STUB_FUNC_DEFAULT};

fn options<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<&'a str> {
    move |name| {
        pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value)
    }
}

fn stub(chips: &[u16]) -> I2cStub {
    I2cStub::new(&Params {
        chip_addr: chips.to_vec(),
        ..Params::default()
    })
    .unwrap()
}

/// One transaction, `data` given and returned.
fn smbus(
    adapter: &I2cAdapter,
    addr: u16,
    read_write: u8,
    command: u8,
    size: u32,
    mut data: I2cSmbusData,
) -> Result<I2cSmbusData> {
    adapter
        .smbus_xfer(addr, 0, read_write, command, size, &mut data)
        .map(|()| data)
}

fn write_byte_data(adapter: &I2cAdapter, addr: u16, command: u8, byte: u8) {
    let mut data = I2cSmbusData::default();
    data.set_byte(byte);
    smbus(
        adapter,
        addr,
        I2C_SMBUS_WRITE,
        command,
        I2C_SMBUS_BYTE_DATA,
        data,
    )
    .unwrap();
}

fn read_byte_data(adapter: &I2cAdapter, addr: u16, command: u8) -> u8 {
    let data = I2cSmbusData::default();
    smbus(
        adapter,
        addr,
        I2C_SMBUS_READ,
        command,
        I2C_SMBUS_BYTE_DATA,
        data,
    )
    .unwrap()
    .byte()
}

fn read_byte(adapter: &I2cAdapter, addr: u16) -> u8 {
    let data = I2cSmbusData::default();
    smbus(adapter, addr, I2C_SMBUS_READ, 0, I2C_SMBUS_BYTE, data)
        .unwrap()
        .byte()
}

fn block(bytes: &[u8]) -> I2cSmbusData {
    let mut data = I2cSmbusData::default();
    data.block[0] = bytes.len() as u8;
    data.block[1..=bytes.len()].copy_from_slice(bytes);
    data
}

#[test]
fn parameters_are_read_as_linux_reads_a_modules() {
    let none = Params::from_options(options(&[])).unwrap();
    assert_eq!(none, Params::default());
    assert_eq!(none.functionality, u64::from(STUB_FUNC_DEFAULT));

    let params = Params::from_options(options(&[
        ("chip_addr", "0x50,81,0122\n"),
        ("functionality", "0xffffffff"),
        ("bank_mask", "0x30"),
        ("bank_end", "+31"),
    ]))
    .unwrap();
    assert_eq!(params.chip_addr, [0x50, 81, 0o122]);
    assert_eq!(params.functionality, 0xffff_ffff);
    assert_eq!(params.bank_mask, [0x30]);
    assert_eq!(params.bank_end, [31]);
    assert!(params.bank_reg.is_empty() && params.bank_start.is_empty());

    for (name, value, error) in [
        ("chip_addr", "0x50,,0x51", EINVAL),
        ("chip_addr", "0x", EINVAL),
        ("chip_addr", "08", EINVAL),
        ("chip_addr", "0x10000", ERANGE),
        ("chip_addr", "1,2,3,4,5,6,7,8,9,10,11", EINVAL),
        ("bank_reg", "256", ERANGE),
        ("functionality", "-1", EINVAL),
        ("functionality", "0x1ffffffffffffffff", ERANGE),
    ] {
        assert_eq!(
            Params::from_options(options(&[(name, value)])),
            Err(error),
            "{name}={value}"
        );
    }
}

#[test]
fn chips_must_be_named_and_at_seven_bit_addresses() {
    for (chips, error) in [
        (&[][..], ENODEV),
        (&[0, 0x50][..], ENODEV),
        (&[0x02][..], EINVAL),
        (&[0x50, 0x78][..], EINVAL),
    ] {
        let params = Params {
            chip_addr: chips.to_vec(),
            ..Params::default()
        };
        assert_eq!(I2cStub::new(&params).err(), Some(error), "{chips:x?}");
    }
    // A bank that ends before it starts.
    let params = Params {
        chip_addr: [0x50].to_vec(),
        bank_mask: [1].to_vec(),
        bank_start: [0x20].to_vec(),
        bank_end: [0x1f].to_vec(),
        ..Params::default()
    };
    assert_eq!(I2cStub::new(&params).err(), Some(EINVAL));
}

#[test]
fn the_chips_keep_bytes_and_words() {
    let stub = stub(&[0x50, 0x51]);
    let adapter = stub.adapter();
    assert_eq!(adapter.name(), c"SMBus stub driver");
    assert_eq!(adapter.functionality(), STUB_FUNC_DEFAULT);

    // Quick answers at a chip, and nowhere else.
    let quick = I2cSmbusData::default();
    assert!(smbus(&adapter, 0x50, I2C_SMBUS_WRITE, 0, I2C_SMBUS_QUICK, quick).is_ok());
    assert_eq!(
        smbus(&adapter, 0x52, I2C_SMBUS_WRITE, 0, I2C_SMBUS_QUICK, quick),
        Err(ENODEV)
    );

    // A byte write keeps the high half of the word; the chips are apart.
    let mut word = I2cSmbusData::default();
    word.set_word(0xbeef);
    smbus(
        &adapter,
        0x50,
        I2C_SMBUS_WRITE,
        0x10,
        I2C_SMBUS_WORD_DATA,
        word,
    )
    .unwrap();
    write_byte_data(&adapter, 0x50, 0x10, 0x42);
    let read = smbus(
        &adapter,
        0x50,
        I2C_SMBUS_READ,
        0x10,
        I2C_SMBUS_WORD_DATA,
        I2cSmbusData::default(),
    )
    .unwrap();
    assert_eq!(read.word(), 0xbe42);
    assert_eq!(read_byte_data(&adapter, 0x50, 0x10), 0x42);
    assert_eq!(read_byte_data(&adapter, 0x51, 0x10), 0);

    // Byte data moves the pointer past the register; a byte read reads on
    // from it, a byte write sets it, and it wraps.
    write_byte_data(&adapter, 0x50, 0x11, 0x43);
    read_byte_data(&adapter, 0x50, 0x0f);
    assert_eq!(read_byte(&adapter, 0x50), 0x42);
    assert_eq!(read_byte(&adapter, 0x50), 0x43);
    let set = I2cSmbusData::default();
    smbus(&adapter, 0x50, I2C_SMBUS_WRITE, 0x10, I2C_SMBUS_BYTE, set).unwrap();
    assert_eq!(read_byte(&adapter, 0x50), 0x42);
    write_byte_data(&adapter, 0x50, 0x00, 0x77);
    write_byte_data(&adapter, 0x50, 0xff, 0x99);
    assert_eq!(read_byte(&adapter, 0x50), 0x77);
    smbus(&adapter, 0x50, I2C_SMBUS_WRITE, 0xff, I2C_SMBUS_BYTE, set).unwrap();
    assert_eq!(read_byte(&adapter, 0x50), 0x99);
    assert_eq!(read_byte(&adapter, 0x50), 0x77);

    // What it does not emulate, and I2C messages, it refuses.
    assert_eq!(
        smbus(
            &adapter,
            0x50,
            I2C_SMBUS_WRITE,
            0,
            I2C_SMBUS_PROC_CALL,
            I2cSmbusData::default()
        ),
        Err(EOPNOTSUPP)
    );
    let mut byte = [0u8; 1];
    assert_eq!(adapter.master_recv(0x50, 0, &mut byte), Err(EOPNOTSUPP));
}

#[test]
fn i2c_blocks_are_bytes_and_stop_at_the_last_register() {
    let stub = stub(&[0x50]);
    let adapter = stub.adapter();
    let written = smbus(
        &adapter,
        0x50,
        I2C_SMBUS_WRITE,
        0xfd,
        I2C_SMBUS_I2C_BLOCK_DATA,
        block(&[1, 2, 3, 4, 5]),
    )
    .unwrap();
    // Cut at the end of the registers.
    assert_eq!(written.block[0], 3);
    assert_eq!(read_byte_data(&adapter, 0x50, 0xff), 3);
    let mut ask = I2cSmbusData::default();
    ask.block[0] = 4;
    let read = smbus(
        &adapter,
        0x50,
        I2C_SMBUS_READ,
        0xfc,
        I2C_SMBUS_I2C_BLOCK_DATA,
        ask,
    )
    .unwrap();
    assert_eq!(read.block[..5], [4, 0, 1, 2, 3]);
    for len in [0, 33] {
        let mut ask = I2cSmbusData::default();
        ask.block[0] = len;
        assert_eq!(
            smbus(
                &adapter,
                0x50,
                I2C_SMBUS_READ,
                0,
                I2C_SMBUS_I2C_BLOCK_DATA,
                ask
            ),
            Err(EINVAL)
        );
    }
}

#[test]
fn smbus_blocks_are_read_back_at_their_largest() {
    let stub = I2cStub::new(&Params {
        chip_addr: [0x50].to_vec(),
        functionality: u64::MAX,
        ..Params::default()
    })
    .unwrap();
    let adapter = stub.adapter();
    assert_eq!(adapter.functionality(), STUB_FUNC_ALL);
    assert_ne!(adapter.functionality() & I2C_FUNC_SMBUS_BLOCK_DATA, 0);
    let empty = I2cSmbusData::default();
    // Read before any write.
    assert_eq!(
        smbus(
            &adapter,
            0x50,
            I2C_SMBUS_READ,
            0x20,
            I2C_SMBUS_BLOCK_DATA,
            empty
        ),
        Err(EOPNOTSUPP)
    );
    let long = block(&[9, 8, 7, 6]);
    smbus(
        &adapter,
        0x50,
        I2C_SMBUS_WRITE,
        0x20,
        I2C_SMBUS_BLOCK_DATA,
        long,
    )
    .unwrap();
    let short = block(&[5, 4]);
    smbus(
        &adapter,
        0x50,
        I2C_SMBUS_WRITE,
        0x20,
        I2C_SMBUS_BLOCK_DATA,
        short,
    )
    .unwrap();
    // The largest write sets the length; the shorter one overwrote its part.
    let read = smbus(
        &adapter,
        0x50,
        I2C_SMBUS_READ,
        0x20,
        I2C_SMBUS_BLOCK_DATA,
        empty,
    )
    .unwrap();
    assert_eq!(read.block[..5], [4, 5, 4, 7, 6]);
    // The register holds the first byte and the length.
    assert_eq!(
        smbus(
            &adapter,
            0x50,
            I2C_SMBUS_READ,
            0x20,
            I2C_SMBUS_WORD_DATA,
            empty
        )
        .unwrap()
        .word(),
        0x0504
    );
    for bad in [I2cSmbusData::default(), {
        let mut data = I2cSmbusData::default();
        data.block[0] = 33;
        data
    }] {
        assert_eq!(
            smbus(
                &adapter,
                0x50,
                I2C_SMBUS_WRITE,
                0x21,
                I2C_SMBUS_BLOCK_DATA,
                bad
            ),
            Err(EINVAL)
        );
    }
}

#[test]
fn a_bank_register_switches_banked_registers() {
    // Bits 5:4 of register 0x4e select one of three banks over 0x10-0x1f.
    let stub = I2cStub::new(&Params {
        chip_addr: [0x2e].to_vec(),
        bank_reg: [0x4e].to_vec(),
        bank_mask: [0x30].to_vec(),
        bank_start: [0x10].to_vec(),
        bank_end: [0x1f].to_vec(),
        ..Params::default()
    })
    .unwrap();
    let adapter = stub.adapter();
    for bank in 0..4u8 {
        write_byte_data(&adapter, 0x2e, 0x4e, bank << 4 | 0x0c);
        write_byte_data(&adapter, 0x2e, 0x10, 0xa0 + bank);
        write_byte_data(&adapter, 0x2e, 0x1f, 0xb0 + bank);
        write_byte_data(&adapter, 0x2e, 0x20, 0xc0 + bank);
    }
    for bank in 0..4u8 {
        write_byte_data(&adapter, 0x2e, 0x4e, bank << 4);
        assert_eq!(read_byte_data(&adapter, 0x2e, 0x10), 0xa0 + bank);
        assert_eq!(read_byte_data(&adapter, 0x2e, 0x1f), 0xb0 + bank);
        // Outside the banked range, one register for all banks.
        assert_eq!(read_byte_data(&adapter, 0x2e, 0x20), 0xc3);
    }
}

#[test]
fn loading_takes_the_command_line_and_goes_once() {
    // Without a chip, nothing to load.
    assert_eq!(i2c_stub::load(options(&[("functionality", "1")])), Ok(None));
    let nr = i2c_stub::load(options(&[("chip_addr", "0x50")]))
        .unwrap()
        .unwrap();
    let adapter = I2cAdapter::get(nr).unwrap();
    assert_eq!(read_byte_data(&adapter, 0x50, 0), 0);
    assert_eq!(
        i2c_stub::load(options(&[("chip_addr", "0x51")])),
        Err(EBUSY)
    );
    i2c_stub::unload();
    // Gone (its number may be another test's adapter by now).
    let byte = I2cSmbusData::default();
    assert_eq!(
        smbus(&adapter, 0x50, I2C_SMBUS_READ, 0, I2C_SMBUS_BYTE_DATA, byte),
        Err(ENODEV)
    );
    assert_eq!(
        i2c_stub::load(options(&[("chip_addr", "0x2")])),
        Err(EINVAL)
    );
    i2c_stub::unload();
}
