// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A console over USB serial (CDC-ACM), for phones with no serial port.
//!
//! **A temporary debugging aid.** It lives in the core, against the rule
//! that drivers are safe crates, because the USB controller (a Synopsys
//! DWC3) moves data by DMA and the phones it is for have no IOMMU the
//! kernel drives: its DMA can only be trusted to code that only ever
//! points it at memory of its own. It goes once real drivers (an SMMU
//! driver and a USB stack in safe crates) exist, or once it has served its
//! purpose. It is deliberately small: one CDC-ACM function at high speed,
//! polled or woken by its interrupt. What the host types is kept for
//! [`read_input`], for the console's terminal.
//!
//! It takes over the controller as the boot loader left it: powered,
//! clocked, its PHY set up. The clocks are checked first, because on these
//! chips touching an unclocked block hangs the bus. The controller does
//! not snoop the CPU caches, so its memory (event buffer, transfer
//! descriptors, buffers) is mapped uncached and touched with volatile
//! accesses only.
//!
//! Everything the console prints since boot goes into a ring
//! ([`feed`]); [`poll`], called often by a kernel task, handles the
//! controller's events and sends what the ring holds once a host has
//! configured the device. On the host it is `/dev/ttyACM0`.

use crate::dma::IdentitySpace;
use crate::mm::{PAGE_SIZE, frame, kspace, phys_to_virt};
use crate::sync::SpinLock;

/// Global registers of the DWC3 core.
const GSNPSID: usize = 0xC120;
const GCTL: usize = 0xC110;
const GEVNTADRLO: usize = 0xC400;
const GEVNTADRHI: usize = 0xC404;
const GEVNTSIZ: usize = 0xC408;
const GEVNTCOUNT: usize = 0xC40C;
/// Device registers.
const DCFG: usize = 0xC700;
const DCTL: usize = 0xC704;
const DEVTEN: usize = 0xC708;
const DSTS: usize = 0xC70C;
const DALEPENA: usize = 0xC720;

const DCTL_RUN_STOP: u32 = 1 << 31;
const DCTL_CSFTRST: u32 = 1 << 30;
const DSTS_HALTED: u32 = 1 << 22;
const DCFG_LPM_CAPABLE: u32 = 1 << 22;
const GEVNTSIZ_INTMASK: u32 = 1 << 31;

/// Endpoint commands.
const DEPCMD_SETEPCONFIG: u32 = 1;
const DEPCMD_SETTRANSFRESOURCE: u32 = 2;
const DEPCMD_SETSTALL: u32 = 4;
const DEPCMD_STARTTRANSFER: u32 = 6;
const DEPCMD_ENDTRANSFER: u32 = 8;
const DEPCMD_DEPSTARTCFG: u32 = 9;
const DEPCMD_ACTIVE: u32 = 1 << 10;
/// With an end-transfer command: take the transfer's resources back now.
const DEPCMD_FORCE_REMOVE: u32 = 1 << 11;

/// Transfer descriptor control bits and types.
const TRB_HWO: u32 = 1 << 0;
const TRB_LST: u32 = 1 << 1;
const TRB_IOC: u32 = 1 << 11;
const TRB_ISP_IMI: u32 = 1 << 10;
const TRB_NORMAL: u32 = 1 << 4;
const TRB_SETUP: u32 = 2 << 4;
const TRB_STATUS2: u32 = 3 << 4;
const TRB_STATUS3: u32 = 4 << 4;
const TRB_DATA: u32 = 5 << 4;

/// Events.
const DEVICE_DISCONNECT: u32 = 0;
const DEVICE_RESET: u32 = 1;
const ENDPOINT_TRANSFER_COMPLETE: u32 = 1;
const ENDPOINT_TRANSFER_NOT_READY: u32 = 3;
const CONTROL_STATUS_PHASE: u32 = 2;

/// Qualcomm's glue: telling the controller a host's power is present.
const QSCRATCH_HS_PHY_CTRL: usize = 0x10;
const QSCRATCH_SS_PHY_CTRL: usize = 0x30;
const UTMI_OTG_VBUS_VALID: u32 = 1 << 20;
const SW_SESSVLD_SEL: u32 = 1 << 28;
const LANE0_PWR_PRESENT: u32 = 1 << 24;

/// The clock controller: the USB power domain and the clocks without
/// which the controller's registers hang the bus (sdm845 offsets, from
/// Linux's `gcc-sdm845.c`).
const GCC_USB30_PRIM_GDSC: usize = 0xF004;
const GCC_NEEDED: [usize; 3] = [0xF00C, 0x502C, 0x8201C];

/// The USB 2 PHY (QUSB2, version 2): its power-down register and the bits
/// Linux clears to power it up, and the status register with core-ready.
const PHY_PORT_POWERDOWN: usize = 0x210;
const PHY_DISABLE_BITS: u32 = 1 << 5 | 1 << 1 | 1 << 0;
const PHY_PLL_STATUS: usize = 0x1A0;
const PHY_CORE_READY: u32 = 1 << 0;

