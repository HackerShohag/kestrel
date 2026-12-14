// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of `/dev/i2c-N` on any machine: Linux's i2c-stub emulates a
//! chip, and BusyBox's i2c tools, unmodified, write, read, dump and
//! detect it through the character device.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::fmt::Write;

use kestrel_i2c::i2c_stub::{I2cStub, Params};
use kestrel_linux::file::MemoryDevice;
use kestrel_linux::process::Exit;

use super::busybox;

/// Where the stub's chip answers.
const CHIP: u16 = 0x50;

pub fn the_tools_talk_to_the_stub() -> Result<(), String> {
    let stub = I2cStub::new(&Params {
        chip_addr: [CHIP].to_vec(),
        ..Params::default()
    })
    .map_err(|error| format!("loading the stub: {error:?}"))?;
    let nr = stub.adapter().index();
    crate::rootfs::add_device_node(
        &format!("i2c-{nr}"),
        (kestrel_linux::i2cdev::I2C_MAJOR, nr as u32),
    );
    kestrel_linux::i2cdev::add_class_device(nr);
    let result = run_the_tools(nr);
    kestrel_linux::i2cdev::remove_class_device(nr);
    drop(stub);
    result
}

/// BusyBox's tools on the stub's adapter, number `nr`.
fn run_the_tools(nr: i32) -> Result<(), String> {
    if !busybox::present() {
        return Ok(());
    }

    // The adapter listed; a byte, a word and an I2C block written and read
    // back; the words dumped; the chip found among its neighbours; and I2C
    // messages, which the stub does not do, refused.
    let script = format!(
        "i2cdetect -l | grep '^i2c-{nr}\t' && \
         i2cset -y {nr} 0x50 0x10 0x42 && i2cget -y {nr} 0x50 0x10 && \
         i2cset -y {nr} 0x50 0x20 0xbeef w && i2cget -y {nr} 0x50 0x20 w && \
         i2cset -y {nr} 0x50 0x30 1 2 3 i && i2cdump -y -r 0x20-0x32 {nr} 0x50 w && \
         i2cdetect -y {nr} 0x4f 0x51 && \
         {{ i2ctransfer -y {nr} r1@0x50 || echo refused; }}"
    );
    let arguments: [&[u8]; 3] = [b"sh", b"-c", script.as_bytes()];
    let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
    let expected = expected_output(nr);
    if exit != Exit::Code(0) || text != expected {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(format!("the i2c script ended with {exit:?}"));
    }
    Ok(())
}

/// What the script prints, as BusyBox's tools format it.
fn expected_output(nr: i32) -> String {
    // i2cdetect -l: the stub speaks SMBus only.
    let mut text = format!(
        "i2c-{nr}\t{:<10}\t{:<32}\tSMBus adapter\n",
        "smbus", "SMBus stub driver"
    );
    text.push_str("0x42\n0xbeef\n");
    // i2cdump's words from 0x20 to 0x32, eight to a row.
    text.push_str("     0,8  1,9  2,a  3,b  4,c  5,d  6,e  7,f\n");
    for row in (0x20..=0x30).step_by(8) {
        let _ = write!(text, "{row:02x}: ");
        for register in row..row + 8 {
            let word: u16 = match register {
                0x20 => 0xbeef,
                0x30..=0x32 => register - 0x2f,
                _ => 0,
            };
            if register > 0x32 {
                text.push_str("     ");
            } else {
                let _ = write!(text, "{word:04x} ");
            }
        }
        text.push('\n');
    }
    // i2cdetect: only 0x4f to 0x51 probed, and only 0x50 answers.
    text.push_str("     0  1  2  3  4  5  6  7  8  9  a  b  c  d  e  f\n");
    for row in (0..128u16).step_by(16) {
        let _ = write!(text, "{row:02x}: ");
        for address in row..row + 16 {
            match address {
                CHIP => {
                    let _ = write!(text, "{address:02x} ");
                }
                0x4f..=0x51 => text.push_str("-- "),
                _ => text.push_str("   "),
            }
        }
        text.push('\n');
    }
    text.push_str("i2ctransfer: adapter does not support I2C transfers\nrefused\n");
    text
}
