// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The exchange heap: values that move between isolation domains.
//!
//! A domain's own heap dies with the domain, so what one domain hands to
//! another cannot live there. It lives here, in memory that belongs to no
//! domain, behind an [`RRef`]: an owned handle that can be moved anywhere a
//! value can. Moving the handle moves the value; nothing is copied.
//!
//! Every value has an owner: the domain heap that was current when it was
//! created or last adopted, or the kernel. When a domain heap is destroyed,
//! the exchange values it owns are freed with it. A domain that fails does
//! not leak the buffers it was holding.
//!
//! Safe code can put a handle anywhere, so the recorded owner can be wrong:
//! a handle that says "domain X" may sit in a list the kernel keeps. Freeing
//! X's values must not turn that handle into a way to reach memory that is
//! now somebody else's. Three things make sure of it:
//!
//! - A handle names a slot and a generation. Freeing a slot changes its
//!   generation, so a handle to a freed value is recognised and refused. The
//!   slot headers are in memory that is never given back, which is what
//!   makes looking at one through an old handle sound.
//! - A value is reached only inside a closure ([`RRef::with`],
//!   [`RRef::with_mut`]), and is pinned for that long. A reference to it
//!   cannot leave the closure, and a pinned value is not freed: if its owner
//!   dies meanwhile, it is freed when the last pin is gone.
//! - Pins held by a call that is abandoned by [`crate::recover::catch`] are
//!   released by the recovery gate.
//!
//! So the owner only decides what is reclaimed together with what. It never
//! decides what is safe.
//!
//! A value can also be lent instead of moved: its owner keeps it as a
//! [`Loaned`] and hands out [`View`]s, names through which others look at
//! it. A view owns nothing, so one that is lost with a domain's heap leaks
//! nothing, and one that outlives the value finds it gone.

use alloc::vec::Vec;
use core::cell::{Cell, UnsafeCell};
use core::marker::PhantomData;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::mm::{PAGE_SIZE, domain_heap, frame, phys_to_virt};
use crate::sync::{IrqGuard, SpinLock};
use crate::task;

/// Bytes at the start of every slot that describe it. The value follows.
const HEADER_SIZE: usize = 48;
/// The strictest alignment a value may need.
const VALUE_ALIGN: usize = 16;
/// Size of the smallest slot, header included. Each class doubles it.
const MIN_SLOT: usize = 128;
/// Slot sizes go up to 4 MiB.
const CLASSES: usize = 16;
/// A slab is at least this large.
const MIN_SLAB: usize = 64 * 1024;

/// What a slot knows about itself. Guarded by the slot's `busy` flag.
struct SlotState {
    /// Changes every time the slot is freed. A handle is good while its
    /// generation is the slot's.
    generation: u64,
    /// The domain heap whose destruction frees the value; 0 is the kernel.
    owner: u64,
    /// Closures currently looking at the value.
    pins: u32,
    class: u8,
    /// Whether the slot holds a value.
    allocated: bool,
    /// The owner is gone, but the value was pinned at the time: it is freed
    /// when the last pin is released.
    orphaned: bool,
    /// For an orphaned value whose owner let go of it in good order (a
    /// [`Loaned`]): what drops it then. A value that goes with its owner's
    /// heap has no destructor run.
    ///
    /// # Safety
    /// As for [`destroy_value`].
    destroy: Option<unsafe fn(NonNull<Header>)>,
}

#[repr(C, align(16))]
struct Header {
    /// A lock for `state`, held for a few instructions at a time.
    busy: AtomicBool,
    state: UnsafeCell<SlotState>,
    /// The next free slot of the class. Guarded by the class's lock and
    /// meaningful only while the slot is on the free list.
    next_free: UnsafeCell<*mut Header>,
}

const _: () =
    assert!(size_of::<Header>() <= HEADER_SIZE && HEADER_SIZE.is_multiple_of(VALUE_ALIGN));

