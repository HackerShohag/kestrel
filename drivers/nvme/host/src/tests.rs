// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the driver, on a simulated controller behind a simulated
//! PCI function, used through Kestrel's block layer. The controller reads
//! commands from the queues through the IOMMU's view of DMA memory when a
//! doorbell is rung, and carries them out there and then, unless a test
//! has it hold the answers back.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Once};

use kernel::dma::fake::{device_read, device_write};
use kernel::sync::SpinLock;
use kernel::{irq, pci};
use kestrel_blk::{BLOCK_SIZE, Disk, Operation, Request, Span, ZeroFlags, genhd};
use kestrel_core::mm::pinned::PinnedPages;
use kestrel_vfs::Errno;

use crate::spec::{IdCtrl, IdNs, Status, admin_op, cns, le16, le32, le64, nvm_op, reg, vs};

/// The simulated functions and disk names are shared: one test at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn start() -> std::sync::MutexGuard<'static, ()> {
    static START: Once = Once::new();
    START.call_once(|| crate::pci::THIS_MODULE.init());
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// How a test wants its controller.
#[derive(Clone)]
struct Layout {
    msix: usize,
    msi: bool,
    vendor: u16,
    device: u16,
    version: u32,
    /// The capabilities' doorbell stride.
    stride: u32,
    mdts: u8,
    oacs: u16,
    oncs: u16,
    sgls: u32,
    oaes: u32,
    /// The largest zeroing in the command set's own Identify.
    wzsl: u8,
    /// How many I/O queues it gives.
    queues: u16,
    namespaces: Vec<(u32, Namespace)>,
}

#[derive(Clone)]
struct Namespace {
    shift: u8,
    metadata: u16,
    dlfeat: u8,
    read_only: bool,
    bytes: Vec<u8>,
}

impl Namespace {
    /// 512-byte blocks, 4 MiB.
    fn new() -> Namespace {
        Namespace {
            shift: 9,
            metadata: 0,
            dlfeat: 0,
            read_only: false,
            bytes: vec![0; 4 << 20],
        }
    }
}

impl Default for Layout {
    fn default() -> Layout {
        Layout {
            msix: 8,
            msi: false,
            vendor: 0x1b36,
            device: 0x0010,
            version: vs(1, 4, 0),
            stride: 0,
            mdts: 7,
            oacs: 0,
            oncs: IdCtrl::ONCS_DSM | IdCtrl::ONCS_WRITE_ZEROES,
            sgls: 1,
            oaes: 1 << 8,
            wzsl: 0,
            queues: 64,
            namespaces: vec![(1, Namespace::new())],
        }
    }
}

struct Submission {
    address: u64,
    size: u16,
    head: u16,
    cqid: u16,
}

struct Completion {
    address: u64,
    size: u16,
    tail: u16,
    phase: u16,
    vector: u16,
    /// The driver's doorbell.
    acknowledged: u16,
}

/// A command the driver gave, for the tests to look at.
#[derive(Clone, Debug)]
struct Seen {
    qid: u16,
    bytes: Vec<u8>,
}

impl Seen {
    fn opcode(&self) -> u8 {
        self.bytes[0]
    }
    fn lba(&self) -> u64 {
        le64(&self.bytes, 40)
    }
    fn blocks(&self) -> u32 {
        u32::from(le16(&self.bytes, 48)) + 1
    }
}

#[derive(Default)]
struct State {
    cc: u32,
    csts: u32,
    aqa: u32,
    asq: u64,
    acq: u64,
    submissions: BTreeMap<u16, Submission>,
    completions: BTreeMap<u16, Completion>,
    seen: Vec<Seen>,
    /// Statuses for the next I/O commands.
    fail: Vec<u16>,
    /// Keep the answers to I/O commands in `held`.
    hold: bool,
    held: Vec<(u16, u16, u32, u16)>,
    /// The event request's identifier, while the controller has it.
    event: Option<u16>,
    /// The namespaces changed since the log was read.
    log_read: u32,
    shadow: Option<(u64, u64)>,
    /// Writes to the I/O queues' doorbell registers.
    rung: u32,
    resets: u32,
    ranges: Vec<(u32, u64)>,
}

struct Fake {
    slot: u8,
    layout: SpinLock<Layout>,
    state: SpinLock<State>,
}

/// A controller that is bound to the driver until the test ends.
struct Bound(Arc<Fake>);

impl core::ops::Deref for Bound {
    type Target = Fake;
    fn deref(&self) -> &Fake {
        &self.0
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        unbind(&self.0.name());
        // For good: the function stays on the bus.
        pci::BUS.set_driver_override(&name(&self.0.name()), Some("retired"));
    }
}

fn name(name: &str) -> kernel::str::CString {
    kernel::str::CString::try_from_str(name).unwrap()
}

fn unbind(function: &str) -> bool {
    pci::BUS.unbind(&name(function))
}

const BAR_LEN: usize = 0x4000;

