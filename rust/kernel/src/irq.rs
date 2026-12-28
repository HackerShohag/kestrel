// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Interrupt handlers.
//!
//! A driver asks its bus for an interrupt (`pdev.request_irq_by_index`)
//! with a handler. Kestrel's core takes the interrupt, masks it and wakes
//! the handler's task; the handler runs there, in safe code, never in the
//! core's interrupt context. A [`Registration`]'s handler runs on the
//! async executor of the CPU that registered it and must not sleep, as in
//! Linux. A [`ThreadedRegistration`]'s runs in a kernel task of its own,
//! and its threaded part may sleep.
//!
//! Unlike Linux, handlers own what they use (`'static`): they run in
//! another task, which cannot borrow from the driver. Dropping a
//! registration stops the handler and waits for a running call to end.
//!
//! The task is the kernel's. The handler of a driver in a domain runs in
//! the domain, by a call for each interrupt ([`crate::isolation`]); when
//! the driver fails, its interrupts are revoked, which ends the task.

use core::marker::PhantomData;
use core::sync::atomic::{AtomicBool, Ordering};

use kestrel_core::exchange::Loaned;
use kestrel_core::sync::SpinLock;
use rust_alloc::sync::Arc;

use crate::device::property::FwNode;
use crate::device::{Bound, Device};
use crate::error::{Error, Result};
use crate::init::PinInit;
use crate::isolation::{Owned, lend};
use crate::str::CStr;

pub mod domain;

/// Flags for requesting an interrupt.
pub mod flags {
    /// Flags, Linux's `IRQF_*`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Flags(u32);

    impl core::ops::BitOr for Flags {
        type Output = Flags;
        fn bitor(self, other: Flags) -> Flags {
            Flags(self.0 | other.0)
        }
    }

    impl Flags {
        /// Keep the trigger the firmware describes.
        pub const TRIGGER_NONE: Flags = Flags(0);
        /// Rising edge.
        pub const TRIGGER_RISING: Flags = Flags(1);
        /// Falling edge.
        pub const TRIGGER_FALLING: Flags = Flags(2);
        /// High level.
        pub const TRIGGER_HIGH: Flags = Flags(4);
        /// Low level.
        pub const TRIGGER_LOW: Flags = Flags(8);
        /// Shared with other devices.
        pub const SHARED: Flags = Flags(0x80);
        /// Keep the line masked until the threaded handler has run.
        pub const ONESHOT: Flags = Flags(0x2000);
        /// Not disabled across suspend.
        pub const NO_SUSPEND: Flags = Flags(0x4000);
        /// Never threaded.
        pub const NO_THREAD: Flags = Flags(0x10000);

        /// The flags as a number.
        pub fn as_raw(self) -> u32 {
            self.0
        }
    }
}

pub use flags::Flags;

/// What a handler did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqReturn {
    /// The interrupt was not this device's.
    None,
    /// The interrupt was handled.
    Handled,
}

/// What the first part of a threaded handler did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadedIrqReturn {
    /// The interrupt was not this device's.
    None,
    /// The interrupt was handled.
    Handled,
    /// Run the threaded part.
    WakeThread,
}

/// An interrupt handler.
pub trait Handler: Sync {
    /// Handle the interrupt. Must not sleep.
    fn handle(&self) -> IrqReturn;
}

impl<T: ?Sized + Handler + Send> Handler for crate::sync::Arc<T> {
    fn handle(&self) -> IrqReturn {
        T::handle(self)
    }
}

impl<T: ?Sized + Handler> Handler for crate::alloc::KBox<T> {
    fn handle(&self) -> IrqReturn {
        T::handle(self)
    }
}

/// A handler with a part that may sleep.
pub trait ThreadedHandler: Sync {
    /// The first part, which must not sleep.
    fn handle(&self) -> ThreadedIrqReturn {
        ThreadedIrqReturn::WakeThread
    }
    /// The part that may sleep.
    fn handle_threaded(&self) -> IrqReturn;
}

