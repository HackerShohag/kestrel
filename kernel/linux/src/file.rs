// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What a file descriptor refers to, and a process's table of them.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use kestrel_blk::Span;
use kestrel_core::sync::{SpinLock, SpinLockGuard};
use kestrel_vfs::{DirEntry, Errno, FileType, Metadata, OpenFile, Result, Whence};

/// An open file of any kind: a file of the VFS, a device, a pipe.
pub trait File: Send + Sync {
    fn read(&self, _buffer: &mut [u8]) -> Result<usize> {
        Err(Errno::EBADF)
    }

    fn write(&self, _data: &[u8]) -> Result<usize> {
        Err(Errno::EBADF)
    }

    fn read_at(&self, _offset: u64, _buffer: &mut [u8]) -> Result<usize> {
        Err(Errno::ESPIPE)
    }

    fn write_at(&self, _offset: u64, _data: &[u8]) -> Result<usize> {
        Err(Errno::ESPIPE)
    }

    /// Whether writes go nowhere, so that nobody has to look at the data:
    /// Linux's `write_null`.
    fn ignores_data(&self) -> bool {
        false
    }

    /// How many of the next `len` bytes from `offset` on (the file's
    /// position if `None`) can go to or from the caller's memory in place,
    /// with [`transfer`](File::transfer); 0 if none can, as for every file
    /// that is not a disk. A guess: the position may move meanwhile.
    fn in_place(&self, _offset: Option<u64>, _len: usize) -> usize {
        0
    }

    /// Read into (or, if `write`, write from) `span` in place, at `offset`
    /// or at the file's position, which moves on: all of it. `None` if it
    /// cannot be done like that and has to be copied.
    fn transfer(&self, _write: bool, _offset: Option<u64>, _span: &Span) -> Option<Result<()>> {
        None
    }