fn controller(layout: Layout) -> Bound {
    static NEXT: SpinLock<u8> = SpinLock::__new(1);
    let slot = {
        let mut next = NEXT.lock();
        *next += 1;
        *next - 1
    };
    let base = 0xd000_0000 + (usize::from(slot) << 16);
    let mut bars = [None; 6];
    bars[0] = Some((base as u64, BAR_LEN as u64));
    pci::fake::add(pci::fake::Description {
        bus: 0,
        device: slot,
        function: 0,
        vendor: layout.vendor,
        device_id: layout.device,
        class: 0x01_0802,
        revision: 1,
        bars,
        msix: layout.msix,
        msi: layout.msi,
        intx: true,
    });
    let region = kernel::io::fake::add(base, BAR_LEN);
    let fake = Arc::new(Fake {
        slot,
        layout: SpinLock::__new(layout),
        state: SpinLock::__new(State::default()),
    });
    let model = fake.clone();
    region.set_model(Box::new(move |_, offset, width, write| {
        assert_eq!(width, 4, "registers are read and written in dwords");
        Some(model.access(offset, write.map(|value| value as u32)).into())
    }));
    pci::BUS.populate();
    Bound(fake)
}

impl Fake {
    fn name(&self) -> String {
        format!("0000:00:{:02x}.0", self.slot)
    }

    fn cap(&self) -> u64 {
        // 64 entries a queue, ready within a second, the NVM command set.
        63 | 2 << 24 | u64::from(self.layout.lock().stride) << 32 | 1 << 37
    }

    fn access(&self, offset: usize, write: Option<u32>) -> u32 {
        if offset >= reg::DBS {
            if let Some(value) = write {
                self.doorbell((offset - reg::DBS) / 4, value as u16);
            }
            return 0;
        }
        let mut state = self.state.lock();
        let Some(value) = write else {
            return match offset {
                reg::CAP => self.cap() as u32,
                0x04 => (self.cap() >> 32) as u32,
                reg::VS => self.layout.lock().version,
                reg::CC => state.cc,
                reg::CSTS => state.csts,
                _ => panic!("read of register {offset:#x}"),
            };
        };
        let halves = |old: u64, high: bool| {
            if high {
                old & 0xffff_ffff | u64::from(value) << 32
            } else {
                old & !0xffff_ffff | u64::from(value)
            }
        };
        if (reg::AQA..reg::ACQ + 8).contains(&offset) {
            assert_eq!(state.csts & 1, 0, "the admin queue of a running controller");
        }
        match offset {
            reg::CC => {
                let was = state.cc & 1 != 0;
                state.cc = value;
                match (was, value & 1 != 0) {
                    (false, true) => {
                        assert_eq!(value >> 16 & 0xff, 0x46, "entry sizes");
                        assert_eq!(value >> 7 & 0xf, 0, "4 KiB pages");
                        state.csts = 1;
                        let (asq, acq, size) = (state.asq, state.acq, state.aqa as u16 + 1);
                        state.submissions.insert(
                            0,
                            Submission {
                                address: asq,
                                size,
                                head: 0,
                                cqid: 0,
                            },
                        );
                        state.completions.insert(0, completion(acq, size, 0));
                    }
                    (true, false) => {
                        state.csts = 0;
                        state.submissions.clear();
                        state.completions.clear();
                        state.event = None;
                        state.shadow = None;
                        state.resets += 1;
                    }
                    _ => {}
                }
                if value >> 14 & 3 == 1 {
                    state.csts |= 2 << 2;
                }
            }
            reg::AQA => state.aqa = value,
            reg::ASQ => state.asq = halves(state.asq, false),
            0x2c => state.asq = halves(state.asq, true),
            reg::ACQ => state.acq = halves(state.acq, false),
            0x34 => state.acq = halves(state.acq, true),
            _ => panic!("write of register {offset:#x}"),
        }
        0
    }

    fn doorbell(&self, index: usize, value: u16) {
        let stride = 1 << self.layout.lock().stride;
        assert_eq!(index % stride, 0, "doorbells are a stride apart");
        let index = index / stride;
        let qid = (index / 2) as u16;
        {
            let mut state = self.state.lock();
            if qid != 0 {
                state.rung += 1;
            }
            if index % 2 == 1 {
                let queue = state.completions.get_mut(&qid).expect("a queue");
                queue.acknowledged = value;
                return;
            }
        }
        self.run(qid, value);
    }

    /// Carry out the commands of queue `qid` up to `tail`, and with shadow
    /// doorbells ask to be told of the next.
    fn run(&self, qid: u16, tail: u16) {
        loop {
            let bytes = {
                let mut state = self.state.lock();
                let queue = state.submissions.get_mut(&qid).expect("a queue");
                assert!(tail < queue.size, "the tail is in the queue");
                if queue.head == tail {
                    if let Some((_, events)) = state.shadow.filter(|_| qid != 0) {
                        let at = events + 8 * u64::from(qid);
                        assert!(device_write(at, &u32::from(tail).to_le_bytes()));
                    }
                    break;
                }
                let at = queue.address + u64::from(queue.head) * 64;
                queue.head = (queue.head + 1) % queue.size;
                let bytes = device_read(at, 64).expect("the queue is mapped");
                state.seen.push(Seen {
                    qid,
                    bytes: bytes.clone(),
                });
                bytes
            };
            let id = le16(&bytes, 2);
            let answer = if qid == 0 {
                self.admin(&bytes)
            } else {
                Some((0, self.io(&bytes)))
            };
            let Some((result, status)) = answer else {
                continue;
            };
            let held = {
                let mut state = self.state.lock();
                let hold = qid != 0 && state.hold;
                if hold {
                    state.held.push((qid, id, result, status));
                }
                hold
            };
            if !held {
                self.answer(qid, id, result, status);
            }
        }
    }