/// Run `action` with exclusive access to the slot's state.
fn locked<R>(header: &Header, action: impl FnOnce(&mut SlotState) -> R) -> R {
    // Interrupts are masked so that nothing on this CPU can want the same
    // slot while the flag is set.
    let _irq = IrqGuard::new();
    while header
        .busy
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    // SAFETY: the flag was clear and is now set by this caller, so nobody
    // else is inside this function for this slot. The closures passed in
    // are a few field updates; they neither panic nor block.
    let result = action(unsafe { &mut *header.state.get() });
    header.busy.store(false, Ordering::Release);
    result
}

/// All slots of one size.
struct Class {
    free: *mut Header,
    /// Every slab of the class: (address, number of slots).
    slabs: Vec<(usize, usize)>,
}

// SAFETY: the pointers lead to slots in exchange slabs, which exist for
// ever and are shared by all CPUs by design; the list is only walked under
// the class's lock.
unsafe impl Send for Class {}

static CLASS_TABLE: [SpinLock<Class>; CLASSES] = [const {
    SpinLock::new(Class {
        free: ptr::null_mut(),
        slabs: Vec::new(),
    })
}; CLASSES];

/// Values that exist right now.
static LIVE: AtomicUsize = AtomicUsize::new(0);
/// Values freed because their owner was destroyed, since boot.
static RECLAIMED: AtomicUsize = AtomicUsize::new(0);
/// Memory taken for slabs. It only grows.
static SLAB_BYTES: AtomicUsize = AtomicUsize::new(0);

/// How the exchange heap is used.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ExchangeStats {
    /// Values that exist right now.
    pub live: usize,
    /// Values freed because their owner was destroyed, since boot.
    pub reclaimed: usize,
    /// Memory the heap has taken from the system. It is kept and reused.
    pub slab_bytes: usize,
}

/// Counters of the exchange heap.
pub fn stats() -> ExchangeStats {
    ExchangeStats {
        live: LIVE.load(Ordering::Relaxed),
        reclaimed: RECLAIMED.load(Ordering::Relaxed),
        slab_bytes: SLAB_BYTES.load(Ordering::Relaxed),
    }
}

const fn slot_size(class: usize) -> usize {
    MIN_SLOT << class
}

/// The class whose slots hold a value of `size` bytes.
const fn class_for(size: usize) -> Option<usize> {
    let mut class = 0;
    while class < CLASSES {
        if slot_size(class) - HEADER_SIZE >= size {
            return Some(class);
        }
        class += 1;
    }
    None
}

/// Give the class one more slab. Returns `false` if there is no memory.
fn grow(class: usize, list: &mut Class) -> bool {
    let size = slot_size(class);
    let slab = size.max(MIN_SLAB);
    let order = (slab / PAGE_SIZE).trailing_zeros() as usize;
    if list.slabs.try_reserve(1).is_err() {
        return false;
    }
    let Some(paddr) = frame::alloc(order) else {
        return false;
    };
    let base = phys_to_virt(paddr);
    let count = slab / size;
    for index in 0..count {
        let header = (base + index * size) as *mut Header;
        // SAFETY: the slab was just taken from the frame pool, so the
        // memory is ours alone; slots are aligned to their size, which is
        // at least the header's alignment.
        unsafe {
            header.write(Header {
                busy: AtomicBool::new(false),
                state: UnsafeCell::new(SlotState {
                    generation: 1,
                    owner: 0,
                    pins: 0,
                    class: class as u8,
                    allocated: false,
                    orphaned: false,
                    destroy: None,
                }),
                next_free: UnsafeCell::new(list.free),
            });
        }
        list.free = header;
    }
    list.slabs.push((base, count));
    SLAB_BYTES.fetch_add(slab, Ordering::Relaxed);
    true
}

/// Take a free slot of `class` off its list.
fn take_slot(class: usize) -> Option<NonNull<Header>> {
    let mut list = CLASS_TABLE[class].lock();
    if list.free.is_null() && !grow(class, &mut list) {
        return None;
    }
    let header = NonNull::new(list.free)?;
    // SAFETY: slots on the free list are live headers, and `next_free` is
    // guarded by the class lock, which is held.
    list.free = unsafe { *header.as_ref().next_free.get() };
    Some(header)
}

/// Put a slot that holds no value back on its class's list.
fn give_slot(list: &mut Class, header: NonNull<Header>) {
    // SAFETY: as in `take_slot`.
    unsafe { *header.as_ref().next_free.get() = list.free };
    list.free = header.as_ptr();
}

