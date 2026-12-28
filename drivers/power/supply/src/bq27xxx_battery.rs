// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 Rodolfo Giometti <giometti@linux.it>
// Copyright (C) 2008 Eurotech S.p.A. <info@eurotech.it>
// Copyright (C) 2010-2011 Lars-Peter Clausen <lars@metafoo.de>
// Copyright (C) 2011 Pali Rohár <pali@kernel.org>
// Copyright (C) 2015 Texas Instruments Incorporated - https://www.ti.com/
// Copyright (C) 2017 Liam Breck <kernel@networkimprov.net>

// Translated from Linux 7.3.5's drivers/power/supply/bq27xxx_battery.c and
// bq27xxx_battery_i2c.c (GPL-2.0), onto kestrel-rfl.

//! Texas Instruments' BQ27xxx fuel gauges: chips next to a battery that
//! measure its voltage, current and temperature and keep count of its
//! charge.
//!
//! Only the gauges with the BQ27421's registers are here (BQ27411, 27421,
//! 27425, 27441 and 27621).
//!
//! Differences from Linux:
//!
//! - Nothing is ever written to the gauge. Linux copies the device tree's
//!   `monitored-battery` (capacity, energy, lowest voltage) into the
//!   gauge's data memory if they differ, which for that has to be
//!   unsealed, put into its configuration mode and reset. The OnePlus 6's
//!   tree gives a lowest voltage, so Linux does that there; Kestrel leaves
//!   the gauge as the phone's maker set it up.
//! - The gauge is not polled, as nobody is told of changes yet: it is
//!   asked when a program reads a property, and its flags and charge at
//!   most every 5 s, as in Linux. For the same reason a gauge's interrupt
//!   is not used.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;

use kernel::device::Core;
use kernel::i2c::{self, I2cClient};
use kernel::ida::Ida;
use kernel::of;
use kernel::power_supply::{
    self, CapacityLevel, Health, PowerSupplyOps, Property, Status, Technology, Type, Value,
};
use kernel::prelude::*;
use kernel::sync::Mutex;
use kernel::sync::aref::ARef;
use kernel::time::{Delta, Instant, Monotonic, delay};

// The standard commands of the BQ27421, `bq27421_regs`.
const REG_TEMP: u8 = 0x02;
const REG_VOLT: u8 = 0x04;
const REG_FLAGS: u8 = 0x06;
/// Nominal available capacity.
const REG_NAC: u8 = 0x08;
/// Full charge capacity.
const REG_FCC: u8 = 0x0e;
/// Average current.
const REG_AI: u8 = 0x10;
/// State of charge.
const REG_SOC: u8 = 0x1c;
/// Design capacity.
const REG_DCAP: u8 = 0x3c;

/// State-of-Charge threshold final.
const FLAG_SOCF: u16 = 1 << 1;
/// State-of-Charge threshold 1.
const FLAG_SOC1: u16 = 1 << 2;
/// Fully charged.
const FLAG_FC: u16 = 1 << 9;
/// Under temperature.
const FLAG_UT: u16 = 1 << 14;
/// Over temperature.
const FLAG_OT: u16 = 1 << 15;

/// How long the flags and the charge last read are good for.
const CACHE_TIME: Delta = Delta::from_secs(5);

/// The gauge's registers. There is no way to write them: a wrong value
/// spoils what the gauge knows about its battery.
struct Gauge(ARef<I2cClient>);

impl Gauge {
    /// `bq27xxx_battery_i2c_read`.
    fn read(&self, register: u8) -> Result<u16> {
        let mut retry = 0;
        loop {
            match self.0.smbus_read_word_data(register) {
                Err(error) if error == EBUSY && retry < 2 => {
                    retry += 1;
                    delay::msleep(10);
                }
                result => return result,
            }
        }
    }
}

/// What is not asked for each time, `struct bq27xxx_reg_cache`.
#[derive(Clone, Copy)]
struct Cache {
    flags: Result<u16>,
    capacity: Result<u16>,
    read_at: Instant<Monotonic>,
}

/// A gauge, `struct bq27xxx_device_info`.
struct Battery {
    gauge: Gauge,
    cache: Mutex<Option<Cache>>,
}

impl Battery {
    /// The flags and the charge, read again if they are old.
    fn cached(&self) -> Cache {
        let mut cache = self.cache.lock();
        match *cache {
            Some(cache) if cache.read_at.elapsed() <= CACHE_TIME => cache,
            _ => {
                let flags = self.gauge.read(REG_FLAGS);
                let new = Cache {
                    flags,
                    capacity: flags.and_then(|_| self.gauge.read(REG_SOC)),
                    read_at: Instant::now(),
                };
                *cache = Some(new);
                new
            }
        }
    }

    /// The average current in µA, negative while the battery empties.
    fn current(&self) -> Result<i32> {
        Ok(i32::from(self.gauge.read(REG_AI)? as i16) * 1000)
    }

    /// `bq27xxx_battery_current_and_status`.
    fn status(&self) -> Result<Status> {
        let current = self.current()?;
        let flags = self.gauge.read(REG_FLAGS)?;
        Ok(if flags & FLAG_FC != 0 {
            Status::Full
        } else if current > 0 {
            Status::Charging
        } else if current < 0 {
            Status::Discharging
        } else {
            Status::NotCharging
        })
    }

    /// A charge in µAh, `bq27xxx_battery_read_charge`.
    fn charge(&self, register: u8) -> Result<Value> {
        Ok(Value::Int(i32::from(self.gauge.read(register)?) * 1000))
    }
}

/// `bq27xxx_battery_read_health`.
fn health(flags: u16) -> Health {
    if flags & FLAG_OT != 0 {
        Health::Overheat
    } else if flags & FLAG_UT != 0 {
        Health::Cold
    } else if flags & (FLAG_SOC1 | FLAG_SOCF) != 0 {
        Health::Dead
    } else {
        Health::Good
    }
}