    /// Post a completion and interrupt.
    fn answer(&self, qid: u16, id: u16, result: u32, status: u16) {
        let vector = {
            let mut state = self.state.lock();
            let head = state.submissions[&qid].head;
            let cqid = state.submissions[&qid].cqid;
            let queue = state.completions.get_mut(&cqid).expect("a queue");
            let mut bytes = [0; 16];
            bytes[0..4].copy_from_slice(&result.to_le_bytes());
            bytes[8..10].copy_from_slice(&head.to_le_bytes());
            bytes[10..12].copy_from_slice(&qid.to_le_bytes());
            bytes[12..14].copy_from_slice(&id.to_le_bytes());
            bytes[14..16].copy_from_slice(&(status << 1 | queue.phase).to_le_bytes());
            assert!(device_write(
                queue.address + u64::from(queue.tail) * 16,
                &bytes
            ));
            queue.tail += 1;
            if queue.tail == queue.size {
                queue.tail = 0;
                queue.phase ^= 1;
            }
            queue.vector
        };
        self.interrupt(vector);
    }

    fn interrupt(&self, vector: u16) {
        let irq = 0x1_0000 + (u32::from(self.slot) << 3) * 0x800 + u32::from(vector);
        assert!(irq::fake::raise(irq), "nobody handles vector {vector}");
    }

    /// Give the answers held back. Those to commands that come of it are
    /// held as well: a real controller does not answer during the write to
    /// its doorbell either.
    fn release(&self) {
        let held = core::mem::take(&mut self.state.lock().held);
        for (qid, id, result, status) in held {
            self.answer(qid, id, result, status);
        }
    }

    /// An event: the namespaces changed.
    fn namespaces_changed(&self) {
        let id = self.state.lock().event.take().expect("an event request");
        self.answer(0, id, 0x04 << 16 | 2, 0);
    }

    fn admin(&self, bytes: &[u8]) -> Option<(u32, u16)> {
        let prp1 = le64(bytes, 24);
        let word = |at| le16(bytes, at);
        let layout = self.layout.lock().clone();
        let mut state = self.state.lock();
        let ok = Some((0, 0));
        match bytes[0] {
            admin_op::IDENTIFY => {
                let nsid = le32(bytes, 4);
                let mut data = vec![0u8; 4096];
                match bytes[40] {
                    cns::CTRL => {
                        data[77] = layout.mdts;
                        data[92..96].copy_from_slice(&layout.oaes.to_le_bytes());
                        data[256..258].copy_from_slice(&layout.oacs.to_le_bytes());
                        let nn = layout.namespaces.iter().map(|(nsid, _)| *nsid).max();
                        data[516..520].copy_from_slice(&nn.unwrap_or(0).to_le_bytes());
                        data[520..522].copy_from_slice(&layout.oncs.to_le_bytes());
                        data[525] = 1;
                        data[536..540].copy_from_slice(&layout.sgls.to_le_bytes());
                    }
                    cns::NS_ACTIVE_LIST => {
                        let later = layout.namespaces.iter().filter(|(id, _)| *id > nsid);
                        for (at, (id, _)) in later.take(1024).enumerate() {
                            data[4 * at..4 * at + 4].copy_from_slice(&id.to_le_bytes());
                        }
                    }
                    cns::NS => {
                        if let Some((_, ns)) = layout.namespaces.iter().find(|(id, _)| *id == nsid)
                        {
                            let blocks = ns.bytes.len() as u64 >> ns.shift;
                            data[0..8].copy_from_slice(&blocks.to_le_bytes());
                            data[8..16].copy_from_slice(&blocks.to_le_bytes());
                            // The second format is the one in use.
                            data[26] = 1;
                            data[33] = ns.dlfeat;
                            data[99] = ns.read_only.into();
                            data[132..134].copy_from_slice(&ns.metadata.to_le_bytes());
                            data[134] = ns.shift;
                        }
                    }
                    cns::CS_CTRL => data[1] = layout.wzsl,
                    other => panic!("identify {other:#x}"),
                }
                assert!(device_write(prp1, &data));
                ok
            }
            admin_op::SET_FEATURES => match le32(bytes, 40) {
                7 => {
                    let given = u32::from(layout.queues) - 1;
                    Some((given << 16 | given, 0))
                }
                0x0b => ok,
                other => panic!("feature {other:#x}"),
            },
            admin_op::CREATE_CQ => {
                assert_eq!(word(44), 3, "contiguous, with interrupts");
                let queue = completion(prp1, word(42) + 1, word(46));
                assert!(state.completions.insert(word(40), queue).is_none());
                ok
            }
            admin_op::CREATE_SQ => {
                assert!(state.completions.contains_key(&word(46)));
                let queue = Submission {
                    address: prp1,
                    size: word(42) + 1,
                    head: 0,
                    cqid: word(46),
                };
                assert!(state.submissions.insert(word(40), queue).is_none());
                ok
            }
            admin_op::DELETE_SQ => {
                assert!(state.submissions.remove(&word(40)).is_some());
                ok
            }
            admin_op::DELETE_CQ => {
                assert!(state.submissions.values().all(|sq| sq.cqid != word(40)));
                assert!(state.completions.remove(&word(40)).is_some());
                ok
            }
            admin_op::ASYNC_EVENT => {
                assert!(state.event.replace(word(2)).is_none(), "one event request");
                None
            }
            admin_op::GET_LOG_PAGE => {
                assert_eq!((bytes[40], word(42)), (4, 1023));
                state.log_read += 1;
                ok
            }
            admin_op::DBBUF => {
                state.shadow = Some((prp1, le64(bytes, 32)));
                ok
            }
            other => panic!("admin command {other:#x}"),
        }
    }