/// Mark the slot as free under its lock: from here on every handle to the
/// value it held is stale. Returns its class.
fn retire(state: &mut SlotState) -> usize {
    state.allocated = false;
    state.orphaned = false;
    state.destroy = None;
    state.generation += 1;
    state.class as usize
}

/// A pin held by a closure that is looking at a value. The pins of a task
/// form a chain through its stack, so that a recovery gate can release
/// those of the frames it abandons.
pub(crate) struct PinFrame {
    header: Cell<Option<NonNull<Header>>>,
    previous: Cell<*const PinFrame>,
}

impl PinFrame {
    /// The place for a pin, on the stack of whoever takes it.
    fn new() -> PinFrame {
        PinFrame {
            header: Cell::new(None),
            previous: Cell::new(ptr::null()),
        }
    }
}

/// What a value leaves behind that goes with its last pin: its class, and
/// how to drop it.
///
/// # Safety
/// The function is for the slot it came from, once, before the slot is
/// used again: see [`destroy_value`].
type Freed = (usize, Option<unsafe fn(NonNull<Header>)>);

/// Give back one pin. If the value's owner is gone and this was the last
/// one, the value goes too, by [`finish`].
fn unpin(header: NonNull<Header>) -> Option<Freed> {
    // SAFETY: a pinned slot is a live header.
    locked(unsafe { header.as_ref() }, |state| {
        state.pins -= 1;
        (state.pins == 0 && state.orphaned).then(|| {
            let destroy = state.destroy;
            (retire(state), destroy)
        })
    })
}