    /// Like [`read`](File::read), but `EAGAIN` instead of waiting. Files
    /// that never make a reader wait keep this default.
    fn try_read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.read(buffer)
    }

    /// Like [`write`](File::write), but `EAGAIN` instead of waiting.
    fn try_write(&self, data: &[u8]) -> Result<usize> {
        self.write(data)
    }

    fn seek(&self, _offset: i64, _whence: Whence) -> Result<u64> {
        Err(Errno::ESPIPE)
    }

    /// How many bytes a read would get now without waiting, for
    /// `FIONREAD`; `None` where that means nothing.
    fn readable_bytes(&self) -> Option<usize> {
        None
    }

    /// The block device this is, for its `ioctl`s.
    fn block_device(&self) -> Option<&crate::blockdev::BlockFile> {
        None
    }

    fn metadata(&self) -> Metadata;

    fn read_dir(&self, _fits: &mut dyn FnMut(&DirEntry) -> bool) -> Result<Vec<DirEntry>> {
        Err(Errno::ENOTDIR)
    }

    /// The terminal this is, for the terminal `ioctl`s.
    fn terminal(&self) -> Option<&'static crate::console::Terminal> {
        None
    }

    /// `fsync`: make what was written durable. Files that are not files of
    /// a file system refuse, as on Linux.
    fn sync(&self) -> Result<()> {
        Err(Errno::EINVAL)
    }

    /// What `/proc/<pid>/fd/<n>` points at: a path, or a name such as
    /// `pipe:[N]` for what has none.
    fn describe(&self, _vfs: &kestrel_vfs::Vfs) -> String {
        let metadata = self.metadata();
        match metadata.kind {
            FileType::Fifo => alloc::format!("pipe:[{}]", metadata.inode),
            FileType::Socket => alloc::format!("socket:[{}]", metadata.inode),
            _ => String::from("anon_inode:[kestrel]"),
        }
    }

    /// The number under which the file announces changes of its readiness
    /// ([`crate::poll::notify_on`]), so that a wait on it is woken by those
    /// only, and by the plain [`crate::poll::notify`]. Every file that can
    /// make a program wait should have one; 0, the default, has the waiter
    /// look again at every change of any file.
    fn wait_key(&self) -> usize {
        0
    }

    /// When the file becomes ready by itself (a timer), so that a wait on
    /// it ends then: a point in `time::now`'s time.
    fn deadline(&self) -> Option<core::time::Duration> {
        None
    }

    /// The timer this is, for `timerfd_settime` and `timerfd_gettime`.
    fn as_timer(&self) -> Option<&crate::events::TimerFd> {
        None
    }

    /// The POSIX message queue this is, for the `mq_*` calls.
    fn message_queue(&self) -> Option<&crate::mqueue::MessageQueue> {
        None
    }

    /// The pipe this is an end of, for `splice`, `tee` and `vmsplice`.
    fn pipe(&self) -> Option<&Arc<crate::pipe::Pipe>> {
        None
    }

    /// The `signalfd` this is, for `signalfd` on it again.
    fn signalfd(&self) -> Option<&crate::events::SignalFd> {
        None
    }

    /// The loop device this is, if it is one (`/dev/loopN`).
    fn loop_device(&self) -> Option<&crate::loopdev::LoopFile> {
        None
    }

    /// Whether this is `/dev/loop-control`.
    fn loop_control(&self) -> bool {
        false
    }

    /// The serial port's terminal this is, if it is one (`/dev/ttyMSM0`
    /// and the like), for the modem-control `ioctl`s.
    fn serial(&self) -> Option<&crate::serialtty::SerialFile> {
        None
    }

    /// The real-time clock this is, if it is one (`/dev/rtcN`).
    fn rtc(&self) -> Option<&crate::rtcdev::RtcFile> {
        None
    }

    /// The input device this is, if it is one (`/dev/input/eventN`).
    fn evdev(&self) -> Option<&crate::evdev::EvdevFile> {
        None
    }

    /// The I2C bus this is, if it is one (`/dev/i2c-N`).
    fn i2c_dev(&self) -> Option<&crate::i2cdev::I2cDevFile> {
        None
    }

    /// The process this stands for, if it is a pidfd.
    fn pidfd(&self) -> Option<&crate::pidfd::PidFd> {
        None
    }

    /// The mount API's object this is (`fsopen`, `fsmount`, `open_tree`).
    fn mount_object(&self) -> Option<&crate::mountapi::Object> {
        None
    }

    /// The `epoll` set this is, for `epoll_ctl` and `epoll_wait`.
    fn epoll(&self) -> Option<&crate::events::Epoll> {
        None
    }

    /// The Unix domain socket this is, for the socket calls.
    fn unix(&self) -> Option<&crate::unix::UnixSocket> {
        None
    }

    /// The socket this is, for the socket calls.
    fn socket(&self) -> Option<&crate::socket::SocketFile> {
        None
    }

    /// The packet socket this is, for the socket calls.
    fn packet(&self) -> Option<&crate::socket::PacketFile> {
        None
    }

    /// The `kq` queue this is, for `kq_enter`.
    fn kq(&self) -> Option<&crate::ring::Kq> {
        None
    }

    /// The namespace this is (`/proc/<pid>/ns/<name>` opened), for
    /// `setns` and the `NS_GET_*` `ioctl`s.
    fn namespace(&self) -> Option<&Arc<crate::namespace::Namespace>> {
        None
    }

    /// The eventfd this is, for asynchronous I/O that signals one.
    fn eventfd(&self) -> Option<&crate::events::EventFd> {
        None
    }

    /// The VFS file behind it, if there is one.
    fn vfs(&self) -> Option<&OpenFile> {
        None
    }

    /// The access mode for `F_GETFL`: 0 read, 1 write, 2 both.
    fn access_mode(&self) -> u64 {
        2
    }

    /// Whether a read or a write would not wait, for `poll`. A file that
    /// can make a reader or a writer wait calls [`crate::poll::notify`]
    /// whenever this changes.
    fn readiness(&self) -> Readiness {
        Readiness::ALWAYS
    }
}