/// The stream identifier of the USB controller.
const USB_STREAM: u32 = 0x740;

/// What [`open_stream`] did.
#[derive(Clone, Copy, Debug)]
pub struct StreamSetup {
    /// The stream-matching entry used, and its stream-to-context register
    /// as read back.
    pub entry: u32,
    pub s2cr: u32,
    /// The context bank that stands in for bypass, when the firmware
    /// turns bypass into fault.
    pub bank: Option<u32>,
}

/// Let the USB controller's DMA through the SMMU untranslated, as Linux
/// does on these chips (`arm-smmu-qcom.c`): a stream-matching entry for
/// the stream, set to bypass; where the hypervisor turns a written bypass
/// into fault, a context bank with translation off instead. The boot
/// loader leaves unmatched streams faulting, and such a fault takes the
/// phone down. Only for when the core does not drive the SMMU (`nosmmu`):
/// otherwise [`init`] puts the controller in a space of its own.
pub fn open_stream() -> Result<StreamSetup, &'static str> {
    let (base, len) = device_tree_reg("arm,mmu-500").ok_or("no SMMU in the device tree")?;
    let smmu = map(base, len).ok_or("no address space")?;
    let (id0, id1) = (smmu.read(0x20), smmu.read(0x24));
    let (entries, banks) = (id0 & 0xFF, id1 & 0xFF);
    let page_shift = if id1 & 1 << 31 != 0 { 16 } else { 12 };
    let pages = 1usize << ((id1 >> 28 & 7) + 1);
    let smr = |index: u32| 0x800 + 4 * index as usize;
    let s2cr = |index: u32| 0xC00 + 4 * index as usize;
    let mut free = None;
    let bank = banks
        .checked_sub(1)
        .ok_or("the SMMU has no context banks")?;
    for index in 0..entries {
        let entry = smmu.read(smr(index));
        if entry & 1 << 31 == 0 {
            free.get_or_insert(index);
            continue;
        }
        let (id, mask) = (entry & 0xFFFF, entry >> 16 & 0x7FFF);
        if (USB_STREAM ^ id) & !mask & 0xFFFF == 0 {
            return Err("the USB stream is mapped already");
        }
        let target = smmu.read(s2cr(index));
        if target >> 16 & 3 == 0 && target & 0xFF == bank {
            return Err("the last context bank is in use");
        }
    }
    let index = free.ok_or("no free stream-matching entry")?;
    smmu.write(s2cr(index), 1 << 16);
    let mut back = smmu.read(s2cr(index));
    let mut emulated = None;
    if back >> 16 & 3 != 1 {
        // Stage 1 with stage 2 bypassed, and stage 1 switched off.
        smmu.write((1 << page_shift) + 4 * bank as usize, 1 << 16);
        let context = (pages + bank as usize) << page_shift;
        if context + 4 > len {
            return Err("the context bank is outside the SMMU's registers");
        }
        smmu.write(context, 0);
        smmu.write(s2cr(index), bank);
        back = smmu.read(s2cr(index));
        emulated = Some(bank);
    }
    smmu.write(smr(index), 1 << 31 | USB_STREAM);
    Ok(StreamSetup {
        entry: index,
        s2cr: back,
        bank: emulated,
    })
}

/// Physical endpoints: number times two, plus one for IN.
const EP0_OUT: usize = 0;
const EP0_IN: usize = 1;
const NOTIFY_IN: usize = 5;
const DATA_OUT: usize = 2;
const DATA_IN: usize = 3;
const BULK_PACKET: u32 = 512;

/// The layout of the DMA page: event buffer elsewhere, this page holds the
/// three descriptors, the control buffer and the receive buffer.
const TRB_EP0: usize = 0x000;
const TRB_DATA_IN: usize = 0x040;
const TRB_DATA_OUT: usize = 0x080;
const CONTROL_BUFFER: usize = 0x100;
const CONTROL_BUFFER_LEN: usize = 0x200;
/// One packet: an OUT transfer's length is a whole number of packets.
const RECEIVE_BUFFER: usize = 0x400;
const EVENT_BUFFER_LEN: usize = PAGE_SIZE;
/// The buffer bulk transfers go out of.
const OUT_PAGES: usize = 4;
const OUT_LEN: usize = OUT_PAGES * PAGE_SIZE;

/// What the console has printed and the host has not been sent yet.
const RING_LEN: usize = 64 * 1024;

struct Ring {
    bytes: [u8; RING_LEN],
    /// Total written and total taken; the difference is what it holds.
    written: usize,
    taken: usize,
}

static RING: SpinLock<Ring> = SpinLock::new(Ring {
    bytes: [0; RING_LEN],
    written: 0,
    taken: 0,
});

/// What the host typed and the console has not read yet. When it is full,
/// what comes is dropped.
const INPUT_LEN: usize = 4096;

struct Input {
    bytes: [u8; INPUT_LEN],
    written: usize,
    taken: usize,
}

static INPUT: SpinLock<Input> = SpinLock::new(Input {
    bytes: [0; INPUT_LEN],
    written: 0,
    taken: 0,
});