    /// Where the `len` bytes of a command's data are.
    fn data(&self, bytes: &[u8], len: usize) -> Vec<(u64, usize)> {
        let (prp1, prp2) = (le64(bytes, 24), le64(bytes, 32));
        if bytes[1] & 0xc0 != 0 {
            assert_ne!(self.layout.lock().sgls & 3, 0, "it takes no lists");
            assert_eq!(le32(bytes, 32) as usize, len);
            assert_eq!(bytes[39], 0, "a data descriptor");
            return vec![(prp1, len)];
        }
        let first = (4096 - prp1 as usize % 4096).min(len);
        let mut pieces = vec![(prp1, first)];
        let rest = len - first;
        if rest > 4096 {
            assert_eq!(prp2 % 4096, 0);
            let count = rest.div_ceil(4096);
            let list = device_read(prp2, 8 * count).expect("the list is mapped");
            for page in 0..count {
                let address = le64(&list, 8 * page);
                assert_eq!(address % 4096, 0);
                pieces.push((address, (rest - page * 4096).min(4096)));
            }
        } else if rest > 0 {
            assert_eq!(prp2 % 4096, 0);
            pieces.push((prp2, rest));
        }
        pieces
    }

    fn io(&self, bytes: &[u8]) -> u16 {
        let failure = {
            let mut state = self.state.lock();
            (!state.fail.is_empty()).then(|| state.fail.remove(0))
        };
        if let Some(status) = failure {
            return status;
        }
        let seen = Seen {
            qid: 0,
            bytes: bytes.to_vec(),
        };
        let nsid = le32(bytes, 4);
        let shift = {
            let layout = self.layout.lock();
            let ns = layout.namespaces.iter().find(|(id, _)| *id == nsid);
            ns.expect("a namespace").1.shift
        };
        let at = (seen.lba() << shift) as usize;
        let len = (seen.blocks() as usize) << shift;
        let change = |change: &mut dyn FnMut(&mut Vec<u8>)| {
            let mut layout = self.layout.lock();
            let ns = layout.namespaces.iter_mut().find(|(id, _)| *id == nsid);
            change(&mut ns.expect("a namespace").1.bytes);
        };
        match seen.opcode() {
            nvm_op::FLUSH => {}
            nvm_op::READ | nvm_op::WRITE => {
                let mdts = self.layout.lock().mdts;
                assert!(mdts == 0 || len <= 4096 << mdts, "{len} bytes at once");
                let mut offset = at;
                for (address, len) in self.data(bytes, len) {
                    change(&mut |image| {
                        if seen.opcode() == nvm_op::READ {
                            assert!(device_write(address, &image[offset..offset + len]));
                        } else {
                            let data = device_read(address, len).expect("the data is mapped");
                            image[offset..offset + len].copy_from_slice(&data);
                        }
                    });
                    offset += len;
                }
            }
            nvm_op::WRITE_ZEROES => change(&mut |image| image[at..at + len].fill(0)),
            nvm_op::DSM => {
                assert_eq!((bytes[40], le32(bytes, 44)), (0, 4), "deallocate one range");
                let range = device_read(le64(bytes, 24), 4096).expect("a page is mapped");
                let (blocks, lba) = (le32(&range, 4), le64(&range, 8));
                self.state.lock().ranges.push((blocks, lba));
                let at = (lba << shift) as usize;
                change(&mut |image| image[at..at + ((blocks as usize) << shift)].fill(0));
            }
            other => panic!("command {other:#x}"),
        }
        0
    }

    /// The I/O commands seen since the last call.
    fn commands(&self) -> Vec<Seen> {
        let mut state = self.state.lock();
        let seen = core::mem::take(&mut state.seen);
        seen.into_iter().filter(|seen| seen.qid != 0).collect()
    }