/// What `poll` reports of a file.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Readiness {
    pub readable: bool,
    pub writable: bool,
    /// The other end is gone (a pipe without writers).
    pub hangup: bool,
}

impl Readiness {
    pub const ALWAYS: Readiness = Readiness {
        readable: true,
        writable: true,
        hangup: false,
    };
}

/// A file of the VFS. The flag says it counts as a writer of its inode
/// (for `ETXTBSY`).
pub struct VfsFile(pub OpenFile, bool);

impl VfsFile {
    /// `file`, opened by a program: a regular file opened for writing
    /// counts as a writer, and cannot be one while it runs as a program
    /// (`ETXTBSY`).
    pub fn new(file: OpenFile) -> Result<VfsFile> {
        let writer = file.options().write && file.inode().metadata().kind == FileType::Regular;
        if writer {
            text::open_for_writing(file.inode())?;
        }
        Ok(VfsFile(file, writer))
    }

    /// `file` as a name only (`O_PATH`): neither read nor written.
    pub fn path_only(file: OpenFile) -> VfsFile {
        VfsFile(file, false)
    }
}

impl Drop for VfsFile {
    /// The open file description goes, and its `F_OFD_*` locks and
    /// leases with it.
    fn drop(&mut self) {
        crate::locks::release(
            crate::locks::Owner::Description(self as *const VfsFile as usize),
            None,
        );
        crate::lease::release(self as *const VfsFile as usize);
        if self.1 {
            text::closed_for_writing(self.0.inode());
        }
    }
}

/// Which files are open for writing and which run as programs: a file
/// cannot be both, as on Linux (`ETXTBSY`), so that a running program's
/// code does not change under it.
pub mod text {
    use alloc::collections::BTreeMap;
    use alloc::sync::Arc;

    use kestrel_core::sync::SpinLock;
    use kestrel_vfs::{Errno, Inode, Result};

    /// Writers and runners, by inode (its address: each holder keeps the
    /// inode alive, so the address stays its own).
    static USES: SpinLock<BTreeMap<usize, (u32, u32)>> = SpinLock::new(BTreeMap::new());

    fn key(inode: &Arc<dyn Inode>) -> usize {
        Arc::as_ptr(inode) as *const u8 as usize
    }

    pub fn open_for_writing(inode: &Arc<dyn Inode>) -> Result<()> {
        let mut uses = USES.lock();
        let entry = uses.entry(key(inode)).or_default();
        if entry.1 > 0 {
            return Err(Errno::ETXTBSY);
        }
        entry.0 += 1;
        Ok(())
    }

    pub fn closed_for_writing(inode: &Arc<dyn Inode>) {
        release(key(inode), |entry| entry.0 = entry.0.saturating_sub(1));
    }

    /// How many open file descriptions write to `inode` (for leases).
    pub fn writers(inode: &Arc<dyn Inode>) -> u32 {
        USES.lock().get(&key(inode)).map_or(0, |entry| entry.0)
    }

    /// Whether `inode` runs as a program now.
    pub fn is_running(inode: &Arc<dyn Inode>) -> bool {
        USES.lock()
            .get(&key(inode))
            .is_some_and(|entry| entry.1 > 0)
    }

    fn release(key: usize, change: impl FnOnce(&mut (u32, u32))) {
        let mut uses = USES.lock();
        if let Some(entry) = uses.get_mut(&key) {
            change(entry);
            if *entry == (0, 0) {
                uses.remove(&key);
            }
        }
    }

    /// A program image made from `inode`, for as long as an address space
    /// holds it.
    pub struct Running(Arc<dyn Inode>);

    impl Running {
        /// `ETXTBSY` if the file is open for writing.
        pub fn new(inode: &Arc<dyn Inode>) -> Result<Running> {
            let mut uses = USES.lock();
            let entry = uses.entry(key(inode)).or_default();
            if entry.0 > 0 {
                return Err(Errno::ETXTBSY);
            }
            entry.1 += 1;
            Ok(Running(inode.clone()))
        }
    }

