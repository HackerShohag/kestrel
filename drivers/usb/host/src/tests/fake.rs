// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A controller that is played here, behind a simulated PCI function. It
//! carries commands out when the doorbell is rung, as the xHCI specification
//! has it, unless a test wants it to misbehave.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Once};

use kernel::dma::fake::{device_read, device_write};
use kernel::sync::SpinLock;
use kernel::{irq, pci};

use super::ring::Reader;
use crate::ctrl::Ctrl;
use crate::regs::{command, command_ring, interrupter, ir, op, port, status};
use crate::trb::{Code, TRB_LEN, Trb, flag, kind};

/// The simulated functions are shared: one test at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// The controller the driver started last.
static STARTED: SpinLock<Option<Arc<Ctrl>>> = SpinLock::__new(None);

/// The driver has started `ctrl`.
pub fn started(ctrl: &Arc<Ctrl>) {
    *STARTED.lock() = Some(ctrl.clone());
}

const LEN: usize = 0x4000;
const OPERATIONAL: usize = 0x40;
const INTERRUPTER: usize = 0x1020;
const DOORBELLS: usize = 0x2000;
const LEGACY: usize = 0x20;
pub const SLOTS: u8 = 8;
pub const PORTS: u8 = 8;
/// The ports before this one are those of USB 2, the others SuperSpeed.
pub const FIRST_SUPER: u8 = 5;
const PORT_REGISTERS: usize = OPERATIONAL + op::PORTS;
/// The protocol capabilities, one after the other.
const PROTOCOLS: usize = 0x200;
/// The size of a context.
const CONTEXT: u64 = 32;

/// How a test wants its controller.
#[derive(Clone, Default)]
pub struct Quirks {
    /// Message signalled interrupts, or the pin if there are none.
    pub pin: bool,
    pub scratchpads: u32,
    /// The firmware has the controller; it gives it up if asked.
    pub firmware: bool,
    /// It does not.
    pub stubborn: bool,
    /// The controller never says that it halted.
    pub never_halts: bool,
    /// It has only larger pages.
    pub large_pages: bool,
    /// Both protocols claim the last port of USB 2.
    pub overlap: bool,
}

#[derive(Default)]
pub struct State {
    pub command: u32,
    pub status: u32,
    pub config: u32,
    pub notifications: u32,
    pub legacy: [u32; 2],
    crcr: u64,
    pub contexts: u64,
    pub iman: u32,
    pub imod: u32,
    erstsz: u32,
    erstba: u64,
    pub erdp: u64,
    ring: Option<Reader>,
    /// Where the next event goes, and the cycle bit it gets.
    event: usize,
    round: bool,
    /// The commands it was given.
    pub seen: Vec<Trb>,
    /// Slots in use.
    pub slots: Vec<u8>,
    /// The code for the next commands, instead of success.
    pub fail: Vec<Code>,
    /// Commands are not answered.
    pub mute: bool,
    /// One such command, which an abort ends.
    stuck: Option<u64>,
    /// An abort does not stop the ring.
    pub unstoppable: bool,
    /// The ring stops without an event about it.
    pub silent_stop: bool,
    /// The event about it comes a moment after the ring has stopped.
    pub slow_stop: bool,
    /// It has not come yet.
    stopping: bool,
    /// The command ends properly right when it is aborted.
    pub late: bool,
    pub resets: u32,
    pub interrupts: u32,
    /// The handler has not said that it is done (`EHB`): no more
    /// interrupts until then.
    busy: bool,
    /// Endpoints in use, by slot and identifier.
    endpoints: BTreeMap<(u8, u8), Endpoint>,
    /// Doorbells of slots that were rung.
    pub rung: Vec<(u8, u32)>,
    /// The port registers, and what is behind each port.
    pub ports: [u32; PORTS as usize],
    plugged: [Option<u8>; PORTS as usize],
    /// A reset of a port takes until [`Fake::finish_reset`].
    pub slow_reset: bool,
}

