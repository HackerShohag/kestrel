// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2010 Marco Stornelli <marco.stornelli@gmail.com>
// Copyright (C) 2011 Kees Cook <keescook@chromium.org>
//
// Translated from Linux 7.3.5's fs/pstore/ram.c (GPL-2.0), onto
// kestrel-rfl.

//! RAM Oops/Panic logger: the kernel's console goes to memory the device
//! tree reserves for it (`compatible = "ramoops"`), which a restart leaves
//! alone. The next boot finds it there, and offers it as
//! `/sys/fs/pstore/console-ramoops-0` as Linux does.
//!
//! Only the console's zone is used. Linux's own dumps (one per oops), its
//! function trace and `/dev/pmsg0` have zones of their own in the same
//! memory, which are left alone; the place of the console's follows from
//! their sizes.

use alloc::string::String;
use alloc::sync::Arc;

use kernel::device::{Core, property::FwNode};
use kernel::prelude::*;
use kernel::{of, platform, sysfs};
#[cfg(target_os = "none")]
use kestrel_core::console::{self, ConsoleSink};
use kestrel_core::sync::Once;

use crate::ram_core::{OldLog, PersistentRamZone};

/// `struct ramoops_platform_data`, as far as the console's zone goes.
struct PlatformData {
    record_size: usize,
    console_size: usize,
    ftrace_size: usize,
    pmsg_size: usize,
    ecc_size: usize,
}

/// `ramoops_parse_dt`. A missing size is 0.
fn ramoops_parse_dt(node: &FwNode) -> Result<PlatformData> {
    let size = |name: &CStr| -> Result<usize> {
        if !node.property_present(name) {
            return Ok(0);
        }
        let value = node.property_read::<u32>(name).optional().ok_or(EINVAL)?;
        if value > i32::MAX as u32 {
            pr_err!("{} {} > INT_MAX\n", name, value);
            return Err(EOVERFLOW);
        }
        Ok(value as usize)
    };
    // The probe rounds every size down to a power of two.
    let zone = |name| {
        size(name).map(|size| match size {
            0 => 0,
            size => 1 << size.ilog2(),
        })
    };
    let mut data = PlatformData {
        record_size: zone(c"record-size")?,
        console_size: zone(c"console-size")?,
        ftrace_size: zone(c"ftrace-size")?,
        pmsg_size: zone(c"pmsg-size")?,
        ecc_size: size(c"ecc-size")?,
    };
    // 1 is a special value, means 16 bytes ECC.
    if data.ecc_size == 1 {
        data.ecc_size = 16;
    }
    Ok(data)
}

/// Where the console's zone starts in memory of `size` bytes: after the
/// dumps, which get what the other zones leave.
fn console_offset(data: &PlatformData, size: usize) -> Result<usize> {
    let others = data.console_size + data.ftrace_size + data.pmsg_size;
    let dumps = size.checked_sub(others).ok_or(ENOMEM)?;
    if data.record_size == 0 || dumps == 0 {
        return Ok(0);
    }
    let count = dumps / data.record_size;
    if count == 0 {
        pr_err!(
            "dmesg record count == 0 ({} / {})\n",
            dumps,
            data.record_size
        );
        return Err(ENOMEM);
    }
    // ALIGN_DOWN(zone_sz, 2)
    Ok(((dumps / count) & !1) * count)
}

/// The file with the log of the boot before.
struct Record(Arc<OldLog>);

impl sysfs::Attribute for Record {
    fn show(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.0.text).into_owned();
        // persistent_ram_ecc_string
        text.push_str(&ecc_string(&self.0));
        text
    }
}

fn ecc_string(old: &OldLog) -> String {
    if old.corrected_bytes == 0 && old.bad_blocks == 0 {
        String::from("\nECC: No errors detected\n")
    } else {
        alloc::format!(
            "\nECC: {} Corrected bytes, {} unrecoverable blocks\n",
            old.corrected_bytes,
            old.bad_blocks
        )
    }
}

static OLD: Once<Arc<OldLog>> = Once::new();

/// What the console showed in the boot before, if the memory kept it.
pub fn old_console() -> Option<&'static OldLog> {
    OLD.get().map(|old| &**old)
}

/// Where the kernel's console goes, set by the one probe that succeeds.
pub(crate) static CONSOLE: Once<Console> = Once::new();

/// The kernel's console, on its way into a zone.
pub(crate) struct Console(pub(crate) PersistentRamZone);

#[cfg(target_os = "none")]
impl ConsoleSink for Console {
    fn write(&self, text: &str) {
        self.0.write(text.as_bytes());
    }
}

pub struct Ramoops;

kernel::of_device_table!(
    RAMOOPS_MATCH_TABLE,
    (),
    [(of::DeviceId::new(c"ramoops"), ())]
);

impl platform::Driver for Ramoops {
    type IdInfo = ();
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&RAMOOPS_MATCH_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _id_info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        let dev = pdev.as_ref();
        // Only a single ramoops area allowed at a time.
        if CONSOLE.get().is_some() {
            pr_err!("already initialized\n");
            return Err(EINVAL);
        }
        let data = ramoops_parse_dt(dev.fwnode().ok_or(EINVAL)?)?;
        let Some(request) = pdev.io_request_by_index(0) else {
            dev_err!(dev, "failed to locate DT /reserved-memory resource\n");
            return Err(EINVAL);
        };
        let memory = request.iomap_wc()?;
        let size = memory.maxsize();
        if data.console_size == 0 {
            dev_info!(dev, "no zone for the console\n");
            return Err(ENODEV);
        }
        let offset = console_offset(&data, size)?;
        if offset + data.console_size > size {
            dev_err!(dev, "no room for console mem region\n");
            return Err(ENOMEM);
        }
        let memory = Arc::new(memory.into_devres()?);
        let (zone, old) =
            PersistentRamZone::new(memory, offset, data.console_size, 0, data.ecc_size)?;
        pr_info!(
            "using {:#x} bytes, console {:#x} at {:#x}, ecc: {}\n",
            size,
            data.console_size,
            offset,
            data.ecc_size
        );
        if let Some(old) = old {
            pr_info!(
                "the boot before left {} bytes of console;{}",
                old.text.len(),
                &ecc_string(&old)[1..]
            );
            let old = Arc::new(old);
            sysfs::create_dir_all("fs/pstore")?;
            let record = Arc::new(Record(old.clone()));
            sysfs::create_file("fs/pstore/console-ramoops-0", 0o444, record)?;
            OLD.call_once(|| old);
        }
        // For good: sinks are not taken away. One whose driver was unbound
        // writes nowhere.
        CONSOLE.call_once(|| Console(zone));
        #[cfg(target_os = "none")]
        if let Some(sink) = CONSOLE.get()
            && !console::add_sink(sink)
        {
            dev_warn!(dev, "the console has too many sinks already\n");
        }
        Ok(())
    }
}

kernel::module_platform_driver! {
    type: Ramoops,
    name: "ramoops",
    authors: ["Marco Stornelli <marco.stornelli@gmail.com>"],
    description: "RAM Oops/Panic logger/driver",
    license: "GPL",
}
