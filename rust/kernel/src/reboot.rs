// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Restarting and powering off, as Linux's `kernel/reboot.c` offers them
//! to drivers: a chain of notifiers called before the machine goes down.
//!
//! Linux's Rust crate has no reboot API; this one is Kestrel's, shaped like
//! the C one (`register_reboot_notifier`, `SYS_RESTART`, `reboot_mode`).
//! Drivers use it to leave their hardware ready for what comes next: a
//! PMIC set to reset rather than power off, the reason for the restart
//! written where the boot loader reads it.

use core::sync::atomic::{AtomicU64, Ordering};

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::sync::SpinLock;

/// What the machine is about to do (`include/linux/notifier.h`).
pub const SYS_RESTART: u64 = 0x0001;
pub const SYS_HALT: u64 = 0x0002;
pub const SYS_POWER_OFF: u64 = 0x0003;

/// How hard a restart is, Linux's `enum reboot_mode`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RebootMode {
    Cold,
    Warm,
    Hard,
    Soft,
    Gpio,
}

/// The mode of the next restart. Linux takes it from `reboot=` on its
/// command line; Kestrel's `reboot=` means something else, so it is cold,
/// Linux's default.
pub fn reboot_mode() -> RebootMode {
    RebootMode::Cold
}

/// What a driver does before the machine restarts, halts or powers off.
pub trait RebootNotifier: Send + Sync {
    /// Called with `SYS_RESTART`, `SYS_HALT` or `SYS_POWER_OFF`, and for a
    /// restart the command it was given (`reboot bootloader`), if any.
    /// Runs in a task with the other CPUs still running.
    fn notify(&self, action: u64, cmd: Option<&str>);
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);
static NOTIFIERS: SpinLock<Vec<(u64, Arc<dyn RebootNotifier>)>> = SpinLock::__new(Vec::new());

/// A registered notifier; dropping it unregisters it
/// (`unregister_reboot_notifier`).
pub struct NotifierRegistration {
    id: u64,
}

impl Drop for NotifierRegistration {
    fn drop(&mut self) {
        NOTIFIERS.lock().retain(|(id, _)| *id != self.id);
    }
}

/// Call `notifier` before the machine goes down, after the notifiers
/// registered before it (`register_reboot_notifier`).
pub fn register_reboot_notifier(notifier: Arc<dyn RebootNotifier>) -> NotifierRegistration {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    NOTIFIERS.lock().push((id, notifier));
    NotifierRegistration { id }
}

/// Call the notifiers with `action` and `cmd`, in the order they were
/// registered. The list is copied first, so a notifier may unregister.
pub fn call_reboot_notifiers(action: u64, cmd: Option<&str>) {
    let notifiers: Vec<_> = NOTIFIERS
        .lock()
        .iter()
        .map(|(_, notifier)| notifier.clone())
        .collect();
    for notifier in notifiers {
        notifier.notify(action, cmd);
    }
}

/// Restart the machine, after telling the drivers (`kernel_restart`).
/// `cmd` is the command `reboot(2)` was given, such as `bootloader`.
#[cfg(target_os = "none")]
pub fn kernel_restart(cmd: Option<&str>) -> ! {
    call_reboot_notifiers(SYS_RESTART, cmd);
    crate::driver::bus::device_shutdown();
    kestrel_core::power::reset()
}

/// Stop the machine, after telling the drivers (`kernel_halt`). Under
/// QEMU that ends the emulator; real hardware stops running.
#[cfg(target_os = "none")]
pub fn kernel_halt() -> ! {
    call_reboot_notifiers(SYS_HALT, None);
    crate::driver::bus::device_shutdown();
    kestrel_core::power::exit(kestrel_core::power::ExitCode::Success)
}

/// Switch the machine off, after telling the drivers
/// (`kernel_power_off`). The core has no way to cut the power yet, so
/// it stops the machine as [`kernel_halt`] does; QEMU ends.
#[cfg(target_os = "none")]
pub fn kernel_power_off() -> ! {
    call_reboot_notifiers(SYS_POWER_OFF, None);
    crate::driver::bus::device_shutdown();
    kestrel_core::power::exit(kestrel_core::power::ExitCode::Success)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Log(SpinLock<Vec<(u64, Option<rust_alloc::string::String>)>>);

    impl RebootNotifier for Log {
        fn notify(&self, action: u64, cmd: Option<&str>) {
            self.0.lock().push((action, cmd.map(Into::into)));
        }
    }

    #[test]
    fn notifiers_run_until_unregistered() {
        let log = Arc::new(Log(SpinLock::__new(Vec::new())));
        let registration = register_reboot_notifier(log.clone());
        call_reboot_notifiers(SYS_RESTART, Some("bootloader"));
        call_reboot_notifiers(SYS_POWER_OFF, None);
        drop(registration);
        call_reboot_notifiers(SYS_RESTART, None);
        assert_eq!(
            *log.0.lock(),
            [
                (SYS_RESTART, Some("bootloader".into())),
                (SYS_POWER_OFF, None)
            ]
        );
    }
}