/// Copy what the host typed into `buffer`, without waiting; how many
/// bytes. More may have come after each [`poll`].
pub fn read_input(buffer: &mut [u8]) -> usize {
    let mut input = INPUT.lock();
    let count = (input.written - input.taken).min(buffer.len());
    for (index, slot) in buffer[..count].iter_mut().enumerate() {
        *slot = input.bytes[(input.taken + index) % INPUT_LEN];
    }
    input.taken += count;
    count
}

/// Keep `bytes` for the host, and start sending them if the controller is
/// free. When the ring is full the oldest output is dropped. Called by the
/// console with its lock held.
pub(crate) fn feed(bytes: &[u8]) {
    {
        let mut ring = RING.lock();
        for &byte in bytes {
            let at = ring.written % RING_LEN;
            ring.bytes[at] = byte;
            ring.written += 1;
        }
        if ring.written - ring.taken > RING_LEN {
            ring.taken = ring.written - RING_LEN;
        }
    }
    // The task that handles the controller only wakes for its interrupts,
    // so the writer starts the transfer: never waiting for the device, which
    // that task may hold. A transfer in flight sends the rest when it
    // completes.
    if let Some(mut device) = DEVICE.try_lock()
        && let Some(device) = device.as_mut()
    {
        device.send();
    }
}

/// Feed from the panic path, which must not wait: skipped if the ring is
/// busy.
pub(crate) fn feed_emergency(bytes: &[u8]) {
    if let Some(mut ring) = RING.try_lock() {
        for &byte in bytes {
            let at = ring.written % RING_LEN;
            ring.bytes[at] = byte;
            ring.written += 1;
        }
        if ring.written - ring.taken > RING_LEN {
            ring.taken = ring.written - RING_LEN;
        }
    }
}

/// Uncached memory the controller reads and writes.
#[derive(Clone, Copy)]
struct Dma {
    vaddr: usize,
    paddr: usize,
}

impl Dma {
    /// Allocate `pages` zeroed pages, write the zeros out of the caches,
    /// and map them uncached, for the controller too if an IOMMU sees it
    /// (`space`, where its addresses are physical ones). The frames are
    /// never freed.
    fn new(pages: usize, space: Option<&IdentitySpace>) -> Option<Dma> {
        let order = pages.next_power_of_two().trailing_zeros() as usize;
        let paddr = frame::alloc_zeroed(order)?;
        crate::arch::clean_invalidate_data_cache(phys_to_virt(paddr), PAGE_SIZE << order);
        if let Some(space) = space
            && !space.map(paddr, pages * PAGE_SIZE, true)
        {
            return None;
        }
        let vaddr = kspace::map_device(paddr, pages * PAGE_SIZE)?;
        Some(Dma { vaddr, paddr })
    }

    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: the offset is inside this mapping (callers use the fixed
        // layout above) and aligned; the memory belongs to this console
        // alone.
        unsafe { ((self.vaddr + offset) as *const u32).read_volatile() }
    }

    fn write32(&self, offset: usize, value: u32) {
        // SAFETY: as in `read32`.
        unsafe { ((self.vaddr + offset) as *mut u32).write_volatile(value) }
    }

    fn read8(&self, offset: usize) -> u8 {
        // SAFETY: as in `read32`, for one byte.
        unsafe { ((self.vaddr + offset) as *const u8).read_volatile() }
    }

    fn write8(&self, offset: usize, value: u8) {
        // SAFETY: as in `read32`, for one byte.
        unsafe { ((self.vaddr + offset) as *mut u8).write_volatile(value) }
    }
}

/// Registers mapped as device memory.
#[derive(Clone, Copy)]
struct Registers(usize);

impl Registers {
    fn read(&self, offset: usize) -> u32 {
        // SAFETY: the offset is one of the block's registers, inside the
        // range mapped and reserved for it; its clocks were checked.
        unsafe { ((self.0 + offset) as *const u32).read_volatile() }
    }

