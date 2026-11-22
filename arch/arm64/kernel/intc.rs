// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The interrupt controller: an ARM GIC version 3, found through the
//! device tree.
//!
//! An interrupt is identified by its number in the controller. Numbers 0
//! to 15 are sent by software from one CPU to another, 16 to 31 belong to
//! devices inside each CPU (the timer is one), and those from 32 up are
//! lines from devices shared by all CPUs.
//!
//! The controller has three parts. The distributor, one per machine,
//! holds the configuration of the shared lines. Each CPU has a
//! redistributor with the configuration of its own first 32 interrupts.
//! The CPU interface, where interrupts are acknowledged and completed, is
//! a set of system registers.

use core::sync::atomic::{AtomicU8, Ordering};

use super::{regs, serial};
use crate::irq::Interrupt;
use crate::mm::kspace;
use crate::sync::{IrqGuard, Once, SpinLock};

/// Wakes a halted CPU so that it looks at its run queue.
pub(crate) const RESCHEDULE: u32 = 0;
/// Asks a CPU to flush its translation cache.
pub(crate) const TLB_FLUSH: u32 = 1;
/// Stops a CPU for good; sent on panic.
const HALT: u32 = 2;
/// The virtual timer, unless the device tree says otherwise.
const DEFAULT_TIMER: u32 = 27;
/// First interrupt shared by all CPUs.
const SHARED_BASE: u32 = 32;
/// Identifiers from here on are not interrupts; they say that there was
/// nothing to acknowledge.
const SPECIAL_BASE: u32 = 1020;

/// Number of device lines that can be in use at once.
pub(crate) const DEVICE_LINES: usize = 64;

// Distributor registers.
const GICD_CTLR: usize = 0x0000;
const GICD_TYPER: usize = 0x0004;
const GICD_IGROUPR: usize = 0x0080;
const GICD_ISENABLER: usize = 0x0100;
const GICD_ICENABLER: usize = 0x0180;
const GICD_ICPENDR: usize = 0x0280;
const GICD_ICACTIVER: usize = 0x0380;
const GICD_IPRIORITYR: usize = 0x0400;
const GICD_ICFGR: usize = 0x0C00;
const GICD_IROUTER: usize = 0x6000;
/// Affinity routing, and both interrupt groups a non-secure kernel can
/// see.
const GICD_CTLR_ENABLE: u32 = 1 << 4 | 1 << 1 | 1 << 0;
const GICD_CTLR_WRITE_PENDING: u32 = 1 << 31;

// Redistributor registers. Each redistributor has two 64 KiB frames: its
// own control registers, then the configuration of interrupts 0 to 31
// laid out like the distributor's.
const GICR_TYPER: usize = 0x0008;
const GICR_WAKER: usize = 0x0014;
const GICR_TYPER_LAST: u64 = 1 << 4;
/// The redistributor has two more frames, for virtual interrupts.
const GICR_TYPER_VIRTUAL: u64 = 1 << 1;
const GICR_WAKER_SLEEP: u32 = 1 << 1;
const GICR_WAKER_ASLEEP: u32 = 1 << 2;
const FRAME: usize = 0x1_0000;

/// Priority given to every interrupt. Lower values are more urgent; the
/// kernel does not use priorities.
const PRIORITY: u32 = 0xA0;

/// A range of device memory, mapped.
#[derive(Clone, Copy)]
struct Region {
    vaddr: usize,
    paddr: usize,
    len: usize,
}

struct Gic {
    distributor: Region,
    redistributors: [Option<Region>; 4],
    /// Number of interrupt identifiers the distributor implements.
    lines: u32,
    /// Identifier of the timer interrupt.
    timer: u32,
}

static GIC: Once<Gic> = Once::new();
/// For each shared interrupt, the slot of the device line it belongs to.
static SLOTS: [AtomicU8; SPECIAL_BASE as usize] =
    [const { AtomicU8::new(NO_SLOT) }; SPECIAL_BASE as usize];
const NO_SLOT: u8 = u8::MAX;
/// Serialises read-modify-write sequences on distributor registers.
static CONFIG: SpinLock<()> = SpinLock::new(());