    impl Clone for Running {
        /// `fork`: the child runs it too.
        fn clone(&self) -> Running {
            USES.lock().entry(key(&self.0)).or_default().1 += 1;
            Running(self.0.clone())
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            release(key(&self.0), |entry| entry.1 = entry.1.saturating_sub(1));
        }
    }
}

impl File for VfsFile {
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        let read = self.0.read(buffer)?;
        let at = self.0.position().saturating_sub(read as u64);
        crate::pagecache::read(self.0.inode(), at, &mut buffer[..read]);
        Ok(read)
    }

    fn readable_bytes(&self) -> Option<usize> {
        let metadata = self.0.inode().metadata();
        (metadata.kind == FileType::Regular)
            .then(|| metadata.size.saturating_sub(self.0.position()) as usize)
    }

    fn write(&self, data: &[u8]) -> Result<usize> {
        let wrote = self.0.write(data)?;
        let at = self.0.position().saturating_sub(wrote as u64);
        crate::pagecache::wrote(self.0.inode(), at, &data[..wrote]);
        Ok(wrote)
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        let read = self.0.read_at(offset, buffer)?;
        crate::pagecache::read(self.0.inode(), offset, &mut buffer[..read]);
        Ok(read)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize> {
        let wrote = self.0.write_at(offset, data)?;
        crate::pagecache::wrote(self.0.inode(), offset, &data[..wrote]);
        Ok(wrote)
    }

    fn sync(&self) -> Result<()> {
        self.0.inode().sync()
    }

    fn describe(&self, vfs: &kestrel_vfs::Vfs) -> String {
        vfs.path_of(self.0.location())
            .unwrap_or_else(|_| String::from("(deleted)"))
    }

    fn seek(&self, offset: i64, whence: Whence) -> Result<u64> {
        self.0.seek(offset, whence)
    }

    fn metadata(&self) -> Metadata {
        self.0.inode().metadata()
    }

    fn read_dir(&self, fits: &mut dyn FnMut(&DirEntry) -> bool) -> Result<Vec<DirEntry>> {
        self.0.read_dir(fits)
    }

    fn vfs(&self) -> Option<&OpenFile> {
        Some(&self.0)
    }

    fn access_mode(&self) -> u64 {
        match (self.0.options().read, self.0.options().write) {
            (true, false) => 0,
            (false, true) => 1,
            _ => 2,
        }
    }
}

/// The device files there are: number and name under `/dev`.
pub const DEVICES: [((u32, u32), &str); 7] = [
    ((5, 1), "console"),
    ((5, 0), "tty"),
    ((1, 3), "null"),
    ((1, 5), "zero"),
    ((1, 7), "full"),
    ((1, 8), "random"),
    ((1, 9), "urandom"),
];

/// The node each device has in `/dev`: its file system and inode, which an
/// open device reports too, so that `ttyname` and `tty` find it there.
static NODES: SpinLock<alloc::collections::BTreeMap<(u32, u32), (u64, u64)>> =
    SpinLock::new(alloc::collections::BTreeMap::new());

pub fn register_node(rdev: (u32, u32), device: u64, inode: u64) {
    NODES.lock().insert(rdev, (device, inode));
}

/// What a character device node numbered `major:minor` reports.
pub fn device_metadata(major: u32, minor: u32) -> Metadata {
    device(major, minor)
}

fn device(major: u32, minor: u32) -> Metadata {
    let (device, inode) = NODES
        .lock()
        .get(&(major, minor))
        .copied()
        .unwrap_or((0, u64::from(major) << 32 | u64::from(minor)));
    Metadata {
        device,
        inode,
        kind: FileType::CharDevice,
        permissions: 0o666,
        links: 1,
        uid: 0,
        gid: 0,
        size: 0,
        rdev: (major, minor),
        times: kestrel_vfs::Times::default(),
    }
}