fn words(address: u64, count: usize) -> Vec<u32> {
    let bytes = device_read(address, count * 4).expect("memory of the driver");
    let word = |four: &[u8]| u32::from_le_bytes(four.try_into().unwrap());
    bytes.chunks(4).map(word).collect()
}

fn set_words(address: u64, words: &[u32]) {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    assert!(device_write(address, &bytes));
}

impl State {
    /// Where the context of slot `slot`'s device is.
    pub fn context(&self, slot: u8) -> u64 {
        let entry = words(self.contexts + u64::from(slot) * 8, 2);
        u64::from(entry[0]) | u64::from(entry[1]) << 32
    }

    /// Endpoint `endpoint` is as the input context at `input` has it.
    fn take_endpoint(&mut self, slot: u8, endpoint: u8, input: u64) {
        let context = self.context(slot) + u64::from(endpoint) * CONTEXT;
        let mut wanted = words(input + (u64::from(endpoint) + 1) * CONTEXT, 5);
        assert_eq!(wanted[0] & 7, 0, "the state is the controller's");
        wanted[0] |= 1;
        set_words(context, &wanted);
        let reader = Reader::new(u64::from(wanted[2]) | u64::from(wanted[3]) << 32);
        let opened = Endpoint { reader, context };
        self.endpoints.insert((slot, endpoint), opened);
    }

    fn drop_endpoints(&mut self, slot: u8, which: u32) {
        for endpoint in (1..32).filter(|endpoint| which & 1 << endpoint != 0) {
            if let Some(old) = self.endpoints.remove(&(slot, endpoint)) {
                old.set_state(0);
            }
        }
    }

    /// The commands about a device as a whole (section 4.6).
    fn device(&mut self, trb: &Trb) -> Code {
        const DEFAULT: u32 = 1;
        const ADDRESSED: u32 = 2;
        const CONFIGURED: u32 = 3;
        let slot = trb.slot();
        if !self.slots.contains(&slot) {
            return Code::SLOT_NOT_ENABLED;
        }
        let context = self.context(slot);
        if trb.kind() == kind::DISABLE_SLOT {
            self.drop_endpoints(slot, !0);
            self.slots.retain(|used| *used != slot);
            return Code::SUCCESS;
        }
        let mut device = words(context, 4);
        let state = device[3] >> 27;
        let input = trb.parameter;
        if trb.kind() == kind::RESET_DEVICE {
            if state < ADDRESSED {
                return Code::CONTEXT_STATE_ERROR;
            }
            self.drop_endpoints(slot, !0 << 2);
            device[3] = DEFAULT << 27;
            set_words(context, &device);
            return Code::SUCCESS;
        }
        let [dropped, added] = words(input, 2)[..] else {
            unreachable!()
        };
        let wanted = words(input + CONTEXT, 4);
        match trb.kind() {
            kind::ADDRESS_DEVICE => {
                assert_eq!((dropped, added), (0, 3));
                assert_eq!(wanted[0] >> 27, 1, "there is only the control endpoint");
                let assign = !trb.has(flag::NO_ADDRESS);
                if state > if assign { DEFAULT } else { 0 } {
                    return Code::CONTEXT_STATE_ERROR;
                }
                device = wanted;
                device[3] = match assign {
                    true => ADDRESSED << 27 | (u32::from(slot) + 0x10),
                    false => DEFAULT << 27,
                };
                self.take_endpoint(slot, 1, input);
            }
            kind::CONFIGURE_ENDPOINT => {
                assert_eq!((dropped & 3, added & 3), (0, 1));
                if state < ADDRESSED {
                    return Code::CONTEXT_STATE_ERROR;
                }
                self.drop_endpoints(slot, dropped);
                for endpoint in (2..32).filter(|endpoint| added & 1 << endpoint != 0) {
                    if self.endpoints.contains_key(&(slot, endpoint)) {
                        return Code::TRB_ERROR;
                    }
                    self.take_endpoint(slot, endpoint, input);
                }
                let of_slot = self.endpoints.keys().filter(|key| key.0 == slot);
                let last = of_slot.map(|key| key.1).max().unwrap();
                assert_eq!(wanted[0] >> 27, last.into(), "the last endpoint in use");
                let state = if last > 1 { CONFIGURED } else { ADDRESSED };
                device[..3].copy_from_slice(&wanted[..3]);
                device[3] = device[3] & 0xff | state << 27;
            }
            _ => {
                assert_eq!((dropped, added), (0, 1 << 1), "of the control endpoint");
                let now = context + CONTEXT;
                let mut endpoint = words(now, 5);
                let wanted = words(input + 2 * CONTEXT, 5);
                assert_eq!(wanted[0] & 7, 0, "the state is the controller's");
                endpoint[1] = endpoint[1] & 0xffff | wanted[1] & !0xffff;
                set_words(now, &endpoint);
            }
        }
        set_words(context, &device);
        Code::SUCCESS
    }
}