impl<T: ?Sized + ThreadedHandler + Send> ThreadedHandler for crate::sync::Arc<T> {
    fn handle(&self) -> ThreadedIrqReturn {
        T::handle(self)
    }
    fn handle_threaded(&self) -> IrqReturn {
        T::handle_threaded(self)
    }
}

/// Where an interrupt comes from, as the firmware describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// A shared peripheral interrupt of the GIC, numbered as device trees
    /// number them (the first is 0), and whether it is level-triggered.
    Spi { number: u32, level: bool },
    /// A legacy interrupt of a PC (ISA), routed as the firmware's tables
    /// say.
    Isa(u8),
    /// An interrupt of a controller with an interrupt [`domain`], by its
    /// virtual number.
    Virtual(u32),
    /// An interrupt of a bound PCI function (by its requester identifier
    /// on segment 0): its legacy pin, its MSI, or MSI-X table entry
    /// `entry`.
    Pci {
        requester: u16,
        kind: crate::pci::IrqType,
        entry: u16,
    },
    /// Something Kestrel cannot route.
    Unsupported,
}

impl Source {
    /// The number Linux would show for it: the GIC's interrupt identifier.
    pub fn irq(self) -> u32 {
        match self {
            Source::Spi { number, .. } => number + 32,
            Source::Isa(irq) => u32::from(irq),
            Source::Virtual(virq) => virq,
            // Linux numbers these from the interrupt domain of the bridge;
            // a number of its own for each function and entry.
            Source::Pci {
                requester, entry, ..
            } => 0x1_0000 + u32::from(requester) * 0x800 + u32::from(entry),
            Source::Unsupported => 0,
        }
    }
}

/// A request for an interrupt of a bound device.
pub struct IrqRequest<'a> {
    dev: &'a Device<Bound>,
    source: Source,
}

impl<'a> IrqRequest<'a> {
    pub(crate) fn new(dev: &'a Device<Bound>, source: Source) -> IrqRequest<'a> {
        IrqRequest { dev, source }
    }

    /// A request for virtual interrupt `virq`, a number from
    /// `gpiod_to_irq` or a domain's mapping, which Linux drivers pass to
    /// `request_irq`. Requesting it fails if somebody holds it.
    pub fn from_virq(dev: &'a Device<Bound>, virq: u32) -> IrqRequest<'a> {
        IrqRequest::new(dev, Source::Virtual(virq))
    }

    /// Interrupt `index` of `node`, a node of the device's own or below
    /// it (a button of `gpio-keys`), Linux's `of_irq_get`. `ENXIO` if it
    /// has none, `EPROBE_DEFER` while its controller has no domain.
    pub fn of_irq_get(dev: &'a Device<Bound>, node: &FwNode, index: u32) -> Result<IrqRequest<'a>> {
        crate::platform::node_irq(node, Some(index), None)
            .map(|source| IrqRequest::new(dev, source))
    }

    /// The interrupt of `node` called `name`, Linux's
    /// `of_irq_get_byname`.
    pub fn of_irq_get_byname(
        dev: &'a Device<Bound>,
        node: &FwNode,
        name: &CStr,
    ) -> Result<IrqRequest<'a>> {
        crate::platform::node_irq(node, None, Some(name)).map(|source| IrqRequest::new(dev, source))
    }

    /// The interrupt's number.
    pub fn irq(&self) -> u32 {
        self.source.irq()
    }

    /// The device that asked for it.
    pub fn dev(&self) -> &'a Device<Bound> {
        self.dev
    }
}

/// What the dispatching task calls.
trait Dispatch: Send + Sync + 'static {
    fn dispatch(&self);
}

struct Hard<T>(T);

impl<T: Handler + Send + 'static> Dispatch for Hard<T> {
    fn dispatch(&self) {
        let _ = self.0.handle();
    }
}

struct Threaded<T>(T);

impl<T: ThreadedHandler + Send + 'static> Dispatch for Threaded<T> {
    fn dispatch(&self) {
        if self.0.handle() == ThreadedIrqReturn::WakeThread {
            let _ = self.0.handle_threaded();
        }
    }
}

