// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2011-2016 Synaptics Incorporated
// Copyright (c) 2011 Unixphere

// Translated from Linux 7.3.5's drivers/input/rmi4/rmi_driver.c
// (GPL-2.0-only), onto kestrel-rfl.

//! The part every RMI4 chip needs: finding its functions, its interrupt,
//! and its input device.
//!
//! The page description table (PDT) starts at 0xe9 of each page and grows
//! downwards, six bytes for a function. It ends at an entry without a
//! number, and two pages without entries end the search.
//!
//! The chip has one interrupt line for all sources. Reading the status
//! register tells which ones, and clears them.
//!
//! Difference from Linux: F01's sources are handled. Linux 7.3.5 only
//! looks at sources a function has enabled, and F01 enables none, so its
//! driver never notices that the chip has reset itself and lost its
//! configuration.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::property::FwNode;
use kernel::input::{self, BUS_RMI, InputDev, InputDevice, InputId};
use kernel::irq::{self, IrqRequest, IrqReturn, ThreadedHandler, ThreadedRegistration};
use kernel::prelude::*;
use kernel::sync::Mutex;
use kernel::sync::aref::ARef;
use kernel::sysfs;
use kernel::time::delay;

use super::f01::F01;
use super::f12::F12;
use super::replacement::{self, Replacement};
use super::{Transport, property_u32};

const PAGE_SIZE: u16 = 0x100;
const MAX_PAGE: u16 = 0xff;
const PDT_START: u16 = 0xe9;
const PDT_END: u16 = 0x05;
const PDT_ENTRY_SIZE: u16 = 6;
const PDT_INT_SOURCE_COUNT_MASK: u8 = 0x07;
const PDT_FUNCTION_VERSION_MASK: u8 = 0x60;

const DEVICE_RESET_CMD: u8 = 0x01;
const DEFAULT_RESET_DELAY_MS: u32 = 100;

const SYNAPTICS_VENDOR_ID: u16 = 0x06cb;

/// Where a function's registers are, `struct rmi_function_descriptor`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FunctionDescriptor {
    pub(crate) query_base: u16,
    pub(crate) command_base: u16,
    pub(crate) control_base: u16,
    pub(crate) data_base: u16,
    pub(crate) interrupt_sources: u8,
    pub(crate) version: u8,
    pub(crate) number: u8,
}

/// Read the PDT entry at `address`, `rmi_read_pdt_entry`.
fn read_pdt_entry(transport: &Transport, address: u16) -> Result<FunctionDescriptor> {
    let mut entry = [0; PDT_ENTRY_SIZE as usize];
    transport
        .read_block(address, &mut entry)
        .inspect_err(|error| {
            dev_err!(
                transport.dev(),
                "Read PDT entry at {:#06x} failed, code: {:?}.\n",
                address,
                error
            );
        })?;
    let page = address & !(PAGE_SIZE - 1);
    Ok(FunctionDescriptor {
        query_base: page + u16::from(entry[0]),
        command_base: page + u16::from(entry[1]),
        control_base: page + u16::from(entry[2]),
        data_base: page + u16::from(entry[3]),
        interrupt_sources: entry[4] & PDT_INT_SOURCE_COUNT_MASK,
        version: (entry[4] & PDT_FUNCTION_VERSION_MASK) >> 5,
        number: entry[5],
    })
}

/// What to do after an entry of the table.
enum Scan {
    Continue,
    Done,
}

/// Call `each` for the table's entries, `rmi_scan_pdt`. It is told whether
/// the chip is in its bootloader, whose table has one page, by setting
/// the flag it is given.
fn scan_pdt(
    transport: &Transport,
    bootloader: &mut bool,
    mut each: impl FnMut(&FunctionDescriptor, &mut bool) -> Result<Scan>,
) -> Result {
    let mut empty_pages = 0;
    for page in 0..=MAX_PAGE {
        let start = page * PAGE_SIZE + PDT_START;
        let end = page * PAGE_SIZE + PDT_END;
        let mut address = start;
        while address >= end {
            let entry = read_pdt_entry(transport, address)?;
            if matches!(entry.number, 0x00 | 0xff) {
                break;
            }
            if let Scan::Done = each(&entry, bootloader)? {
                return Ok(());
            }
            address -= PDT_ENTRY_SIZE;
        }
        // Count number of empty PDT pages. If a gap of two pages or more
        // is found, stop scanning.
        if address == start {
            empty_pages += 1;
        } else {
            empty_pages = 0;
        }
        if *bootloader || empty_pages >= 2 {
            break;
        }
    }
    Ok(())
}