/// Drop the value of a slot whose last pin is gone, with interrupts as they
/// were for whoever looked at it.
fn finish(header: NonNull<Header>, freed: Option<Freed>) {
    if let Some((class, destroy)) = freed {
        if let Some(destroy) = destroy {
            // SAFETY: the slot holds a value its owner has given up and
            // nobody looks at any more; it is retired but not on the free
            // list yet, so this is the only access there will be to it.
            domain_heap::in_kernel_heap(|| unsafe { destroy(header) });
        }
        give_slot(&mut CLASS_TABLE[class].lock(), header);
        LIVE.fetch_sub(1, Ordering::Relaxed);
        RECLAIMED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Release the pins of frames that were abandoned: those on the chain from
/// `top` down to, not including, `kept`.
///
/// # Safety
/// The chain from `top` to `kept` must be pin frames of the calling task
/// whose stack frames will never run again but are still mapped.
pub(crate) unsafe fn release_abandoned(top: *const PinFrame, kept: *const PinFrame) {
    let mut frame = top;
    while !frame.is_null() && frame != kept {
        // SAFETY: the caller vouches for the chain.
        let (header, previous) = unsafe { ((*frame).header.get(), (*frame).previous.get()) };
        let header = header.expect("a pin on the chain is complete");
        finish(header, unpin(header));
        frame = previous;
    }
}

/// Free every value owned by the domain heap with identifier `owner`, or,
/// for values that are being looked at right now, arrange for that to
/// happen when the looking is over. No destructor runs: like the heap
/// itself, the values simply cease to exist.
pub(crate) fn reclaim(owner: u64) {
    assert!(
        owner != 0,
        "the kernel's exchange values are never reclaimed"
    );
    for (class, table) in CLASS_TABLE.iter().enumerate() {
        let mut list = table.lock();
        let size = slot_size(class);
        for slab in 0..list.slabs.len() {
            let (base, count) = list.slabs[slab];
            for index in 0..count {
                let header = (base + index * size) as *mut Header;
                // SAFETY: every slot of a registered slab is a header
                // that was initialised in `grow` and lives for ever.
                let freed = locked(unsafe { &*header }, |state| {
                    if !state.allocated || state.owner != owner {
                        return false;
                    }
                    if state.pins > 0 {
                        state.orphaned = true;
                        state.destroy = None;
                        return false;
                    }
                    retire(state);
                    true
                });
                if freed {
                    // SAFETY: `header` is not null.
                    give_slot(&mut list, unsafe { NonNull::new_unchecked(header) });
                    LIVE.fetch_sub(1, Ordering::Relaxed);
                    RECLAIMED.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

/// An owned value on the exchange heap.
///
/// The value is reached through [`with`](RRef::with) and
/// [`with_mut`](RRef::with_mut). The handle can be moved to any task and
/// any domain; the value does not move. Dropping the handle frees the
/// value.
///
/// A handle goes stale if the domain heap that owns the value is destroyed
/// while the handle is elsewhere. To take a value over, [`adopt`] it.
///
/// [`adopt`]: RRef::adopt
pub struct RRef<T: Send + 'static> {
    slot: NonNull<Header>,
    generation: u64,
    marker: PhantomData<T>,
}

// SAFETY: the handle owns the value; sending it sends the value.
unsafe impl<T: Send + 'static> Send for RRef<T> {}
// SAFETY: a shared handle gives out `&T` only.
unsafe impl<T: Send + Sync + 'static> Sync for RRef<T> {}

impl<T: Send + 'static> RRef<T> {
    const FITS: () = assert!(
        align_of::<T>() <= VALUE_ALIGN && class_for(size_of::<T>()).is_some(),
        "the type is too large or too strictly aligned for the exchange heap"
    );

    /// Move `value` to the exchange heap, owned by the calling context: the
    /// domain heap the task is inside, or the kernel. Gives the value back
    /// if there is no memory.
    pub fn try_new(value: T) -> Result<RRef<T>, T> {
        let () = Self::FITS;
        let class = class_for(size_of::<T>()).expect("checked at compile time");
        let Some(slot) = take_slot(class) else {
            return Err(value);
        };
        let owner = domain_heap::current_owner();
        // SAFETY: the slot is off the free list and not yet marked as
        // holding a value, so nobody else can reach it; the space after
        // the header is large enough and aligned for `T` (`FITS`).
        unsafe { Self::value_of(slot).write(value) };
        // Only now does the slot count as allocated: a reclaim of `owner`
        // that runs at this very moment either misses the slot or finds a
        // complete value.
        // SAFETY: the slot is a live header.
        let generation = locked(unsafe { slot.as_ref() }, |state| {
            state.allocated = true;
            state.orphaned = false;
            state.pins = 0;
            state.owner = owner;
            state.generation
        });
        LIVE.fetch_add(1, Ordering::Relaxed);
        Ok(RRef {
            slot,
            generation,
            marker: PhantomData,
        })
    }

    /// Like [`try_new`](RRef::try_new), but running out of memory is a
    /// panic, as it is for `Box::new`.
    pub fn new(value: T) -> RRef<T> {
        match Self::try_new(value) {
            Ok(handle) => handle,
            Err(_) => panic!("memory allocation on the exchange heap failed"),
        }
    }

    fn value_of(slot: NonNull<Header>) -> *mut T {
        // SAFETY: the value's place is inside the slot, right after the
        // header.
        unsafe { slot.as_ptr().cast::<u8>().add(HEADER_SIZE).cast() }
    }

    /// Look at the value. `None` if the handle is stale: the value's owner
    /// was destroyed while the handle was not adopted by anybody else.
    pub fn try_with<R>(&self, action: impl FnOnce(&T) -> R) -> Option<R> {
        let frame = PinFrame::new();
        let _pinned = Pinned::new(&frame, self.slot, self.generation)?;
        // SAFETY: the slot holds a `T` (generation checked) and is pinned,
        // so it is not freed while the closure runs. Others may be
        // reading through the same shared handle; nobody is writing,
        // because that takes the handle exclusively.
        Some(action(unsafe { &*Self::value_of(self.slot) }))
    }

    /// Change the value. `None` if the handle is stale.
    pub fn try_with_mut<R>(&mut self, action: impl FnOnce(&mut T) -> R) -> Option<R> {
        let frame = PinFrame::new();
        let _pinned = Pinned::new(&frame, self.slot, self.generation)?;
        // SAFETY: as in `try_with`; the handle is borrowed exclusively, so
        // this is the only access to the value.
        Some(action(unsafe { &mut *Self::value_of(self.slot) }))
    }

    /// Look at the value. Panics if the handle is stale.
    pub fn with<R>(&self, action: impl FnOnce(&T) -> R) -> R {
        self.try_with(action)
            .expect("stale RRef: the owner of the value was destroyed")
    }

    /// Change the value. Panics if the handle is stale.
    pub fn with_mut<R>(&mut self, action: impl FnOnce(&mut T) -> R) -> R {
        self.try_with_mut(action)
            .expect("stale RRef: the owner of the value was destroyed")
    }

    /// Whether the value still exists.
    pub fn is_live(&self) -> bool {
        // SAFETY: as in `Pinned::new`.
        locked(unsafe { self.slot.as_ref() }, |state| {
            state.allocated && state.generation == self.generation
        })
    }

    /// Make the calling context the owner of the value: from now on it is
    /// reclaimed with the domain heap the task is inside, or never, if
    /// that is the kernel. Returns `false` if the handle is stale.
    ///
    /// This is for a value that has just arrived from elsewhere. Handles
    /// inside the value are not touched; [`Exchangeable::adopt`] does the
    /// whole tree.
    pub fn adopt(&mut self) -> bool {
        let owner = domain_heap::current_owner();
        // SAFETY: as in `Pinned::new`.
        locked(unsafe { self.slot.as_ref() }, |state| {
            let good = state.allocated && state.generation == self.generation;
            if good {
                state.owner = owner;
                state.orphaned = false;
            }
            good
        })
    }

    /// Free the slot if the handle is good and hand out the value it
    /// held.
    fn take(&mut self) -> Option<T> {
        // SAFETY: as in `Pinned::new`.
        let class = locked(unsafe { self.slot.as_ref() }, |state| {
            if !state.allocated || state.generation != self.generation {
                return None;
            }
            if state.pins > 0 {
                // Cannot happen with a handle held by value, except for
                // pins that were lost. Leave the value to whoever holds
                // them.
                state.orphaned = true;
                return None;
            }
            Some(retire(state))
        })?;
        // SAFETY: the slot held a `T` that this handle owned; it is
        // marked free but not yet on the free list, so nobody can reuse
        // the memory before the value has been read out.
        let value = unsafe { Self::value_of(self.slot).read() };
        give_slot(&mut CLASS_TABLE[class].lock(), self.slot);
        LIVE.fetch_sub(1, Ordering::Relaxed);
        Some(value)
    }

    /// Take the value out and free its place. `None` if the handle is
    /// stale.
    pub fn into_inner(mut self) -> Option<T> {
        self.take()
    }
}

impl<T: Send + 'static> Drop for RRef<T> {
    fn drop(&mut self) {
        // The value's own destructor runs outside every lock.
        drop(self.take());
    }
}

/// A value on the exchange heap that others may look at while its owner
/// keeps it. See [`View`].
///
/// Dropping it ends the loan: from then on every view is refused, and the
/// value is dropped at once, or, if somebody is looking at it right then,
/// when they are done, by them.
pub struct Loaned<T: Send + Sync + 'static>(RRef<T>);

/// The name of a [`Loaned`] value: a way to look at it for as long as its
/// owner keeps it. It can be cloned and lost freely.
pub struct View<T: Send + Sync + 'static> {
    slot: NonNull<Header>,
    generation: u64,
    marker: PhantomData<fn() -> T>,
}

// SAFETY: a view gives out `&T` only, to a value that is `Sync`; the last
// one to look may drop it, which needs `Send`. Both are bounds of the type.
unsafe impl<T: Send + Sync + 'static> Send for View<T> {}
// SAFETY: as above.
unsafe impl<T: Send + Sync + 'static> Sync for View<T> {}

impl<T: Send + Sync + 'static> Clone for View<T> {
    fn clone(&self) -> Self {
        View {
            slot: self.slot,
            generation: self.generation,
            marker: PhantomData,
        }
    }
}

impl<T: Send + Sync + 'static> Loaned<T> {
    /// Move `value` to the exchange heap, owned by the calling context as
    /// with [`RRef::try_new`]. Gives it back if there is no memory.
    pub fn try_new(value: T) -> Result<Loaned<T>, T> {
        RRef::try_new(value).map(Loaned)
    }

    /// Look at the value, as its owner. Panics if the loan has ended with
    /// the domain it was made in.
    pub fn with<R>(&self, action: impl FnOnce(&T) -> R) -> R {
        self.0.with(action)
    }

    /// End the loan and get the value back. `None` if somebody is looking
    /// at it right now, who then drops it, or if it is gone.
    pub fn into_inner(mut self) -> Option<T> {
        self.close();
        self.0.take()
    }

    /// Refuse views from here on, and have the last one that is looking
    /// drop the value if it is given up meanwhile.
    fn close(&self) {
        // SAFETY: the handle's slot is a live header.
        locked(unsafe { self.0.slot.as_ref() }, |state| {
            if state.allocated && state.generation == self.0.generation {
                state.orphaned = true;
                state.destroy = Some(destroy_value::<T>);
            }
        });
    }

    /// End the loan without running the value's destructor: for a value
    /// that points into the heap of a domain that is gone.
    pub fn forget(self) {
        // SAFETY: the handle's slot is a live header.
        let freed = locked(unsafe { self.0.slot.as_ref() }, |state| {
            if !state.allocated || state.generation != self.0.generation {
                return None;
            }
            if state.pins > 0 {
                state.orphaned = true;
                state.destroy = None;
                return None;
            }
            Some(retire(state))
        });
        if let Some(class) = freed {
            give_slot(&mut CLASS_TABLE[class].lock(), self.0.slot);
            LIVE.fetch_sub(1, Ordering::Relaxed);
        }
        core::mem::forget(self);
    }

    /// A view of the value.
    pub fn view(&self) -> View<T> {
        View {
            slot: self.0.slot,
            generation: self.0.generation,
            marker: PhantomData,
        }
    }
}

/// Drop the value in `slot`, which held a `T`.
///
/// # Safety
/// The slot must hold a `T` that nobody uses any more, and must not be
/// reused before this returns.
unsafe fn destroy_value<T: Send + 'static>(slot: NonNull<Header>) {
    // SAFETY: forwarded from the caller.
    unsafe { RRef::<T>::value_of(slot).drop_in_place() };
}

