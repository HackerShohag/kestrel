// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The kernel's side of a disk whose driver may fail and come back.
//!
//! What the rest of the kernel has of such a disk is its [`Shell`]: the
//! device that is listed (`vda`), that file systems hold and that programs
//! have open. The driver behind it is a [`Backend`]. The shell keeps every
//! request, with its data, until the driver has finished it. When the
//! driver fails, requests wait; when it is back it finds its shell by its
//! domain and the disk's name ([`attach`]), and gets those that it had not
//! finished once more, the oldest first. So whoever made a request sees it
//! take longer, and nothing else.
//!
//! Doing a request twice is harmless: reads, and writes, discards and
//! zeroing of the same blocks with the same data, come to the same as once.
//! No request that was *finished* is done again, so an old write does not
//! overwrite a newer one: the file systems and the page cache wait for a
//! write before they write the same block again.
//!
//! Each issue of a request has a [`Ticket`], which names the attachment of
//! the driver it was made to. A ticket of an earlier one is good for
//! nothing: what a driver does on its way down does not count.
//!
//! A driver that lives in the kernel proper has a shell as well. It is
//! attached once.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use kestrel_core::exchange::{Loaned, View};
use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

use crate::genhd::{self, DiskHandle};
use crate::{Completion, Data, Device, Operation, Request, Span, Transfer};

/// How often a request is given to a driver that fails with it before the
/// request is taken to be the reason, and fails.
const MAX_ISSUES: u32 = 5;

/// What the block layer knows of a disk (Linux's `queue_limits` and
/// capacity). A driver that comes back must bring the same.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Geometry {
    pub blocks: u64,
    pub queues: usize,
    /// The most requests on one queue at a time.
    pub depth: usize,
    pub logical_block_size: usize,
    /// See [`Device::max_blocks`].
    pub max_blocks: usize,
    /// See [`Device::max_blocks_in_place`].
    pub max_blocks_in_place: usize,
    pub read_only: bool,
    /// Without one a write is durable when it completes, and no flush
    /// reaches the driver.
    pub write_cache: bool,
    pub max_discard_sectors: u32,
    pub discard_granularity: u32,
    pub max_write_zeroes_sectors: u32,
}

/// A request as the driver gets it. It owns nothing, as whatever a driver
/// owns is lost when it fails.
#[derive(Clone)]
pub struct Parcel {
    pub operation: Operation,
    pub block: u64,
    /// How many bytes it moves.
    pub len: usize,
    /// What to write.
    pub data: Option<View<Vec<u8>>>,
    /// Where to read to or write from instead, if the request is one in
    /// place ([`Device::submit_in_place`]).
    pub span: Option<View<Span>>,
}

/// What became of a request that was given to the driver.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Issue {
    /// The driver has it, or has finished it already.
    Taken,
    /// The driver cannot take it now.
    Again,
    /// It will not take it.
    Refused(Errno),
}

/// The driver behind a [`Shell`].
pub trait Backend: Send + Sync {
    /// Start `parcel` on queue `queue`, and complete `ticket` when it has
    /// finished. `None` if the driver is gone.
    fn issue(&self, queue: usize, parcel: Parcel, ticket: Ticket) -> Option<Issue>;
}

/// The right to finish one issue of a request.
#[derive(Clone)]
pub struct Ticket {
    shell: View<Arc<Shell>>,
    queue: usize,
    id: u64,
    epoch: u64,
}

impl Ticket {
    /// The driver's part: the request is finished, with the data if it was
    /// a read (without, it reads as zeros). Only the first call counts, and
    /// only while the driver that got the ticket is the disk's.
    ///
    /// A driver in a domain calls it as the kernel
    /// (`kestrel_core::recover::outside`), and `result` must hold nothing
    /// of the domain's.
    pub fn complete(self, result: Result<Option<Data>>) {
        // Not under the pin: finishing may take a while.
        if let Some(shell) = self.shell.try_with(Arc::clone) {
            shell.finish(self.queue, self.id, Some(self.epoch), result);
        }
    }
}