/// `bq27xxx_battery_capacity_level`.
fn capacity_level(flags: u16) -> CapacityLevel {
    if flags & FLAG_FC != 0 {
        CapacityLevel::Full
    } else if flags & FLAG_SOCF != 0 {
        CapacityLevel::Critical
    } else if flags & FLAG_SOC1 != 0 {
        CapacityLevel::Low
    } else {
        CapacityLevel::Normal
    }
}

impl PowerSupplyOps for Battery {
    fn supply_type(&self) -> Type {
        Type::Battery
    }

    /// `bq27421_props`, and the health, which Linux leaves out for these
    /// gauges although it reads it from the same flags.
    fn properties(&self) -> &'static [Property] {
        &[
            Property::Status,
            Property::Present,
            Property::VoltageNow,
            Property::CurrentNow,
            Property::Capacity,
            Property::CapacityLevel,
            Property::Temp,
            Property::Technology,
            Property::ChargeFull,
            Property::ChargeNow,
            Property::ChargeFullDesign,
            Property::Health,
            Property::Manufacturer,
        ]
    }

    /// `bq27xxx_battery_get_property`.
    fn get_property(&self, property: Property) -> Result<Value> {
        let cache = self.cached();
        if property == Property::Present {
            return Ok(Value::Int(i32::from(cache.flags.is_ok())));
        }
        let flags = cache.flags?;
        match property {
            Property::Status => self.status().map(Value::Status),
            // The gauge has millivolts.
            Property::VoltageNow => Ok(Value::Int(i32::from(self.gauge.read(REG_VOLT)?) * 1000)),
            Property::CurrentNow => self.current().map(Value::Int),
            Property::Capacity => Ok(Value::Int(i32::from(cache.capacity?))),
            Property::CapacityLevel => Ok(Value::CapacityLevel(capacity_level(flags))),
            // Tenths of a kelvin to tenths of a degree Celsius.
            Property::Temp => Ok(Value::Int(i32::from(self.gauge.read(REG_TEMP)?) - 2731)),
            Property::Technology => Ok(Value::Technology(Technology::LiIon)),
            Property::ChargeFull => self.charge(REG_FCC),
            Property::ChargeNow => self.charge(REG_NAC),
            Property::ChargeFullDesign => self.charge(REG_DCAP),
            Property::Health => Ok(Value::Health(health(flags))),
            Property::Manufacturer => Ok(Value::Text("Texas Instruments")),
            _ => Err(EINVAL),
        }
    }
}

/// The numbers in the supplies' names, `battery_id`.
static BATTERY_ID: Ida = Ida::new();

struct Number(u32);

impl Drop for Number {
    fn drop(&mut self) {
        BATTERY_ID.free(self.0);
    }
}

/// What the driver keeps while it is bound: the supply goes before its
/// number.
struct Bq27xxx {
    _supply: power_supply::Registration,
    _number: Number,
}

/// `bq27xxx_battery_i2c_probe`.
fn probe(client: &I2cClient<Core<'_>>, chip: &'static str) -> Result<Bq27xxx> {
    let number = Number(BATTERY_ID.alloc()?);
    let name: String = format!("{chip}-{}", number.0);
    let battery = Arc::new(Battery {
        gauge: Gauge(ARef::from(&**client)),
        cache: Mutex::__new(None),
    });
    let supply = power_supply::Registration::register(&name, battery.clone())?;
    if let Err(error) = battery.cached().flags {
        dev_warn!(client.as_ref(), "the gauge does not answer: {:?}\n", error);
    }
    Ok(Bq27xxx {
        _supply: supply,
        _number: number,
    })
}

kernel::of_device_table!(
    BQ27XXX_OF_MATCH,
    &'static str,
    [
        (of::DeviceId::new(c"ti,bq27411"), "bq27411"),
        (of::DeviceId::new(c"ti,bq27421"), "bq27421"),
        (of::DeviceId::new(c"ti,bq27425"), "bq27425"),
        (of::DeviceId::new(c"ti,bq27441"), "bq27441"),
        (of::DeviceId::new(c"ti,bq27621"), "bq27621"),
    ]
);
kernel::i2c_device_table!(
    BQ27XXX_ID,
    &'static str,
    [
        (i2c::DeviceId::new(c"bq27411"), "bq27411"),
        (i2c::DeviceId::new(c"bq27421"), "bq27421"),
        (i2c::DeviceId::new(c"bq27425"), "bq27425"),
        (i2c::DeviceId::new(c"bq27441"), "bq27441"),
        (i2c::DeviceId::new(c"bq27621"), "bq27621"),
    ]
);

struct Bq27xxxDriver;

impl i2c::Driver for Bq27xxxDriver {
    type IdInfo = &'static str;
    type Data<'bound> = Bq27xxx;
    const OF_ID_TABLE: Option<of::IdTable<&'static str>> = Some(&BQ27XXX_OF_MATCH);
    const I2C_ID_TABLE: Option<i2c::IdTable<&'static str>> = Some(&BQ27XXX_ID);

    fn probe<'bound>(
        client: &'bound I2cClient<Core<'_>>,
        chip: Option<&'bound &'static str>,
    ) -> impl PinInit<Bq27xxx, Error> + 'bound {
        probe(client, chip.copied().ok_or(ENODEV)?)
    }
}

kernel::module_i2c_driver! {
    type: Bq27xxxDriver,
    name: "bq27xxx-battery",
    authors: ["Rodolfo Giometti <giometti@linux.it>", "Andrew F. Davis <afd@ti.com>"],
    description: "BQ27xxx battery monitor i2c driver",
    license: "GPL",
}