impl<T: Send + Sync + 'static> Drop for Loaned<T> {
    fn drop(&mut self) {
        self.close();
        // The handle inside is dropped next. It takes the value if nobody
        // is looking at it, and otherwise leaves it to the last who is.
    }
}

impl<T: Send + Sync + 'static> View<T> {
    /// Look at the value. `None` if its owner does not keep it any more.
    pub fn try_with<R>(&self, action: impl FnOnce(&T) -> R) -> Option<R> {
        let frame = PinFrame::new();
        let _pinned = Pinned::new(&frame, self.slot, self.generation)?;
        // SAFETY: the slot holds a `T` (generation checked) and is pinned,
        // so it is not dropped while the closure runs. Nobody writes to a
        // loaned value: there is no way to get a `&mut` to it.
        Some(action(unsafe { &*RRef::<T>::value_of(self.slot) }))
    }

    /// Like [`try_with`](View::try_with), for a few instructions that
    /// neither panic nor block nor touch another exchange value: they run
    /// with interrupts masked and the slot locked, which costs less than a
    /// pin.
    pub(crate) fn try_with_locked<R>(&self, action: impl FnOnce(&T) -> R) -> Option<R> {
        // SAFETY: a view's slot is a live header.
        locked(unsafe { self.slot.as_ref() }, |state| {
            let good = state.allocated && state.generation == self.generation && !state.orphaned;
            // SAFETY: as in `try_with`; what keeps the value is that
            // dropping it takes the lock which is held here.
            good.then(|| action(unsafe { &*RRef::<T>::value_of(self.slot) }))
        })
    }
}