/// The controller's side of an endpoint.
struct Endpoint {
    reader: Reader,
    /// Where its context is.
    context: u64,
}

impl Endpoint {
    /// 1 running, 2 halted, 3 stopped, 4 error.
    fn state(&self) -> u8 {
        device_read(self.context, 1).unwrap()[0] & 7
    }

    fn set_state(&self, state: u8) {
        assert!(device_write(self.context, &[state]));
    }

    fn command(&mut self, trb: &Trb) -> Code {
        match (trb.kind(), self.state()) {
            (kind::RESET_ENDPOINT, 2) | (kind::STOP_ENDPOINT, 1) => self.set_state(3),
            (kind::SET_DEQUEUE, 3 | 4) => {
                self.reader = Reader::new(trb.parameter);
                self.set_state(3);
            }
            (kind::RESET_ENDPOINT | kind::STOP_ENDPOINT | kind::SET_DEQUEUE, _) => {
                return Code::CONTEXT_STATE_ERROR;
            }
            _ => {}
        }
        Code::SUCCESS
    }
}

pub struct Fake {
    slot: u8,
    quirks: Quirks,
    pub state: SpinLock<State>,
}

/// A controller that is bound to the driver until the test ends.
pub struct Bound {
    pub fake: Arc<Fake>,
    /// `None` if the driver did not take it.
    pub ctrl: Option<Arc<Ctrl>>,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Bound {
    pub fn ctrl(&self) -> &Arc<Ctrl> {
        self.ctrl.as_ref().expect("a controller that started")
    }

    pub fn unbind(&self) -> bool {
        pci::BUS.unbind(&self.fake.name())
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        self.unbind();
        // For good: the function stays on the bus.
        pci::BUS.set_driver_override(&self.fake.name(), Some("retired"));
    }
}

/// A controller, which the driver has probed.
pub fn controller(quirks: Quirks) -> Bound {
    static START: Once = Once::new();
    START.call_once(|| crate::pci::THIS_MODULE.init());
    let serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    static NEXT: SpinLock<u8> = SpinLock::__new(1);
    let slot = {
        let mut next = NEXT.lock();
        *next += 1;
        *next - 1
    };
    let base = 0xc000_0000 + (usize::from(slot) << 16);
    let mut bars = [None; 6];
    bars[0] = Some((base as u64, LEN as u64));
    pci::fake::add(pci::fake::Description {
        bus: 0,
        device: slot,
        function: 0,
        vendor: 0x1b36,
        device_id: 0x000d,
        class: 0x0c_0330,
        revision: 1,
        bars,
        msix: if quirks.pin { 0 } else { 16 },
        msi: false,
        intx: true,
    });
    let mut state = State {
        // The firmware left it running.
        command: command::RUN,
        round: true,
        ..State::default()
    };
    if quirks.firmware || quirks.stubborn {
        state.legacy = [1 | 1 << 16, 0xe000_e011];
    }
    let fake = Arc::new(Fake {
        slot,
        quirks,
        state: SpinLock::__new(state),
    });
    let model = fake.clone();
    kernel::io::fake::add(base, LEN).set_model(Box::new(move |_, offset, width, write| {
        assert_eq!(width, 4, "registers are read and written in dwords");
        let value = match write {
            Some(value) => {
                model.write(offset, value as u32);
                0
            }
            None => model.read(offset),
        };
        Some(value.into())
    }));
    *STARTED.lock() = None;
    pci::BUS.populate();
    let ctrl = STARTED.lock().take();
    Bound {
        fake,
        ctrl,
        _serial: serial,
    }
}

fn set_half(value: &mut u64, high: bool, half: u32) {
    let shift = if high { 32 } else { 0 };
    *value = *value & !(0xffff_ffff << shift) | u64::from(half) << shift;
}

impl Fake {
    fn name(&self) -> kernel::str::CString {
        let name = format!("0000:00:{:02x}.0", self.slot);
        kernel::str::CString::try_from_str(&name).unwrap()
    }

