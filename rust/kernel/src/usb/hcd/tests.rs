// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of the border between the USB core and a controller's driver, with
//! a driver that does as it is told, or not.

use super::*;
use crate::dma::fake;
use crate::error::{EPIPE, EPROTO};

/// What the driver does with a transfer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Manner {
    /// Ends it before `submit` returns.
    Quick,
    /// Leaves it, but ends it when it is cancelled.
    Slow,
    /// Forgets it.
    Bad,
    /// Refuses it.
    Refuse,
    /// Ends it and says that it could not start it.
    Confused,
}

struct Driver {
    manner: SpinLock<Manner>,
    core: SpinLock<Option<Arc<Registration>>>,
    seen: SpinLock<Vec<Transfer>>,
    cancelled: SpinLock<Vec<u64>>,
}

impl Driver {
    fn complete(&self, id: u64, status: Result, actual: u32) -> Result {
        let core = self.core.lock().clone().unwrap();
        core.complete(id, status, actual)
    }
}

impl HostOps for Driver {
    fn ports(&self) -> u8 {
        4
    }
    fn is_super_speed(&self, _port: u8) -> Option<bool> {
        None
    }
    fn port_status(&self, _port: u8) -> Result<PortStatus> {
        Err(EPROTO)
    }
    fn acknowledge(&self, _port: u8, _changes: u16) -> Result {
        Ok(())
    }
    fn set_power(&self, _port: u8, _on: bool) -> Result {
        Ok(())
    }
    fn reset_port(&self, _port: u8, _warm: bool) -> Result {
        Ok(())
    }
    fn disable_port(&self, _port: u8) -> Result {
        Ok(())
    }
    fn enable(&self, _place: Place) -> Result<u8> {
        Ok(1)
    }
    fn address(&self, _slot: u8, _assign: bool) -> Result<u8> {
        Ok(1)
    }
    fn set_packet(&self, _slot: u8, _bytes: u16) -> Result {
        Ok(())
    }
    fn configure(&self, _slot: u8, _drop: &[u8], _add: &[HostEndpoint]) -> Result {
        Ok(())
    }
    fn set_hub(&self, _slot: u8, _hub: Hub) -> Result {
        Ok(())
    }
    fn reset_device(&self, _slot: u8) -> Result {
        Ok(())
    }
    fn release(&self, _slot: u8) {}
    fn submit(&self, transfer: Transfer) -> Result {
        let id = transfer.id;
        self.seen.lock().push(transfer);
        let manner = *self.manner.lock();
        match manner {
            Manner::Quick => self.complete(id, Ok(()), 5),
            Manner::Slow | Manner::Bad => Ok(()),
            Manner::Refuse => Err(EPROTO),
            Manner::Confused => {
                self.complete(id, Err(EPIPE), 0)?;
                Err(EPROTO)
            }
        }
    }
    fn cancel(&self, _slot: u8, _endpoint: u8, id: u64) -> Result {
        self.cancelled.lock().push(id);
        let manner = *self.manner.lock();
        match manner {
            Manner::Slow => self.complete(id, Err(ETIMEDOUT), 0),
            _ => Err(ENOENT),
        }
    }
}

struct Setup {
    driver: Arc<Driver>,
    hcd: Arc<Hcd>,
    events: Arc<SpinLock<Vec<Event>>>,
}

impl Setup {
    fn new(manner: Manner) -> Setup {
        let driver = Arc::new(Driver {
            manner: SpinLock::__new(manner),
            core: SpinLock::__new(None),
            seen: SpinLock::__new(Vec::new()),
            cancelled: SpinLock::__new(Vec::new()),
        });
        let events = Arc::new(SpinLock::__new(Vec::new()));
        let heard = events.clone();
        let core = Registration::with(&fake::device(), driver.clone(), |_| {
            Box::new(move |event| heard.lock().push(event))
        });
        let core = core.unwrap();
        let hcd = core.hcd().unwrap();
        *driver.core.lock() = Some(Arc::new(core));
        Setup {
            driver,
            hcd,
            events,
        }
    }

    /// The driver lets go of the controller.
    fn unregister(&self) {
        let core = self.driver.core.lock().take();
        drop(core);
    }

    /// Start a transfer that says what became of it, each time.
    fn submit(&self, buffer: &Buffer) -> (Result<u64>, Arc<SpinLock<Vec<Outcome>>>) {
        let ended = Arc::new(SpinLock::__new(Vec::new()));
        let told = ended.clone();
        let done = Box::new(move |outcome| told.lock().push(outcome));
        let id = self.hcd.submit(3, 0x81, None, Some((buffer, 8)), done);
        (id, ended)
    }
}

const SECOND: Delta = Delta::from_secs(1);

fn read(length: u16) -> Option<CtrlRequest> {
    Some(CtrlRequest {
        bRequestType: 0x80,
        bRequest: 6,
        wValue: 0,
        wIndex: 0,
        wLength: length,
    })
}