/// A request's data.
enum Payload {
    /// What to write, lent to the driver.
    Write(Loaned<Vec<u8>>),
    /// The buffer that came with a read, or an empty one.
    Read(Vec<u8>),
    /// A program's memory, lent to the driver.
    InPlace(Loaned<Span>),
}

/// A request the shell has.
struct Pending {
    operation: Operation,
    block: u64,
    len: usize,
    payload: Payload,
    done: Completion,
    /// The attachment it was last given to; 0 for none.
    epoch: u64,
    /// When that was.
    since: Duration,
    issues: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// Being listed: its first partition scan has not finished. The scan
    /// runs in the driver's probe, and must fail with the driver instead of
    /// waiting for one that cannot come back before the probe has ended.
    New,
    /// Listed. Requests wait while there is no driver.
    Listed,
    /// The driver failed too often: requests fail until it is tried again.
    Abandoned,
    /// Unlisted by its driver.
    Removed,
}

impl Mode {
    /// What a request gets that there is no driver for; `None` if it is to
    /// wait.
    fn refusal(self) -> Option<Errno> {
        match self {
            Mode::Listed => None,
            Mode::New | Mode::Abandoned => Some(Errno::EIO),
            Mode::Removed => Some(Errno::ENXIO),
        }
    }
}

/// One queue. Queues share nothing that a request touches, so CPUs with
/// queues of their own do not meet here.
struct Lane {
    mode: Mode,
    /// Names the driver that is attached. Changes when it is detached as
    /// well, which makes its tickets void.
    epoch: u64,
    backend: Option<Arc<dyn Backend>>,
    pending: BTreeMap<u64, Pending>,
    next: u64,
}

struct Queue {
    lane: SpinLock<Lane>,
    /// For whoever waits for room on the queue.
    #[cfg(target_os = "none")]
    room: kestrel_sync::WaitQueue,
}

/// See the module's documentation.
pub struct Shell {
    geometry: Geometry,
    queues: Vec<Queue>,
    /// What tickets find the shell by. A circle, which is opened when the
    /// shell is unlisted and has no request left.
    own: SpinLock<Option<Loaned<Arc<Shell>>>>,
    /// Requests that were given to a driver again.
    replayed: AtomicU64,
}

fn now() -> Duration {
    #[cfg(target_os = "none")]
    return kestrel_core::time::now();
    #[cfg(not(target_os = "none"))]
    Duration::ZERO
}

/// Before a request that the driver could not take is tried again.
fn pause() {
    #[cfg(target_os = "none")]
    kestrel_sched::sleep(Duration::from_millis(1));
    #[cfg(not(target_os = "none"))]
    core::hint::spin_loop();
}

impl Shell {
    fn new(geometry: Geometry) -> Result<Arc<Shell>> {
        let shell = Arc::new(Shell {
            queues: (0..geometry.queues.max(1))
                .map(|_| Queue {
                    lane: SpinLock::new(Lane {
                        mode: Mode::New,
                        epoch: 0,
                        backend: None,
                        pending: BTreeMap::new(),
                        next: 0,
                    }),
                    #[cfg(target_os = "none")]
                    room: kestrel_sync::WaitQueue::new(),
                })
                .collect(),
            geometry,
            own: SpinLock::new(None),
            replayed: AtomicU64::new(0),
        });
        let own = Loaned::try_new(shell.clone()).map_err(|_| Errno::ENOMEM)?;
        *shell.own.lock() = Some(own);
        Ok(shell)
    }

    /// Requests that were given to a driver more than once.
    pub fn replayed(&self) -> u64 {
        self.replayed.load(Ordering::Relaxed)
    }

