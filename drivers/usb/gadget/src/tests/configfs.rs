// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Gadgets made with files, through a file system with configfs in it, and
//! what the simulated host then finds.

use kestrel_vfs::{Errno, FileType, OpenOptions, Vfs, ramfs};

use super::*;
use crate::configfs;

struct Shell {
    vfs: Vfs,
    _subsystem: configfs::GadgetSubsystem,
    _turn: Turn,
}

type Done = Result<(), Errno>;

impl Shell {
    fn new() -> Shell {
        let turn = turn();
        ncm::home();
        let vfs = Vfs::new(ramfs::new());
        let shell = Shell {
            vfs,
            _subsystem: configfs::load().unwrap(),
            _turn: turn,
        };
        let root = shell.vfs.root();
        for path in ["/config", "/sys"] {
            let made = shell
                .vfs
                .make_node(&root, path, FileType::Directory, 0o755, (0, 0));
            made.unwrap();
        }
        let config = kernel::configfs::root();
        shell.vfs.mount(&root, "/config", config).unwrap();
        let sys = kernel::sysfs::root();
        shell.vfs.mount(&root, "/sys", sys).unwrap();
        shell
    }

    fn path(path: &str) -> String {
        if path.starts_with('/') {
            path.into()
        } else {
            format!("/config/usb_gadget/{path}")
        }
    }

    fn mkdir(&self, path: &str) -> Done {
        let path = Shell::path(path);
        let root = self.vfs.root();
        let kind = FileType::Directory;
        let made = self.vfs.make_node(&root, &path, kind, 0o755, (0, 0));
        made.map(|_| ())
    }

    fn rmdir(&self, path: &str) -> Done {
        self.vfs.unlink(&self.vfs.root(), &Shell::path(path), true)
    }

    fn rm(&self, path: &str) -> Done {
        self.vfs.unlink(&self.vfs.root(), &Shell::path(path), false)
    }

    fn ln(&self, target: &str, path: &str) -> Done {
        let (target, path) = (Shell::path(target), Shell::path(path));
        self.vfs.symlink(&self.vfs.root(), &target, &path)
    }

    /// `echo text > path`.
    fn echo(&self, text: &str, path: &str) -> Done {
        let options = OpenOptions {
            write: true,
            truncate: true,
            ..OpenOptions::default()
        };
        let root = self.vfs.root();
        let file = self.vfs.open(&root, &Shell::path(path), options)?;
        file.write(format!("{text}\n").as_bytes()).map(|_| ())
    }

    fn cat(&self, path: &str) -> String {
        let options = OpenOptions {
            read: true,
            ..OpenOptions::default()
        };
        let root = self.vfs.root();
        let file = self.vfs.open(&root, &Shell::path(path), options).unwrap();
        let mut bytes = [0; 4096];
        let len = file.read(&mut bytes).unwrap();
        String::from_utf8(bytes[..len].to_vec()).unwrap()
    }

    /// A gadget with an interface and a serial port in configuration 1.
    fn gadget(&self, name: &str) {
        for path in [
            "",
            "/functions/ncm.net",
            "/functions/acm.tty",
            "/configs/c.1",
        ] {
            self.mkdir(&format!("{name}{path}")).unwrap();
        }
        for function in ["ncm.net", "acm.tty"] {
            let target = format!("{name}/functions/{function}");
            self.ln(&target, &format!("{name}/configs/c.1/{function}"))
                .unwrap();
        }
    }
}