/// The handler's side of a registration, in the driver's domain.
struct Shared<D> {
    dispatch: D,
    stop: AtomicBool,
    running: AtomicBool,
}

impl<D: Dispatch> Shared<D> {
    /// Run the handler once, unless the registration is being dropped.
    /// `running` is set before `stop` is read, and the dropping side sets
    /// `stop` before it reads `running` (both sequentially consistent),
    /// so either the drop sees the call or the call sees the stop.
    fn fire(&self) {
        self.running.store(true, Ordering::SeqCst);
        if !self.stop.load(Ordering::SeqCst) {
            self.dispatch.dispatch();
        }
        self.running.store(false, Ordering::SeqCst);
    }

    fn synchronize(&self) {
        while self.running.load(Ordering::SeqCst) {
            core::hint::spin_loop();
        }
    }
}

/// The kernel's side of a registration: the interrupt, which its task waits
/// for.
struct Wire {
    /// `None` once the registration is dropped, which ends the task.
    line: SpinLock<Option<backend::Line>>,
    /// Of the task, to tell it.
    waker: SpinLock<Option<core::task::Waker>>,
}

impl Wire {
    fn cut(&self) {
        let line = self.line.lock().take();
        drop(line);
        let waker = self.waker.lock().take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// A registration of either kind.
struct Request<D: Dispatch> {
    shared: Arc<Shared<D>>,
    /// What the task runs the handler through (the simulated interrupts of
    /// host tests call it directly).
    #[cfg_attr(not(target_os = "none"), allow(dead_code))]
    lent: Loaned<Arc<Shared<D>>>,
    wire: Owned<Arc<Wire>>,
}

impl<D: Dispatch> Drop for Request<D> {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.wire.with(|wire| wire.cut());
        self.shared.synchronize();
    }
}

fn start<D: Dispatch>(
    source: Source,
    flags: Flags,
    name: &'static CStr,
    dispatch: D,
    threaded: bool,
) -> Result<Request<D>> {
    // Claimed by the driver's domain, so that the interrupt is taken away
    // from it if it fails.
    let line = backend::Line::claim(source, flags.as_raw() & domain::IRQ_TYPE_SENSE_MASK)?;
    let wire = Owned::make(|| {
        Ok(Arc::new(Wire {
            line: SpinLock::new(Some(line)),
            waker: SpinLock::new(None),
        }))
    })?;
    let shared = Arc::new(Shared {
        dispatch,
        stop: AtomicBool::new(false),
        running: AtomicBool::new(false),
    });
    let request = Request {
        lent: lend(shared.clone())?,
        wire,
        shared,
    };
    backend::run(&request, name, threaded)?;
    Ok(request)
}

/// An interrupt handler registration. The handler runs until it is
/// dropped.
pub struct Registration<'a, T: Handler + Send + 'static> {
    request: Request<Hard<T>>,
    _device: PhantomData<&'a ()>,
}

impl<'a, T: Handler + Send + 'static> Registration<'a, T> {
    /// Run `handler` on the interrupt of `request`. The trigger is the
    /// one the firmware describes; `flags` other than that are accepted.
    pub fn new(
        request: IrqRequest<'a>,
        flags: Flags,
        name: &'static CStr,
        handler: impl PinInit<T, Error> + 'a,
    ) -> impl PinInit<Registration<'a, T>, Error> + 'a {
        crate::init::pin_init_from_fn(move || {
            let handler = handler.__pinned_init()?;
            Ok(Registration {
                request: start(request.source, flags, name, Hard(handler), false)?,
                _device: PhantomData,
            })
        })
    }

    /// The handler.
    pub fn handler(&self) -> &T {
        &self.request.shared.dispatch.0
    }

    /// Wait until a call of the handler that is running has ended.
    pub fn synchronize(&self) {
        self.request.shared.synchronize()
    }
}

/// A threaded interrupt handler registration.
pub struct ThreadedRegistration<'a, T: ThreadedHandler + Send + 'static> {
    request: Request<Threaded<T>>,
    _device: PhantomData<&'a ()>,
}