    /// Have `backend` take the requests from now on. Those that are waiting
    /// come with [`reissue`](Shell::reissue).
    fn connect(&self, backend: &Arc<dyn Backend>) -> u64 {
        let mut epoch = 0;
        for queue in &self.queues {
            let previous = {
                let mut lane = queue.lane.lock();
                lane.epoch += 1;
                epoch = lane.epoch;
                if lane.mode == Mode::Abandoned {
                    lane.mode = Mode::Listed;
                }
                lane.backend.replace(backend.clone())
            };
            drop(previous);
        }
        epoch
    }

    /// The driver attached as number `epoch` is gone: requests wait for the
    /// next, or fail if there will be none.
    pub fn detach(&self, epoch: u64) {
        for queue in &self.queues {
            let (backend, refusal) = {
                let mut lane = queue.lane.lock();
                if lane.epoch != epoch {
                    continue;
                }
                lane.epoch += 1;
                (lane.backend.take(), lane.mode.refusal())
            };
            drop(backend);
            if let Some(error) = refusal {
                queue.fail_all(error);
            }
        }
        self.dissolve();
    }

    /// The driver will not be back: requests that wait for it fail.
    fn abandon(&self) {
        for queue in &self.queues {
            let down = {
                let mut lane = queue.lane.lock();
                lane.mode = Mode::Abandoned;
                lane.backend.is_none()
            };
            if down {
                queue.fail_all(Errno::EIO);
            }
        }
    }

    /// No request gets to the driver any more. Those it has are its to
    /// finish.
    fn close(&self) {
        for queue in &self.queues {
            let backend = {
                let mut lane = queue.lane.lock();
                lane.mode = Mode::Removed;
                lane.backend.take()
            };
            if backend.is_none() {
                // It went before its disk: nobody finishes them.
                queue.fail_all(Errno::ENXIO);
            }
        }
        self.dissolve();
    }

    /// Open the circle if the shell is unlisted and its last request has
    /// finished.
    fn dissolve(&self) {
        let over = self.queues.iter().all(|queue| {
            let lane = queue.lane.lock();
            lane.mode == Mode::Removed && lane.pending.is_empty()
        });
        if over {
            let own = self.own.lock().take();
            drop(own);
        }
    }

    /// Give the driver everything that waits for one, in the order it came.
    fn reissue(self: &Arc<Self>) {
        for (index, queue) in self.queues.iter().enumerate() {
            let waiting: Vec<u64> = {
                let lane = queue.lane.lock();
                let epoch = lane.epoch;
                let old = |(_, p): &(&u64, &Pending)| p.epoch != epoch;
                lane.pending.iter().filter(old).map(|(&id, _)| id).collect()
            };
            for id in waiting {
                self.issue(index, id);
            }
        }
    }

    /// What to do with request `id`, which the calling task is giving to the
    /// driver attached as number `mine` if that could not take it before.
    fn next_step(&self, lane: &mut Lane, id: u64, mine: Option<u64>) -> Step {
        let Some(pending) = lane.pending.get_mut(&id) else {
            return Step::Nothing;
        };
        let Some(backend) = &lane.backend else {
            return lane.mode.refusal().map_or(Step::Nothing, Step::Fail);
        };
        if mine != Some(lane.epoch) {
            // The first time for this driver, or another task's: it was
            // attached while this one tried the last.
            if pending.epoch == lane.epoch || mine.is_some() {
                return Step::Nothing;
            }
            if pending.issues >= MAX_ISSUES {
                return Step::Fail(Errno::EIO);
            }
            if pending.issues > 0 {
                self.replayed.fetch_add(1, Ordering::Relaxed);
            }
            pending.issues += 1;
            pending.epoch = lane.epoch;
            pending.since = now();
        }
        Step::Give(backend.clone(), lane.epoch, pending.parcel())
    }