    fn change(&self, change: impl FnOnce(&mut Layout)) {
        change(&mut self.layout.lock());
    }
}

fn completion(address: u64, size: u16, vector: u16) -> Completion {
    Completion {
        address,
        size,
        tail: 0,
        phase: 1,
        vector,
        acknowledged: 0,
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|at| (at / 7 + at / 4096) as u8).collect()
}

fn disk(name: &str) -> Disk {
    Disk::new(genhd::find(name).expect("listed").device)
}

fn listed(name: &str) -> bool {
    genhd::find(name).is_some()
}

#[test]
fn a_disk_is_read_written_and_flushed() {
    let _serial = start();
    let fake = controller(Layout::default());
    let disk = disk("nvme0n1");
    assert_eq!(disk.blocks(), 1024);
    fake.commands();

    let data = pattern(2 * BLOCK_SIZE);
    disk.write(3, data.clone()).unwrap();
    assert_eq!(disk.read(3, 2).unwrap(), data);
    disk.flush().unwrap();
    let seen = fake.commands();
    let what: Vec<_> = seen.iter().map(Seen::opcode).collect();
    assert_eq!(what, [nvm_op::WRITE, nvm_op::READ, nvm_op::FLUSH]);
    assert_eq!((seen[0].lba(), seen[0].blocks()), (24, 16));
    assert_eq!(seen[2].bytes[24..], [0; 40], "a flush has nothing else");

    // Every completion was acknowledged, more than once around the queue.
    for round in 0..200 {
        assert_eq!(disk.read(round % 8, 1).unwrap().len(), BLOCK_SIZE);
    }
    let state = fake.state.lock();
    for queue in state.completions.values() {
        assert_eq!(queue.acknowledged, queue.tail);
    }
}

#[test]
fn data_is_described_by_pages_or_a_scatter_gather_list() {
    let _serial = start();
    for sgls in [1, 0] {
        let fake = controller(Layout {
            sgls,
            ..Layout::default()
        });
        let disk = disk("nvme0n1");
        for blocks in [1, 2, 3, 16, 128] {
            fake.commands();
            let data = pattern(blocks * BLOCK_SIZE);
            disk.write(5, data.clone()).unwrap();
            assert_eq!(disk.read(5, blocks).unwrap(), data, "{blocks} blocks");
            let list = fake.commands().iter().any(|seen| seen.bytes[1] != 0);
            assert_eq!(list, sgls != 0 && blocks > 2, "{blocks} blocks");
        }
    }
}

#[test]
fn a_programs_memory_is_moved_in_place() {
    let _serial = start();
    for sgls in [1, 0] {
        let fake = controller(Layout {
            sgls,
            ..Layout::default()
        });
        let disk = disk("nvme0n1");
        const LEN: usize = 64 * BLOCK_SIZE;
        // Not at the start of a page: the first piece is a short one.
        let source = PinnedPages::from_bytes(vec![0; LEN + 4096], false);
        let data = pattern(LEN);
        let from = Span::new(source.clone(), 512, LEN).unwrap();
        source.write(512, &data);
        let made = kernel::dma::fake::mapped_in_place();
        disk.transfer(true, 8, &from).unwrap();
        let at = 8 * BLOCK_SIZE;
        assert!(fake.layout.lock().namespaces[0].1.bytes[at..at + LEN] == data[..]);
        let target = PinnedPages::from_bytes(vec![0; LEN + 4096], true);
        let to = Span::new(target.clone(), 1024, LEN).unwrap();
        disk.transfer(false, 8, &to).unwrap();
        let mut back = vec![0; LEN];
        target.read(1024, &mut back);
        assert!(back == data);
        assert_eq!(kernel::dma::fake::mapped_in_place(), made, "all unmapped");
    }
}

#[test]
fn large_requests_are_cut_to_what_the_controller_takes() {
    let _serial = start();
    // 16 KiB at once; the controller checks.
    let fake = controller(Layout {
        mdts: 2,
        ..Layout::default()
    });
    let disk = disk("nvme0n1");
    let data = pattern(40 * BLOCK_SIZE);
    fake.commands();
    disk.write(0, data.clone()).unwrap();
    assert_eq!(fake.commands().len(), 10);
    assert_eq!(disk.read(0, 40).unwrap(), data);
}

#[test]
fn discards_and_zeroing() {
    let _serial = start();
    let fake = controller(Layout::default());
    let disk = disk("nvme0n1");
    disk.write(0, vec![0xff; 8 * BLOCK_SIZE]).unwrap();
    disk.issue_discard(9, 7).unwrap();
    assert_eq!(fake.state.lock().ranges, [(7, 9)]);
    fake.commands();
    let keep = ZeroFlags {
        nounmap: true,
        nofallback: true,
    };
    disk.issue_zeroout(32, 8, keep).unwrap();
    let seen = fake.commands();
    assert_eq!(seen[0].opcode(), nvm_op::WRITE_ZEROES);
    assert_eq!((seen[0].lba(), seen[0].blocks()), (32, 8));
    let data = disk.read(0, 8).unwrap();
    let zeroed = |sector: usize| data[sector * 512..][..512].iter().all(|&byte| byte == 0);
    let found: Vec<_> = (0..64).filter(|&sector| zeroed(sector)).collect();
    assert_eq!(found, (9..16).chain(32..40).collect::<Vec<_>>());
}