fn gic() -> &'static Gic {
    GIC.get().expect("the interrupt controller is initialised")
}

/// Read the 32-bit register at `offset` in `region`.
fn read(region: Region, offset: usize) -> u32 {
    assert!(offset + 4 <= region.len);
    // SAFETY: the address is inside a mapping of the controller's
    // registers, which stays for ever. Reading one has no side effect.
    unsafe { ((region.vaddr + offset) as *const u32).read_volatile() }
}

/// Write the 32-bit register at `offset` in `region`.
///
/// Only this module calls it, with offsets of interrupt configuration
/// registers; none of those can affect memory.
fn write(region: Region, offset: usize, value: u32) {
    assert!(offset + 4 <= region.len);
    // SAFETY: as for `read`; the controller cannot reach memory.
    unsafe { ((region.vaddr + offset) as *mut u32).write_volatile(value) }
}

fn read64(region: Region, offset: usize) -> u64 {
    read(region, offset) as u64 | (read(region, offset + 4) as u64) << 32
}

fn wait_for_distributor(distributor: Region) {
    for _ in 0..1_000_000 {
        if read(distributor, GICD_CTLR) & GICD_CTLR_WRITE_PENDING == 0 {
            return;
        }
        core::hint::spin_loop();
    }
}

/// How the controller names the calling CPU: its affinity value, with the
/// fields where the routing registers want them.
pub(crate) fn hardware_id() -> u64 {
    regs::read_mpidr_el1() & 0xFF_00FF_FFFF
}

/// The affinity value as a redistributor reports it: four bytes.
fn packed_affinity(hardware_id: u64) -> u64 {
    (hardware_id >> 32 & 0xFF) << 24 | (hardware_id & 0xFF_FFFF)
}

/// Bring up the distributor. Runs once, on the boot CPU.
pub(crate) fn init_boot() {
    let tree = crate::boot::device_tree().expect("the machine has a device tree");
    let node = tree
        .compatible("arm,gic-v3")
        .expect("the device tree describes no GIC version 3");
    let map = |(address, len): (u64, u64)| {
        let (paddr, len) = (address as usize, len as usize);
        let vaddr = kspace::map_device(paddr, len).expect("mapping the interrupt controller");
        Region { vaddr, paddr, len }
    };
    let mut reg = node.reg();
    let distributor = map(reg.next().expect("the GIC has a distributor"));
    let mut redistributors = [None; 4];
    let wanted = node.u32("#redistributor-regions").unwrap_or(1) as usize;
    for (slot, range) in redistributors.iter_mut().zip(reg.take(wanted)) {
        *slot = Some(map(range));
    }

    // The virtual timer is the third interrupt of the timer node. Each is
    // three cells: kind (1 for a per-CPU interrupt), number, flags.
    let timer = tree
        .compatible("arm,armv8-timer")
        .and_then(|node| {
            let mut cells = node.cells("interrupts").skip(6);
            match (cells.next()?, cells.next()?) {
                (1, number) if number < 16 => Some(16 + number),
                _ => None,
            }
        })
        .unwrap_or(DEFAULT_TIMER);

    write(distributor, GICD_CTLR, 0);
    wait_for_distributor(distributor);
    let lines = (32 * ((read(distributor, GICD_TYPER) & 0x1F) + 1)).min(SPECIAL_BASE);
    // Every shared line: non-secure group 1, off, not pending, not
    // active, default priority.
    for group in (SHARED_BASE / 32)..(lines / 32) {
        let offset = 4 * group as usize;
        write(distributor, GICD_IGROUPR + offset, u32::MAX);
        write(distributor, GICD_ICENABLER + offset, u32::MAX);
        write(distributor, GICD_ICPENDR + offset, u32::MAX);
        write(distributor, GICD_ICACTIVER + offset, u32::MAX);
    }
    for word in (SHARED_BASE / 4)..(lines / 4) {
        write(
            distributor,
            GICD_IPRIORITYR + 4 * word as usize,
            PRIORITY * 0x0101_0101,
        );
    }
    wait_for_distributor(distributor);
    write(distributor, GICD_CTLR, GICD_CTLR_ENABLE);
    wait_for_distributor(distributor);

    GIC.call_once(|| Gic {
        distributor,
        redistributors,
        lines,
        timer,
    });
}