    /// Give request `id` of queue `index` to the driver, unless there is
    /// none, or it has the request already.
    fn issue(self: &Arc<Self>, index: usize, id: u64) {
        let queue = &self.queues[index];
        let mut mine = None;
        loop {
            let step = self.next_step(&mut queue.lane.lock(), id, mine);
            let (backend, epoch, parcel) = match step {
                Step::Give(backend, epoch, parcel) => (backend, epoch, parcel),
                Step::Nothing => return,
                Step::Fail(error) => {
                    self.finish(index, id, None, Err(error));
                    return;
                }
            };
            let Some(shell) = self.own.lock().as_ref().map(Loaned::view) else {
                self.finish(index, id, Some(epoch), Err(Errno::ENXIO));
                return;
            };
            let ticket = Ticket {
                shell,
                queue: index,
                id,
                epoch,
            };
            match backend.issue(index, parcel, ticket) {
                Some(Issue::Taken) => return,
                Some(Issue::Again) => {
                    mine = Some(epoch);
                    pause();
                }
                Some(Issue::Refused(error)) => {
                    self.finish(index, id, Some(epoch), Err(error));
                    return;
                }
                None => {
                    // It waits for the next driver, unless this one went in
                    // good order, and the disk with it.
                    let removed = queue.lane.lock().mode == Mode::Removed;
                    if removed {
                        self.finish(index, id, Some(epoch), Err(Errno::ENXIO));
                    }
                    return;
                }
            }
        }
    }

    /// Request `id` has finished, if it still is with the driver that
    /// `epoch` names.
    fn finish(&self, index: usize, id: u64, epoch: Option<u64>, result: Result<Option<Data>>) {
        let queue = &self.queues[index];
        let removed;
        let pending = {
            let mut lane = queue.lane.lock();
            let valid = |pending: &Pending| {
                epoch.is_none_or(|epoch| epoch == pending.epoch && epoch == lane.epoch)
            };
            if !lane.pending.get(&id).is_some_and(valid) {
                return;
            }
            removed = lane.mode == Mode::Removed;
            lane.pending.remove(&id)
        };
        #[cfg(target_os = "none")]
        queue.room.wake_one();
        if let Some(pending) = pending {
            pending.complete(result);
        }
        if removed {
            self.dissolve();
        }
    }

    /// Whether the driver has had a request for longer than `limit`.
    fn stuck(&self, limit: Duration) -> bool {
        let now = now();
        self.queues.iter().any(|queue| {
            let lane = queue.lane.lock();
            lane.backend.is_some()
                && lane.pending.values().any(|pending| {
                    pending.epoch == lane.epoch && now.saturating_sub(pending.since) > limit
                })
        })
    }
}

/// See [`Shell::next_step`].
enum Step {
    Give(Arc<dyn Backend>, u64, Parcel),
    Nothing,
    Fail(Errno),
}

impl Queue {
    /// Wait until `enter` finds room.
    fn wait_for_room<R>(
        &self,
        #[cfg_attr(target_os = "none", allow(unused_mut))] mut enter: impl FnMut() -> Option<R>,
    ) -> R {
        #[cfg(target_os = "none")]
        return self.room.wait_until(enter);
        #[cfg(not(target_os = "none"))]
        loop {
            if let Some(result) = enter() {
                return result;
            }
            pause();
        }
    }

    /// Fail everything on it.
    fn fail_all(&self, error: Errno) {
        let gone = core::mem::take(&mut self.lane.lock().pending);
        #[cfg(target_os = "none")]
        self.room.wake_all();
        for (_, pending) in gone {
            pending.complete(Err(error));
        }
    }
}

impl Pending {
    fn parcel(&self) -> Parcel {
        Parcel {
            operation: self.operation,
            block: self.block,
            len: self.len,
            data: match &self.payload {
                Payload::Write(data) => Some(data.view()),
                _ => None,
            },
            span: match &self.payload {
                Payload::InPlace(span) => Some(span.view()),
                _ => None,
            },
        }
    }