    fn write(&self, offset: usize, value: u32) {
        // SAFETY: as in `read`. What the writes make the controller do with
        // memory is confined to this module's own DMA pages.
        unsafe { ((self.0 + offset) as *mut u32).write_volatile(value) }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Control {
    /// Waiting for a setup packet.
    Setup,
    /// A data stage in this direction is running.
    DataIn,
    DataOut,
    /// Waiting for the host to start the status stage.
    Status {
        three_stage: bool,
    },
    /// The status stage is running.
    Finishing,
}

struct Device {
    core: Registers,
    page: Dma,
    events: Dma,
    out: Dma,
    event_offset: usize,
    control: Control,
    configured: bool,
    sending: bool,
    /// The bytes of the transfer in flight, to take from the ring when it
    /// completes.
    in_flight: usize,
    /// The running transfer of each endpoint, by its resource index: what
    /// ending it names.
    resources: [Option<u32>; 6],
    /// Events handled so far.
    seen: u64,
    /// The device descriptor, which names the serial number if there is
    /// one.
    descriptor: [u8; 18],
    /// The manufacturer, product and serial number, string descriptors
    /// 1 to 3.
    strings: [StringDescriptor; 3],
}

static DEVICE: SpinLock<Option<Device>> = SpinLock::new(None);

/// Wait for a register to say something, a bounded number of times.
fn wait(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..10_000_000 {
        if done() {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

fn device_tree_reg(compatible: &str) -> Option<(usize, usize)> {
    let tree = crate::boot::device_tree()?;
    let node = tree.compatible(compatible)?;
    let (address, len) = node.reg().next()?;
    Some((address as usize, len as usize))
}

fn map(address: usize, len: usize) -> Option<Registers> {
    let start = address & !(PAGE_SIZE - 1);
    let end = (address + len).next_multiple_of(PAGE_SIZE);
    crate::io::reserve(start, end, false);
    let base = kspace::map_device(start, end - start)?;
    Some(Registers(base + (address - start)))
}

/// The strings the device tells the host: string descriptors 1 to 3.
pub struct Names<'a> {
    pub manufacturer: &'a str,
    /// None (or empty): the device names no product.
    pub product: Option<&'a str>,
    /// None (or empty): the device has no serial number.
    pub serial: Option<&'a str>,
}

/// Take over the controller, if the machine has one, clocked, in the
/// device tree, and tell hosts `names`. Returns what happened, for the
/// log.
pub fn init(names: &Names) -> Result<(), &'static str> {
    let (gcc, gcc_len) = device_tree_reg("qcom,gcc-sdm845").ok_or("no clock controller")?;
    let (core, core_len) = device_tree_reg("snps,dwc3").ok_or("no DWC3 controller")?;
    let (glue, glue_len) = device_tree_reg("qcom,dwc3").ok_or("no Qualcomm glue")?;
    let (phy, phy_len) = device_tree_reg("qcom,sdm845-qusb2-phy").ok_or("no USB 2 PHY")?;
    // The clock controller is only read; the probe of the clocks maps it
    // without reserving it.
    let start = gcc & !(PAGE_SIZE - 1);
    let clocks = Registers(
        kspace::map_device(start, (gcc + gcc_len).next_multiple_of(PAGE_SIZE) - start)
            .ok_or("no address space")?
            + (gcc - start),
    );
    let powered = clocks.read(GCC_USB30_PRIM_GDSC) & 1 << 31 != 0;
    let clocked = GCC_NEEDED
        .iter()
        .all(|&offset| clocks.read(offset) & 1 << 31 == 0);
    if !powered || !clocked {
        return Err("the boot loader left the USB controller without power or clocks");
    }
    // The PHY's register interface runs on this clock.
    if clocks.read(0x6A004) & 1 << 31 != 0 {
        return Err("the USB PHY's register clock is off");
    }
    let core = map(core, core_len).ok_or("no address space")?;
    let glue = map(glue, glue_len).ok_or("no address space")?;
    let phy = map(phy, phy_len).ok_or("no address space")?;
    // The boot loader leaves the PHY powered down: power it up as Linux
    // does, trusting its tuning and supplies to be still in place.
    let powerdown = phy.read(PHY_PORT_POWERDOWN);
    if powerdown & PHY_DISABLE_BITS != 0 {
        phy.write(PHY_PORT_POWERDOWN, powerdown & !PHY_DISABLE_BITS);
        if !wait(|| phy.read(PHY_PLL_STATUS) & PHY_CORE_READY != 0) {
            return Err("the USB PHY does not come up");
        }
    }
    if core.read(GSNPSID) >> 16 != 0x5533 {
        return Err("not a DWC3 core");
    }
    // Behind the SMMU the controller reaches its buffers, and nothing
    // else, at their physical addresses. The space stays for good.
    let tree = crate::boot::device_tree().ok_or("no device tree")?;
    let node = tree.compatible("snps,dwc3").ok_or("no DWC3 controller")?;
    let space = IdentitySpace::for_node(&node).map_err(|_| "no DMA space for the controller")?;
    let page = Dma::new(1, space.as_ref()).ok_or("no memory")?;
    let events = Dma::new(1, space.as_ref()).ok_or("no memory")?;
    let out = Dma::new(OUT_PAGES, space.as_ref()).ok_or("no memory")?;
    if let Some(space) = space {
        if !space.attach() {
            return Err("the SMMU does not take the controller's streams");
        }
        core::mem::forget(space);
    }

    // The host's power is there, whatever the PHY reports.
    glue.write(
        QSCRATCH_HS_PHY_CTRL,
        glue.read(QSCRATCH_HS_PHY_CTRL) | UTMI_OTG_VBUS_VALID | SW_SESSVLD_SEL,
    );
    glue.write(
        QSCRATCH_SS_PHY_CTRL,
        glue.read(QSCRATCH_SS_PHY_CTRL) | LANE0_PWR_PRESENT,
    );

    // Stop and reset the device side; it forgets the boot loader's event
    // buffer, address and endpoints.
    core.write(DCTL, core.read(DCTL) & !DCTL_RUN_STOP);
    if !wait(|| core.read(DSTS) & DSTS_HALTED != 0) {
        return Err("the controller does not halt");
    }
    core.write(DCTL, DCTL_CSFTRST);
    if !wait(|| core.read(DCTL) & DCTL_CSFTRST == 0) {
        return Err("the controller does not finish its reset");
    }
    // Device mode.
    core.write(GCTL, core.read(GCTL) & !(3 << 12) | 2 << 12);

    core.write(GEVNTADRLO, events.paddr as u32);
    core.write(GEVNTADRHI, (events.paddr >> 32) as u32);
    // Polled: the interrupt stays masked.
    core.write(GEVNTSIZ, GEVNTSIZ_INTMASK | EVENT_BUFFER_LEN as u32);
    core.write(GEVNTCOUNT, core.read(GEVNTCOUNT));
    // High speed, address 0, no link power management.
    core.write(DCFG, core.read(DCFG) & !(7 | 0x7F << 3 | DCFG_LPM_CAPABLE));
    // Disconnect, reset, connection done.
    core.write(DEVTEN, 0b111);

    let mut device = Device {
        core,
        page,
        events,
        out,
        event_offset: 0,
        control: Control::Setup,
        configured: false,
        sending: false,
        in_flight: 0,
        resources: [None; 6],
        seen: 0,
        descriptor: DEVICE_DESCRIPTOR,
        strings: [
            StringDescriptor::new(names.manufacturer),
            StringDescriptor::new(names.product.unwrap_or("")),
            StringDescriptor::new(names.serial.unwrap_or("")),
        ],
    };
    // A string that is not there is named by no index in the device
    // descriptor, and hosts show none.
    let given = [Some(names.manufacturer), names.product, names.serial];
    for (index, text) in given.iter().enumerate() {
        if text.is_none_or(str::is_empty) {
            device.descriptor[14 + index] = 0;
        }
    }
    device.command(EP0_OUT, DEPCMD_DEPSTARTCFG, [0, 0, 0], 0)?;
    device.enable(EP0_OUT, 0, 64, 0)?;
    device.enable(EP0_IN, 0, 64, 0)?;
    device.start_setup()?;
    core.write(
        DCTL,
        core.read(DCTL) & !(DCTL_CSFTRST | 0xF << 1 | 0xF << 5) | DCTL_RUN_STOP,
    );
    if !wait(|| core.read(DSTS) & DSTS_HALTED == 0) {
        return Err("the controller does not start");
    }
    *DEVICE.lock() = Some(device);
    Ok(())
}

/// Handle what happened since the last call, and send what the ring holds.
/// Returns whether anything is going on (events came, text is waiting or
/// on its way), for a caller that polls: often then, seldom otherwise. A
/// caller that waits on the controller's interrupt needs no timer at all.
pub fn poll() -> bool {
    let mut device = DEVICE.lock();
    let Some(device) = device.as_mut() else {
        return false;
    };
    let seen = device.seen;
    device.events();
    device.send();
    let waiting = {
        let ring = RING.lock();
        ring.written != ring.taken
    };
    device.seen != seen || device.sending || (waiting && device.configured)
}

/// The controller's interrupt line, as the device tree gives it: shared
/// peripheral interrupt number and whether it is level-triggered.
pub fn interrupt() -> Option<(u32, bool)> {
    let tree = crate::boot::device_tree()?;
    let node = tree.compatible("snps,dwc3")?;
    let mut cells = node.cells("interrupts");
    let (kind, number, flags) = (cells.next()?, cells.next()?, cells.next()?);
    // Only shared peripheral interrupts (type 0).
    (kind == 0).then_some((number, flags & 0xC != 0))
}

/// Let the controller raise its interrupt when it writes events, for a
/// caller that waits on the line instead of polling.
pub fn unmask_interrupt() {
    if let Some(device) = DEVICE.lock().as_ref() {
        let size = device.core.read(GEVNTSIZ);
        device.core.write(GEVNTSIZ, size & !GEVNTSIZ_INTMASK);
    }
}

/// Whether a host has configured the device: someone is listening.
pub fn connected() -> bool {
    DEVICE
        .lock()
        .as_ref()
        .is_some_and(|device| device.configured)
}

impl Device {
    /// Run endpoint command `command` on physical endpoint `endpoint`.
    fn command(
        &mut self,
        endpoint: usize,
        command: u32,
        parameters: [u32; 3],
        high: u32,
    ) -> Result<u32, &'static str> {
        let base = 0xC800 + endpoint * 0x10;
        let core = self.core;
        core.write(base + 0x08, parameters[0]);
        core.write(base + 0x04, parameters[1]);
        core.write(base, parameters[2]);
        core.write(base + 0x0C, command | DEPCMD_ACTIVE | high << 16);
        if !wait(|| core.read(base + 0x0C) & DEPCMD_ACTIVE == 0) {
            return Err("an endpoint command did not finish");
        }
        let result = core.read(base + 0x0C);
        if result >> 12 & 0xF != 0 {
            return Err("an endpoint command failed");
        }
        Ok(result)
    }

    /// Configure physical endpoint `endpoint` of `kind` (0 control, 2
    /// bulk, 3 interrupt) and enable it.
    fn enable(
        &mut self,
        endpoint: usize,
        kind: u32,
        packet: u32,
        interval: u32,
    ) -> Result<(), &'static str> {
        let fifo = if endpoint & 1 == 1 {
            (endpoint as u32 >> 1) << 17
        } else {
            0
        };
        let p0 = kind << 1 | packet << 3 | fifo;
        // Transfer-complete events, and not-ready events on the control
        // endpoint only, where they start status stages: on a bulk
        // endpoint the host's every request for data the console has not
        // queued would be one, and would keep it polling.
        let not_ready = if kind == 0 { 1 << 10 } else { 0 };
        let p1 =
            1 << 8 | not_ready | (endpoint as u32) << 25 | interval.saturating_sub(1).min(13) << 16;
        self.command(endpoint, DEPCMD_SETEPCONFIG, [p0, p1, 0], 0)?;
        self.command(endpoint, DEPCMD_SETTRANSFRESOURCE, [1, 0, 0], 0)?;
        let enabled = self.core.read(DALEPENA);
        self.core.write(DALEPENA, enabled | 1 << endpoint);
        Ok(())
    }

    /// Write a transfer descriptor at `offset` of the DMA page and start
    /// it on `endpoint`.
    fn transfer(
        &mut self,
        endpoint: usize,
        offset: usize,
        buffer: usize,
        len: usize,
        control: u32,
    ) -> Result<(), &'static str> {
        let page = self.page;
        page.write32(offset, buffer as u32);
        page.write32(offset + 4, (buffer >> 32) as u32);
        page.write32(offset + 8, len as u32);
        page.write32(offset + 12, control | TRB_LST | TRB_IOC | TRB_HWO);
        let trb = page.paddr + offset;
        let result = self.command(
            endpoint,
            DEPCMD_STARTTRANSFER,
            [(trb >> 32) as u32, trb as u32, 0],
            0,
        )?;
        self.resources[endpoint] = Some(result >> 16 & 0x7F);
        Ok(())
    }