/// The kernel console, as `/dev/console`: output goes to it, and input
/// comes from what is typed on the serial console, through its terminal.
pub struct Console;

impl File for Console {
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        crate::console::console().read(buffer)
    }

    fn try_read(&self, buffer: &mut [u8]) -> Result<usize> {
        crate::console::console()
            .try_read(buffer)
            .ok_or(Errno::EAGAIN)
    }

    fn write(&self, data: &[u8]) -> Result<usize> {
        kestrel_core::kprint!("{}", String::from_utf8_lossy(data));
        Ok(data.len())
    }

    fn metadata(&self) -> Metadata {
        device(5, 1)
    }

    fn terminal(&self) -> Option<&'static crate::console::Terminal> {
        Some(crate::console::console())
    }

    fn wait_key(&self) -> usize {
        crate::console::console().key()
    }

    fn readiness(&self) -> Readiness {
        Readiness {
            readable: crate::console::console().readable(),
            ..Readiness::ALWAYS
        }
    }

    fn describe(&self, _vfs: &kestrel_vfs::Vfs) -> String {
        String::from("/dev/console")
    }
}

/// Linux's memory devices: `/dev/null`, `/dev/zero`, `/dev/full`,
/// `/dev/random` and `/dev/urandom` (major 1), by minor number, with the
/// access mode they were opened with (`F_GETFL`, and whether a shared
/// mapping of `/dev/zero` may be writable).
pub struct MemoryDevice {
    minor: u32,
    mode: u64,
}

impl MemoryDevice {
    /// `/dev/null`, open for reading and writing.
    pub fn null() -> MemoryDevice {
        MemoryDevice { minor: 3, mode: 2 }
    }
}

impl File for MemoryDevice {
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        match self.minor {
            3 => Ok(0),
            8 | 9 => {
                crate::process::random_bytes(buffer);
                Ok(buffer.len())
            }
            _ => {
                buffer.fill(0);
                Ok(buffer.len())
            }
        }
    }

    fn write(&self, data: &[u8]) -> Result<usize> {
        // /dev/full is always full; the others take everything.
        if self.minor == 7 {
            return Err(Errno::ENOSPC);
        }
        Ok(data.len())
    }

    fn ignores_data(&self) -> bool {
        // null and zero.
        matches!(self.minor, 3 | 5)
    }

    fn metadata(&self) -> Metadata {
        device(1, self.minor)
    }

    fn access_mode(&self) -> u64 {
        self.mode
    }
}

/// The file for a device node, by its numbers.
/// `mode` is the access mode it is opened with (0 read, 1 write, 2 both).
pub fn open_device(rdev: (u32, u32), mode: u64) -> Result<Arc<dyn File>> {
    Ok(match rdev {
        (5, 0) | (5, 1) | (4, _) => Arc::new(Console),
        (1, minor @ (3 | 5 | 7 | 8 | 9)) => Arc::new(MemoryDevice { minor, mode }),
        crate::loopdev::CONTROL => Arc::new(crate::loopdev::Control),
        (crate::rtcdev::MAJOR, minor) => return crate::rtcdev::open(minor),
        (crate::i2cdev::I2C_MAJOR, minor) => return crate::i2cdev::open(minor),
        (crate::serialtty::TTY_MAJOR, minor) => return crate::serialtty::open(minor),
        (crate::evdev::INPUT_MAJOR, minor)
            if (crate::evdev::EVDEV_MINOR_BASE
                ..crate::evdev::EVDEV_MINOR_BASE + crate::evdev::EVDEV_MINORS)
                .contains(&minor) =>
        {
            return crate::evdev::open(minor - crate::evdev::EVDEV_MINOR_BASE);
        }
        _ => return Err(Errno::ENXIO),
    })
}

