// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests of the Qualcomm QUP serial engines on the phone: its I2C
//! buses and its debug UART. They only read from the chips on the buses
//! (a register pointer is written before each read, as every I2C read
//! does): nothing is written to the fuel gauge, the speaker amplifier or
//! the NFC chip. Elsewhere there is no QUP and they say so.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;

use kernel::i2c::{I2C_M_RD, I2cAdapter, I2cMsg};
use kernel::input::{
    self, ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, BUS_RMI, INPUT_PROP_DIRECT,
};
use kernel::platform::BUS;
use kernel::prelude::*;
use kernel::serial::{self, Ktermios, TIOCM_LOOP};
use kestrel_core::sync::SpinLock;

/// The phone's I2C buses with chips the tests read: the fuel gauge's and
/// the touchscreen's.
pub(super) const FUEL_GAUGE_BUS: i32 = 10;
pub(super) const FUEL_GAUGE: u16 = 0x55;
const TOUCH_BUS: i32 = 12;
const TOUCH: u16 = 0x20;

/// How many devices are compatible with `compatible`, and how many of
/// them `driver` drives.
fn bound(compatible: &str, driver: &str) -> (usize, usize) {
    let devices = BUS.devices();
    let matching: Vec<_> = devices
        .iter()
        .filter(|(_, node, _)| {
            node.as_ref()
                .is_some_and(|node| node.node().is_compatible(compatible))
        })
        .collect();
    let driven = matching
        .iter()
        .filter(|(_, _, bound)| *bound == Some(driver))
        .count();
    (matching.len(), driven)
}

/// Whether the device tree has QUP wrappers; prints why not if not.
fn have_qup() -> bool {
    if bound("qcom,geni-se-qup", "geni_se_qup").0 == 0 {
        kestrel_core::kprintln!("        (no QUP here; not exercised)");
        return false;
    }
    true
}

/// Every QUP wrapper, I2C controller and UART the tree enables is bound.
pub fn engines_bind() -> Result<(), String> {
    if !have_qup() {
        return Ok(());
    }
    for (compatible, driver) in [
        ("qcom,geni-se-qup", "geni_se_qup"),
        ("qcom,geni-i2c", "geni_i2c"),
        ("qcom,geni-debug-uart", "qcom_geni_serial"),
        ("qcom,geni-uart", "qcom_geni_serial"),
    ] {
        let (count, driven) = bound(compatible, driver);
        check!(
            driven == count,
            "{driven} of {count} {compatible} devices bound"
        );
    }
    for index in [FUEL_GAUGE_BUS, TOUCH_BUS] {
        check!(I2cAdapter::get(index).is_ok(), "no adapter i2c-{index}");
    }
    Ok(())
}

/// Read `buf.len()` bytes from `addr`'s register `reg`: the register
/// number written, then the bytes read after a repeated start.
pub(super) fn read_registers(
    adapter: &I2cAdapter,
    addr: u16,
    reg: u8,
    buf: &mut [u8],
) -> Result<()> {
    let mut pointer = [reg];
    let mut msgs = [
        I2cMsg::write(addr, 0, &mut pointer),
        I2cMsg::read(addr, I2C_M_RD, buf),
    ];
    adapter.transfer(&mut msgs).map(|_| ())
}

/// The fuel gauge (a TI bq27411, always powered from the battery) gives
/// a plausible voltage and charge through its standard commands, which
/// need no write first.
pub fn fuel_gauge_answers() -> Result<(), String> {
    if !have_qup() {
        return Ok(());
    }
    let adapter = I2cAdapter::get(FUEL_GAUGE_BUS).map_err(|error| format!("{error:?}"))?;
    let mut word = [0u8; 2];
    // Voltage(): millivolts.
    read_registers(&adapter, FUEL_GAUGE, 0x04, &mut word)
        .map_err(|error| format!("Voltage(): {error:?}"))?;
    let millivolts = u16::from_le_bytes(word);
    // StateOfCharge(): percent.
    read_registers(&adapter, FUEL_GAUGE, 0x1c, &mut word)
        .map_err(|error| format!("StateOfCharge(): {error:?}"))?;
    let percent = u16::from_le_bytes(word);
    kestrel_core::kprintln!("        battery: {millivolts} mV, {percent}%");
    check!(
        (2500..=4600).contains(&millivolts),
        "implausible battery voltage {millivolts} mV"
    );
    check!(percent <= 100, "implausible charge {percent}%");
    Ok(())
}