/// A pin on the calling task's chain, for as long as it lives.
///
/// The task may be stopped wherever interrupts are enabled, and what its
/// gate finds on the chain then is all it knows. So that a value is pinned
/// if and only if the pin is on the chain, each end is one step with
/// interrupts masked.
struct Pinned<'a> {
    frame: &'a PinFrame,
    header: NonNull<Header>,
}

impl<'a> Pinned<'a> {
    /// Pin the value in `slot` if it is still that of `generation`.
    fn new(frame: &'a PinFrame, slot: NonNull<Header>, generation: u64) -> Option<Pinned<'a>> {
        let _irq = IrqGuard::new();
        // SAFETY: a handle's slot is a live header, even if the value it
        // referred to is gone.
        let good = locked(unsafe { slot.as_ref() }, |state| {
            let good = state.allocated && state.generation == generation && !state.orphaned;
            if good {
                state.pins += 1;
            }
            good
        });
        if !good {
            return None;
        }
        // Complete before it is on the chain.
        frame.header.set(Some(slot));
        frame.previous.set(task::current_pins());
        task::set_pins(frame);
        Some(Pinned {
            frame,
            header: slot,
        })
    }
}

impl Drop for Pinned<'_> {
    fn drop(&mut self) {
        let freed = {
            let _irq = IrqGuard::new();
            task::set_pins(self.frame.previous.get());
            unpin(self.header)
        };
        finish(self.header, freed);
    }
}