/// Output kept in memory, for whoever started a program to look at.
pub struct Capture(SpinLock<Vec<u8>>);

impl Default for Capture {
    fn default() -> Capture {
        Capture(SpinLock::new(Vec::new()))
    }
}

impl Capture {
    /// What was written so far.
    pub fn contents(&self) -> Vec<u8> {
        self.0.lock().clone()
    }
}

impl File for Capture {
    fn write(&self, data: &[u8]) -> Result<usize> {
        let mut kept = self.0.lock();
        if kept.len() + data.len() > 1 << 20 {
            return Err(Errno::ENOSPC);
        }
        kept.extend_from_slice(data);
        Ok(data.len())
    }

    fn metadata(&self) -> Metadata {
        Metadata {
            kind: FileType::Fifo,
            ..device(0, 0)
        }
    }

    fn access_mode(&self) -> u64 {
        1
    }
}

/// The most descriptors a process may have.
pub const MAX_FILES: usize = 1024;

#[derive(Clone)]
struct Entry {
    file: Arc<dyn File>,
    close_on_exec: bool,
    /// `O_NONBLOCK`. Shared by the copies `dup` and `fork` make, as the
    /// flag of an open file description is on Linux.
    nonblocking: Arc<AtomicBool>,
}

/// A process's file descriptors.
#[derive(Clone)]
pub struct Files {
    entries: Vec<Option<Entry>>,
    /// `RLIMIT_NOFILE`: descriptors are below it.
    limit: usize,
    /// Files that were closed under the table's lock, to be let go of
    /// without it ([`FilesGuard`]).
    closed: Vec<Arc<dyn File>>,
}

/// The descriptor table of a process, shared by its threads.
pub struct FileTable(SpinLock<Files>);

impl FileTable {
    pub fn new(files: Files) -> FileTable {
        FileTable(SpinLock::new(files))
    }

    pub fn lock(&self) -> FilesGuard<'_> {
        FilesGuard(Some(self.0.lock()))
    }
}

/// A locked [`FileTable`]. The files that were closed in it go after the
/// lock: the last reference to a socket says goodbye to its peer, through a
/// network driver's domain, and that to a file on a disk may write.
pub struct FilesGuard<'a>(Option<SpinLockGuard<'a, Files>>);

impl core::ops::Deref for FilesGuard<'_> {
    type Target = Files;

    fn deref(&self) -> &Files {
        self.0.as_ref().expect("locked until it is dropped")
    }
}

impl core::ops::DerefMut for FilesGuard<'_> {
    fn deref_mut(&mut self) -> &mut Files {
        self.0.as_mut().expect("locked until it is dropped")
    }
}

impl Drop for FilesGuard<'_> {
    fn drop(&mut self) {
        let closed = core::mem::take(&mut self.closed);
        drop(self.0.take());
        drop(closed);
    }
}

impl Default for Files {
    fn default() -> Files {
        Files {
            entries: Vec::new(),
            limit: MAX_FILES,
            closed: Vec::new(),
        }
    }
}

impl Files {
    /// Change `RLIMIT_NOFILE` (at most [`MAX_FILES`]). Descriptors at or
    /// above it stay open, as on Linux; new ones go below it.
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit.min(MAX_FILES);
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Put `file` at the lowest free descriptor from `from` on.
    pub fn add_from(
        &mut self,
        from: usize,
        file: Arc<dyn File>,
        close_on_exec: bool,
    ) -> Result<usize> {
        let Some(free) =
            (from..self.limit).find(|&fd| self.entries.get(fd).is_none_or(Option::is_none))
        else {
            self.closed.push(file);
            return Err(Errno::EMFILE);
        };
        self.set(free, file, close_on_exec)?;
        Ok(free)
    }

    pub fn add(&mut self, file: Arc<dyn File>, close_on_exec: bool) -> Result<usize> {
        self.add_from(0, file, close_on_exec)
    }