    /// End the transfer running on `endpoint`, if there is one.
    fn end(&mut self, endpoint: usize) {
        if let Some(resource) = self.resources[endpoint].take() {
            let _ = self.command(
                endpoint,
                DEPCMD_ENDTRANSFER | DEPCMD_FORCE_REMOVE,
                [0, 0, 0],
                resource,
            );
        }
    }

    fn start_setup(&mut self) -> Result<(), &'static str> {
        self.control = Control::Setup;
        let buffer = self.page.paddr + CONTROL_BUFFER;
        self.transfer(EP0_OUT, TRB_EP0, buffer, 8, TRB_SETUP | TRB_ISP_IMI)
    }

    fn stall(&mut self) {
        let _ = self.command(EP0_OUT, DEPCMD_SETSTALL, [0, 0, 0], 0);
        let _ = self.start_setup();
    }

    fn events(&mut self) {
        let count = self.core.read(GEVNTCOUNT) as usize & 0xFFFC;
        let mut done = 0;
        while done < count {
            let event = self.events.read32(self.event_offset);
            self.event_offset = (self.event_offset + 4) % EVENT_BUFFER_LEN;
            done += 4;
            self.seen += 1;
            if event & 1 == 1 {
                self.device_event(event >> 8 & 0xF);
            } else {
                let endpoint = (event >> 1 & 0x1F) as usize;
                self.endpoint_event(endpoint, event >> 6 & 0xF, event >> 12 & 0xF);
            }
        }
        if count > 0 {
            self.core.write(GEVNTCOUNT, count as u32);
        }
    }

    fn device_event(&mut self, kind: u32) {
        if kind == DEVICE_DISCONNECT || kind == DEVICE_RESET {
            self.end(DATA_IN);
            self.end(DATA_OUT);
            // A control transfer cut short starts over with a setup stage;
            // the setup stage itself is still waiting.
            if self.control != Control::Setup {
                self.end(EP0_OUT);
                self.end(EP0_IN);
                let _ = self.start_setup();
            }
            self.configured = false;
            self.sending = false;
            self.in_flight = 0;
            let core = self.core;
            core.write(DCFG, core.read(DCFG) & !(0x7F << 3));
            core.write(DALEPENA, 0b11);
        }
        // Connection done needs nothing: the speed is high speed, as set.
    }

    fn endpoint_event(&mut self, endpoint: usize, kind: u32, status: u32) {
        if kind == ENDPOINT_TRANSFER_COMPLETE {
            self.resources[endpoint] = None;
        }
        match (endpoint, kind, self.control) {
            (EP0_OUT, ENDPOINT_TRANSFER_COMPLETE, Control::Setup) => self.setup(),
            (EP0_IN, ENDPOINT_TRANSFER_COMPLETE, Control::DataIn)
            | (EP0_OUT, ENDPOINT_TRANSFER_COMPLETE, Control::DataOut) => {
                self.control = Control::Status { three_stage: true };
            }
            (EP0_OUT | EP0_IN, ENDPOINT_TRANSFER_NOT_READY, Control::Status { three_stage })
                if status & 3 == CONTROL_STATUS_PHASE =>
            {
                self.control = Control::Finishing;
                let kind = if three_stage {
                    TRB_STATUS3
                } else {
                    TRB_STATUS2
                };
                let buffer = self.page.paddr + CONTROL_BUFFER;
                if self.transfer(endpoint, TRB_EP0, buffer, 0, kind).is_err() {
                    self.stall();
                }
            }
            (EP0_OUT | EP0_IN, ENDPOINT_TRANSFER_COMPLETE, Control::Finishing) => {
                let _ = self.start_setup();
            }
            (DATA_OUT, ENDPOINT_TRANSFER_COMPLETE, _) => {
                // The descriptor's size is what the transfer did not fill.
                let left = self.page.read32(TRB_DATA_OUT + 8) as usize & 0xFF_FFFF;
                let count = (BULK_PACKET as usize).saturating_sub(left);
                {
                    let mut input = INPUT.lock();
                    for index in 0..count {
                        if input.written - input.taken == INPUT_LEN {
                            break;
                        }
                        let at = input.written % INPUT_LEN;
                        input.bytes[at] = self.page.read8(RECEIVE_BUFFER + index);
                        input.written += 1;
                    }
                }
                if self.configured {
                    let _ = self.receive();
                }
            }
            (DATA_IN, ENDPOINT_TRANSFER_COMPLETE, _) => {
                let mut ring = RING.lock();
                ring.taken = (ring.taken + self.in_flight).min(ring.written);
                self.in_flight = 0;
                self.sending = false;
            }
            _ => {}
        }
    }

    /// Answer the setup packet in the control buffer.
    fn setup(&mut self) {
        let page = self.page;
        let byte = |index: usize| page.read8(CONTROL_BUFFER + index);
        let (kind, request) = (byte(0), byte(1));
        let value = u16::from(byte(2)) | u16::from(byte(3)) << 8;
        let length = usize::from(byte(6)) | usize::from(byte(7)) << 8;
        let reply: Option<&[u8]> = match (kind, request) {
            // GET_STATUS: self-powered, nothing else.
            (0x80, 0x00) => Some(&[1, 0]),
            (0x81 | 0x82, 0x00) => Some(&[0, 0]),
            // GET_DESCRIPTOR.
            (0x80, 0x06) => match (value >> 8, value & 0xFF) {
                (1, _) => Some(&self.descriptor),
                (2, _) => Some(&CONFIGURATION),
                (3, 0) => Some(&[4, 3, 0x09, 0x04]),
                (3, index @ 1..=3) => Some(self.strings[usize::from(index) - 1].as_bytes()),
                _ => None,
            },
            // GET_CONFIGURATION.
            (0x80, 0x08) => Some(if self.configured { &[1] } else { &[0] }),
            // GET_LINE_CODING: 115200 8N1, whatever was set.
            (0xA1, 0x21) => Some(&[0x00, 0xC2, 0x01, 0x00, 0, 0, 8]),
            _ => None,
        };
        if let Some(reply) = reply {
            let len = reply.len().min(length).min(CONTROL_BUFFER_LEN);
            for (index, &byte) in reply[..len].iter().enumerate() {
                page.write8(CONTROL_BUFFER + index, byte);
            }
            self.control = Control::DataIn;
            if self
                .transfer(EP0_IN, TRB_EP0, page.paddr + CONTROL_BUFFER, len, TRB_DATA)
                .is_err()
            {
                self.stall();
            }
            return;
        }
        let accepted = match (kind, request) {
            // SET_ADDRESS: takes effect now, the status stage follows.
            (0x00, 0x05) => {
                let core = self.core;
                core.write(
                    DCFG,
                    core.read(DCFG) & !(0x7F << 3) | u32::from(value & 0x7F) << 3,
                );
                true
            }
            // SET_CONFIGURATION.
            (0x00, 0x09) => self.configure(value == 1).is_ok(),
            // SET_FEATURE, CLEAR_FEATURE, SET_INTERFACE: nothing to do.
            (0x00..=0x02, 0x01 | 0x03) | (0x01, 0x0B) => true,
            // SET_LINE_CODING: its seven bytes come in a data stage.
            (0x21, 0x20) => {
                self.control = Control::DataOut;
                // OUT transfers are whole packets.
                if self
                    .transfer(EP0_OUT, TRB_EP0, page.paddr + CONTROL_BUFFER, 64, TRB_DATA)
                    .is_err()
                {
                    self.stall();
                }
                return;
            }
            // SET_CONTROL_LINE_STATE, SEND_BREAK.
            (0x21, 0x22 | 0x23) => true,
            _ => false,
        };
        if accepted && length == 0 {
            self.control = Control::Status { three_stage: false };
        } else {
            self.stall();
        }
    }

    /// Set up the function's endpoints (or take them away).
    fn configure(&mut self, on: bool) -> Result<(), &'static str> {
        if !on {
            self.configured = false;
            self.core.write(DALEPENA, 0b11);
            return Ok(());
        }
        // Transfer resources for every endpoint after the control one.
        self.command(EP0_OUT, DEPCMD_DEPSTARTCFG, [0, 0, 0], 2)?;
        self.enable(NOTIFY_IN, 3, 16, 9)?;
        self.enable(DATA_OUT, 2, BULK_PACKET, 0)?;
        self.enable(DATA_IN, 2, BULK_PACKET, 0)?;
        self.configured = true;
        self.sending = false;
        self.receive()
    }

    /// Wait for one packet from the host, ending early on a short one.
    fn receive(&mut self) -> Result<(), &'static str> {
        let buffer = self.page.paddr + RECEIVE_BUFFER;
        self.transfer(
            DATA_OUT,
            TRB_DATA_OUT,
            buffer,
            BULK_PACKET as usize,
            TRB_NORMAL | TRB_ISP_IMI,
        )
    }

    /// Start sending what the ring holds, if nothing is in flight.
    fn send(&mut self) {
        if !self.configured || self.sending {
            return;
        }
        let ring = RING.lock();
        let mut len = (ring.written - ring.taken).min(OUT_LEN);
        // A transfer that ends on a whole packet would leave the host
        // waiting for more: keep the last byte for the next one.
        if len > 1 && len.is_multiple_of(BULK_PACKET as usize) {
            len -= 1;
        }
        if len == 0 {
            return;
        }
        for index in 0..len {
            let byte = ring.bytes[(ring.taken + index) % RING_LEN];
            self.out.write8(index, byte);
        }
        drop(ring);
        let buffer = self.out.paddr;
        if self
            .transfer(DATA_IN, TRB_DATA_IN, buffer, len, TRB_NORMAL)
            .is_ok()
        {
            self.sending = true;
            self.in_flight = len;
        }
    }
}