#[test]
fn zeroing_deallocates_where_that_gives_zeroes() {
    let _serial = start();
    let mut ns = Namespace::new();
    ns.dlfeat = 0b1001;
    let fake = controller(Layout {
        namespaces: vec![(1, ns)],
        ..Layout::default()
    });
    let disk = disk("nvme0n1");
    fake.commands();
    for (nounmap, bits) in [(false, 1 << 9), (true, 0)] {
        let flags = ZeroFlags {
            nounmap,
            nofallback: true,
        };
        disk.issue_zeroout(0, 8, flags).unwrap();
        assert_eq!(le16(&fake.commands()[0].bytes, 50), bits);
    }
}

/// The command counts blocks in 16 bits; a controller may say that it
/// zeroes more at once.
#[test]
fn a_long_zeroing_is_not_cut_short() {
    let _serial = start();
    let mut ns = Namespace::new();
    ns.bytes = vec![0xff; 48 << 20];
    let fake = controller(Layout {
        wzsl: 16,
        namespaces: vec![(1, ns)],
        ..Layout::default()
    });
    let disk = disk("nvme0n1");
    fake.commands();
    let flags = ZeroFlags {
        nounmap: true,
        nofallback: true,
    };
    disk.issue_zeroout(0, 48 << 11, flags).unwrap();
    assert_eq!(fake.commands().len(), 2, "32 MiB, then 16");
    let zeroed = |ns: &Namespace| ns.bytes.iter().all(|&byte| byte == 0);
    assert!(zeroed(&fake.layout.lock().namespaces[0].1));
}

#[test]
fn a_controller_with_a_quirk_zeroes_by_deallocating() {
    let _serial = start();
    let fake = controller(Layout {
        vendor: 0x8086,
        device: 0x0953,
        ..Layout::default()
    });
    let disk = disk("nvme0n1");
    fake.commands();
    let flags = ZeroFlags {
        nounmap: false,
        nofallback: true,
    };
    disk.issue_zeroout(8, 8, flags).unwrap();
    assert_eq!(fake.commands()[0].opcode(), nvm_op::DSM);
    assert_eq!(fake.state.lock().ranges, [(8, 8)]);
}

/// A read whose answers come once the submission is over, as from a real
/// controller. `answers` is how often the controller answers.
fn held_read(fake: &Fake, disk: &Disk, answers: usize) -> Result<Vec<u8>, Errno> {
    fake.state.lock().hold = true;
    let pending = disk
        .submit(Request {
            operation: Operation::Read,
            block: 1,
            data: vec![0; BLOCK_SIZE],
        })
        .unwrap();
    for round in 0..answers {
        assert!(!pending.is_done(), "done after {round} answers");
        fake.release();
    }
    assert!(pending.is_done());
    fake.state.lock().hold = false;
    pending.wait()
}

#[test]
fn a_failed_command_is_tried_again_unless_told_not_to() {
    let _serial = start();
    let fake = controller(Layout::default());
    let disk = disk("nvme0n1");
    let data = pattern(BLOCK_SIZE);
    disk.write(1, data.clone()).unwrap();
    fake.commands();

    // Twice "command interrupted", then it works.
    fake.state.lock().fail = vec![0x21, 0x21];
    assert_eq!(held_read(&fake, &disk, 3).unwrap(), data);
    let ids: Vec<u16> = fake
        .commands()
        .iter()
        .map(|seen| le16(&seen.bytes, 2))
        .collect();
    assert_eq!(ids.len(), 3);
    assert!(ids[0] != ids[1] && ids[1] != ids[2], "each try has its own");
    assert_eq!(ids[0] & 0xfff, ids[1] & 0xfff, "and the request's tag");

    // An unrecovered read error, with "do not retry".
    fake.state.lock().fail = vec![Status::DNR | 0x281];
    assert_eq!(held_read(&fake, &disk, 1), Err(Errno(61)));
    assert_eq!(fake.commands().len(), 1);

    // It never works: five more tries.
    fake.state.lock().fail = vec![0x06; 10];
    assert_eq!(held_read(&fake, &disk, 6), Err(Errno::EIO));
    assert_eq!(fake.commands().len(), 6);
    fake.state.lock().fail.clear();
    assert_eq!(disk.read(1, 1).unwrap(), data);
}