/// The calling CPU's redistributor: its two frames as one region.
fn redistributor(gic: &Gic, hardware_id: u64) -> Option<Region> {
    let affinity = packed_affinity(hardware_id);
    for region in gic.redistributors.iter().flatten() {
        let mut offset = 0;
        while offset + 2 * FRAME <= region.len {
            let frame = Region {
                vaddr: region.vaddr + offset,
                paddr: region.paddr + offset,
                len: 2 * FRAME,
            };
            let kind = read64(frame, GICR_TYPER);
            if kind >> 32 == affinity {
                return Some(frame);
            }
            if kind & GICR_TYPER_LAST != 0 {
                break;
            }
            offset += if kind & GICR_TYPER_VIRTUAL != 0 {
                4 * FRAME
            } else {
                2 * FRAME
            };
        }
    }
    None
}

/// Enable the calling CPU's part of the interrupt controller and return
/// the CPU's hardware identifier.
pub(crate) fn init_cpu() -> u64 {
    let gic = gic();
    let hardware_id = hardware_id();
    let frame = redistributor(gic, hardware_id).expect("this CPU has no redistributor");

    write(
        frame,
        GICR_WAKER,
        read(frame, GICR_WAKER) & !GICR_WAKER_SLEEP,
    );
    for _ in 0..1_000_000 {
        if read(frame, GICR_WAKER) & GICR_WAKER_ASLEEP == 0 {
            break;
        }
        core::hint::spin_loop();
    }
    // Interrupts 0 to 31: group 1, default priority, and only the
    // software interrupts and the timer enabled.
    write(frame, FRAME + GICD_IGROUPR, u32::MAX);
    write(frame, FRAME + GICD_ICENABLER, u32::MAX);
    write(frame, FRAME + GICD_ICPENDR, u32::MAX);
    write(frame, FRAME + GICD_ICACTIVER, u32::MAX);
    for word in 0..8 {
        write(
            frame,
            FRAME + GICD_IPRIORITYR + 4 * word,
            PRIORITY * 0x0101_0101,
        );
    }
    write(frame, FRAME + GICD_ISENABLER, 0xFFFF | 1 << gic.timer);

    // SAFETY: these registers configure how this CPU takes interrupts:
    // through system registers, any priority, group 1, with completion
    // and deactivation in one step. None of it touches memory.
    unsafe {
        regs::write_icc_sre(regs::read_icc_sre() | 1);
        regs::isb();
        regs::write_icc_pmr(0xFF);
        regs::write_icc_bpr1(0);
        regs::write_icc_ctlr(0);
        regs::write_icc_igrpen1(1);
    }
    regs::isb();
    hardware_id
}

/// Identifier of the timer interrupt.
pub(crate) fn timer_interrupt() -> u32 {
    GIC.get().map_or(DEFAULT_TIMER, |gic| gic.timer)
}

/// Take the pending interrupt of highest priority and return its
/// identifier.
pub(crate) fn acknowledge() -> u32 {
    regs::acknowledge_interrupt()
}

/// Classify interrupt `id`.
pub(crate) fn classify(id: u32) -> Interrupt {
    match id {
        RESCHEDULE => Interrupt::Reschedule,
        TLB_FLUSH => Interrupt::TlbFlush,
        HALT => Interrupt::Halt,
        id if id == timer_interrupt() => Interrupt::Timer,
        SHARED_BASE..SPECIAL_BASE => match SLOTS[id as usize].load(Ordering::Acquire) {
            NO_SLOT => Interrupt::Unknown,
            slot => Interrupt::Device(slot as usize),
        },
        // Nothing was pending after all.
        SPECIAL_BASE.. => Interrupt::Spurious,
        _ => Interrupt::Unknown,
    }
}

/// Signal the end of the interrupt being handled.
pub(crate) fn end_of_interrupt(id: u32) {
    // SAFETY: completing an interrupt that was acknowledged; the register
    // affects interrupt delivery only.
    unsafe { regs::write_icc_eoir1(id as u64) }
}