    /// Put `file` at `fd`, closing what was there.
    pub fn set(&mut self, fd: usize, file: Arc<dyn File>, close_on_exec: bool) -> Result<()> {
        if fd >= self.limit {
            self.closed.push(file);
            return Err(Errno::EBADF);
        }
        if self.entries.len() <= fd {
            self.entries.resize(fd + 1, None);
        }
        let old = self.entries[fd].replace(Entry {
            file,
            close_on_exec,
            nonblocking: Arc::new(AtomicBool::new(false)),
        });
        self.closed.extend(old.map(|old| old.file));
        Ok(())
    }

    fn entry(&self, fd: u64) -> Result<&Entry> {
        usize::try_from(fd)
            .ok()
            .and_then(|fd| self.entries.get(fd)?.as_ref())
            .ok_or(Errno::EBADF)
    }

    /// `dup2`: `fd` again at `to` (closing what was there), sharing its
    /// file and its status flags.
    pub fn copy(&mut self, fd: u64, to: usize, close_on_exec: bool) -> Result<()> {
        let entry = self.entry(fd)?.clone();
        self.set(to, entry.file.clone(), close_on_exec)?;
        self.entries[to].as_mut().expect("just set").nonblocking = entry.nonblocking;
        Ok(())
    }

    /// `dup` and `F_DUPFD`: `fd` again at the lowest free descriptor from
    /// `from` on.
    pub fn copy_from(&mut self, fd: u64, from: usize, close_on_exec: bool) -> Result<usize> {
        let file = self.entry(fd)?.file.clone();
        let to = self.add_from(from, file, close_on_exec)?;
        self.copy(fd, to, close_on_exec)?;
        Ok(to)
    }

    /// Whether `fd` is in non-blocking mode (`O_NONBLOCK`).
    pub fn nonblocking(&self, fd: u64) -> bool {
        self.entry(fd)
            .is_ok_and(|entry| entry.nonblocking.load(Ordering::Relaxed))
    }

    pub fn set_nonblocking(&self, fd: u64, on: bool) -> Result<()> {
        self.entry(fd)?.nonblocking.store(on, Ordering::Relaxed);
        Ok(())
    }

    pub fn get(&self, fd: u64) -> Result<Arc<dyn File>> {
        let entry = usize::try_from(fd)
            .ok()
            .and_then(|fd| self.entries.get(fd)?.as_ref())
            .ok_or(Errno::EBADF)?;
        Ok(entry.file.clone())
    }

    pub fn close(&mut self, fd: u64) -> Result<()> {
        let slot = usize::try_from(fd)
            .ok()
            .and_then(|fd| self.entries.get_mut(fd))
            .ok_or(Errno::EBADF)?;
        let entry = slot.take().ok_or(Errno::EBADF)?;
        self.closed.push(entry.file);
        Ok(())
    }

    /// Every open descriptor and its file.
    pub fn entries(&self) -> Vec<(usize, Arc<dyn File>)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(fd, entry)| Some((fd, entry.as_ref()?.file.clone())))
            .collect()
    }

    /// `execve`: close every descriptor marked close-on-exec.
    pub fn close_on_exec_all(&mut self) {
        for slot in &mut self.entries {
            let entry = slot.take_if(|entry| entry.close_on_exec);
            self.closed.extend(entry.map(|entry| entry.file));
        }
    }

    pub fn close_on_exec(&self, fd: u64) -> Result<bool> {
        let entry = usize::try_from(fd)
            .ok()
            .and_then(|fd| self.entries.get(fd)?.as_ref())
            .ok_or(Errno::EBADF)?;
        Ok(entry.close_on_exec)
    }

    pub fn set_close_on_exec(&mut self, fd: u64, on: bool) -> Result<()> {
        let entry = usize::try_from(fd)
            .ok()
            .and_then(|fd| self.entries.get_mut(fd)?.as_mut())
            .ok_or(Errno::EBADF)?;
        entry.close_on_exec = on;
        Ok(())
    }
}