fn string_in(udc: &Udc, language: u16, id: u8) -> Option<String> {
    let bytes = udc.descriptor(USB_DT_STRING, id, language, 255).ok()?;
    let words: Vec<u16> = bytes[2..]
        .chunks(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    Some(String::from_utf16(&words).unwrap())
}

#[test]
fn a_gadget_made_with_files_is_what_the_host_finds() {
    let sh = Shell::new();
    let udc = Udc::new("udc.files");
    sh.gadget("g1");
    assert_eq!(sh.cat("g1/bcdDevice"), "0x0703\n");
    assert_eq!(sh.cat("g1/idVendor"), "0x0000\n");
    for (text, path) in [
        ("0x1d6b", "g1/idVendor"),
        ("0x0104", "g1/idProduct"),
        ("0xef", "g1/bDeviceClass"),
        ("2", "g1/bDeviceSubClass"),
        ("01", "g1/bDeviceProtocol"),
        ("0x0210", "g1/bcdDevice"),
        ("250", "g1/configs/c.1/MaxPower"),
        ("0xa0", "g1/configs/c.1/bmAttributes"),
        ("02:00:00:00:77:01", "g1/functions/ncm.net/host_addr"),
        ("02:00:00:00:77:02", "g1/functions/ncm.net/dev_addr"),
        ("made%d", "g1/functions/ncm.net/ifname"),
    ] {
        // The functions are in a configuration: their settings are fixed.
        let fixed = path.contains("functions");
        let wanted = if fixed { Err(Errno::EBUSY) } else { Ok(()) };
        assert_eq!(sh.echo(text, path), wanted, "{path}");
        if fixed {
            sh.rm("g1/configs/c.1/ncm.net").unwrap();
            assert_eq!(sh.echo(text, path), Ok(()), "{path}");
            assert_eq!(sh.cat(path), format!("{text}\n"));
            sh.ln("g1/functions/ncm.net", "g1/configs/c.1/ncm.net")
                .unwrap();
        }
    }
    for language in ["0x409", "0x407"] {
        sh.mkdir(&format!("g1/strings/{language}")).unwrap();
        sh.mkdir(&format!("g1/configs/c.1/strings/{language}"))
            .unwrap();
    }
    for (text, path) in [
        ("Maker", "g1/strings/0x409/manufacturer"),
        ("Thing", "g1/strings/0x409/product"),
        ("Ding", "g1/strings/0x407/product"),
        ("Net", "g1/configs/c.1/strings/0x409/configuration"),
        ("Netz", "g1/configs/c.1/strings/0x407/configuration"),
    ] {
        sh.echo(text, path).unwrap();
        assert_eq!(sh.cat(path), format!("{text}\n"));
    }

    assert_eq!(sh.cat("g1/UDC"), "\n");
    assert_eq!(sh.cat("/sys/class/udc/udc.files/function"), "");
    assert!(!udc.is_pulled_up());
    sh.echo("udc.files", "g1/UDC").unwrap();
    assert_eq!(sh.cat("g1/UDC"), "udc.files\n");
    assert_eq!(sh.cat("/sys/class/udc/udc.files/function"), "g1\n");
    assert_eq!(sh.cat("g1/functions/ncm.net/ifname"), "made0\n");
    assert!(udc.is_pulled_up());

    udc.reset(Speed::High);
    let device = udc.descriptor(USB_DT_DEVICE, 0, 0, 18).unwrap();
    assert_eq!(device[4..7], [0xef, 2, 1]);
    assert_eq!(device[8..14], [0x6b, 0x1d, 0x04, 0x01, 0x10, 0x02]);
    let [maker, product, serial] = [device[14], device[15], device[16]];
    assert_eq!(string(&udc, maker), "Maker");
    assert_eq!(string(&udc, product), "Thing");
    assert_eq!(string_in(&udc, 0x407, product).unwrap(), "Ding");
    // Nobody said it in German, and there is no serial number at all.
    assert_eq!(string_in(&udc, 0x407, maker), None);
    assert_eq!(serial, 0);
    let languages = udc.descriptor(USB_DT_STRING, 0, 0, 255).unwrap();
    assert_eq!(languages, [6, 3, 0x09, 0x04, 0x07, 0x04]);

    let config = udc.descriptor(USB_DT_CONFIG, 0, 0, 1024).unwrap();
    // Four interfaces; may wake the host; 250 mA.
    assert_eq!((config[4], config[5], config[7]), (4, 1, 0xa0));
    assert_eq!(config[8], 125);
    assert_eq!(string_in(&udc, 0x407, config[6]).unwrap(), "Netz");
    configure(&udc, 1);
    let sysfs = |name: &str| sh.cat(&format!("/sys/class/udc/udc.files/{name}"));
    assert_eq!(sysfs("state"), "configured\n");
    assert_eq!(sysfs("current_speed"), "high-speed\n");
    assert_eq!(sysfs("maximum_speed"), "high-speed\n");
    assert_eq!(sysfs("is_selfpowered"), "0\n");

    // Only one device is on a controller, and one controller has a device.
    sh.gadget("g2");
    assert_eq!(sh.echo("udc.files", "g2/UDC"), Err(Errno::EBUSY));
    assert_eq!(sh.cat("g2/UDC"), "\n");
    assert_eq!(sh.echo("udc.files", "g1/UDC"), Err(Errno::EBUSY));
    // Nor does the device move to one that is free.
    let free = Udc::new("udc.free");
    assert_eq!(sh.echo("udc.free", "g1/UDC"), Err(Errno::EBUSY));
    assert_eq!(sh.cat("g1/UDC"), "udc.files\n");
    assert!(udc.is_pulled_up() && !free.is_pulled_up());

    // What the function had stays for the next time.
    let port = sh.cat("g1/functions/acm.tty/port_num");
    sh.echo("", "g1/UDC").unwrap();
    assert!(!udc.is_pulled_up());
    assert_eq!(sh.echo("", "g1/UDC"), Err(Errno::ENODEV));
    assert_eq!(sh.cat("g1/functions/ncm.net/ifname"), "made0\n");
    sh.echo("udc.files", "g1/UDC").unwrap();
    assert!(udc.is_pulled_up());
    assert_eq!(sh.cat("g1/functions/acm.tty/port_num"), port);
    // Pulling the cable without pulling it.
    let soft = "/sys/class/udc/udc.files/soft_connect";
    sh.echo("disconnect", soft).unwrap();
    assert!(!udc.is_pulled_up());
    sh.echo("connect", soft).unwrap();
    assert!(udc.is_pulled_up());
    assert_eq!(sh.echo("maybe", soft), Err(Errno::EINVAL));
    // A function that goes takes the device along.
    sh.rm("g1/configs/c.1/acm.tty").unwrap();
    assert!(!udc.is_pulled_up());
    assert_eq!(sh.cat("g1/UDC"), "\n");
    assert_eq!(sh.echo("connect", soft), Err(Errno::EOPNOTSUPP));
    drop(udc);
    assert!(kernel::sysfs::read("class/udc/udc.files/state").is_err());
}

#[test]
fn a_gadget_goes_only_in_pieces() {
    let sh = Shell::new();
    let udc = Udc::new("udc.pieces");
    sh.gadget("g1");
    sh.mkdir("g1/strings/0x409").unwrap();
    sh.echo("udc.pieces", "g1/UDC").unwrap();
    assert_eq!(sh.rmdir("g1"), Err(Errno::ENOTEMPTY));
    assert_eq!(sh.rmdir("g1/functions"), Err(Errno::EPERM));
    assert_eq!(sh.rmdir("g1/functions/ncm.net"), Err(Errno::EBUSY));
    assert_eq!(sh.rmdir("g1/configs/c.1"), Err(Errno::ENOTEMPTY));
    assert!(udc.is_pulled_up());
    sh.rm("g1/configs/c.1/ncm.net").unwrap();
    sh.rm("g1/configs/c.1/acm.tty").unwrap();
    assert!(!udc.is_pulled_up());
    for path in [
        "g1/configs/c.1",
        "g1/functions/ncm.net",
        "g1/functions/acm.tty",
        "g1/strings/0x409",
        "g1",
    ] {
        assert_eq!(sh.rmdir(path), Ok(()), "{path}");
    }
    // Gone with everything: the same names are free, also the port's.
    sh.gadget("g1");
    sh.echo("udc.pieces", "g1/UDC").unwrap();
    assert!(udc.is_pulled_up());
    // The whole tree can go too, as when a module is unloaded.
    drop(sh);
    assert!(!udc.is_pulled_up());
}

#[test]
fn nonsense_in_files_is_refused() {
    let sh = Shell::new();
    let _udc = Udc::new("udc.nonsense");
    sh.gadget("g1");
    for (path, error) in [
        ("g1/functions/ncm", Errno::EINVAL),
        ("g1/functions/rndis.0", Errno::ENOENT),
        ("g1/functions/ncm.net", Errno::EEXIST),
        (
            "g1/functions/ncm.0123456789012345678901234567890123456789",
            Errno::ENAMETOOLONG,
        ),
        ("g1/configs/c", Errno::EINVAL),
        ("g1/configs/.2", Errno::EINVAL),
        ("g1/configs/c.0", Errno::EINVAL),
        ("g1/configs/c.x", Errno::EINVAL),
        ("g1/configs/c.256", Errno::ERANGE),
        ("g1/configs/d.1", Errno::EBUSY),
        ("g1/strings/0", Errno::EINVAL),
        ("g1/strings/0x0009", Errno::EINVAL),
        ("g1/strings/english", Errno::EINVAL),
        ("g1/more", Errno::EPERM),
        ("g1/configs/c.1/more", Errno::EPERM),
    ] {
        assert_eq!(sh.mkdir(path), Err(error), "{path}");
    }
    // One language, whichever way its number is written, and two at most.
    sh.mkdir("g1/strings/0x409").unwrap();
    assert_eq!(sh.mkdir("g1/strings/1033"), Err(Errno::EEXIST));
    sh.mkdir("g1/strings/0x407").unwrap();
    assert_eq!(sh.mkdir("g1/strings/0x40c"), Err(Errno::EOVERFLOW));
    sh.rmdir("g1/strings/0x407").unwrap();
    sh.mkdir("g1/strings/0x40c").unwrap();

    sh.rm("g1/configs/c.1/ncm.net").unwrap();
    let long = "x".repeat(126);
    for (text, path, error) in [
        ("0x10000", "g1/idVendor", Errno::ERANGE),
        ("12 ", "g1/idVendor", Errno::EINVAL),
        ("", "g1/idVendor", Errno::EINVAL),
        ("09", "g1/idVendor", Errno::EINVAL),
        ("0x1a", "g1/bcdDevice", Errno::EINVAL),
        ("0x100", "g1/bDeviceClass", Errno::ERANGE),
        ("2048", "g1/configs/c.1/MaxPower", Errno::ERANGE),
        ("0x40", "g1/configs/c.1/bmAttributes", Errno::EINVAL),
        ("0x81", "g1/configs/c.1/bmAttributes", Errno::EINVAL),
        ("warp", "g1/max_speed", Errno::EINVAL),
        ("other.udc", "g1/UDC", Errno::EBUSY),
        (&long, "g1/strings/0x409/product", Errno::EOVERFLOW),
        ("1", "g1/functions/acm.tty/port_num", Errno::EACCES),
        ("1", "g1/functions/acm.tty/protocol", Errno::EBUSY),
        ("02:00", "g1/functions/ncm.net/dev_addr", Errno::EINVAL),
        (
            "03:00:00:00:00:01",
            "g1/functions/ncm.net/dev_addr",
            Errno::EINVAL,
        ),
        ("usb0", "g1/functions/ncm.net/ifname", Errno::EINVAL),
        ("a%s%d", "g1/functions/ncm.net/ifname", Errno::EINVAL),
        ("a%d%d", "g1/functions/ncm.net/ifname", Errno::EINVAL),
        ("a/%d", "g1/functions/ncm.net/ifname", Errno::EINVAL),
        (
            "a-very-long-name%d",
            "g1/functions/ncm.net/ifname",
            Errno::E2BIG,
        ),
        (
            "8001",
            "g1/functions/ncm.net/max_segment_size",
            Errno::EINVAL,
        ),
    ] {
        assert_eq!(sh.echo(text, path), Err(error), "{text} > {path}");
    }

    // A link is to a function of the same gadget, and once.
    sh.gadget("g2");
    let link = "g1/configs/c.1/more";
    for (target, error) in [
        ("g2/functions/ncm.net", Errno::EINVAL),
        ("g1/configs/c.1", Errno::EINVAL),
        ("g1/functions/acm.tty", Errno::EEXIST),
        ("g1/functions/none", Errno::ENOENT),
        ("/sys/class", Errno::EPERM),
    ] {
        assert_eq!(sh.ln(target, link), Err(error), "{target}");
    }
    // No configuration, or one without a function, is no device.
    sh.rm("g1/configs/c.1/acm.tty").unwrap();
    assert_eq!(sh.echo("udc.nonsense", "g1/UDC"), Err(Errno::EBUSY));
    sh.rmdir("g1/configs/c.1").unwrap();
    assert_eq!(sh.echo("udc.nonsense", "g1/UDC"), Err(Errno::EBUSY));
    // The speed is one at a time, and not while the host sees the device.
    assert_eq!(sh.cat("g1/max_speed"), "super-speed-plus\n");
    sh.echo("full-speed", "g1/max_speed").unwrap();
    assert_eq!(sh.cat("g1/max_speed"), "full-speed\n");
    sh.echo("udc.nonsense", "g2/UDC").unwrap();
    assert_eq!(sh.echo("full-speed", "g2/max_speed"), Err(Errno::EINVAL));
    assert_eq!(
        sh.ln("g2/functions/ncm.net", "g2/configs/c.1/again"),
        Err(Errno::EINVAL)
    );
}

#[test]
fn two_configurations_share_a_function() {
    let sh = Shell::new();
    let udc = Udc::new("udc.shared");
    sh.gadget("g1");
    sh.mkdir("g1/configs/d.2").unwrap();
    sh.ln("g1/functions/acm.tty", "g1/configs/d.2/tty").unwrap();
    sh.echo("udc.shared", "g1/UDC").unwrap();
    udc.reset(Speed::High);
    let device = udc.descriptor(USB_DT_DEVICE, 0, 0, 18).unwrap();
    assert_eq!(device[17], 2);
    let numbers = [0, 1].map(|index| {
        let config = udc.descriptor(USB_DT_CONFIG, index, 0, 1024).unwrap();
        (config[5], config[4])
    });
    assert_eq!(numbers, [(1, 4), (2, 2)]);
    // The port works in whichever the host chooses.
    let number = sh.cat("g1/functions/acm.tty/port_num");
    let uart = crate::u_serial::port(number.trim().parse().unwrap()).unwrap();
    let received = Arc::new(SpinLock::__new(Vec::<u8>::new()));
    let sink = received.clone();
    uart.open(Arc::new(move |bytes: &[u8]| sink.lock().extend(bytes)))
        .unwrap();
    for (value, interface) in [(1, 2), (2, 0), (1, 2)] {
        configure(&udc, value);
        let config = udc.descriptor(USB_DT_CONFIG, value as u8 - 1, 0, 1024);
        let mut all = endpoints(&config.unwrap()).into_iter();
        let out = all.find(|ep| ep.0 == interface + 1 && ep.1 & USB_DIR_IN == 0);
        assert!(udc.write(out.unwrap().1, &[value as u8]), "{value}");
    }
    assert_eq!(received.lock().as_slice(), [1, 2, 1]);
}