/// Send software interrupt `id` to the CPU with `hardware_id`.
/// A non-maskable interrupt: the GIC has none (pseudo-NMIs through
/// interrupt priorities are not used), so none is sent.
pub(crate) fn send_nmi(_hardware_id: u64) -> bool {
    false
}

pub(crate) fn send_ipi(hardware_id: u64, id: u32) {
    let target = hardware_id & 0xFF;
    // The register addresses a group of sixteen CPUs that differ in the
    // lowest affinity byte only, and selects among them with a bit mask.
    let value = (hardware_id >> 32 & 0xFF) << 48
        | (hardware_id >> 16 & 0xFF) << 32
        | (hardware_id >> 8 & 0xFF) << 16
        | (target >> 4) << 44
        | (id as u64 & 0xF) << 24
        | 1 << (target & 0xF);
    // SAFETY: sending a software interrupt affects interrupt delivery only.
    unsafe { regs::write_icc_sgi1r(value) }
    regs::isb();
}

/// Stop every other CPU for good. Used on panic.
pub(crate) fn stop_other_cpus() {
    /// Deliver to all CPUs but the sender.
    const ALL_OTHERS: u64 = 1 << 40;
    if GIC.get().is_none() {
        return;
    }
    // SAFETY: as in `send_ipi`.
    unsafe { regs::write_icc_sgi1r(ALL_OTHERS | (HALT as u64) << 24) }
    regs::isb();
}

/// Whether physical range `start..end` contains registers the core drives
/// itself and no driver may claim: the interrupt controller and the
/// console.
pub(crate) fn owns_memory(start: usize, end: usize) -> bool {
    let controller = GIC.get().is_some_and(|gic| {
        core::iter::once(gic.distributor)
            .chain(gic.redistributors.iter().flatten().copied())
            .any(|region| region.paddr < end && start < region.paddr + region.len)
    });
    controller || serial::owns_memory(start, end)
}

/// Deliver shared interrupt `source` to the CPU with `hardware_id`, as the
/// interrupt that [`classify`] reports as `Device(slot)`. The line starts
/// masked. Returns `false` if the controller has no such line.
pub(crate) fn route(
    source: u32,
    slot: usize,
    hardware_id: u64,
    level_triggered: bool,
    _active_low: bool,
) -> bool {
    let gic = gic();
    if !(SHARED_BASE..gic.lines).contains(&source) || slot >= NO_SLOT as usize {
        return false;
    }
    set_line_masked(source, true);
    {
        let _irq = IrqGuard::new();
        let _config = CONFIG.lock();
        // Two bits per interrupt; the upper one selects edge triggering.
        let offset = GICD_ICFGR + 4 * (source as usize / 16);
        let bit = 2 << (2 * (source % 16));
        let old = read(gic.distributor, offset);
        let new = if level_triggered {
            old & !bit
        } else {
            old | bit
        };
        write(gic.distributor, offset, new);
    }
    let router = GICD_IROUTER + 8 * source as usize;
    write(gic.distributor, router, hardware_id as u32);
    write(gic.distributor, router + 4, (hardware_id >> 32) as u32);
    SLOTS[source as usize].store(slot as u8, Ordering::Release);
    true
}

/// Mask or unmask shared interrupt `source`.
pub(crate) fn set_line_masked(source: u32, masked: bool) {
    let gic = gic();
    if !(SHARED_BASE..gic.lines).contains(&source) {
        return;
    }
    let register = if masked {
        GICD_ICENABLER
    } else {
        GICD_ISENABLER
    };
    write(
        gic.distributor,
        register + 4 * (source as usize / 32),
        1 << (source % 32),
    );
}

/// What a function's MSI capability is programmed with, and what to give
/// back when the interrupt goes.
pub(crate) struct MsiMessage {
    pub(crate) address: u64,
    pub(crate) data: u16,
    pub(crate) handle: usize,
}

/// Message-signalled interrupts go through the GIC's ITS, which the core
/// does not drive yet: none.
pub(crate) fn msi_compose(_slot: usize, _hardware_id: u64, _requester: u16) -> Option<MsiMessage> {
    None
}

pub(crate) fn msi_release(_handle: usize) {}