/// The touchscreen (Synaptics RMI4) runs, or says why not: its driver has
/// switched its supplies on, read who it is, and made an input device
/// with a slot for each finger. A phone of another maker's parts may have
/// none.
pub fn touchscreen_runs() -> Result<(), String> {
    if !have_qup() {
        return Ok(());
    }
    let client = kernel::i2c::BUS
        .devices()
        .into_iter()
        .find(|(name, _, _)| name.to_bytes() == b"12-0020");
    let Some((_, _, driver)) = client else {
        kestrel_core::kprintln!("        (the device tree has no touchscreen; not exercised)");
        return Ok(());
    };
    if driver != Some("rmi4_i2c") {
        touchscreen_answers_or_is_off()?;
        return Err(format!("its driver is not bound ({driver:?})"));
    }
    let device = input::devices()
        .into_iter()
        .find(|device| device.id().bustype == BUS_RMI)
        .ok_or("the driver has no input device")?;
    let axis = |code| {
        device
            .abs_info(code)
            .ok_or_else(|| format!("no axis {code:#x}"))
    };
    let (x, y) = (axis(ABS_MT_POSITION_X)?, axis(ABS_MT_POSITION_Y)?);
    let slots = axis(ABS_MT_SLOT)?.maximum + 1;
    kestrel_core::kprintln!(
        "        {:?}: {} x {} units ({} and {} a millimetre), {slots} fingers",
        device.name(),
        x.maximum + 1,
        y.maximum + 1,
        x.resolution,
        y.resolution
    );
    check!(
        x.maximum > 0 && y.maximum > 0,
        "a sensor without a size: {} x {}",
        x.maximum,
        y.maximum
    );
    check!(slots > 1, "only {slots} finger");
    check!(
        device.properties().test(INPUT_PROP_DIRECT),
        "not a direct device"
    );
    Ok(())
}

/// Ask a touchscreen controller without a driver for its functions, which
/// it lists in its page description table, from 0xe9 down, six bytes an
/// entry with the function's number last. If its supplies are off it does
/// not answer. Its 1.8 V supply, switched by GPIO 88, also feeds the bus's
/// pull-ups: with it off, the lines stay low, the controller cannot even
/// send the address and the transfer times out (as in Linux). So a timeout
/// passes only if the supply is off and a bus line is low; the bus
/// otherwise has to say that the address is not acknowledged.
fn touchscreen_answers_or_is_off() -> Result<(), String> {
    let adapter = I2cAdapter::get(TOUCH_BUS).map_err(|error| format!("{error:?}"))?;
    let mut functions = Vec::new();
    let mut address = 0xe9u8;
    while address >= 6 {
        let mut entry = [0u8; 6];
        match read_registers(&adapter, TOUCH, address, &mut entry) {
            Ok(()) => {}
            Err(error) if error == ENXIO && functions.is_empty() => {
                kestrel_core::kprintln!("        touchscreen: no answer (its supplies are off)");
                return Ok(());
            }
            Err(error) if error == ETIMEDOUT && functions.is_empty() => {
                return touch_bus_unpowered();
            }
            Err(error) => return Err(format!("reading the PDT at {address:#x}: {error:?}")),
        }
        let function = entry[5];
        if function == 0 || function == 0xff {
            break;
        }
        functions.push(function);
        address -= 6;
    }
    kestrel_core::kprintln!("        touchscreen: RMI4 functions {functions:02x?}");
    // F01, device control, is in every RMI4 device.
    check!(
        functions.contains(&0x01),
        "no F01 among the functions {:02x?}",
        functions
    );
    Ok(())
}

/// The TLMM lines of the touchscreen's bus and supply.
const TOUCH_SDA: u32 = 49;
const TOUCH_SCL: u32 = 50;
const TOUCH_1P8_ENABLE: u32 = 88;