/// Whether the first page's table has F01, as that of every RMI4 chip that
/// has started. Only this page is looked at: a chip that is none may have
/// the same table on all.
fn has_f01(transport: &Transport) -> bool {
    let mut found = false;
    let one_page = &mut true;
    let _ = scan_pdt(transport, one_page, |entry, _| {
        found |= entry.number == 0x01;
        Ok(Scan::Continue)
    });
    found
}

/// Reset the chip, `rmi_initial_reset`: it may be in any state after a
/// warm boot, and a new firmware may have moved its registers.
fn initial_reset(transport: &Transport, reset_delay_ms: u32) -> Result {
    let mut found = false;
    scan_pdt(transport, &mut false, |entry, _| {
        if entry.number != 0x01 {
            // F01 should always be on page 0. If we don't find it there,
            // fail.
            return if entry.command_base < PAGE_SIZE {
                Ok(Scan::Continue)
            } else {
                Err(ENODEV)
            };
        }
        found = true;
        transport
            .write(entry.command_base, DEVICE_RESET_CMD)
            .inspect_err(|error| {
                dev_err!(
                    transport.dev(),
                    "Initial reset failed. Code = {:?}.\n",
                    error
                );
            })?;
        delay::msleep(match reset_delay_ms {
            0 => DEFAULT_RESET_DELAY_MS,
            delay => delay,
        });
        Ok(Scan::Done)
    })?;
    if found { Ok(()) } else { Err(ENODEV) }
}

/// Whether the chip runs its bootloader, `rmi_check_bootloader_mode`.
fn in_bootloader(transport: &Transport, entry: &FunctionDescriptor) -> Result<bool> {
    let bit = match entry.number {
        0x34 if entry.version > 1 => 1 << 7,
        0x01 => 1 << 6,
        _ => return Ok(false),
    };
    let status = transport.read(entry.data_base).inspect_err(|error| {
        dev_err!(
            transport.dev(),
            "Failed to read F{:02X} status: {:?}.\n",
            entry.number,
            error
        );
    })?;
    Ok(status & bit != 0)
}

/// A set of interrupt sources, a bit for each as in the chip's registers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IrqBits(Vec<u8>);

impl IrqBits {
    /// `count` sources from `first` on, of a chip with `registers` status
    /// registers. Sources beyond them do not exist.
    pub(crate) fn new(registers: usize, first: usize, count: usize) -> IrqBits {
        let mut bits = alloc::vec![0; registers];
        for source in first..first + count {
            if let Some(byte) = bits.get_mut(source / 8) {
                *byte |= 1 << (source % 8);
            }
        }
        IrqBits(bits)
    }

    fn insert(&mut self, other: &IrqBits) {
        for (byte, other) in self.0.iter_mut().zip(&other.0) {
            *byte |= other;
        }
    }

    fn remove(&mut self, other: &IrqBits) {
        for (byte, other) in self.0.iter_mut().zip(&other.0) {
            *byte &= !other;
        }
    }

    fn intersects(&self, other: &IrqBits) -> bool {
        self.0.iter().zip(&other.0).any(|(a, b)| a & b != 0)
    }
}

/// What a supported function does.
enum Handler {
    F01(Box<F01>),
    F12(Box<F12>),
}

struct Function {
    irqs: IrqBits,
    handler: Handler,
}

/// Which interrupt sources are on.
struct IrqState {
    /// Those the chip has enabled.
    current: IrqBits,
    /// Those a function wants to be called for.
    wanted: IrqBits,
}

/// What the interrupt handler and the functions share,
/// `struct rmi_driver_data`.
pub(crate) struct Shared {
    pub(crate) transport: Transport,
    pub(crate) input: Arc<InputDevice>,
    functions: Vec<Function>,
    irq_enable: u16,
    irq_status: u16,
    irqs: Mutex<IrqState>,
    /// One look at the status register at a time: reading it clears it.
    processing: Mutex<()>,
}

