// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2011-2014, Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/nvme/host/pci.c and core.c
// (GPL-2.0-only), onto kestrel-rfl.

//! The admin queue: commands about the controller, one caller waiting for
//! each, and the events the controller tells of by itself.

use alloc::boxed::Box;
use alloc::vec::Vec;

use kernel::device;
use kernel::dma::{BufferPool, DmaDevice};
use kernel::error::code::{ENODEV, ETIMEDOUT};
use kernel::prelude::*;
use kernel::sync::aref::ARef;
use kernel::sync::{SpinLock, WaitQueue};
use kernel::time::Delta;

use crate::queue::Queue;
use crate::spec::{Command, Completion, IDENTIFY_LEN, Status, admin_op, aer, reg};

/// Entries of the admin queue (`NVME_AQ_DEPTH`).
pub const AQ_DEPTH: u16 = 32;
/// Commands that callers wait for (`NVME_AQ_MQ_TAG_DEPTH`): one entry of
/// the queue stays free, one is for the event request.
const TAGS: usize = AQ_DEPTH as usize - 2;
/// The identifier of the event request, which is no caller's
/// (`NVME_AQ_BLK_MQ_DEPTH`).
const EVENT_ID: u16 = AQ_DEPTH - 1;
/// How long a command may take (`NVME_ADMIN_TIMEOUT`).
const TIMEOUT_SECS: i64 = 60;

/// Why a command did not do what it was to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The controller refused it, or failed.
    Status(Status),
    /// It did not get as far, or no answer came.
    Host(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Failure {
        Failure::Host(error)
    }
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        match failure {
            Failure::Status(status) => status.error(),
            Failure::Host(error) => error,
        }
    }
}

/// Where a command is.
#[derive(Clone, Copy)]
enum Tag {
    Free,
    /// The controller has it.
    Sent,
    /// It is done, and its caller has not looked yet.
    Done(Completion),
    /// Its caller gave up. The controller may still answer.
    Abandoned,
}

/// What to do on an event, given the result of the event request.
type OnEvent = Box<dyn Fn(u32) + Send + Sync>;

/// The admin queue.
pub struct Admin {
    dev: ARef<device::Device>,
    dma: DmaDevice,
    queue: Queue,
    tags: SpinLock<[Tag; TAGS]>,
    changed: WaitQueue,
    pool: BufferPool,
    on_event: SpinLock<Option<alloc::sync::Arc<OnEvent>>>,
}

impl Admin {
    /// The commands of `queue`.
    pub fn new(dev: ARef<device::Device>, dma: DmaDevice, queue: Queue) -> Admin {
        Admin {
            dev,
            dma,
            queue,
            tags: SpinLock::__new([Tag::Free; TAGS]),
            changed: WaitQueue::new(),
            pool: BufferPool::new(),
            on_event: SpinLock::__new(None),
        }
    }

    /// The queue.
    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    /// The device, for messages.
    pub fn dev(&self) -> &device::Device {
        &self.dev
    }

    /// Send `command` and wait for its result (`nvme_submit_sync_cmd`).
    pub fn command(&self, mut command: Command) -> Result<u32, Failure> {
        let tag = self.changed.wait_until(|| {
            let mut tags = self.tags.lock();
            let free = tags.iter().position(|tag| matches!(tag, Tag::Free))?;
            tags[free] = Tag::Sent;
            Some(free)
        });
        command.set_id(tag as u16);
        if let Err(error) = self.queue.submit(&command) {
            self.release(tag);
            return Err(error.into());
        }
        let done = self
            .changed
            .wait_until_timeout(Delta::from_secs(TIMEOUT_SECS), || {
                match self.tags.lock()[tag] {
                    Tag::Done(completion) => Some(completion),
                    _ => None,
                }
            });
        let Some(completion) = done else {
            self.tags.lock()[tag] = Tag::Abandoned;
            kernel::dev_err!(
                &*self.dev,
                "admin command {:#04x} timed out\n",
                command.opcode()
            );
            return Err(ETIMEDOUT.into());
        };
        self.release(tag);
        if completion.status.is_ok() {
            Ok(completion.result)
        } else {
            Err(Failure::Status(completion.status))
        }
    }