/// After a timeout on the touchscreen's bus: its levels, read without
/// taking the pins from the I2C engine, show the supply off and a line
/// held low.
fn touch_bus_unpowered() -> Result<(), String> {
    let tlmm = BUS
        .devices()
        .into_iter()
        .find(|(_, _, bound)| *bound == Some("sdm845-pinctrl"))
        .and_then(|(_, node, _)| node)
        .and_then(|node| kernel::gpio::gpio_device_find_by_fwnode(&node))
        .ok_or("timed out, and the TLMM has no GPIO chip to say why")?;
    let level = |line| {
        tlmm.get_raw_value(line)
            .map_err(|error| format!("reading GPIO {line}: {error:?}"))
    };
    let (supply, sda, scl) = (
        level(TOUCH_1P8_ENABLE)?,
        level(TOUCH_SDA)?,
        level(TOUCH_SCL)?,
    );
    kestrel_core::kprintln!(
        "        touchscreen: timed out; 1.8 V enable {}, SDA {}, SCL {}",
        supply as u8,
        sda as u8,
        scl as u8
    );
    check!(!supply, "timed out with the touchscreen's supply on");
    check!(!sda || !scl, "timed out with both bus lines high");
    kestrel_core::kprintln!("        touchscreen: its supply is off and holds the bus low");
    Ok(())
}

/// The performance state the debug UART's power domain (CX) runs at, by
/// the votes of its devices.
fn debug_uart_rail_level() -> Option<u32> {
    let node = kernel::platform::BUS
        .devices()
        .into_iter()
        .filter_map(|(_, node, _)| node)
        .find(|node| node.node().is_compatible("qcom,geni-debug-uart"))?;
    let domain = kernel::pm_domain::of_get(&node, 0).ok()?;
    Some(domain.performance_state())
}

/// The debug UART (UART 9, `ttyMSM0`) in internal loopback receives what
/// it sends, at 115200 baud through its FIFOs. Its pins are test points
/// on the board. Its clock rate needs a level of the CX rail
/// (`required-opps`), which it votes for while it is open.
pub fn debug_uart_loops_back() -> Result<(), String> {
    if !have_qup() {
        return Ok(());
    }
    let port = serial::ports()
        .into_iter()
        .find(|port| port.name() == "ttyMSM0")
        .ok_or("no ttyMSM0")?;
    let received = Arc::new(SpinLock::new(Vec::new()));
    let sink = received.clone();
    port.open(Arc::new(move |bytes: &[u8]| {
        sink.lock().extend_from_slice(bytes)
    }))
    .map_err(|error| format!("open: {error:?}"))?;
    let result = (|| {
        port.tiocmset(TIOCM_LOOP, 0)
            .map_err(|error| format!("TIOCM_LOOP: {error:?}"))?;
        // The loopback takes effect with new settings, as in Linux.
        let settings = Ktermios {
            c_cflag: (serial::CS8 | serial::CREAD | serial::CLOCAL) | serial::BOTHER,
            c_ispeed: 115_200,
            c_ospeed: 115_200,
            ..Ktermios::default()
        };
        port.set_termios(settings)
            .map_err(|error| format!("settings: {error:?}"))?;
        if let Some(level) = debug_uart_rail_level() {
            kestrel_core::kprintln!("        CX level while the port is open: {level}");
            check!(level > 0, "the open port votes for no CX level");
        }
        // Until the loopback is on, the receiver hears its pin, which
        // nothing drives on the phone: noise may come in as a byte (seen
        // once the CPUs ran slower under cpufreq, which widens that
        // window). Let what is under way arrive, over 20 characters'
        // time, and leave it out.
        kestrel_sched::sleep(Duration::from_millis(2));
        received.lock().clear();
        // More than the FIFO's 64 bytes.
        let message: Vec<u8> = (0..100u8).map(|i| b'!' + i % 90).collect();
        let written = port
            .write(&message)
            .map_err(|error| format!("write: {error:?}"))?;
        check!(written == message.len(), "wrote {written} bytes");
        // 100 bytes take under 9 ms at 115200 baud.
        for _ in 0..500 {
            if received.lock().len() >= message.len() {
                break;
            }
            kestrel_sched::sleep(Duration::from_millis(1));
        }
        let got = received.lock().clone();
        check!(
            got == message,
            "received {} bytes back: {:?}",
            got.len(),
            String::from_utf8_lossy(&got)
        );
        Ok(())
    })();
    port.close();
    if let Some(level) = debug_uart_rail_level() {
        kestrel_core::kprintln!("        CX level after it closed: {level}");
    }
    result
}