#[test]
fn an_answer_that_comes_twice_ends_nothing_else() {
    let _serial = start();
    let fake = controller(Layout::default());
    let disk = disk("nvme0n1");
    let data = pattern(BLOCK_SIZE);
    disk.write(1, data.clone()).unwrap();
    fake.commands();
    disk.read(1, 1).unwrap();
    let old = fake.commands().remove(0);
    let old_id = le16(&old.bytes, 2);

    fake.state.lock().hold = true;
    let pending = disk
        .submit(Request {
            operation: Operation::Read,
            block: 1,
            data: vec![0; BLOCK_SIZE],
        })
        .unwrap();
    let new = fake.commands().remove(0);
    assert_eq!(new.qid, old.qid);
    assert_eq!(le16(&new.bytes, 2) & 0xfff, old_id & 0xfff, "the same tag");
    fake.answer(old.qid, old_id, 0, 0);
    // One that no request can have.
    fake.answer(old.qid, 0xfff, 0, 0);
    assert!(!pending.is_done(), "ended by another command's answer");
    fake.release();
    assert_eq!(pending.wait().unwrap(), data);
}

#[test]
fn every_kind_of_interrupt_serves_the_queues() {
    let _serial = start();
    // MSI-X with a vector for one queue only, a single MSI, the pin.
    for (msix, msi, queues) in [(2, false, 1), (0, true, 1), (0, false, 1)] {
        let fake = controller(Layout {
            msix,
            msi,
            ..Layout::default()
        });
        assert_eq!(fake.state.lock().submissions.len(), 1 + queues);
        let data = pattern(BLOCK_SIZE);
        let disk = disk("nvme0n1");
        disk.write(9, data.clone()).unwrap();
        assert_eq!(disk.read(9, 1).unwrap(), data);
    }
}

#[test]
fn doorbells_are_where_the_controller_says() {
    let _serial = start();
    let _fake = controller(Layout {
        stride: 2,
        ..Layout::default()
    });
    let disk = disk("nvme0n1");
    let data = pattern(3 * BLOCK_SIZE);
    disk.write(0, data.clone()).unwrap();
    assert_eq!(disk.read(0, 3).unwrap(), data);
}

#[test]
fn shadow_doorbells_save_register_writes() {
    let _serial = start();
    let fake = controller(Layout {
        oacs: IdCtrl::OACS_DBBUF,
        ..Layout::default()
    });
    let (doorbells, events) = fake.state.lock().shadow.expect("shadow doorbells");
    let disk = disk("nvme0n1");
    fake.state.lock().hold = true;
    let submit = || {
        disk.submit(Request {
            operation: Operation::Read,
            block: 0,
            data: vec![0; BLOCK_SIZE],
        })
        .unwrap()
    };
    let tail = |qid: u64| {
        let bytes = device_read(doorbells + 8 * qid, 4).unwrap();
        le32(&bytes, 0) as u16
    };
    let first = submit();
    let qid = fake.commands()[0].qid;
    let at = tail(qid.into());
    let rung = fake.state.lock().rung;
    // It is looking at the queue: no need to tell it.
    let far = u32::from(at.wrapping_sub(2));
    assert!(device_write(
        events + 8 * u64::from(qid),
        &far.to_le_bytes()
    ));
    let second = submit();
    assert_eq!(fake.state.lock().rung, rung, "the register was written");
    assert_eq!(tail(qid.into()), at + 1, "the doorbell in memory was not");
    fake.run(qid, at + 1);
    // It stopped looking: the next command has to ring.
    let third = submit();
    assert_eq!(fake.state.lock().rung, rung + 1);
    fake.release();
    for pending in [first, second, third] {
        assert_eq!(pending.wait().unwrap().len(), BLOCK_SIZE);
    }
}

#[test]
fn namespaces_come_and_go() {
    let _serial = start();
    let fake = controller(Layout {
        namespaces: vec![(1, Namespace::new()), (4, Namespace::new())],
        ..Layout::default()
    });
    assert!(listed("nvme0n1") && listed("nvme0n4"));
    let kept = disk("nvme0n4");
    fake.change(|layout| {
        layout.namespaces.remove(0);
        layout.namespaces.push((7, Namespace::new()));
    });
    fake.namespaces_changed();
    assert!(!listed("nvme0n1") && listed("nvme0n4") && listed("nvme0n7"));
    kept.read(0, 1).unwrap();
    assert_eq!(
        fake.state.lock().log_read,
        1,
        "or no other event would come"
    );
    // The request for events was given again.
    fake.change(|layout| layout.namespaces.truncate(1));
    fake.namespaces_changed();
    assert!(listed("nvme0n4") && !listed("nvme0n7"));
}

#[test]
fn a_controller_without_the_list_is_asked_one_by_one() {
    let _serial = start();
    let fake = controller(Layout {
        version: vs(1, 0, 0),
        namespaces: vec![(1, Namespace::new()), (3, Namespace::new())],
        ..Layout::default()
    });
    assert!(listed("nvme0n1") && !listed("nvme0n2") && listed("nvme0n3"));
    let seen = core::mem::take(&mut fake.state.lock().seen);
    let asked = |seen: &Seen| seen.opcode() == admin_op::IDENTIFY && seen.bytes[40] > 1;
    assert!(!seen.iter().any(asked), "version 1.0 has two kinds");
}