/// The longest string a descriptor carries, in bytes of UTF-8: Linux's
/// `USB_MAX_STRING_LEN`.
const MAX_STRING: usize = 126;

/// A string descriptor, made at boot.
struct StringDescriptor {
    bytes: [u8; 2 + 2 * MAX_STRING],
}

impl StringDescriptor {
    /// `text` in UTF-16, cut after [`MAX_STRING`] bytes of UTF-8 as Linux's
    /// `usb_gadget_get_string` cuts it (here at a character boundary).
    fn new(text: &str) -> Self {
        let mut bytes = [0u8; 2 + 2 * MAX_STRING];
        let mut len = 2;
        let mut taken = 0;
        for character in text.chars() {
            taken += character.len_utf8();
            if taken > MAX_STRING {
                break;
            }
            for unit in character.encode_utf16(&mut [0; 2]) {
                bytes[len..len + 2].copy_from_slice(&unit.to_le_bytes());
                len += 2;
            }
        }
        // At most 2 + 2 * 126 bytes: a UTF-16 unit takes at least one
        // byte of UTF-8.
        bytes[0] = len as u8;
        bytes[1] = 3;
        Self { bytes }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.bytes[0])]
    }
}

/// USB 2.0, class from the interfaces, 64-byte control packets, the
/// pid.codes test identifiers 1209:0001.
const DEVICE_DESCRIPTOR: [u8; 18] = [
    18, 1, 0x00, 0x02, 0xEF, 0x02, 0x01, 64, 0x09, 0x12, 0x01, 0x00, 0x00, 0x01, 1, 2, 3, 1,
];

