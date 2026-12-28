// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Modules. Kestrel builds its drivers into the kernel; a module is what
//! `module_platform_driver!` or [`module!`](crate::module!) declares
//! (`THIS_MODULE`), and the kernel starts the modules it lists at boot.

use core::pin::Pin;

use crate::alloc::{GFP_KERNEL, KBox};
use crate::error::{EBUSY, Error, Result};
use crate::init::PinInit;
use crate::sync::Mutex;
use crate::{i2c, pci, platform, spmi};

/// A module that is made whole by its `init`, as Linux's `kernel::Module`.
pub trait Module: Sized + Sync + Send {
    /// Start the module. What it returns lives until the module ends.
    fn init(module: &'static ThisModule) -> Result<Self>;
}

/// A module whose `init` gives an initialiser, as Linux's
/// `kernel::InPlaceModule`. Every [`Module`] is one.
pub trait InPlaceModule: Sized + Sync + Send {
    /// The initialiser of the module.
    fn init(module: &'static ThisModule) -> impl PinInit<Self, Error>;
}

impl<T: Module> InPlaceModule for T {
    fn init(module: &'static ThisModule) -> impl PinInit<Self, Error> {
        <T as Module>::init(module)
    }
}

/// What [`module!`](crate::module!) keeps: a module, from its `init`
/// until it ends.
pub trait AnyModule: Sync {
    /// Make the module and keep it. `EBUSY` if it already runs.
    fn start(&self, this: &'static ThisModule) -> Result;
    /// Drop the module, if it runs.
    fn stop(&self);
}

/// The place of a [`module!`](crate::module!)'s module.
#[doc(hidden)]
pub struct ModuleState<T>(Mutex<Option<Pin<KBox<T>>>>);

impl<T> ModuleState<T> {
    #[doc(hidden)]
    pub const fn new() -> ModuleState<T> {
        ModuleState(Mutex::__new(None))
    }
}

impl<T> Default for ModuleState<T> {
    fn default() -> ModuleState<T> {
        ModuleState::new()
    }
}

// Unpin: Kestrel pins a value after it is made (see `crate::init`).
impl<T: InPlaceModule + Unpin> AnyModule for ModuleState<T> {
    fn start(&self, this: &'static ThisModule) -> Result {
        if self.0.lock().is_some() {
            return Err(EBUSY);
        }
        // Made without the lock held: `init` may take others, and sleep.
        let made = KBox::pin_init(T::init(this), GFP_KERNEL)?;
        let mut held = self.0.lock();
        if held.is_some() {
            drop(held);
            drop(made);
            return Err(EBUSY);
        }
        *held = Some(made);
        Ok(())
    }

    fn stop(&self) {
        // Dropped without the lock held, for the same reason.
        let taken = self.0.lock().take();
        drop(taken);
    }
}

/// The driver a module registers.
#[derive(Clone, Copy)]
pub enum ModuleDriver {
    /// A platform driver.
    Platform(&'static dyn platform::AnyDriver<platform::Platform>),
    /// An SPMI driver.
    Spmi(&'static dyn crate::driver::bus::AnyDriver<spmi::Spmi>),
    /// An I2C driver.
    I2c(&'static dyn crate::driver::bus::AnyDriver<i2c::I2c>),
    /// A PCI driver.
    Pci(&'static dyn crate::driver::bus::AnyDriver<pci::Pci>),
    /// A virtio driver.
    Virtio(&'static dyn crate::driver::bus::AnyDriver<crate::virtio::Virtio>),
    /// A USB driver.
    Usb(&'static dyn crate::driver::bus::AnyDriver<crate::usb::Usb>),
    /// A module of its own ([`module!`](crate::module!)).
    Module(&'static dyn AnyModule),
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

    /// Register the module's driver with the kernel's bus, or start the
    /// module. A module that fails to start says so, as Linux does.
    pub fn init(&'static self) {
        match self.driver {
            ModuleDriver::Module(module) => {
                if let Err(error) = module.start(self) {
                    crate::pr_err!("{}: init failed: {:?}\n", self.name, error);
                }
            }
            ModuleDriver::Platform(driver) => platform::BUS.register(driver),
            ModuleDriver::Spmi(driver) => spmi::BUS.register(driver),
            ModuleDriver::I2c(driver) => i2c::BUS.register(driver),
            ModuleDriver::Pci(driver) => pci::BUS.register(driver),
            ModuleDriver::Virtio(driver) => crate::virtio::BUS.register(driver),
            ModuleDriver::Usb(driver) => crate::usb::BUS.register(driver),
        }
    }

    /// Register the module's driver with `bus` (for tests). SPMI, I2C, PCI,
    /// virtio and USB drivers go to the kernel's buses of their kind, where controllers
    /// put their devices.
    pub fn init_on(&'static self, bus: &'static platform::Bus) {
        match self.driver {
            ModuleDriver::Module(_) => self.init(),
            ModuleDriver::Platform(driver) => bus.register(driver),
            ModuleDriver::Spmi(driver) => spmi::BUS.register(driver),
            ModuleDriver::I2c(driver) => i2c::BUS.register(driver),
            ModuleDriver::Pci(driver) => pci::BUS.register(driver),
            ModuleDriver::Virtio(driver) => crate::virtio::BUS.register(driver),
            ModuleDriver::Usb(driver) => crate::usb::BUS.register(driver),
        }
    }
}

impl ThisModule {
    /// End a module that [`module!`](crate::module!) declared: what its
    /// `init` made is dropped. Drivers stay registered (Kestrel's are
    /// built in).
    pub fn exit(&'static self) {
        if let ModuleDriver::Module(module) = self.driver {
            module.stop();
        }
    }

    /// Start a module that [`module!`](crate::module!) declared, with
    /// its error (`EBUSY` if it already runs).
    pub fn start(&'static self) -> Result {
        match self.driver {
            ModuleDriver::Module(module) => module.start(self),
            _ => {
                self.init();
                Ok(())
            }
        }
    }
}

/// Declare a module, as Linux's `module!`: `type` implements
/// [`Module`] or [`InPlaceModule`]; the kernel starts it with the
/// modules it lists (`THIS_MODULE`). The authors, description and
/// license are for the reader; Kestrel keeps only the name.
#[macro_export]
macro_rules! module {
    (type: $type:ty, name: $name:literal $(, $field:ident: $value:expr)* $(,)?) => {
        static __MODULE: $crate::module::ModuleState<$type> = $crate::module::ModuleState::new();

        pub static THIS_MODULE: $crate::ThisModule =
            $crate::ThisModule::new($name, $crate::module::ModuleDriver::Module(&__MODULE));
    };
}

/// Start `modules`, in order.
pub fn init(modules: &[&'static ThisModule]) {
    for module in modules {
        module.init();
    }
}