impl Shared {
    fn write_enabled(&self, irqs: &mut IrqState, new: IrqBits) -> Result {
        self.transport
            .write_block(self.irq_enable, &new.0)
            .inspect_err(|_| {
                dev_err!(
                    self.transport.dev(),
                    "Failed to change enabled interrupts!\n"
                );
            })?;
        irqs.current = new;
        Ok(())
    }

    /// Have the chip raise `mask`, `rmi_driver_set_irq_bits`.
    pub(crate) fn set_irq_bits(&self, mask: &IrqBits) -> Result {
        let mut irqs = self.irqs.lock();
        let mut new = irqs.current.clone();
        new.insert(mask);
        self.write_enabled(&mut irqs, new)?;
        irqs.wanted.insert(mask);
        Ok(())
    }

    /// Have it not raise `mask`, `rmi_driver_clear_irq_bits`.
    pub(crate) fn clear_irq_bits(&self, mask: &IrqBits) -> Result {
        let mut irqs = self.irqs.lock();
        irqs.wanted.remove(mask);
        let mut new = irqs.current.clone();
        new.remove(mask);
        self.write_enabled(&mut irqs, new)
    }

    /// The chip has reset itself, `rmi_driver_reset_handler`: what it has
    /// enabled is what it starts with, and its settings are gone.
    fn after_reset(&self) -> Result {
        {
            let mut irqs = self.irqs.lock();
            let mut current = irqs.current.clone();
            self.transport
                .read_block(self.irq_enable, &mut current.0)
                .inspect_err(|_| {
                    dev_err!(self.transport.dev(), "Failed to read current IRQ mask.\n");
                })?;
            irqs.current = current;
        }
        self.configure()
    }
}

/// A chip that has interrupts.
pub(super) trait Attention: Send + Sync {
    fn transport(&self) -> &Transport;
    /// Write the settings to the chip.
    fn configure(&self) -> Result;
    /// See what the chip has to say.
    fn process_interrupts(&self) -> Result;
}

impl Attention for Shared {
    fn transport(&self) -> &Transport {
        &self.transport
    }

    /// Every function's, `rmi_driver_process_config_requests`.
    fn configure(&self) -> Result {
        for function in &self.functions {
            match &function.handler {
                Handler::F01(f01) => f01.config(&self.transport),
                Handler::F12(f12) => f12.config(self),
            }
            .inspect_err(|error| {
                dev_err!(
                    self.transport.dev(),
                    "Config failed with code {:?}.\n",
                    error
                );
            })?;
        }
        Ok(())
    }

    /// `rmi_process_interrupt_requests`.
    fn process_interrupts(&self) -> Result {
        let _one = self.processing.lock();
        let mut status = IrqBits(alloc::vec![0; self.irqs.lock().current.0.len()]);
        self.transport
            .read_block(self.irq_status, &mut status.0)
            .inspect_err(|error| {
                dev_err!(
                    self.transport.dev(),
                    "Failed to read irqs, code={:?}\n",
                    error
                );
            })?;
        for (byte, wanted) in status.0.iter_mut().zip(&self.irqs.lock().wanted.0) {
            *byte &= wanted;
        }
        for function in &self.functions {
            if !function.irqs.intersects(&status) {
                continue;
            }
            match &function.handler {
                Handler::F01(f01) => {
                    if f01.attention(&self.transport)?
                        && let Err(error) = self.after_reset()
                    {
                        dev_err!(self.transport.dev(), "Device reset failed: {:?}\n", error);
                    }
                }
                Handler::F12(f12) => f12.attention(self),
            }
        }
        self.input.sync();
        Ok(())
    }
}

/// The interrupt handler, `rmi_irq_fn`.
struct RmiIrq(Arc<dyn Attention>);

impl ThreadedHandler for RmiIrq {
    fn handle_threaded(&self) -> IrqReturn {
        // What failed has been said.
        let _ = self.0.process_interrupts();
        IrqReturn::Handled
    }
}

/// The input device of chip `name`, for the functions to fill in.
fn new_input(name: &str) -> Result<InputDev> {
    let mut input = InputDev::new();
    input.set_id(InputId {
        bustype: BUS_RMI,
        vendor: SYNAPTICS_VENDOR_ID,
        ..InputId::default()
    });
    input.set_phys(&CString::try_from_fmt(fmt!("{name}/input0"))?)?;
    Ok(input)
}

