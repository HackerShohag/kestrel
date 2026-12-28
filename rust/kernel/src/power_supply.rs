// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Batteries and chargers, shaped like Linux's power supply class
//! (`drivers/power/supply/power_supply_core.c` and
//! `power_supply_sysfs.c`).
//!
//! Linux's Rust crate has no power supply API, so this one is Kestrel's
//! own. A driver registers a supply with [`PowerSupplyOps`]
//! (`struct power_supply_desc`): which properties it has, and what each
//! reads now. Programs find it as `/sys/class/power_supply/NAME`, with a
//! file for each property and `uevent` with all of them, under Linux's
//! names, in Linux's units (µV, µA, µAh, tenths of a degree Celsius) and
//! with Linux's words. Reading a property the driver cannot give now
//! fails with the driver's error.
//!
//! Differences from Linux: no property can be written, so programs cannot
//! change how a battery is charged. Nothing is sent when a supply
//! changes (Kestrel has no uevents yet), so a program has to look.

use rust_alloc::format;
use rust_alloc::string::String;
use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec::Vec;

use crate::error::{EEXIST, EINVAL, ENODATA, ENODEV, Error, Result};
use crate::sysfs::{self, Attribute};
use kestrel_core::sync::SpinLock;

/// Defines an enumeration with the word Linux shows for each value.
macro_rules! words {
    ($(#[$doc:meta])* $name:ident { $($value:ident = $word:literal,)* }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        pub enum $name { $($value,)* }

        impl $name {
            /// The word in Linux's files.
            pub const fn text(self) -> &'static str {
                match self { $($name::$value => $word,)* }
            }
        }
    };
}

words! {
    /// What a supply is (`enum power_supply_type`).
    Type { Battery = "Battery", Usb = "USB", }
}

words! {
    /// What a battery or charger is doing (`POWER_SUPPLY_STATUS_*`).
    Status {
        Unknown = "Unknown",
        Charging = "Charging",
        Discharging = "Discharging",
        NotCharging = "Not charging",
        Full = "Full",
    }
}

words! {
    /// How a battery is (`POWER_SUPPLY_HEALTH_*`).
    Health {
        Good = "Good",
        Overheat = "Overheat",
        Dead = "Dead",
        Overvoltage = "Over voltage",
        Cold = "Cold",
        Warm = "Warm",
        Cool = "Cool",
    }
}

words! {
    /// A battery's chemistry (`POWER_SUPPLY_TECHNOLOGY_*`).
    Technology { Unknown = "Unknown", LiIon = "Li-ion", }
}

words! {
    /// A battery's charge in words (`POWER_SUPPLY_CAPACITY_LEVEL_*`).
    CapacityLevel {
        Critical = "Critical",
        Low = "Low",
        Normal = "Normal",
        Full = "Full",
    }
}

words! {
    /// The kind of USB port that feeds a charger (`enum
    /// power_supply_usb_type`): a computer's (SDP), a computer's that
    /// charges faster (CDP), or a wall charger (DCP).
    UsbType { Unknown = "Unknown", Sdp = "SDP", Dcp = "DCP", Cdp = "CDP", }
}

words! {
    /// The properties drivers here have, in the order of Linux's `enum
    /// power_supply_property`; the text is the file's name.
    Property {
        Status = "status",
        Health = "health",
        Present = "present",
        Online = "online",
        Technology = "technology",
        VoltageNow = "voltage_now",
        CurrentMax = "current_max",
        CurrentNow = "current_now",
        ChargeFullDesign = "charge_full_design",
        ChargeFull = "charge_full",
        ChargeNow = "charge_now",
        Capacity = "capacity",
        CapacityLevel = "capacity_level",
        Temp = "temp",
        UsbType = "usb_type",
        ModelName = "model_name",
        Manufacturer = "manufacturer",
    }
}

/// What a property reads (`union power_supply_propval`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    Int(i32),
    Text(&'static str),
    Status(Status),
    Health(Health),
    Technology(Technology),
    CapacityLevel(CapacityLevel),
    UsbType(UsbType),
}

/// A driver's side of a supply (`struct power_supply_desc`).
pub trait PowerSupplyOps: Send + Sync {
    /// What the supply is.
    fn supply_type(&self) -> Type;

