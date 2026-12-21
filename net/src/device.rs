// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The kernel's network devices, as Linux's `register_netdev`: a driver
//! registers its [`Link`] here, under a name made from a template
//! (`eth%d` gives the lowest free `eth0`, `eth1`, ...), and hands what it
//! receives to its [`Registration`]. It need not know about stacks: the
//! stack of the first network namespace, once the kernel names it with
//! [`set_home`], takes every device as an [`Interface`] (a new namespace
//! has only loopback, as on Linux). Dropping the registration takes the
//! interface away.
//!
//! The stack holds the link, so the link must not hold its own
//! registration, or neither would ever go: the driver keeps the
//! registration beside it.

use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use kestrel_core::sync::SpinLock;

use crate::{Interface, Link, Stack};

struct Entry {
    name: String,
    link: Arc<dyn Link>,
    /// The stack and interface it is part of, once there is a home.
    place: SpinLock<Option<(Arc<Stack>, Arc<Interface>)>>,
}

static DEVICES: SpinLock<Vec<Arc<Entry>>> = SpinLock::new(Vec::new());
static HOME: SpinLock<Option<Arc<Stack>>> = SpinLock::new(None);

/// What a driver holds for a registered device.
pub struct Registration {
    entry: Arc<Entry>,
}

impl Registration {
    /// The device's name.
    pub fn name(&self) -> &str {
        &self.entry.name
    }

    /// The interface it is, once a stack has taken it.
    pub fn interface(&self) -> Option<Arc<Interface>> {
        self.entry
            .place
            .lock()
            .as_ref()
            .map(|(_, interface)| interface.clone())
    }

    /// A frame arrived: to the stack, if one has the device (as Linux's
    /// `netif_receive_skb`). Call it from a task, with no lock held that
    /// sending takes: the stack may answer through the link at once.
    pub fn receive(&self, frame: &[u8]) {
        receive(&self.entry, frame);
    }

    /// A handle that receives for the device while it is registered. It
    /// holds the device weakly, so a link may keep one without keeping
    /// itself alive.
    pub fn receiver(&self) -> Receiver {
        Receiver {
            entry: Arc::downgrade(&self.entry),
        }
    }
}

fn receive(entry: &Entry, frame: &[u8]) {
    let place = entry.place.lock().clone();
    if let Some((stack, interface)) = place {
        stack.receive_frame(&interface, frame);
    }
}

fn notify_peers(entry: &Entry) {
    let place = entry.place.lock().clone();
    if let Some((_, interface)) = place {
        interface.notify_peers();
    }
}

/// See [`Registration::receiver`].
#[derive(Clone)]
pub struct Receiver {
    entry: Weak<Entry>,
}

impl Receiver {
    /// As [`Registration::receive`]; nothing once the device is gone.
    pub fn receive(&self, frame: &[u8]) {
        if let Some(entry) = self.entry.upgrade() {
            receive(&entry, frame);
        }
    }