    fn read(&self, offset: usize) -> u32 {
        let state = self.state.lock();
        let firmware = self.quirks.firmware || self.quirks.stubborn;
        match offset {
            0x00 => 0x0100_0000 | OPERATIONAL as u32,
            0x04 => u32::from(PORTS) << 24 | 16 << 8 | u32::from(SLOTS),
            0x08 => self.quirks.scratchpads << 27,
            0x0c => 0,
            0x10 => 1 | (if firmware { LEGACY } else { PROTOCOLS } as u32 / 4) << 16,
            0x14 => DOORBELLS as u32,
            0x18 => INTERRUPTER as u32 - 0x20,
            LEGACY => state.legacy[0] | ((PROTOCOLS - LEGACY) as u32 / 4) << 8,
            _ if (PROTOCOLS..PROTOCOLS + 0x20).contains(&offset) => {
                let (super_speed, first) = match offset < PROTOCOLS + 0x10 {
                    true => (false, 1),
                    false => (true, FIRST_SUPER),
                };
                let next = if super_speed { 0 } else { 0x10 / 4 };
                match (offset % 0x10, super_speed) {
                    (0, false) => 0x0200_0002 | next << 8,
                    (0, true) => 0x0300_0002 | next << 8,
                    (8, true) if self.quirks.overlap => (u32::from(first) - 1) | 5 << 8,
                    (8, _) => u32::from(first) | 4 << 8,
                    _ => panic!("the driver reads {offset:#x}"),
                }
            }
            _ if (PORT_REGISTERS..PORT_REGISTERS + usize::from(PORTS) * 0x10).contains(&offset)
                && offset.is_multiple_of(0x10) =>
            {
                state.ports[(offset - PORT_REGISTERS) / 0x10]
            }
            0x24 => state.legacy[1],
            _ if offset == OPERATIONAL + op::COMMAND => state.command,
            _ if offset == OPERATIONAL + op::STATUS => {
                let halted = state.command & command::RUN == 0 && !self.quirks.never_halts;
                state.status | if halted { status::HALTED } else { 0 }
            }
            _ if offset == OPERATIONAL + op::PAGE_SIZE => 1 << u32::from(self.quirks.large_pages),
            _ if offset == OPERATIONAL + op::NOTIFICATIONS => state.notifications,
            // The address reads as 0.
            _ if offset == OPERATIONAL + op::COMMAND_RING => {
                let running = state.ring.is_some() && state.stuck.is_some();
                if running { command_ring::RUNNING } else { 0 }
            }
            _ if offset == OPERATIONAL + op::COMMAND_RING + 4 => 0,
            _ if offset == OPERATIONAL + op::CONFIG => state.config,
            _ if offset == INTERRUPTER + ir::MANAGEMENT => state.iman,
            _ if offset == INTERRUPTER + ir::MODERATION => state.imod,
            _ if offset == INTERRUPTER + ir::TABLE_SIZE => state.erstsz,
            _ => panic!("the driver reads {offset:#x}"),
        }
    }