impl<'a, T: ThreadedHandler + Send + 'static> ThreadedRegistration<'a, T> {
    /// Run `handler` on the interrupt of `request`, in a task of its own.
    pub fn new(
        request: IrqRequest<'a>,
        flags: Flags,
        name: &'static CStr,
        handler: impl PinInit<T, Error> + 'a,
    ) -> impl PinInit<ThreadedRegistration<'a, T>, Error> + 'a {
        crate::init::pin_init_from_fn(move || {
            let handler = handler.__pinned_init()?;
            Ok(ThreadedRegistration {
                request: start(request.source, flags, name, Threaded(handler), true)?,
                _device: PhantomData,
            })
        })
    }

    /// The handler.
    pub fn handler(&self) -> &T {
        &self.request.shared.dispatch.0
    }

    /// Wait until a call of the handler that is running has ended.
    pub fn synchronize(&self) {
        self.request.shared.synchronize()
    }
}

#[cfg(target_os = "none")]
mod backend {
    use core::future::poll_fn;
    use core::task::Poll;

    use kestrel_core::irq::IrqLine;
    use rust_alloc::sync::Arc;

    use super::domain::VirqDesc;
    use super::{Dispatch, Request, Source, Wire};
    use crate::error::{ENXIO, Result};
    use crate::isolation::Visit;
    use crate::str::CStr;

    pub(super) enum Line {
        Core(IrqLine),
        Virtual(Arc<VirqDesc>),
    }

    impl Line {
        pub(super) fn claim(source: Source, flow_type: u32) -> Result<Line> {
            match source {
                Source::Virtual(virq) => VirqDesc::claim(virq, flow_type).map(Line::Virtual),
                Source::Pci {
                    requester,
                    kind,
                    entry,
                } => crate::pci::irq_line(requester, kind, entry).map(Line::Core),
                #[cfg(target_arch = "aarch64")]
                Source::Spi { number, level } => IrqLine::spi(number, level)
                    .map(Line::Core)
                    .map_err(|error| match error {
                        kestrel_core::irq::IrqError::Busy => crate::error::EBUSY,
                        _ => ENXIO,
                    }),
                #[cfg(target_arch = "x86_64")]
                Source::Isa(irq) => {
                    IrqLine::isa(irq)
                        .map(Line::Core)
                        .map_err(|error| match error {
                            kestrel_core::irq::IrqError::Busy => crate::error::EBUSY,
                            _ => ENXIO,
                        })
                }
                _ => Err(ENXIO),
            }
        }

        /// Ready at the next interrupt: whether there was one, rather
        /// than the line taken away from its domain.
        fn poll_next(&self, context: &mut core::task::Context<'_>) -> Poll<bool> {
            match self {
                Line::Core(line) => line.poll_next(context).map(|count| count.is_some()),
                Line::Virtual(desc) => desc.poll_wait(context).map(|_| true),
            }
        }
    }

    impl Drop for Line {
        fn drop(&mut self) {
            if let Line::Virtual(desc) = self {
                desc.release();
            }
        }
    }

    /// Wait for the next interrupt; false once the registration is gone.
    async fn next(wire: &Wire) -> bool {
        poll_fn(|context| {
            // The driver's task may have cut the wire already and found no
            // waker; the line it took says so.
            *wire.waker.lock() = Some(context.waker().clone());
            match &*wire.line.lock() {
                None => Poll::Ready(false),
                Some(line) => line.poll_next(context),
            }
        })
        .await
    }