#[test]
fn more_namespaces_than_a_list_has_room_for() {
    let _serial = start();
    let mut small = Namespace::new();
    small.bytes.truncate(4096);
    // Without a capacity but for the last ones, so that they are no disks.
    let mut none = small.clone();
    none.bytes.clear();
    let mut namespaces: Vec<_> = (1..=1023).map(|nsid| (nsid, none.clone())).collect();
    namespaces.push((1024, small.clone()));
    namespaces.push((1025, small));
    let _fake = controller(Layout {
        namespaces,
        ..Layout::default()
    });
    assert!(!listed("nvme0n1") && listed("nvme0n1024") && listed("nvme0n1025"));
}

#[test]
fn what_cannot_be_a_disk_is_left_out() {
    let _serial = start();
    let with = |change: fn(&mut Namespace)| {
        let mut ns = Namespace::new();
        change(&mut ns);
        ns
    };
    let _fake = controller(Layout {
        namespaces: vec![
            (1, with(|ns| ns.metadata = 8)),
            (2, with(|ns| ns.shift = 16)),
            (3, with(|ns| ns.shift = 0)),
            (4, with(|ns| ns.shift = 12)),
            (5, with(|ns| ns.read_only = true)),
        ],
        ..Layout::default()
    });
    for (name, there) in [(1, false), (2, false), (3, false), (4, true), (5, true)] {
        assert_eq!(listed(&format!("nvme0n{name}")), there, "namespace {name}");
    }
    let disk = disk("nvme0n4");
    assert_eq!(disk.logical_block_size(), 4096);
    let data = pattern(3 * BLOCK_SIZE);
    disk.write(7, data.clone()).unwrap();
    assert_eq!(disk.read(7, 3).unwrap(), data);
    let read_only = Disk::new(genhd::find("nvme0n5").unwrap().device);
    assert_eq!(read_only.write(0, data), Err(Errno::EROFS));
}

#[test]
fn the_controller_is_shut_down_when_unbound() {
    let _serial = start();
    let fake = controller(Layout::default());
    let kept = disk("nvme0n1");
    let inner = fake.0.clone();
    let queue = fake.state.lock().submissions[&1].address;
    assert!(device_read(queue, 64).is_some());
    drop(fake);
    assert!(!listed("nvme0n1"));
    assert_eq!(kept.read(0, 1).err(), Some(Errno::ENXIO));
    let state = inner.state.lock();
    assert_eq!(state.submissions.len(), 1, "only the admin queue is left");
    assert_eq!(state.csts >> 2 & 3, 2, "it was told to shut down");
    for address in [state.asq, state.acq, queue] {
        assert!(device_read(address, 64).is_none(), "a queue was not freed");
    }
    drop(state);

    // Bound again, as after a restart of the driver, it is reset first, and
    // its disk has the same name.
    pci::BUS.set_driver_override(&name(&inner.name()), None);
    pci::BUS.reprobe();
    assert!(listed("nvme0n1"));
    assert_eq!(inner.state.lock().resets, 1);
    drop(Bound(inner));
}

#[test]
fn the_controller_is_shut_down_when_the_machine_is() {
    let _serial = start();
    let fake = controller(Layout::default());
    let kept = disk("nvme0n1");
    pci::BUS.shutdown();
    {
        let state = fake.0.state.lock();
        assert_eq!(state.submissions.len(), 1, "only the admin queue is left");
        assert_eq!(state.csts >> 2 & 3, 2, "it was told to shut down");
    }
    // Still there, but of no more use.
    assert!(listed("nvme0n1"));
    assert!(kept.read(0, 1).is_err());
    // Once is enough, and unbinding does not begin again.
    fake.0.state.lock().csts = 0;
    pci::BUS.shutdown();
    let inner = fake.0.clone();
    drop(fake);
    assert_eq!(inner.state.lock().csts, 0);
    assert!(!listed("nvme0n1"));
}

#[test]
fn a_controller_that_is_gone_is_not_used() {
    let _serial = start();
    // The registers of a function that fell off the bus read as ones.
    let base = 0xdfff_0000usize;
    let mut bars = [None; 6];
    bars[0] = Some((base as u64, BAR_LEN as u64));
    pci::fake::add(pci::fake::Description {
        bus: 1,
        device: 0,
        function: 0,
        vendor: 1,
        device_id: 1,
        class: 0x01_0802,
        revision: 1,
        bars,
        msix: 2,
        msi: false,
        intx: false,
    });
    kernel::io::fake::add(base, BAR_LEN).set_model(Box::new(|_, _, _, _| Some(0xffff_ffff)));
    pci::BUS.populate();
    assert!(!listed("nvme0n1"));
}

#[test]
fn the_format_in_use_may_be_an_extended_one() {
    let mut data = vec![0; 4096];
    // Format 0x21: the upper bits of its number are apart from the lower.
    data[26] = 0x21;
    data[128 + 4 * 17 + 2] = 12;
    assert_eq!(IdNs::parse(&data).block_shift, 12);
}