    /// The properties it has.
    fn properties(&self) -> &'static [Property];

    /// The kinds of USB port it can tell apart, if it has
    /// [`Property::UsbType`].
    fn usb_types(&self) -> &'static [UsbType] {
        &[]
    }

    /// What `property`, one of [`properties`](Self::properties), reads
    /// now. May sleep.
    fn get_property(&self, property: Property) -> Result<Value>;
}

struct Supply {
    name: String,
    ops: Arc<dyn PowerSupplyOps>,
}

impl Supply {
    /// `power_supply_get_property`.
    fn get(&self, property: Property) -> Result<Value> {
        if !self.ops.properties().contains(&property) {
            return Err(EINVAL);
        }
        self.ops.get_property(property)
    }

    /// `power_supply_format_property`, without the newline.
    fn format(&self, property: Property) -> Result<String> {
        Ok(match self.get(property)? {
            Value::Int(value) => format!("{value}"),
            Value::Text(text) => String::from(text),
            Value::Status(value) => String::from(value.text()),
            Value::Health(value) => String::from(value.text()),
            Value::Technology(value) => String::from(value.text()),
            Value::CapacityLevel(value) => String::from(value.text()),
            // `power_supply_show_enum_with_available`.
            Value::UsbType(value) => {
                let types = self.ops.usb_types();
                if !types.contains(&value) {
                    return Err(EINVAL);
                }
                let words: Vec<String> = types
                    .iter()
                    .map(|kind| match *kind == value {
                        true => format!("[{}]", kind.text()),
                        false => String::from(kind.text()),
                    })
                    .collect();
                words.join(" ")
            }
        })
    }