    pub(super) fn run<D: Dispatch>(
        request: &Request<D>,
        name: &'static CStr,
        threaded: bool,
    ) -> Result {
        // The task looks at the handler and does not hold it, so that
        // dropping the registration frees what the handler owns at once.
        let handler = Visit::to(&request.lent);
        let started = request.wire.with(move |wire| {
            let wire = wire.clone();
            let task = async move {
                while next(&wire).await {
                    if handler.visit(|shared| shared.fire()).is_none() {
                        break;
                    }
                }
            };
            if threaded {
                let name = name.to_str().unwrap_or("irq");
                // Linux's `sched_set_fifo`: half of the highest priority.
                let class = kestrel_sched::Class::RealTime {
                    priority: kestrel_sched::MAX_PRIORITY.div_ceil(2),
                    round_robin: false,
                };
                kestrel_sched::spawn_with(name, class, None, move || kestrel_async::block_on(task))
                    .ok_or(crate::error::ENOMEM)?;
            } else {
                drop(kestrel_async::spawn(task));
            }
            Ok(())
        });
        // Without the wire, the driver's life is over.
        started.unwrap_or(Err(ENXIO))
    }
}

#[cfg(not(target_os = "none"))]
mod backend {
    use rust_alloc::sync::Arc;

    use super::domain::VirqDesc;
    use super::{Dispatch, Request, Shared, Source, fake};
    use crate::error::{EBUSY, ENXIO, Result};
    use crate::str::CStr;

    pub(super) struct Line(u32, Option<Arc<VirqDesc>>);

    impl Line {
        pub(super) fn claim(source: Source, flow_type: u32) -> Result<Line> {
            if source == Source::Unsupported {
                return Err(ENXIO);
            }
            let irq = source.irq();
            {
                let mut lines = fake::LINES.lock();
                if lines.iter().any(|(taken, _)| *taken == irq) {
                    return Err(EBUSY);
                }
                // Recorded by `run` once the handler exists; reserved here.
                lines.push((irq, rust_alloc::sync::Weak::<fake::Nothing>::new()));
            }
            let desc = match source {
                Source::Virtual(virq) => match VirqDesc::claim(virq, flow_type) {
                    Ok(desc) => Some(desc),
                    Err(error) => {
                        fake::LINES.lock().retain(|(taken, _)| *taken != irq);
                        return Err(error);
                    }
                },
                _ => None,
            };
            Ok(Line(irq, desc))
        }
    }

    impl Drop for Line {
        fn drop(&mut self) {
            fake::LINES.lock().retain(|(irq, _)| *irq != self.0);
            if let Some(desc) = &self.1 {
                desc.release();
            }
        }
    }

    impl<D: Dispatch> fake::Raise for Shared<D> {
        fn raise(&self) {
            self.fire();
        }
    }

    pub(super) fn run<D: Dispatch>(
        request: &Request<D>,
        _name: &'static CStr,
        _threaded: bool,
    ) -> Result {
        let irq = request
            .wire
            .with(|wire| wire.line.lock().as_ref().map(|line| line.0))
            .flatten()
            .ok_or(ENXIO)?;
        let weak: rust_alloc::sync::Weak<dyn fake::Raise> = Arc::downgrade(&request.shared) as _;
        let mut lines = fake::LINES.lock();
        for entry in lines.iter_mut().filter(|(taken, _)| *taken == irq) {
            entry.1 = weak.clone();
        }
        Ok(())
    }
}

/// Simulated interrupts for host tests.
#[cfg(not(target_os = "none"))]
pub mod fake {
    use kestrel_core::sync::SpinLock;
    use rust_alloc::sync::Weak;
    use rust_alloc::vec::Vec;

    pub(super) trait Raise: Send + Sync {
        fn raise(&self);
    }

    pub(super) struct Nothing;

    impl Raise for Nothing {
        fn raise(&self) {}
    }

    pub(super) static LINES: SpinLock<Vec<(u32, Weak<dyn Raise>)>> = SpinLock::new(Vec::new());

    /// Raise interrupt `irq` (the GIC's numbering): its handler runs now,
    /// on the calling thread. False if no handler holds it.
    pub fn raise(irq: u32) -> bool {
        let handler = LINES
            .lock()
            .iter()
            .find(|(taken, _)| *taken == irq)
            .and_then(|(_, handler)| handler.upgrade());
        match handler {
            Some(handler) => {
                handler.raise();
                true
            }
            None => false,
        }
    }
}
