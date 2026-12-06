// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Modules. Kestrel builds its drivers into the kernel; a module is what
//! `module_platform_driver!` declares (`THIS_MODULE`), and the kernel
//! starts the modules it lists at boot.

use crate::platform;

/// The driver a module registers.
#[derive(Clone, Copy)]
pub enum ModuleDriver {
    /// A platform driver.
    Platform(&'static dyn platform::AnyDriver<platform::Platform>),
}

/// A module.
pub struct ThisModule {
    name: &'static str,
    driver: ModuleDriver,
}

impl ThisModule {
    /// The module called `name`, with `driver`.
    pub const fn new(name: &'static str, driver: ModuleDriver) -> ThisModule {
        ThisModule { name, driver }
    }

    /// The module's name.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The driver it registers.
    pub fn driver(&self) -> ModuleDriver {
        self.driver
    }

    /// Register the module's driver with the kernel's bus.
    pub fn init(&'static self) {
        match self.driver {
            ModuleDriver::Platform(driver) => platform::BUS.register(driver),
        }
    }

    /// Register the module's driver with `bus` (for tests).
    pub fn init_on(&'static self, bus: &'static platform::Bus) {
        match self.driver {
            ModuleDriver::Platform(driver) => bus.register(driver),
        }
    }
}

/// Start `modules`, in order.
pub fn init(modules: &[&'static ThisModule]) {
    for module in modules {
        module.init();
    }
}