    fn write(self: &Arc<Fake>, offset: usize, value: u32) {
        let mut state = self.state.lock();
        let halted = state.command & command::RUN == 0;
        match offset {
            LEGACY => {
                state.legacy[0] = value & !0xff00;
                if value & 1 << 24 != 0 && !self.quirks.stubborn {
                    state.legacy[0] &= !(1 << 16);
                }
            }
            0x24 => state.legacy[1] = value,
            _ if offset == OPERATIONAL + op::COMMAND => {
                state.command = value;
                if value & command::RESET != 0 {
                    assert!(halted, "reset while it runs");
                    let old = core::mem::take(&mut *state);
                    state.round = true;
                    state.legacy = old.legacy;
                    state.resets = old.resets + 1;
                }
            }
            _ if (PORT_REGISTERS..PORT_REGISTERS + usize::from(PORTS) * 0x10).contains(&offset)
                && offset.is_multiple_of(0x10) =>
            {
                let port = ((offset - PORT_REGISTERS) / 0x10) as u8 + 1;
                let slow = state.slow_reset;
                drop(state);
                self.write_port(port, value);
                if value & (port::RESET | port::WARM_RESET) != 0 && !slow {
                    self.finish_reset(port);
                }
            }
            _ if offset == OPERATIONAL + op::STATUS => state.status &= !value,
            _ if offset == OPERATIONAL + op::NOTIFICATIONS => state.notifications = value,
            _ if offset == OPERATIONAL + op::COMMAND_RING => {
                set_half(&mut state.crcr, false, value)
            }
            _ if offset == OPERATIONAL + op::COMMAND_RING + 4 => {
                set_half(&mut state.crcr, true, value);
                let register = state.crcr;
                if register & command_ring::ABORT != 0 {
                    drop(state);
                    self.abort();
                } else {
                    state.ring = Some(Reader::new(register));
                }
            }
            _ if offset == OPERATIONAL + op::CONTEXTS => {
                set_half(&mut state.contexts, false, value)
            }
            _ if offset == OPERATIONAL + op::CONTEXTS + 4 => {
                set_half(&mut state.contexts, true, value)
            }
            _ if offset == OPERATIONAL + op::CONFIG => state.config = value,
            _ if offset == INTERRUPTER + ir::MANAGEMENT => {
                // Pending is cleared by writing 1.
                let pending = state.iman & !value & interrupter::PENDING;
                state.iman = value & interrupter::ENABLE | pending;
            }
            _ if offset == INTERRUPTER + ir::MODERATION => state.imod = value,
            _ if offset == INTERRUPTER + ir::TABLE_SIZE => state.erstsz = value,
            _ if offset == INTERRUPTER + ir::TABLE => set_half(&mut state.erstba, false, value),
            _ if offset == INTERRUPTER + ir::TABLE + 4 => set_half(&mut state.erstba, true, value),
            _ if offset == INTERRUPTER + ir::DEQUEUE => {
                set_half(&mut state.erdp, false, value);
                // Cleared by writing 1.
                state.busy &= value & 1 << 3 == 0;
            }
            _ if offset == INTERRUPTER + ir::DEQUEUE + 4 => set_half(&mut state.erdp, true, value),
            DOORBELLS => {
                assert!(!halted && value == 0);
                drop(state);
                self.commands();
            }
            _ if offset > DOORBELLS && offset <= DOORBELLS + usize::from(SLOTS) * 4 => {
                let slot = ((offset - DOORBELLS) / 4) as u8;
                state.rung.push((slot, value));
                if let Some(endpoint) = state.endpoints.get(&(slot, value as u8)) {
                    assert!(matches!(endpoint.state(), 1 | 3), "it does not run");
                    endpoint.set_state(1);
                }
            }
            _ => panic!("the driver writes {value:#x} to {offset:#x}"),
        }
    }