    /// `power_supply_uevent`. A property without a value now is left out.
    fn uevent(&self) -> Result<String> {
        let mut text = format!(
            "DEVTYPE=power_supply\nPOWER_SUPPLY_NAME={}\nPOWER_SUPPLY_TYPE={}\n",
            self.name,
            self.ops.supply_type().text()
        );
        let mut properties = self.ops.properties().to_vec();
        properties.sort_unstable();
        for property in properties {
            match self.format(property) {
                Ok(value) => {
                    let name = property.text().to_ascii_uppercase();
                    text.push_str(&format!("POWER_SUPPLY_{name}={value}\n"));
                }
                Err(error) if [ENODEV, ENODATA, EINVAL].contains(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(text)
    }
}

/// The supplies there are.
static SUPPLIES: SpinLock<Vec<Arc<Supply>>> = SpinLock::new(Vec::new());

/// A supply's files, which do not keep it.
enum File {
    Type,
    Uevent,
    Property(Property),
}

struct SupplyFile {
    supply: Weak<Supply>,
    file: File,
}

impl SupplyFile {
    fn read(&self) -> Result<String> {
        let supply = self.supply.upgrade().ok_or(ENODEV)?;
        match self.file {
            File::Type => Ok(format!("{}\n", supply.ops.supply_type().text())),
            File::Uevent => supply.uevent(),
            File::Property(property) => supply.format(property).map(|text| text + "\n"),
        }
    }
}

impl Attribute for SupplyFile {
    fn show(&self) -> String {
        self.read().unwrap_or_default()
    }

    fn try_show(&self) -> core::result::Result<String, kestrel_vfs::Errno> {
        self.read()
            .map_err(|error: Error| kestrel_vfs::Errno((-error.to_errno()) as u16))
    }
}

/// A supply a driver registered (`power_supply_register`); dropping it
/// takes the supply and its files away.
pub struct Registration(Arc<Supply>);

impl Registration {
    /// Register the supply `name`, which no other may have.
    pub fn register(name: &str, ops: Arc<dyn PowerSupplyOps>) -> Result<Registration> {
        if name.is_empty() || name.contains('/') {
            return Err(EINVAL);
        }
        let supply = Arc::new(Supply {
            name: String::from(name),
            ops,
        });
        {
            let mut supplies = SUPPLIES.lock();
            if supplies.iter().any(|other| other.name == name) {
                return Err(EEXIST);
            }
            supplies.push(supply.clone());
        }
        // From here on, dropping it undoes what was done.
        let registration = Registration(supply);
        let add = |file_name: &str, file| {
            sysfs::create_file(
                &format!("class/power_supply/{name}/{file_name}"),
                0o444,
                Arc::new(SupplyFile {
                    supply: Arc::downgrade(&registration.0),
                    file,
                }),
            )
        };
        add("type", File::Type)?;
        add("uevent", File::Uevent)?;
        for property in registration.0.ops.properties() {
            add(property.text(), File::Property(*property))?;
        }
        Ok(registration)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = sysfs::remove(&format!("class/power_supply/{}", self.0.name));
        SUPPLIES.lock().retain(|other| !Arc::ptr_eq(other, &self.0));
    }
}

/// The names of the supplies there are.
pub fn names() -> Vec<String> {
    SUPPLIES
        .lock()
        .iter()
        .map(|supply| supply.name.clone())
        .collect()
}

/// The name of the machine's battery, if a driver has registered it.
pub fn battery() -> Option<String> {
    SUPPLIES
        .lock()
        .iter()
        .find(|supply| supply.ops.supply_type() == Type::Battery)
        .map(|supply| supply.name.clone())
}

/// What `property` of the supply `name` reads now
/// (`power_supply_get_by_name` and `power_supply_get_property`).
pub fn get_property(name: &str, property: Property) -> Result<Value> {
    let supply = SUPPLIES
        .lock()
        .iter()
        .find(|supply| supply.name == name)
        .cloned()
        .ok_or(ENODEV)?;
    supply.get(property)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::EIO;

    struct Fake(SpinLock<Result<Value>>);

    impl PowerSupplyOps for Fake {
        fn supply_type(&self) -> Type {
            Type::Usb
        }

        fn properties(&self) -> &'static [Property] {
            // Not in Linux's order.
            &[Property::UsbType, Property::Temp, Property::Status]
        }

        fn usb_types(&self) -> &'static [UsbType] {
            &[UsbType::Unknown, UsbType::Sdp, UsbType::Dcp]
        }

        fn get_property(&self, property: Property) -> Result<Value> {
            match property {
                Property::Status => Ok(Value::Status(Status::NotCharging)),
                Property::Temp => *self.0.lock(),
                _ => Ok(Value::UsbType(UsbType::Sdp)),
            }
        }
    }

    #[test]
    fn a_supply_has_linuxs_files() {
        let read = |name: &str| sysfs::read(&format!("class/power_supply/test-0/{name}"));
        let fake = Arc::new(Fake(SpinLock::new(Ok(Value::Int(-15)))));
        let supply = Registration::register("test-0", fake.clone()).unwrap();
        assert!(names().contains(&String::from("test-0")));
        assert_eq!(
            Registration::register("test-0", fake.clone()).err(),
            Some(EEXIST)
        );
        assert!(Registration::register("a/b", fake.clone()).is_err());
        // The one refused left the first alone.
        assert_eq!(read("type").unwrap(), "USB\n");
        assert_eq!(read("status").unwrap(), "Not charging\n");
        assert_eq!(read("temp").unwrap(), "-15\n");
        assert_eq!(read("usb_type").unwrap(), "Unknown [SDP] DCP\n");
        assert!(sysfs::write("class/power_supply/test-0/status", "1").is_err());
        assert_eq!(
            read("uevent").unwrap(),
            "DEVTYPE=power_supply\nPOWER_SUPPLY_NAME=test-0\nPOWER_SUPPLY_TYPE=USB\n\
             POWER_SUPPLY_STATUS=Not charging\nPOWER_SUPPLY_TEMP=-15\n\
             POWER_SUPPLY_USB_TYPE=Unknown [SDP] DCP\n"
        );
        assert_eq!(get_property("test-0", Property::Online), Err(EINVAL));

        // No value now: the file says so, `uevent` leaves it out. A
        // broken supply fails both.
        *fake.0.lock() = Err(ENODATA);
        assert_eq!(read("temp"), Err(ENODATA));
        assert!(!read("uevent").unwrap().contains("TEMP"));
        *fake.0.lock() = Err(EIO);
        assert_eq!(read("uevent"), Err(EIO));

        drop(supply);
        assert!(read("type").is_err());
        assert_eq!(get_property("test-0", Property::Temp), Err(ENODEV));
    }
}