/// What the device tree says about function `number`.
fn function_node(node: Option<&FwNode>, number: u8) -> Option<ARef<FwNode>> {
    let name = CString::try_from_fmt(fmt!("rmi4-f{number:02x}")).ok()?;
    node?.get_child_by_name(&name)
}

/// The directory of a device's attributes, gone with it.
struct SysfsDir(String);

impl SysfsDir {
    fn new(name: &str) -> SysfsDir {
        SysfsDir(format!("bus/rmi4/devices/{name}"))
    }

    fn add(&self, name: &str, value: String) -> Result {
        sysfs::create_file(
            &format!("{}/{name}", self.0),
            0o444,
            Arc::new(sysfs::ShowFn(move || format!("{value}\n"))),
        )
    }
}

impl Drop for SysfsDir {
    fn drop(&mut self) {
        // It is not there if no attribute was added.
        let _ = sysfs::remove(&self.0);
    }
}

/// A running chip. Dropped in this order: the interrupt, the attributes,
/// the input device.
pub struct RmiDevice<'bound> {
    _irq: ThreadedRegistration<'bound, RmiIrq>,
    _attributes: SysfsDir,
    input: input::Registration,
}

impl<'bound> RmiDevice<'bound> {
    /// The input device touches come from.
    pub fn input(&self) -> &Arc<InputDevice> {
        self.input.device()
    }

    /// Start the chip behind `transport`, `rmi_driver_probe`. `node`
    /// describes it, with a child for each function.
    pub(crate) fn probe(
        transport: Transport,
        irq: IrqRequest<'bound>,
        node: Option<&FwNode>,
        number: u32,
    ) -> Result<RmiDevice<'bound>> {
        let name = format!("rmi4-{number:02}");
        if !has_f01(&transport)
            && let Ok(Some((registers, product))) = replacement::find(&transport)
        {
            return RmiDevice::probe_replacement(transport, registers, product, irq, node, &name);
        }
        // For a number of reasons, this initial reset may fail to return
        // within the specified time, but the driver can still come up
        // after that: most often in a cold boot, where the firmware takes
        // longer than the delay says.
        if initial_reset(&transport, property_u32(node, c"syna,reset-delay-ms")).is_err() {
            dev_warn!(
                transport.dev(),
                "RMI initial reset failed! Continuing in spite of this.\n"
            );
        }

        // The sources are counted first: a function has to know how many
        // status registers there are.
        let mut entries = Vec::new();
        let mut bootloader = false;
        scan_pdt(&transport, &mut bootloader, |entry, bootloader| {
            entries.push(*entry);
            *bootloader |= in_bootloader(&transport, entry)?;
            Ok(Scan::Continue)
        })
        .inspect_err(|error| {
            dev_err!(
                transport.dev(),
                "IRQ counting failed with code {:?}.\n",
                error
            );
        })?;
        if bootloader {
            dev_warn!(transport.dev(), "Device in bootloader mode.\n");
        }
        let sources: usize = entries
            .iter()
            .map(|entry| usize::from(entry.interrupt_sources))
            .sum();
        let registers = sources.div_ceil(8);

        let mut input = new_input(&name)?;
        let attributes = SysfsDir::new(&name);
        let mut functions = Vec::new();
        let mut control = None;
        let mut first_source = 0;
        for entry in &entries {
            let count = usize::from(entry.interrupt_sources);
            let irqs = IrqBits::new(registers, first_source, count);
            let child = function_node(node, entry.number);
            let handler = match entry.number {
                0x01 if control.is_none() => {
                    let f01 = F01::probe(&transport, entry, child.as_deref(), registers)?;
                    for (name, value) in f01.attributes() {
                        attributes.add(name, value)?;
                    }
                    let name = fmt!("Synaptics {}", f01.product_id());
                    input.set_name(&CString::try_from_fmt(name)?)?;
                    control = Some((*entry, irqs.clone()));
                    Some(Handler::F01(Box::new(f01)))
                }
                0x12 => {
                    let context = (registers, first_source);
                    match F12::probe(&transport, entry, child.as_deref(), context, &mut input) {
                        Ok(f12) => Some(Handler::F12(Box::new(f12))),
                        // The others may still be of use.
                        Err(error) => {
                            dev_err!(transport.dev(), "F12 not started: {:?}\n", error);
                            None
                        }
                    }
                }
                number => {
                    dev_dbg!(transport.dev(), "F{:02X} is not supported\n", number);
                    None
                }
            };
            if let Some(handler) = handler {
                functions.push(Function { irqs, handler });
            }
            first_source += count;
        }
        let Some((f01, f01_irqs)) = control else {
            dev_err!(transport.dev(), "Missing F01 container!\n");
            return Err(EINVAL);
        };