    /// The doorbell of the command ring.
    fn commands(&self) {
        loop {
            let mut state = self.state.lock();
            assert!(state.stuck.is_none(), "one command at a time");
            assert!(!state.stopping, "the ring is still being stopped");
            let Some((address, trb, _)) = state.ring.as_mut().expect("a ring").next() else {
                return;
            };
            state.seen.push(trb);
            if state.mute {
                state.stuck = Some(address);
                return;
            }
            let mut slot = trb.slot();
            let code = match state.fail.pop() {
                Some(code) => code,
                None => {
                    if trb.kind() == kind::ENABLE_SLOT {
                        slot = (1..=SLOTS)
                            .find(|slot| !state.slots.contains(slot))
                            .unwrap();
                        state.slots.push(slot);
                    }
                    let key = (trb.slot(), trb.endpoint());
                    match state.endpoints.get_mut(&key) {
                        Some(endpoint) => endpoint.command(&trb),
                        None => match trb.kind() {
                            kind::DISABLE_SLOT
                            | kind::ADDRESS_DEVICE
                            | kind::CONFIGURE_ENDPOINT
                            | kind::EVALUATE_CONTEXT
                            | kind::RESET_DEVICE => state.device(&trb),
                            _ => Code::SUCCESS,
                        },
                    }
                }
            };
            drop(state);
            self.answer(address, code, slot);
        }
    }

    /// The driver writes to a port's register.
    fn write_port(&self, port: u8, value: u32) {
        let mut state = self.state.lock();
        let now = &mut state.ports[usize::from(port) - 1];
        *now &= !(value & port::CHANGES);
        if value & port::ENABLED != 0 {
            assert!(port < FIRST_SUPER, "it would not come back");
            *now &= !port::ENABLED;
        }
        *now = *now & !port::POWER | value & port::POWER;
        if value & (port::RESET | port::WARM_RESET) != 0 {
            let link = *now & port::LINK_MASK;
            let lost = matches!(link, port::LINK_INACTIVE | port::LINK_COMPLIANCE);
            let warm = value & port::WARM_RESET != 0;
            assert!(!lost || warm, "this reset does not help the link");
            *now = *now & !port::ENABLED | port::RESET;
        }
    }

    /// Port `port` has been reset.
    pub fn finish_reset(&self, port: u8) {
        let speed = self.state.lock().plugged[usize::from(port) - 1];
        self.set_port(port, |now| {
            let mut now = now & !(port::RESET | port::LINK_MASK | 0xf << 10);
            if let Some(speed) = speed {
                now |= port::ENABLED | u32::from(speed) << 10;
            }
            now | port::RESET_CHANGE
        });
    }

    pub fn is_running(&self) -> bool {
        self.state.lock().command & command::RUN != 0
    }

    /// Plug a device with speed `speed` into port `port`.
    pub fn plug(&self, port: u8, speed: u8) {
        self.state.lock().plugged[usize::from(port) - 1] = Some(speed);
        self.set_port(port, |now| {
            let now = now | port::POWER | port::CONNECT | port::CONNECT_CHANGE;
            match speed {
                // The link comes up by itself.
                4.. => now | port::ENABLED | u32::from(speed) << 10,
                // Which of the two faster ones it is, a reset tells.
                2 => now | port::LINK_POLLING | 2 << 10,
                _ => now | port::LINK_POLLING | 1 << 10,
            }
        });
    }

    pub fn unplug(&self, port: u8) {
        self.state.lock().plugged[usize::from(port) - 1] = None;
        self.set_port(port, |now| {
            now & !(port::CONNECT | port::ENABLED | 0xf << 10) | port::CONNECT_CHANGE
        });
    }

    /// Change a port. There is an event only if nothing was waiting to be
    /// acknowledged (section 4.19.2).
    pub fn set_port(&self, port: u8, change: impl FnOnce(u32) -> u32) {
        let mut state = self.state.lock();
        let now = &mut state.ports[usize::from(port) - 1];
        let old = core::mem::replace(now, change(*now));
        let news = old & port::CHANGES == 0 && *now & port::CHANGES != 0;
        drop(state);
        if news {
            let mut event = Trb::new(kind::PORT_STATUS);
            event.parameter = u64::from(port) << 24;
            event.status = 1 << 24;
            self.event(event);
        }
    }