/// Types that may cross a domain boundary.
///
/// What crosses must not point into a domain's heap, which dies with the
/// domain: plain data, and [`RRef`]s to such. `Box`, `Vec` and `String` are
/// not exchangeable on purpose.
///
/// Implementing the trait for a type that does point into a heap breaks no
/// memory safety (the pointer becomes a kernel fault once the heap is
/// gone), only the promise that what crossed stays usable.
pub trait Exchangeable: Send + 'static {
    /// Make the calling context the owner of every [`RRef`] in the value.
    fn adopt(&mut self);
}

macro_rules! plain_data {
    ($($type:ty),*) => {
        $(impl Exchangeable for $type {
            fn adopt(&mut self) {}
        })*
    };
}

plain_data!(
    (),
    bool,
    char,
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    i8,
    i16,
    i32,
    i64,
    i128,
    isize,
    f32,
    f64
);

impl<T: Exchangeable, const N: usize> Exchangeable for [T; N] {
    fn adopt(&mut self) {
        self.iter_mut().for_each(Exchangeable::adopt);
    }
}

impl<T: Exchangeable> Exchangeable for Option<T> {
    fn adopt(&mut self) {
        if let Some(value) = self {
            value.adopt();
        }
    }
}

impl<A: Exchangeable> Exchangeable for (A,) {
    fn adopt(&mut self) {
        self.0.adopt();
    }
}

impl<A: Exchangeable, B: Exchangeable> Exchangeable for (A, B) {
    fn adopt(&mut self) {
        self.0.adopt();
        self.1.adopt();
    }
}

impl<A: Exchangeable, B: Exchangeable, C: Exchangeable> Exchangeable for (A, B, C) {
    fn adopt(&mut self) {
        self.0.adopt();
        self.1.adopt();
        self.2.adopt();
    }
}

impl<A: Exchangeable, B: Exchangeable, C: Exchangeable, D: Exchangeable> Exchangeable
    for (A, B, C, D)
{
    fn adopt(&mut self) {
        self.0.adopt();
        self.1.adopt();
        self.2.adopt();
        self.3.adopt();
    }
}

impl<T: Exchangeable, E: Exchangeable> Exchangeable for Result<T, E> {
    fn adopt(&mut self) {
        match self {
            Ok(value) => value.adopt(),
            Err(error) => error.adopt(),
        }
    }
}

impl<T: Exchangeable> Exchangeable for RRef<T> {
    fn adopt(&mut self) {
        if RRef::adopt(self) {
            let _ = self.try_with_mut(Exchangeable::adopt);
        }
    }
}

/// Make a struct [`Exchangeable`] by naming its fields, all of which have
/// to be exchangeable themselves:
///
/// ```ignore
/// struct Request { sector: u64, buffer: RRef<[u8; 4096]> }
/// kestrel_core::exchangeable!(Request { sector, buffer });
/// ```
#[macro_export]
macro_rules! exchangeable {
    ($type:ty { $($field:ident),* $(,)? }) => {
        impl $crate::exchange::Exchangeable for $type {
            fn adopt(&mut self) {
                $( $crate::exchange::Exchangeable::adopt(&mut self.$field); )*
            }
        }
    };
}