        let mut current = IrqBits::new(registers, 0, 0);
        transport
            .read_block(f01.control_base + 1, &mut current.0)
            .inspect_err(|_| {
                dev_err!(transport.dev(), "Failed to read current IRQ mask.\n");
            })?;
        let input = input.register().inspect_err(|_| {
            dev_err!(transport.dev(), "Failed to register input device.\n");
        })?;
        let shared = Arc::new(Shared {
            transport,
            input: input.device().clone(),
            functions,
            irq_enable: f01.control_base + 1,
            irq_status: f01.data_base + 1,
            irqs: Mutex::__new(IrqState {
                current,
                wanted: f01_irqs,
            }),
            processing: Mutex::__new(()),
        });
        RmiDevice::start(shared, irq, attributes, input)
    }

    /// Start a chip that is no RMI4 chip, but takes its place.
    fn probe_replacement(
        transport: Transport,
        registers: replacement::Registers,
        product: String,
        irq: IrqRequest<'bound>,
        node: Option<&FwNode>,
        name: &str,
    ) -> Result<RmiDevice<'bound>> {
        dev_info!(
            transport.dev(),
            "a replacement for a Synaptics {}\n",
            product
        );
        let mut input = new_input(name)?;
        input.set_name(&CString::try_from_fmt(fmt!("Synaptics {product}"))?)?;
        let child = function_node(node, 0x12);
        let sensor = replacement::sensor(&transport, &registers, child.as_deref(), &mut input)?;
        let attributes = SysfsDir::new(name);
        attributes.add("product_id", product)?;
        let input = input.register()?;
        let chip = Replacement::new(transport, registers, sensor, input.device().clone());
        RmiDevice::start(Arc::new(chip), irq, attributes, input)
    }

    /// Listen to `chip`, then set it up, `rmi_enable_sensor`.
    fn start(
        chip: Arc<dyn Attention>,
        irq: IrqRequest<'bound>,
        attributes: SysfsDir,
        input: input::Registration,
    ) -> Result<RmiDevice<'bound>> {
        let irq =
            ThreadedRegistration::new(irq, irq::Flags::ONESHOT, c"rmi4_i2c", RmiIrq(chip.clone()))
                .__pinned_init()
                .inspect_err(|error| {
                    dev_err!(
                        chip.transport().dev(),
                        "Failed to register interrupt: {:?}\n",
                        error
                    );
                })?;
        // The status is read once here: the line may have fallen before
        // anyone listened, and gives no other edge until then.
        chip.configure()?;
        chip.process_interrupts()?;
        Ok(RmiDevice {
            _irq: irq,
            _attributes: attributes,
            input,
        })
    }
}

/// One register of a kind (query, control or data) a function has,
/// `struct rmi_register_desc_item`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegisterItem {
    pub(crate) register: u16,
    pub(crate) size: u32,
    subpackets: Vec<u16>,
}

impl RegisterItem {
    /// `rmi_register_desc_has_subpacket`.
    pub(crate) fn has_subpacket(&self, subpacket: u16) -> bool {
        self.subpackets.contains(&subpacket)
    }

    /// How many parts it has: for touch data, how many fingers.
    pub(crate) fn subpackets(&self) -> usize {
        self.subpackets.len()
    }
}

/// The registers of one kind, `struct rmi_register_descriptor`. Each takes
/// one address, whatever its size.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RegisterDescriptor(Vec<RegisterItem>);

const PRESENCE_BITS: usize = 32 * 8;
const PRESENCE_BYTES_MAX: usize = 3 + PRESENCE_BITS / 8;
const SUBPACKET_BITS: usize = 37 * 8;

