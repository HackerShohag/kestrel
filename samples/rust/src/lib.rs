// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Linux's Rust driver samples, built against `kestrel-rfl`.
//!
//! The samples are Linux's files, unchanged apart from their header, and
//! show that a driver written for Linux's `kernel` crate builds and runs
//! on Kestrel's. The tests here give them the devices they look for.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

// Linux's formatting, not this tree's, so that the file stays identical
// to Linux's.
#[rustfmt::skip]
pub mod rust_driver_platform;
// Linux's lifetimes, which clippy finds needless.
#[rustfmt::skip]
#[allow(clippy::needless_lifetimes)]
pub mod rust_driver_i2c;
#[rustfmt::skip]
pub mod rust_i2c_client;
#[rustfmt::skip]
pub mod rust_configfs;

#[cfg(test)]
mod tests {
    use kernel::platform::Bus;
    use kernel::testing::FdtBuilder;

    /// The device tree the sample's comments describe, as a test tree:
    /// a `test,rust-device` node with the properties it reads, and a
    /// child with a reference to it.
    fn tree() -> kestrel_core::fdt::Fdt<'static> {
        let mut tree = FdtBuilder::new();
        tree.begin("");
        tree.cells("#address-cells", &[1]);
        tree.cells("#size-cells", &[1]);
        tree.begin("test-device@10000");
        tree.strings("compatible", &["test,rust-device"]);
        tree.cells("reg", &[0x10000, 0x100]);
        tree.cells("phandle", &[7]);
        tree.flag("test,bool-prop");
        tree.cells("test,u32-prop", &[0xdeadbeef]);
        tree.cells("test,i16-array", &[0x0001_0002, 0x0003_fffc]);
        tree.begin("child");
        tree.cells("test,ref-arg", &[7, 1, 2]);
        tree.end();
        tree.end();
        tree.end();
        tree.finish()
    }

    /// The samples print to the one kernel log the tests read: one test
    /// at a time.
    static LOG: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn linux_platform_sample_binds_and_reads_its_properties() {
        let _log = LOG.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
        assert_eq!(bus.populate(tree()), 1);
        super::rust_driver_platform::THIS_MODULE.init_on(bus);

        let devices = bus.devices();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].0.to_str(), Ok("10000.test-device"));
        assert_eq!(devices[0].2, Some("rust_driver_platform"));

        let log: Vec<String> = kernel::print::take_log()
            .into_iter()
            .filter(|line| line.contains("10000.test-device"))
            .collect();
        let expected = [
            "[info] rust_driver_platform 10000.test-device: Probed with info: '42'.",
            "[info] rust_driver_platform 10000.test-device: matched compatible string idx = 0",
            "[info] rust_driver_platform 10000.test-device: 'compatible'='\"test,rust-device\"'",
            "[info] rust_driver_platform 10000.test-device: 'test,bool-prop'='true'",
            "[info] rust_driver_platform 10000.test-device: 'test,u32-prop' is present",
            "[info] rust_driver_platform 10000.test-device: 'test,u32-optional-prop'='0x12' (default = 0x12)",
            "[error] rust_driver_platform 10000.test-device: /test-device@10000: property 'test,u32-required-prop' is missing",
            "[info] rust_driver_platform 10000.test-device: 'test,u32-prop'='0xdeadbeef'",
            "[info] rust_driver_platform 10000.test-device: 'test,i16-array'='[1, 2, 3, -4]'",
            "[info] rust_driver_platform 10000.test-device: 'test,i16-array' length is 4",
            "[info] rust_driver_platform 10000.test-device: 'test,i16-array'='[1, 2, 3, -4]' (KVec)",
            "[info] rust_driver_platform 10000.test-device: 'test,ref-arg'='[1, 2]'",
            "[info] platform: 10000.test-device: bound to rust_driver_platform",
        ];
        assert_eq!(log, expected);

        // Unbinding drops the driver's data; binding again works.
        assert!(bus.unbind(c"10000.test-device"));
        assert_eq!(bus.devices()[0].2, None);
        bus.reprobe();
        assert_eq!(bus.devices()[0].2, Some("rust_driver_platform"));
        bus.unregister("rust_driver_platform");
        assert_eq!(bus.devices()[0].2, None);
    }

    /// An I2C controller whose bus has nobody on it.
    struct EmptyBus;

    impl kernel::i2c::Algorithm for EmptyBus {
        fn xfer(&self, _msgs: &mut [kernel::i2c::I2cMsg<'_>]) -> kernel::error::Result<usize> {
            Err(kernel::error::code::ENXIO)
        }
        fn functionality(&self) -> u32 {
            kernel::i2c::I2C_FUNC_I2C
        }
    }

    /// The controller's driver: adapter 0, by its alias.
    struct Controller;

    kernel::of_device_table!(
        CTRL_TABLE,
        (),
        [(kernel::of::DeviceId::new(c"test,i2c-ctrl"), ())]
    );

    impl kernel::platform::Driver for Controller {
        type IdInfo = ();
        type Data<'bound> = kernel::i2c::AdapterRegistration;
        const OF_ID_TABLE: Option<kernel::of::IdTable<()>> = Some(&CTRL_TABLE);

        fn probe<'bound>(
            pdev: &'bound kernel::platform::Device<kernel::device::Core<'_>>,
            _info: Option<&'bound ()>,
        ) -> impl kernel::init::PinInit<Self::Data<'bound>, kernel::error::Error> + 'bound {
            let algo: std::sync::Arc<dyn kernel::i2c::Algorithm> = std::sync::Arc::new(EmptyBus);
            kernel::i2c::AdapterRegistration::add(pdev.as_ref(), c"Empty", algo)
        }
    }

    static CONTROLLER: kernel::platform::Adapter<Controller> =
        kernel::platform::Adapter::new("test-i2c-ctrl");

    /// An I2C controller as adapter 0, and the node Linux's client
    /// registration sample binds to.
    fn i2c_tree() -> kestrel_core::fdt::Fdt<'static> {
        let mut tree = FdtBuilder::new();
        tree.begin("");
        tree.cells("#address-cells", &[1]);
        tree.cells("#size-cells", &[1]);
        tree.begin("aliases");
        tree.strings("i2c0", &["/i2c@20000"]);
        tree.end();
        tree.begin("i2c@20000");
        tree.strings("compatible", &["test,i2c-ctrl"]);
        tree.cells("reg", &[0x20000, 0x1000]);
        tree.cells("#address-cells", &[1]);
        tree.cells("#size-cells", &[0]);
        tree.end();
        tree.begin("test-device@30000");
        tree.strings("compatible", &["test,rust-device"]);
        tree.cells("reg", &[0x30000, 0x100]);
        tree.end();
        tree.end();
        tree.finish()
    }

    #[test]
    fn linux_i2c_samples_register_and_bind_a_client() {
        let _log = LOG.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
        bus.register(&CONTROLLER);
        super::rust_driver_i2c::THIS_MODULE.init();
        super::rust_i2c_client::THIS_MODULE.init_on(bus);
        bus.populate(i2c_tree());

        let clients = kernel::i2c::BUS.devices();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].0.to_str(), Ok("0-0030"));
        assert_eq!(clients[0].2, Some("rust_driver_i2c"));

        // Unbinding the sample unregisters its client.
        assert!(bus.unbind(c"30000.test-device"));
        assert!(kernel::i2c::BUS.devices().is_empty());

        let log: Vec<String> = kernel::print::take_log()
            .into_iter()
            .filter(|line| line.contains("0-0030") || line.contains("30000.test-device"))
            .collect();
        let expected = [
            "[info] rust_device_i2c 30000.test-device: Probe Rust I2C Client registration sample.",
            "[info] rust_driver_i2c 0-0030: Probe Rust I2C driver sample.",
            "[info] rust_driver_i2c 0-0030: Probed with info: '0'.",
            "[info] i2c: 0-0030: bound to rust_driver_i2c",
            "[info] platform: 30000.test-device: bound to rust_device_i2c",
            "[info] rust_device_i2c 30000.test-device: Unbind Rust I2C Client registration sample.",
            "[info] rust_driver_i2c 0-0030: Unbind Rust I2C driver sample.",
        ];
        assert_eq!(log, expected);
    }

    /// What a read of the file gives.
    fn read(file: &std::sync::Arc<dyn kestrel_vfs::Inode>) -> String {
        let mut buffer = [0u8; 4096];
        let len = file.read_at(0, &mut buffer).unwrap();
        String::from_utf8(buffer[..len].to_vec()).unwrap()
    }

    /// The configfs sample's tree, as a shell sees it: `cat` its
    /// attributes, `echo` into `bar`, `mkdir` a child and a grandchild
    /// (but nothing below that), `rmdir` them; then the module ends and
    /// its directory goes.
    #[test]
    fn linux_configfs_sample_makes_its_tree() {
        use kestrel_vfs::{Errno, FileType};
        let _log = LOG.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::rust_configfs::THIS_MODULE.start().unwrap();
        let root = kernel::configfs::root();
        let subsystem = root.lookup("rust_configfs").unwrap();
        let names: Vec<String> = (0..)
            .map_while(|index| subsystem.read_dir(index).unwrap())
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, [".", "..", "message", "bar"]);

        let message = subsystem.lookup("message").unwrap();
        assert_eq!(read(&message), "Hello World\n");
        assert_eq!(message.metadata().permissions, 0o444);
        assert_eq!(message.write_at(0, b"x"), Err(Errno::EACCES));
        let bar = subsystem.lookup("bar").unwrap();
        assert_eq!(bar.metadata().permissions, 0o644);
        assert_eq!(read(&bar), "");
        bar.truncate(0).unwrap();
        assert_eq!(bar.write_at(0, b"kestrel\n"), Ok(8));
        assert_eq!(read(&bar), "kestrel\n");

        // No files and no nodes of one's own.
        assert_eq!(
            subsystem
                .create("file", FileType::Regular, 0o644, (0, 0))
                .err(),
            Some(Errno::EACCES)
        );
        let child = subsystem
            .create("child", FileType::Directory, 0o755, (0, 0))
            .unwrap();
        assert_eq!(
            subsystem
                .create("child", FileType::Directory, 0o755, (0, 0))
                .err(),
            Some(Errno::EEXIST)
        );
        assert_eq!(read(&child.lookup("baz").unwrap()), "Hello Baz\n");
        let grandchild = child
            .create("grandchild", FileType::Directory, 0o755, (0, 0))
            .unwrap();
        assert_eq!(read(&grandchild.lookup("gc").unwrap()), "Hello GC\n");
        assert_eq!(
            grandchild
                .create("deeper", FileType::Directory, 0o755, (0, 0))
                .err(),
            Some(Errno::EPERM)
        );
        assert_eq!(subsystem.unlink("child", true), Err(Errno::ENOTEMPTY));
        assert_eq!(child.unlink("baz", false), Err(Errno::EPERM));
        child.unlink("grandchild", true).unwrap();
        subsystem.unlink("child", true).unwrap();
        assert_eq!(subsystem.lookup("child").err(), Some(Errno::ENOENT));
        // The kernel's to take away, not the user's.
        assert_eq!(root.unlink("rust_configfs", true), Err(Errno::EPERM));
        assert_eq!(
            crate::rust_configfs::THIS_MODULE.start(),
            Err(kernel::error::code::EBUSY)
        );

        crate::rust_configfs::THIS_MODULE.exit();
        assert_eq!(root.lookup("rust_configfs").err(), Some(Errno::ENOENT));
        // A directory still open after its subsystem ended makes nothing.
        assert_eq!(
            subsystem
                .create("late", FileType::Directory, 0o755, (0, 0))
                .err(),
            Some(Errno::ENOENT)
        );
        let log: Vec<String> = kernel::print::take_log()
            .into_iter()
            .filter(|line| {
                line.contains("Show") || line.contains("Store") || line.contains("configfs")
            })
            .collect();
        assert_eq!(
            log,
            [
                "[info] rust_configfs: Rust configfs sample (init)",
                "[info] rust_configfs: Show message",
                "[info] rust_configfs: Show bar",
                "[info] rust_configfs: Store bar",
                "[info] rust_configfs: Show bar",
                "[info] rust_configfs: Show baz",
                "[info] rust_configfs: Show grand child",
            ]
        );
    }
}