#[test]
fn a_transfer_goes_to_the_driver_as_it_was_asked_for() {
    let setup = Setup::new(Manner::Quick);
    let buffer = setup.hcd.buffer(64).unwrap();
    let data = Some((&buffer, 8));
    assert_eq!(setup.hcd.transfer(3, 0x81, None, data, SECOND), Ok(5));
    assert_eq!(setup.hcd.transfer(3, 0, read(8), data, SECOND), Ok(5));
    // It cannot have moved anything here.
    assert_eq!(setup.hcd.transfer(3, 0, read(0), None, SECOND), Ok(0));
    let none = Some((&buffer, 0));
    assert_eq!(setup.hcd.transfer(3, 0, read(0), none, SECOND), Ok(0));
    let seen = core::mem::take(&mut *setup.driver.seen.lock());
    let pieces = vec![(buffer.dma_address(), 8)];
    assert_eq!((seen[0].slot, seen[0].endpoint), (3, 0x81));
    assert_eq!((&seen[0].data, seen[0].request), (&pieces, None));
    assert_eq!((&seen[1].data, seen[1].request), (&pieces, read(8)));
    assert!(seen[2].data.is_empty() && seen[3].data.is_empty());
    assert!(seen[0].id != seen[1].id && seen[1].id != seen[2].id);

    // More than there is, and a request about something else.
    for (request, len) in [(None, 65), (read(9), 8), (read(8), 0)] {
        let data = Some((&buffer, len));
        assert_eq!(setup.hcd.transfer(3, 0, request, data, SECOND), Err(EINVAL));
    }
    assert_eq!(setup.hcd.transfer(3, 0, read(8), None, SECOND), Err(EINVAL));
    assert!(setup.driver.seen.lock().is_empty());
    setup.unregister();
}

#[test]
fn a_transfer_ends_once() {
    let setup = Setup::new(Manner::Slow);
    let buffer = setup.hcd.buffer(8).unwrap();
    let (id, ended) = setup.submit(&buffer);
    let id = id.unwrap();
    assert_eq!(Arc::strong_count(&buffer), 2, "the core keeps the memory");
    // The driver says that it moved more than it was given.
    setup.driver.complete(id, Ok(()), 4096).unwrap();
    let whole = Outcome {
        status: Ok(()),
        actual: 8,
    };
    assert_eq!(*ended.lock(), [whole]);
    assert_eq!(Arc::strong_count(&buffer), 1);
    for unknown in [id, 0, id + 1] {
        assert_eq!(setup.driver.complete(unknown, Ok(()), 0), Err(ENOENT));
    }
    assert_eq!(ended.lock().len(), 1);
    setup.unregister();
}

#[test]
fn a_transfer_that_does_not_start_is_an_error_or_has_ended() {
    let setup = Setup::new(Manner::Refuse);
    let buffer = setup.hcd.buffer(8).unwrap();
    let (id, ended) = setup.submit(&buffer);
    assert_eq!((id, ended.lock().len()), (Err(EPROTO), 0));
    assert_eq!(Arc::strong_count(&buffer), 1);
    // One of the two, never both.
    *setup.driver.manner.lock() = Manner::Confused;
    let (id, ended) = setup.submit(&buffer);
    assert!(id.is_ok());
    assert_eq!(ended.lock()[0].status, Err(EPIPE));
    setup.unregister();
}

#[test]
fn who_waits_does_not_wait_for_ever() {
    for manner in [Manner::Slow, Manner::Bad] {
        let setup = Setup::new(manner);
        let buffer = setup.hcd.buffer(8).unwrap();
        let data = Some((&buffer, 8));
        let result = setup.hcd.transfer(3, 0x81, None, data, SECOND);
        assert_eq!(result, Err(ETIMEDOUT));
        assert_eq!(setup.driver.cancelled.lock().len(), 1);
        // The driver may remember it later; then it is nothing any more.
        assert_eq!(Arc::strong_count(&buffer), 1);
        let id = setup.driver.seen.lock()[0].id;
        assert_eq!(setup.driver.complete(id, Ok(()), 8), Err(ENOENT));
        setup.unregister();
    }
}

#[test]
fn a_driver_that_goes_leaves_no_transfer() {
    let setup = Setup::new(Manner::Bad);
    let buffer = setup.hcd.buffer(8).unwrap();
    let (first, second) = (setup.submit(&buffer).1, setup.submit(&buffer).1);
    setup.unregister();
    let shut_down = Outcome {
        status: Err(ESHUTDOWN),
        actual: 0,
    };
    assert_eq!((*first.lock()).as_slice(), [shut_down]);
    assert_eq!((*second.lock()).as_slice(), [shut_down]);
    assert_eq!(Arc::strong_count(&buffer), 1);
    // Nobody is asked any more.
    assert!(setup.hcd.is_gone());
    assert_eq!(setup.hcd.ask(|ops| ops.ports()), Err(ENODEV));
    let (id, ended) = setup.submit(&buffer);
    assert_eq!((id, ended.lock().len()), (Err(ESHUTDOWN), 0));
    assert_eq!(setup.driver.seen.lock().len(), 2);
}

#[test]
fn the_core_hears_of_ports() {
    let setup = Setup::new(Manner::Quick);
    assert_eq!(setup.hcd.ask(|ops| ops.ports()), Ok(4));
    let core = setup.driver.core.lock().clone().unwrap();
    core.start();
    core.port_changed(2);
    assert_eq!(*setup.events.lock(), [Event::Started, Event::Port(2)]);
    drop(core);
    setup.unregister();
    assert_eq!(setup.events.lock()[2..], [Event::Gone]);
}