    fn complete(self, result: Result<Option<Data>>) {
        let Pending { payload, done, .. } = self;
        // The buffer goes back to who made the request. If the driver is
        // looking at it at this moment, it goes when that is over.
        let buffer = || match payload {
            Payload::Write(write) => write.into_inner().unwrap_or_default(),
            Payload::Read(read) => read,
            // The data is in its place.
            Payload::InPlace(_) => Vec::new(),
        };
        done.complete_data(result.map(|data| data.unwrap_or_else(|| Data::from(buffer()))));
    }
}

impl Device for Arc<Shell> {
    fn blocks(&self) -> u64 {
        self.geometry.blocks
    }

    fn queues(&self) -> usize {
        self.queues.len()
    }

    fn read_only(&self) -> bool {
        self.geometry.read_only
    }

    fn logical_block_size(&self) -> usize {
        self.geometry.logical_block_size
    }

    fn max_blocks(&self) -> usize {
        self.geometry.max_blocks
    }

    fn max_blocks_in_place(&self) -> usize {
        self.geometry.max_blocks_in_place
    }

    fn max_discard_sectors(&self) -> u32 {
        self.geometry.max_discard_sectors
    }

    fn discard_granularity(&self) -> u32 {
        self.geometry.discard_granularity
    }

    fn max_write_zeroes_sectors(&self) -> u32 {
        self.geometry.max_write_zeroes_sectors
    }

    fn submit(&self, queue: usize, request: Request, done: Completion) {
        if request.operation == Operation::Flush && !self.geometry.write_cache {
            done.complete(Ok(request.data));
            return;
        }
        let len = request.data.len();
        let payload = if request.operation == Operation::Write {
            match Loaned::try_new(request.data) {
                Ok(data) => Payload::Write(data),
                Err(_) => {
                    done.complete(Err(Errno::ENOMEM));
                    return;
                }
            }
        } else {
            Payload::Read(request.data)
        };
        self.enter(queue, request.operation, request.block, len, payload, done);
    }

    fn submit_in_place(&self, queue: usize, transfer: Transfer, done: Completion) {
        let operation = if transfer.write {
            Operation::Write
        } else {
            Operation::Read
        };
        let len = transfer.span.len();
        match Loaned::try_new(transfer.span) {
            Ok(span) => {
                let payload = Payload::InPlace(span);
                self.enter(queue, operation, transfer.block, len, payload, done);
            }
            Err(_) => done.complete(Err(Errno::ENOMEM)),
        }
    }
}

impl Shell {
    /// Take a request in, when there is room for it on queue `queue`, and
    /// give it to the driver.
    fn enter(
        self: &Arc<Self>,
        queue: usize,
        operation: Operation,
        block: u64,
        len: usize,
        payload: Payload,
        done: Completion,
    ) {
        let mut pending = Some(Pending {
            operation,
            block,
            len,
            payload,
            done,
            epoch: 0,
            since: Duration::ZERO,
            issues: 0,
        });
        let index = queue % self.queues.len();
        let queue = &self.queues[index];
        // The request's number, once there is room for it; `None` if it
        // was refused.
        let enter = || {
            let mut lane = queue.lane.lock();
            if lane.pending.len() >= self.geometry.depth.max(1) {
                return None;
            }
            let pending = pending.take()?;
            if lane.backend.is_none()
                && let Some(error) = lane.mode.refusal()
            {
                drop(lane);
                pending.complete(Err(error));
                return Some(None);
            }
            let id = lane.next;
            lane.next += 1;
            lane.pending.insert(id, pending);
            Some(Some(id))
        };
        if let Some(id) = queue.wait_for_room(enter) {
            self.issue(index, id);
        }
    }
}

/// A disk with a shell.
struct Known {
    /// Whose it is: a driver's domain, or `None` for the kernel proper.
    home: Option<u64>,
    name: String,
    shell: Arc<Shell>,
    /// Once it is listed.
    handle: Option<DiskHandle>,
}