    /// The device moved: its interface tells the neighbours (Linux's
    /// `netdev_notify_peers`, see [`Interface::notify_peers`]).
    pub fn notify_peers(&self) {
        if let Some(entry) = self.entry.upgrade() {
            notify_peers(&entry);
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        DEVICES
            .lock()
            .retain(|entry| !Arc::ptr_eq(entry, &self.entry));
        let place = self.entry.place.lock().take();
        if let Some((stack, interface)) = place {
            stack.detach(interface.index());
        }
    }
}

/// The name `template` gives with the devices there are: its `%d` is the
/// lowest number not taken; a template without one is the name itself.
fn name_for(template: &str, devices: &[Arc<Entry>]) -> Option<String> {
    let Some((before, after)) = template.split_once("%d") else {
        return (!devices.iter().any(|entry| entry.name == template)).then(|| template.to_string());
    };
    (0..u32::MAX)
        .map(|number| alloc::format!("{before}{number}{after}"))
        .find(|name| !devices.iter().any(|entry| entry.name == *name))
}

/// Register `link` under a name made from `template`; `None` if the name
/// (without `%d`) is taken.
pub fn register(template: &str, link: Arc<dyn Link>) -> Option<Registration> {
    let entry = {
        let mut devices = DEVICES.lock();
        let name = name_for(template, &devices)?;
        let entry = Arc::new(Entry {
            name,
            link,
            place: SpinLock::new(None),
        });
        devices.push(entry.clone());
        entry
    };
    let home = HOME.lock().clone();
    if let Some(stack) = home {
        settle(&stack, &entry);
    }
    Some(Registration { entry })
}

/// Make `entry` an interface of `stack`, unless it is one already.
fn settle(stack: &Arc<Stack>, entry: &Arc<Entry>) {
    let mut place = entry.place.lock();
    if place.is_none() {
        let interface = stack.attach(&entry.name, entry.link.clone());
        *place = Some((stack.clone(), interface));
    }
}

/// Make `stack` the one devices join, and give it those registered so far.
pub fn set_home(stack: Arc<Stack>) {
    *HOME.lock() = Some(stack.clone());
    let devices = DEVICES.lock().clone();
    for entry in devices {
        settle(&stack, &entry);
    }
}

/// The names of the registered devices.
pub fn names() -> Vec<String> {
    DEVICES
        .lock()
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Hooks;
    use crate::ether::Mac;
    use core::time::Duration;

    struct Quiet(Mac);

    impl Link for Quiet {
        fn transmit(&self, _frame: Vec<u8>) {}
        fn mac(&self) -> Mac {
            self.0
        }
    }

    fn stack() -> Arc<Stack> {
        fn nothing() {}
        fn now() -> Duration {
            Duration::ZERO
        }
        Stack::new(
            1,
            Hooks {
                now,
                changed: nothing,
                timer_armed: nothing,
            },
        )
    }

    // One test, since the registry is global.
    #[test]
    fn devices_get_names_and_join_their_home_stack() {
        let first = register("eth%d", Arc::new(Quiet([2, 0, 0, 0, 0, 1]))).unwrap();
        let second = register("eth%d", Arc::new(Quiet([2, 0, 0, 0, 0, 2]))).unwrap();
        assert_eq!((first.name(), second.name()), ("eth0", "eth1"));
        assert!(register("eth1", Arc::new(Quiet([2; 6]))).is_none());
        // No home yet: no interface, and what arrives goes nowhere.
        assert!(first.interface().is_none());
        first.receive(&[0; 60]);

        let home = stack();
        set_home(home.clone());
        let joined: Vec<String> = home
            .interfaces()
            .iter()
            .map(|interface| interface.name().to_string())
            .collect();
        assert_eq!(joined, ["eth0", "eth1"]);
        assert_eq!(first.interface().unwrap().mac(), [2, 0, 0, 0, 0, 1]);
        let late = register("wlan%d", Arc::new(Quiet([2, 0, 0, 0, 0, 3]))).unwrap();
        assert_eq!(late.interface().unwrap().name(), "wlan0");
        let eth0 = first.interface().unwrap();
        let received = || {
            eth0.stats
                .rx_packets
                .load(core::sync::atomic::Ordering::Relaxed)
        };
        first.receive(&[0; 60]);
        assert_eq!(received(), 1);
        let receiver = first.receiver();
        receiver.receive(&[0; 60]);
        assert_eq!(received(), 2);

        // Going, a device leaves the stack, and its name is free again;
        // its receiver does nothing then.
        drop(first);
        receiver.receive(&[0; 60]);
        assert_eq!(received(), 2);
        assert_eq!(home.interfaces().len(), 2);
        assert_eq!(names(), ["eth1", "wlan0"]);
        let again = register("eth%d", Arc::new(Quiet([2, 0, 0, 0, 0, 4]))).unwrap();
        assert_eq!(again.name(), "eth0");
        drop((second, late, again));
        assert!(home.interfaces().is_empty());
        assert!(names().is_empty());
    }
}