/// One configuration: an association of the CDC-ACM control interface
/// (with its functional descriptors and notification endpoint 0x82) and
/// the data interface (bulk 0x01 out, 0x81 in). The data goes on endpoint
/// 1, whose transmit FIFO the boot loader's own gadget used.
#[rustfmt::skip]
const CONFIGURATION: [u8; 75] = [
    9, 2, 75, 0, 2, 1, 0, 0xC0, 50,
    // Interface association: interfaces 0 and 1, CDC ACM.
    8, 11, 0, 2, 2, 2, 1, 0,
    // Interface 0: communications, ACM, AT commands, one endpoint.
    9, 4, 0, 0, 1, 2, 2, 1, 0,
    // Header (CDC 1.10), call management, ACM, union.
    5, 0x24, 0x00, 0x10, 0x01,
    5, 0x24, 0x01, 0x00, 1,
    4, 0x24, 0x02, 0x02,
    5, 0x24, 0x06, 0, 1,
    // Notification endpoint 0x82: interrupt, 16 bytes, every 2^8 frames.
    7, 5, 0x82, 3, 16, 0, 9,
    // Interface 1: CDC data, two endpoints.
    9, 4, 1, 0, 2, 0x0A, 0, 0, 0,
    7, 5, 0x01, 2, 0x00, 0x02, 0,
    7, 5, 0x81, 2, 0x00, 0x02, 0,
];