static SHELLS: SpinLock<Vec<Known>> = SpinLock::new(Vec::new());

fn find(home: Option<u64>, name: &str) -> Option<Arc<Shell>> {
    SHELLS
        .lock()
        .iter()
        .find(|known| known.home == home && known.name == name)
        .map(|known| known.shell.clone())
}

/// Have `backend` drive the disk called `name`. If the driver at `home` had
/// a disk of this name when it failed, it gets that one back, and with it
/// what it had not finished. Otherwise the disk is new and gets listed, as
/// [`genhd::add_disk`] does it, whose warnings are returned.
///
/// `watch` is called with the shell and the number of this attachment
/// before any request reaches the driver: it is to call [`Shell::detach`]
/// when the driver fails.
pub fn attach(
    home: Option<u64>,
    name: &str,
    geometry: Geometry,
    backend: Arc<dyn Backend>,
    watch: impl FnOnce(Arc<Shell>, u64),
) -> Result<Vec<String>> {
    if home.is_some()
        && let Some(shell) = find(home, name)
    {
        if shell.geometry == geometry {
            let epoch = shell.connect(&backend);
            watch(shell.clone(), epoch);
            shell.reissue();
            return Ok(Vec::new());
        }
        // Another disk now, whatever its name.
        unlist(home, name);
    }
    let shell = Shell::new(geometry)?;
    let epoch = shell.connect(&backend);
    SHELLS.lock().push(Known {
        home,
        name: name.into(),
        shell: shell.clone(),
        handle: None,
    });
    watch(shell.clone(), epoch);
    let forget = || {
        let gone = take(|known| Arc::ptr_eq(&known.shell, &shell));
        drop(gone);
        shell.close();
    };
    match genhd::add_disk(name, Arc::new(shell.clone())) {
        Ok((handle, warnings)) => {
            let mut handle = Some(handle);
            if let Some(known) = SHELLS
                .lock()
                .iter_mut()
                .find(|known| Arc::ptr_eq(&known.shell, &shell))
            {
                known.handle = handle.take();
            }
            drop(handle);
            // Lost while it was scanned: what the scan saw means nothing.
            let lost = shell.queues.iter().any(|queue| {
                let mut lane = queue.lane.lock();
                lane.mode = Mode::Listed;
                lane.backend.is_none()
            });
            if lost {
                forget();
                return Err(Errno::EIO);
            }
            Ok(warnings)
        }
        Err(error) => {
            forget();
            Err(error)
        }
    }
}

fn take(which: impl Fn(&Known) -> bool) -> Vec<Known> {
    let mut shells = SHELLS.lock();
    let (gone, kept) = core::mem::take(&mut *shells)
        .into_iter()
        .partition(|known| which(known));
    *shells = kept;
    gone
}

/// Unlist the disk `name` of the driver at `home`, which is taken down in
/// good order (`del_gendisk`). New requests fail with `ENXIO`; the driver
/// finishes those it has.
pub fn unlist(home: Option<u64>, name: &str) {
    let gone = take(|known| known.home == home && known.name == name);
    for known in &gone {
        known.shell.close();
    }
    // The name and the partitions go from the list, without a lock held.
    drop(gone);
}

/// The driver at `home` is given up: requests to its disks fail with `EIO`
/// instead of waiting for it, until it is attached again after all.
pub fn abandon(home: u64) {
    for shell in of(home) {
        shell.abandon();
    }
}

/// Whether the driver at `home` has had a request for longer than `limit`.
pub fn stuck(home: u64, limit: Duration) -> bool {
    of(home).iter().any(|shell| shell.stuck(limit))
}

/// The shells of the driver at `home`.
pub fn of(home: u64) -> Vec<Arc<Shell>> {
    SHELLS
        .lock()
        .iter()
        .filter(|known| known.home == Some(home))
        .map(|known| known.shell.clone())
        .collect()
}

#[cfg(test)]
mod tests;