    fn release(&self, tag: usize) {
        self.tags.lock()[tag] = Tag::Free;
        self.changed.wake_all();
    }

    /// Send `command`, which has the controller write `len` bytes, a page
    /// at most, and give those.
    pub fn read(&self, mut command: Command, len: usize) -> Result<Vec<u8>, Failure> {
        let buffer = self.pool.get(&self.dma, IDENTIFY_LEN)?;
        // What the last command left is not this one's answer.
        buffer.write_bytes(0, &alloc::vec![0; len])?;
        command.set_prps(buffer.dma_address(), 0);
        match self.command(command) {
            Ok(_) => {
                let mut bytes = alloc::vec![0; len];
                buffer.read_bytes(0, &mut bytes)?;
                Ok(bytes)
            }
            Err(Failure::Host(error)) => {
                // The controller may still write there: nobody else gets
                // the buffer.
                core::mem::forget(buffer);
                Err(error.into())
            }
            Err(status) => Err(status),
        }
    }

    /// Have the controller tell of events, and call `handler` for each:
    /// from the interrupt handler, where it must not wait.
    pub fn listen(&self, handler: OnEvent) -> Result {
        *self.on_event.lock() = Some(alloc::sync::Arc::new(handler));
        self.request_event()
    }

    /// Call no handler any more.
    pub fn stop_listening(&self) {
        let handler = self.on_event.lock().take();
        drop(handler);
    }

    /// `nvme_pci_submit_async_event`.
    fn request_event(&self) -> Result {
        let mut command = Command::new(admin_op::ASYNC_EVENT, 0);
        command.set_id(EVENT_ID);
        self.queue.submit(&command)
    }

    /// Take what has completed (`nvme_irq`): whether anything had.
    pub fn poll(&self) -> bool {
        let mut done = Vec::new();
        let found = self.queue.poll(|completion| done.push(completion));
        for completion in done {
            if completion.id == EVENT_ID {
                self.event(completion);
                continue;
            }
            let mut tags = self.tags.lock();
            match tags.get_mut(usize::from(completion.id)) {
                Some(tag @ Tag::Sent) => *tag = Tag::Done(completion),
                Some(tag @ Tag::Abandoned) => *tag = Tag::Free,
                _ => kernel::dev_warn!(
                    &*self.dev,
                    "invalid id {} completed on queue 0\n",
                    completion.id
                ),
            }
        }
        self.changed.wake_all();
        found.unwrap_or(false)
    }

    /// `nvme_complete_async_event`.
    fn event(&self, completion: Completion) {
        if !completion.status.is_ok() {
            // The controller gave the request back: at its end, or because
            // it does not do events.
            return;
        }
        let result = completion.result;
        match result & 7 {
            aer::ERROR | aer::SMART => {
                kernel::dev_warn!(&*self.dev, "the controller reports event {:#x}\n", result)
            }
            _ => {}
        }
        let handler = self.on_event.lock().clone();
        if let Some(handler) = handler {
            handler(result);
            if let Err(error) = self.request_event() {
                kernel::dev_warn!(&*self.dev, "no more events: {:?}\n", error);
            }
        }
    }
}

/// Wait until the bits `mask` of the controller's status are `value`
/// (`nvme_wait_ready`), for `timeout` at most.
pub fn wait_ready(
    dev: &device::Device,
    registers: &crate::queue::Registers,
    mask: u32,
    value: u32,
    timeout: Delta,
    what: &str,
) -> Result {
    let start = kernel::time::Instant::<kernel::time::Monotonic>::now();
    loop {
        let csts = registers.read32(reg::CSTS)?;
        if csts == !0 {
            return Err(ENODEV);
        }
        if csts & mask == value {
            return Ok(());
        }
        if start.elapsed().as_nanos() > timeout.as_nanos() {
            kernel::dev_err!(
                dev,
                "Device not ready; aborting {}, CSTS={:#x}\n",
                what,
                csts
            );
            return Err(ENODEV);
        }
        // Some disks take longer than a driver's call may. This wait has an
        // end of its own, so it does not count as hanging.
        kernel::isolation::outside(|| kernel::time::delay::fsleep(Delta::from_millis(1)));
    }
}