/// Take `count` bytes off the front of `bytes`.
fn take<'a>(bytes: &mut &'a [u8], count: usize) -> Result<&'a [u8]> {
    let (taken, rest) = bytes.split_at_checked(count).ok_or(EIO)?;
    *bytes = rest;
    Ok(taken)
}

/// Read one register's description off the front of `bytes`,
/// `rmi_parse_register_desc_item`: its size in 1 byte, or if that is 0 in
/// the next 2, or if those are 0 in the next 4; then a map of its parts,
/// 7 to a byte, whose top bit says that another follows.
pub(super) fn parse_item(register: u16, bytes: &mut &[u8]) -> Result<RegisterItem> {
    let mut size = u32::from(take(bytes, 1)?[0]);
    if size == 0 {
        let field = take(bytes, 2)?;
        size = u32::from(u16::from_le_bytes([field[0], field[1]]));
    }
    if size == 0 {
        let field = take(bytes, 4)?;
        size = u32::from_le_bytes([field[0], field[1], field[2], field[3]]);
    }
    let mut subpackets = Vec::new();
    let mut first = 0;
    loop {
        let map = take(bytes, 1)?[0];
        for bit in (0..7).filter(|bit| map & (1 << bit) != 0) {
            if first + bit >= SUBPACKET_BITS {
                return Err(EIO);
            }
            subpackets.push((first + bit) as u16);
        }
        first += 7;
        if map & 0x80 == 0 {
            break;
        }
    }
    Ok(RegisterItem {
        register,
        size,
        subpackets,
    })
}

impl RegisterDescriptor {
    /// Read the three registers from `address` on that describe the
    /// registers of a kind, `rmi_read_register_desc`: the size of the
    /// second, which has the size of the third and says which registers
    /// there are, and the third, which describes each.
    pub(crate) fn read(transport: &Transport, address: u16) -> Result<RegisterDescriptor> {
        let size = usize::from(transport.read(address)?);
        if !(1..=PRESENCE_BYTES_MAX).contains(&size) {
            return Err(EIO);
        }
        let mut presence = [0; PRESENCE_BYTES_MAX];
        let presence = &mut presence[..size];
        transport.read_block(address.wrapping_add(1), presence)?;
        let (struct_size, map) = match *presence {
            [0, low, high, ref map @ ..] => (u16::from_le_bytes([low, high]), map),
            [0, ..] => return Err(EIO),
            [size, ref map @ ..] => (u16::from(size), map),
            [] => return Err(EIO),
        };
        let mut present = Vec::new();
        for (index, byte) in map.iter().enumerate() {
            for bit in (0..8).filter(|bit| byte & (1 << bit) != 0) {
                if index * 8 + bit >= PRESENCE_BITS {
                    return Err(EIO);
                }
                present.push((index * 8 + bit) as u16);
            }
        }

        let mut structure = alloc::vec![0; usize::from(struct_size)];
        transport.read_block(address.wrapping_add(2), &mut structure)?;
        let mut rest = &structure[..];
        let mut items = Vec::new();
        for register in present {
            if rest.is_empty() {
                break;
            }
            let Ok(item) = parse_item(register, &mut rest) else {
                dev_warn!(
                    transport.dev(),
                    "Failed to parse register {} descriptor, ignoring it\n",
                    register
                );
                break;
            };
            if item.size == 0 {
                dev_warn!(
                    transport.dev(),
                    "Register {} has 0 size, ignoring it\n",
                    register
                );
                continue;
            }
            items.push(item);
        }
        Ok(RegisterDescriptor(items))
    }

    /// `rmi_get_register_desc_item`.
    pub(crate) fn get(&self, register: u16) -> Option<&RegisterItem> {
        self.0.iter().find(|item| item.register == register)
    }

    /// All of them, in the order of their registers.
    pub(crate) fn items(&self) -> &[RegisterItem] {
        &self.0
    }

    /// The bytes they have together, `rmi_register_desc_calc_size`.
    pub(crate) fn size(&self) -> u64 {
        self.0.iter().map(|item| u64::from(item.size)).sum()
    }

    /// How far `register` is from the first,
    /// `rmi_register_desc_calc_reg_offset`.
    pub(crate) fn offset(&self, register: u16) -> Option<u16> {
        self.0
            .iter()
            .position(|item| item.register == register)
            .map(|index| index as u16)
    }
}
