// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Firmware for devices, as Linux's `kernel::firmware`:
//! [`Firmware::request`] finds a file by name, first among the firmware
//! built into the kernel ([`add_builtin`], Linux's
//! `CONFIG_EXTRA_FIRMWARE`), then through the loader the kernel installs
//! ([`set_loader`]: Kestrel's reads Linux's `/lib/firmware` paths from
//! the root file system).
//!
//! Where Kestrel differs from Linux: names are relative paths without
//! `..` (anything else is `EINVAL`, never looked for), and there is no
//! user-space fallback (`/sys/class/firmware`).

use rust_alloc::string::{String, ToString};
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use kestrel_core::sync::SpinLock;

use crate::device::Device;
use crate::error::{EINVAL, ENOENT, Error, Result};
use crate::str::CStr;

/// What reads a firmware file by name, if it is there.
pub type Loader = fn(&str) -> Option<Vec<u8>>;

static LOADER: SpinLock<Option<Loader>> = SpinLock::new(None);
static BUILTIN: SpinLock<Vec<(String, Arc<[u8]>)>> = SpinLock::new(Vec::new());

/// Have `loader` look for the firmware not built in.
pub fn set_loader(loader: Loader) {
    *LOADER.lock() = Some(loader);
}

/// Build `data` in as the firmware `name`, replacing any of that name.
pub fn add_builtin(name: &str, data: Vec<u8>) {
    let mut builtin = BUILTIN.lock();
    builtin.retain(|(there, _)| there != name);
    builtin.push((name.to_string(), data.into()));
}

/// Remove the firmware built in as `name`.
pub fn remove_builtin(name: &str) {
    BUILTIN.lock().retain(|(there, _)| there != name);
}

/// Whether `name` may be looked for: a relative path that stays below
/// the firmware directory.
fn valid(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('/') && !name.split('/').any(|part| part == "..")
}

/// A firmware file, read whole.
pub struct Firmware(Arc<[u8]>);

impl Firmware {
    fn find(name: &CStr) -> Result<Firmware> {
        let name = name.to_str().map_err(|_| EINVAL)?;
        if !valid(name) {
            return Err(EINVAL);
        }
        let builtin = BUILTIN
            .lock()
            .iter()
            .find(|(there, _)| there == name)
            .map(|(_, data)| data.clone());
        if let Some(data) = builtin {
            return Ok(Firmware(data));
        }
        // Read without the lock held: the loader sleeps.
        let loader = *LOADER.lock();
        loader
            .and_then(|loader| loader(name))
            .map(|data| Firmware(data.into()))
            .ok_or(ENOENT)
    }

    /// The firmware `name` for `dev`; says so when it cannot be had, as
    /// Linux's `request_firmware` does.
    pub fn request(name: &CStr, dev: &Device) -> Result<Firmware> {
        Firmware::find(name).inspect_err(|error: &Error| {
            crate::dev_warn!(
                dev,
                "Direct firmware load for {} failed with error {}\n",
                name.to_str().unwrap_or("?"),
                error.to_errno()
            );
        })
    }

    /// [`Firmware::request`] without the warning.
    pub fn request_nowarn(name: &CStr, _dev: &Device) -> Result<Firmware> {
        Firmware::find(name)
    }

    /// The firmware's bytes.
    pub fn data(&self) -> &[u8] {
        &self.0
    }

    /// Its size in bytes.
    pub fn size(&self) -> usize {
        self.0.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_alloc::vec;

    #[test]
    fn firmware_comes_from_the_kernel_or_the_loader() {
        let dev = crate::device::Device::from_inner(crate::device::DeviceInner::new(
            crate::str::CString::try_from_str("fw-test").unwrap(),
            None,
        ));
        add_builtin("vendor/built-in.bin", vec![1, 2, 3]);
        let fw = Firmware::request(c"vendor/built-in.bin", &dev).unwrap();
        assert_eq!((fw.data(), fw.size()), (&[1, 2, 3][..], 3));
        assert_eq!(
            Firmware::request(c"vendor/none.bin", &dev).err(),
            Some(ENOENT)
        );
        for bad in [c"", c"/lib/firmware/x.bin", c"../x.bin", c"a/../../x.bin"] {
            assert_eq!(Firmware::request_nowarn(bad, &dev).err(), Some(EINVAL));
        }
        fn loader(name: &str) -> Option<Vec<u8>> {
            (name == "vendor/loaded.bin").then(|| vec![9; 5])
        }
        set_loader(loader);
        assert_eq!(
            Firmware::request(c"vendor/loaded.bin", &dev)
                .unwrap()
                .size(),
            5
        );
        // What is built in comes first.
        add_builtin("vendor/loaded.bin", vec![7]);
        assert_eq!(
            Firmware::request(c"vendor/loaded.bin", &dev)
                .unwrap()
                .data(),
            [7]
        );
        remove_builtin("vendor/loaded.bin");
        remove_builtin("vendor/built-in.bin");
        assert_eq!(
            Firmware::request(c"vendor/loaded.bin", &dev)
                .unwrap()
                .size(),
            5
        );
    }
}