    /// Endpoint `endpoint` of slot `slot` is in use from now on.
    pub fn open(&self, slot: u8, endpoint: u8, start: u64, context: u64) {
        let opened = Endpoint {
            reader: Reader::new(start),
            context,
        };
        opened.set_state(3);
        self.state.lock().endpoints.insert((slot, endpoint), opened);
    }

    /// The next TRB of a running endpoint, with its address.
    pub fn trb(&self, slot: u8, endpoint: u8) -> Option<(u64, Trb)> {
        let mut state = self.state.lock();
        let endpoint = state.endpoints.get_mut(&(slot, endpoint)).unwrap();
        assert_eq!(endpoint.state(), 1, "it does not run");
        loop {
            let (address, trb, _) = endpoint.reader.next()?;
            if trb.kind() != kind::NOOP {
                return Some((address, trb));
            }
        }
    }

    /// The TRB at `address` ended with `code`.
    pub fn transferred(&self, slot: u8, endpoint: u8, address: u64, code: Code, residue: u32) {
        let halts = match code {
            Code::STALL | Code::BABBLE | Code::TRANSACTION_ERROR | Code::SPLIT_ERROR => Some(2),
            Code::TRB_ERROR => Some(4),
            _ => None,
        };
        if let Some(halted) = halts {
            self.state.lock().endpoints[&(slot, endpoint)].set_state(halted);
        }
        let mut event = Trb::command(kind::TRANSFER_EVENT, slot, endpoint);
        event.parameter = address;
        event.status = u32::from(code.0) << 24 | residue;
        self.event(event);
    }

    fn answer(&self, address: u64, code: Code, slot: u8) {
        let mut event = Trb::command(kind::COMMAND_COMPLETION, slot, 0);
        event.parameter = address;
        event.status = u32::from(code.0) << 24;
        self.event(event);
    }

    fn abort(self: &Arc<Fake>) {
        let mut state = self.state.lock();
        if state.unstoppable {
            return;
        }
        let stuck = state.stuck.take().expect("a command under way");
        state.mute = false;
        let (silent, late) = (state.silent_stop, state.late);
        let slow = state.slow_stop;
        state.stopping = slow;
        drop(state);
        self.answer(stuck, if late { Code::SUCCESS } else { Code::ABORTED }, 0);
        if slow {
            let fake = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(core::time::Duration::from_millis(5));
                fake.state.lock().stopping = false;
                fake.answer(stuck, Code::RING_STOPPED, 0);
            });
        } else if !silent {
            self.answer(stuck, Code::RING_STOPPED, 0);
        }
    }

    /// Give the driver an event and interrupt it.
    pub fn event(&self, event: Trb) {
        self.post(event);
        self.interrupt();
    }

    /// Give the driver an event.
    pub fn post(&self, mut event: Trb) {
        let mut state = self.state.lock();
        assert_eq!(state.erstsz & 0xffff, 1);
        let table = device_read(state.erstba, 16).expect("the segment table");
        let word = |at: usize| u64::from_le_bytes(table[at..at + 8].try_into().unwrap());
        let (segment, size) = (word(0), word(8) as usize);
        let free = (state.erdp & !0xf).wrapping_sub(segment) as usize / TRB_LEN;
        assert!((state.event + 1) % size != free, "the event ring is full");
        event.control = event.control & !flag::CYCLE | u32::from(state.round);
        let at = segment + (state.event * TRB_LEN) as u64;
        assert!(device_write(at, &event.to_bytes()));
        state.event += 1;
        if state.event == size {
            state.event = 0;
            state.round = !state.round;
        }
        state.status |= status::INTERRUPT;
    }

    pub fn interrupt(&self) {
        {
            let mut state = self.state.lock();
            assert!(state.iman & interrupter::ENABLE != 0);
            assert!(!state.busy, "the driver has not finished the last one");
            state.busy = true;
            state.iman |= interrupter::PENDING;
            state.interrupts += 1;
        }
        // The first vector, or the pin.
        let irq = 0x1_0000 + (u32::from(self.slot) << 3) * 0x800;
        assert!(irq::fake::raise(irq), "nobody handles the interrupt");
    }
}
