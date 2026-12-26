// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2010 Nokia Corporation
// Contact: Yauheni Kaliuta <yauheni.kaliuta@nokia.com>
// Copyright (C) 2003-2005,2008 David Brownell

// Translated in part from Linux 7.3.5's
// drivers/usb/gadget/function/f_ncm.c, which is GPL-2.0+.

//! A network interface as a USB function: the network control model of the
//! communications device class (CDC NCM 1.0), which Linux, Windows 11,
//! macOS and Android have drivers for.
//!
//! The function has two interfaces. The control interface takes the
//! format's settings, and its interrupt endpoint tells the host the speed
//! and whether the interface is up here. The data interface has two
//! settings: the first has no endpoints, the second the interface's two
//! bulk endpoints ([`u_ether`](crate::u_ether)).
//!
//! A transfer is a network transfer block (NTB, [`ntb`]): a header, up to
//! 31 Ethernet frames, and a table of where they are, in one of two widths
//! and with or without checksums, as the host chooses.
//!
//! Left out: Microsoft OS descriptors, with which Windows 10 finds its
//! driver.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::ops::Range;

use kernel::error::{ECONNRESET, EINVAL, ENODEV, EOPNOTSUPP, ESHUTDOWN, Result};
use kernel::net::{ETH_FRAME_LEN, ETH_HLEN};
use kernel::prelude::*;
use kernel::sync::{Mutex, SpinLock};
use kernel::usb::ch9::*;
use kernel::usb::gadget::{Complete, Ep, Gadget, Request};

use crate::composite::{Active, Binding, Descriptors, Function, Setup};
use crate::u_ether::{self, DEFAULT_FILTER, Ether, Framing, Gether, Pack};

const USB_CDC_SUBCLASS_NCM: u8 = 0x0d;
const USB_CDC_PROTO_NONE: u8 = 0;
const USB_CDC_NCM_PROTO_NTB: u8 = 1;

const USB_CDC_SET_ETHERNET_PACKET_FILTER: u8 = 0x43;
const USB_CDC_GET_NTB_PARAMETERS: u8 = 0x80;
const USB_CDC_GET_NTB_FORMAT: u8 = 0x83;
const USB_CDC_SET_NTB_FORMAT: u8 = 0x84;
const USB_CDC_GET_NTB_INPUT_SIZE: u8 = 0x85;
const USB_CDC_SET_NTB_INPUT_SIZE: u8 = 0x86;
const USB_CDC_GET_CRC_MODE: u8 = 0x89;
const USB_CDC_SET_CRC_MODE: u8 = 0x8a;

const USB_CDC_NOTIFY_NETWORK_CONNECTION: u8 = 0x00;
const USB_CDC_NOTIFY_SPEED_CHANGE: u8 = 0x2a;

/// It takes a packet filter and does checksums
/// (`USB_CDC_NCM_NCAP_ETH_FILTER`, `USB_CDC_NCM_NCAP_CRC_MODE`).
const NCAPS: u8 = 1 << 0 | 1 << 4;

/// The largest blocks to the host, which it may make smaller, and from it.
const NTB_DEFAULT_IN_SIZE: usize = 16384;
const NTB_OUT_SIZE: usize = 16384;
const USB_CDC_NCM_NTB_MIN_IN_SIZE: usize = 2048;
/// The longest frame that may be asked for: two fit in a block.
pub const MAX_DATAGRAM_SIZE: usize = 8000;

/// The host hears of changes at most this often.
const NCM_STATUS_INTERVAL_MS: u8 = 32;
/// The same at high speed: 2^(n-1) microframes (`USB_MS_TO_HS_INTERVAL`).
const HS_STATUS_INTERVAL: u8 = (NCM_STATUS_INTERVAL_MS as u32 * 8).ilog2() as u8 + 1;
/// The longest notification: eight bytes and two speeds.
const NCM_STATUS_BYTECOUNT: u16 = 16;

/// What `GET_NTB_PARAMETERS` says (`struct usb_cdc_ncm_ntb_parameters`):
/// both formats, and frames at multiples of four bytes.
fn ntb_parameters() -> Vec<u8> {
    const LENGTH: u16 = 28;
    const FORMATS: u16 = 0b11;
    let direction = |size: usize| {
        let mut bytes = Vec::from((size as u32).to_le_bytes());
        // The divisor, the remainder, the table's alignment, and padding
        // or how many frames there may be: any number.
        for field in [4u16, 0, 4, 0] {
            bytes.extend(field.to_le_bytes());
        }
        bytes
    };
    let mut bytes = Vec::from(LENGTH.to_le_bytes());
    bytes.extend(FORMATS.to_le_bytes());
    bytes.extend(direction(NTB_DEFAULT_IN_SIZE));
    bytes.extend(direction(NTB_OUT_SIZE));
    bytes
}

/// Network transfer blocks: packing frames into them and finding the frames
/// in them.
pub mod ntb {
    use super::*;

    /// The most entries in a table to the host, with the empty one that
    /// ends it (`TX_MAX_NUM_DPE`).
    const TX_MAX_NUM_DPE: usize = 32;
    /// Where frames and tables begin.
    const ALIGN: usize = 4;

    /// How blocks are made, Linux's `struct ndp_parser_opts`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Format {
        /// Sizes and offsets have 32 bits, not 16.
        pub wide: bool,
        /// Each frame is followed by its CRC-32.
        pub crc: bool,
    }

    impl Format {
        pub(super) fn to_bits(self) -> u32 {
            u32::from(self.wide) | u32::from(self.crc) << 1
        }

        pub(super) fn from_bits(bits: u32) -> Format {
            Format {
                wide: bits & 1 != 0,
                crc: bits & 2 != 0,
            }
        }

        /// The block's signature, "NCMH" or "ncmh".
        fn nth_sign(self) -> u32 {
            if self.wide { 0x686d_636e } else { 0x484d_434e }
        }

        /// The table's signature, "NCM0" or "ncm0", with a 1 for
        /// checksums.
        fn ndp_sign(self) -> u32 {
            let sign = if self.wide { 0x306d_636e } else { 0x304d_434e };
            sign | u32::from(self.crc) << 24
        }

        /// The size of the block's header.
        fn nth_size(self) -> usize {
            if self.wide { 16 } else { 12 }
        }

        /// The size of the table's header.
        fn ndp_size(self) -> usize {
            if self.wide { 16 } else { 8 }
        }

        /// The size of an entry: where a frame is and how long.
        fn dpe_size(self) -> usize {
            if self.wide { 8 } else { 4 }
        }

        /// What the table's length is a multiple of.
        fn ndp_len_align(self) -> usize {
            if self.wide { 8 } else { 4 }
        }

        fn crc_len(self) -> usize {
            if self.crc { 4 } else { 0 }
        }

        /// Write a number of the format's width at `at`; what is behind it.
        fn put(self, buf: &mut [u8], at: usize, value: usize) -> usize {
            if self.wide {
                buf[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
                at + 4
            } else {
                buf[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
                at + 2
            }
        }

        /// Read a number of the format's width at `at`.
        fn get(self, bytes: &[u8], at: usize) -> Result<usize> {
            if self.wide {
                get32(bytes, at).map(|value| value as usize)
            } else {
                get16(bytes, at)
            }
        }
    }

    fn get16(bytes: &[u8], at: usize) -> Result<usize> {
        let bytes = bytes.get(at..at + 2).ok_or(EINVAL)?;
        Ok(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
    }

    fn get32(bytes: &[u8], at: usize) -> Result<u32> {
        let bytes = bytes.get(at..at + 4).ok_or(EINVAL)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// The CRC-32 of Ethernet, `~crc32_le(~0, …)`.
    pub fn crc32(bytes: &[u8]) -> u32 {
        const TABLE: [u32; 256] = {
            let mut table = [0; 256];
            let mut n = 0;
            while n < 256 {
                let mut value = n as u32;
                let mut bit = 0;
                while bit < 8 {
                    value = value >> 1 ^ (0xedb8_8320 & (value & 1).wrapping_neg());
                    bit += 1;
                }
                table[n] = value;
                n += 1;
            }
            table
        };
        !bytes.iter().fold(!0, |crc: u32, byte| {
            TABLE[usize::from(crc as u8 ^ byte)] ^ crc >> 8
        })
    }

    /// Begin a block of at most `limit` bytes in `buf`.
    pub fn begin(format: Format, buf: &mut [u8], limit: usize) -> Pack {
        let size = format.nth_size();
        buf[..size].fill(0);
        buf[..4].copy_from_slice(&format.nth_sign().to_le_bytes());
        buf[4..6].copy_from_slice(&(size as u16).to_le_bytes());
        Pack {
            len: size,
            limit: limit.min(buf.len()),
            format: format.to_bits(),
            frames: Vec::new(),
        }
    }

    /// Whether a frame of `len` bytes, and the table then, fit.
    pub fn has_room(pack: &Pack, len: usize) -> bool {
        let format = Format::from_bits(pack.format);
        let end = pack.len.next_multiple_of(ALIGN) + len + format.crc_len();
        // An entry for each frame, this one, and the empty one.
        let entries = pack.frames.len() + 2;
        let table = format.ndp_size() + entries * format.dpe_size();
        entries <= TX_MAX_NUM_DPE && end.next_multiple_of(ALIGN) + table <= pack.limit
    }

    /// Put `frame` into the block, if there is room.
    pub fn add(pack: &mut Pack, buf: &mut [u8], frame: &[u8]) -> bool {
        if !has_room(pack, frame.len()) {
            return false;
        }
        let format = Format::from_bits(pack.format);
        let start = pack.len.next_multiple_of(ALIGN);
        buf[pack.len..start].fill(0);
        let mut end = start + frame.len();
        buf[start..end].copy_from_slice(frame);
        if format.crc {
            buf[end..end + 4].copy_from_slice(&crc32(frame).to_le_bytes());
            end += 4;
        }
        pack.frames.push(start..end);
        pack.len = end;
        true
    }

    /// Write the table and complete the header (`package_for_tx`). The
    /// block's length.
    pub fn finish(pack: &Pack, buf: &mut [u8]) -> usize {
        let format = Format::from_bits(pack.format);
        let ndp = pack.len.next_multiple_of(ALIGN);
        buf[pack.len..ndp].fill(0);
        let table = format.ndp_size() + (pack.frames.len() + 1) * format.dpe_size();
        let len = ndp + table;
        buf[ndp..len].fill(0);
        buf[ndp..ndp + 4].copy_from_slice(&format.ndp_sign().to_le_bytes());
        buf[ndp + 4..ndp + 6].copy_from_slice(&(table as u16).to_le_bytes());
        let mut at = ndp + format.ndp_size();
        for frame in &pack.frames {
            at = format.put(buf, at, frame.start);
            at = format.put(buf, at, frame.len());
        }
        // Behind the sequence number, which Linux leaves zero.
        let at = format.put(buf, 8, len);
        format.put(buf, at, ndp);
        len
    }

    /// Where the frames are in a transfer from the host, which can be
    /// several blocks (`ncm_unwrap_ntb`). Frames of more than `frame_max`
    /// bytes are wrong, and with anything wrong all of it is.
    ///
    /// Stricter than Linux where a host could have it read past the block
    /// or go round in circles: the whole table is in the block, and there
    /// are no more frames than fit in it. More lenient where Linux does not
    /// take full frames with checksums, whose four bytes it counts too.
    pub fn parse(format: Format, transfer: &[u8], frame_max: usize) -> Result<Vec<Range<usize>>> {
        let mut frames = Vec::new();
        let mut at = 0;
        loop {
            let len = parse_block(format, &transfer[at..], frame_max, |frame| {
                frames.push(at + frame.start..at + frame.end);
            })?;
            at += len;
            match &transfer[at..] {
                // Windows avoids empty packets by a byte of padding.
                [] | [0] => return Ok(frames),
                _ => {}
            }
        }
    }

    fn parse_block(
        format: Format,
        bytes: &[u8],
        frame_max: usize,
        mut found: impl FnMut(Range<usize>),
    ) -> Result<usize> {
        let (nth_size, ndp_size, dpe_size) =
            (format.nth_size(), format.ndp_size(), format.dpe_size());
        if get32(bytes, 0)? != format.nth_sign() || get16(bytes, 4)? != nth_size {
            return Err(EINVAL);
        }
        let number = if format.wide { 4 } else { 2 };
        let len = match format.get(bytes, 8)? {
            0 => bytes.len(),
            len => len,
        };
        if len < nth_size + ndp_size || len > NTB_OUT_SIZE || len > bytes.len() {
            return Err(EINVAL);
        }
        let block = &bytes[..len];
        let mut ndp = format.get(block, 8 + number)?;
        let mut left = len / ETH_HLEN;
        loop {
            if ndp % 4 != 0 || ndp < nth_size || ndp > len - ndp_size {
                return Err(EINVAL);
            }
            let ndp_len = get16(block, ndp + 4)?;
            if get32(block, ndp)? != format.ndp_sign()
                || ndp_len < ndp_size + 2 * dpe_size
                || ndp_len % format.ndp_len_align() != 0
            {
                return Err(EINVAL);
            }
            let table = block.get(ndp + ndp_size..ndp + ndp_len).ok_or(EINVAL)?;
            // The last entry is the empty one, whatever it says.
            let entries = table.len() / dpe_size - 1;
            for entry in 0..entries {
                let index = format.get(table, entry * dpe_size)?;
                let length = format.get(table, entry * dpe_size + number)?;
                if entry > 0 && (index == 0 || length == 0) {
                    break;
                }
                if index < nth_size
                    || index > len
                    || length < ETH_HLEN + format.crc_len()
                    || length > frame_max + format.crc_len()
                    || length > len - index
                    || left == 0
                {
                    return Err(EINVAL);
                }
                left -= 1;
                let end = index + length - format.crc_len();
                if format.crc && get32(block, end)? != crc32(&block[index..end]) {
                    return Err(EINVAL);
                }
                found(index..end);
            }
            // The next table, behind this one's length and, in the wide
            // format, two bytes of nothing.
            ndp = format.get(block, ndp + 4 + number)?;
            if ndp == 0 {
                return Ok(len);
            }
        }
    }
}

use ntb::Format;

/// What the function has while it is bound.
struct Bound {
    gadget: Arc<Gadget>,
    control: u8,
    data: u8,
    notify: Arc<Ep>,
    ep_in: Arc<Ep>,
    ep_out: Arc<Ep>,
}

/// What the host set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Settings {
    format: Format,
    /// The largest block it takes (`fixed_in_len`).
    in_size: usize,
    filter: u16,
}

/// `ncm_reset_values`.
const DEFAULT_SETTINGS: Settings = Settings {
    format: Format {
        wide: false,
        crc: false,
    },
    in_size: NTB_DEFAULT_IN_SIZE,
    filter: DEFAULT_FILTER,
};

/// What to tell the host next.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Notice {
    None,
    Connect,
    Speed,
}

struct Notices {
    next: Notice,
    /// The interface is up.
    is_open: bool,
    /// The one notification, unless it is on its way.
    request: Option<Box<Request>>,
}

/// How a [`Ncm`] is to be.
#[derive(Clone, Debug)]
pub struct Options {
    pub ether: u_ether::Options,
    /// The longest frame, with its header; the interface's MTU follows
    /// from it.
    pub max_segment_size: usize,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            ether: u_ether::Options::default(),
            max_segment_size: ETH_FRAME_LEN,
        }
    }
}

/// What of the function its interface needs, Linux's `struct gether`
/// inside `struct f_ncm`.
struct Port {
    max_segment_size: usize,
    bound: SpinLock<Option<Arc<Bound>>>,
    settings: SpinLock<Settings>,
    notices: SpinLock<Notices>,
}

/// The function, Linux's `struct f_ncm`.
pub struct Ncm {
    ether: Arc<Ether>,
    port: Arc<Port>,
    /// Whether the host chose the data interface's setting with endpoints.
    active: Mutex<bool>,
}

/// Linux's `gether_bitrate`: bulk packets of all a frame's time.
fn bitrate(speed: Speed) -> u32 {
    match speed {
        Speed::High => 13 * 512 * 8 * 1000 * 8,
        _ => 19 * 64 * 1000 * 8,
    }
}

impl Port {
    fn bound(&self) -> Result<Arc<Bound>> {
        self.bound.lock().clone().ok_or(ENODEV)
    }

    /// Tell the host the speed, then whether the interface is up
    /// (`ncm_notify`).
    fn notify(&self) {
        self.notices.lock().next = Notice::Speed;
        self.send_notice();
    }

    /// `ncm_do_notify`.
    fn send_notice(&self) {
        let Ok(bound) = self.bound() else { return };
        let request = {
            let mut notices = self.notices.lock();
            if notices.next == Notice::None {
                return;
            }
            let Some(mut request) = notices.request.take() else {
                return;
            };
            let speed = notices.next == Notice::Speed;
            let (kind, value, length) = if speed {
                notices.next = Notice::Connect;
                (USB_CDC_NOTIFY_SPEED_CHANGE, 0, 8)
            } else {
                notices.next = Notice::None;
                let value = u8::from(notices.is_open);
                (USB_CDC_NOTIFY_NETWORK_CONNECTION, value, 0)
            };
            let mut message = Vec::from([
                USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE,
                kind,
                value,
                0,
                bound.control,
                0,
                length,
                0,
            ]);
            if speed {
                // Both ways.
                let rate = bitrate(bound.gadget.speed()).to_le_bytes();
                message.extend([rate, rate].concat());
            }
            request.fill(&message);
            request
        };
        if let Err(failed) = bound.notify.queue(request) {
            self.notices.lock().request = Some(failed.request);
        }
    }

    /// `ncm_notify_complete`.
    fn notified(&self, request: Box<Request>) {
        {
            let mut notices = self.notices.lock();
            if matches!(request.status, Err(error) if error == ECONNRESET || error == ESHUTDOWN) {
                notices.next = Notice::None;
            }
            notices.request = Some(request);
        }
        self.send_notice();
    }

    fn opened(&self, is_open: bool) {
        self.notices.lock().is_open = is_open;
        self.notify();
    }
}

impl Framing for Port {
    fn sizes(&self) -> (usize, usize) {
        (NTB_DEFAULT_IN_SIZE, NTB_OUT_SIZE)
    }

    fn filter(&self) -> u16 {
        self.settings.lock().filter
    }

    fn begin(&self, buf: &mut [u8]) -> Pack {
        let settings = *self.settings.lock();
        ntb::begin(settings.format, buf, settings.in_size)
    }

    fn add(&self, pack: &mut Pack, buf: &mut [u8], frame: &[u8]) -> bool {
        ntb::add(pack, buf, frame)
    }

    fn has_room(&self, pack: &Pack, len: usize) -> bool {
        ntb::has_room(pack, len)
    }

    fn finish(&self, pack: Pack, buf: &mut [u8]) -> (usize, bool) {
        let len = ntb::finish(&pack, buf);
        // The host knows the end of a block of the size it set.
        (len, len != pack.limit)
    }

    fn unwrap(&self, transfer: &[u8]) -> Result<Vec<Range<usize>>> {
        let format = self.settings.lock().format;
        ntb::parse(format, transfer, self.max_segment_size)
    }

    /// `ncm_open`.
    fn open(&self) {
        self.opened(true);
    }

    /// `ncm_close`.
    fn close(&self) {
        self.opened(false);
    }
}

impl Ncm {
    /// The function with its network interface.
    pub fn new(options: &Options) -> Result<Arc<Ncm>> {
        let ether = Arc::new(Ncm::interface(options)?);
        Ok(Ncm::with_interface(ether, options.max_segment_size))
    }

    /// The network interface for functions with these options.
    pub fn interface(options: &Options) -> Result<Ether> {
        let size = options.max_segment_size;
        if size <= ETH_HLEN || size > MAX_DATAGRAM_SIZE {
            return Err(EINVAL);
        }
        Ether::new(&u_ether::Options {
            mtu: size - ETH_HLEN,
            ..options.ether.clone()
        })
    }

    /// The function for the interface `ether`, which several functions can
    /// share as long as the host turns on one at a time.
    pub fn with_interface(ether: Arc<Ether>, max_segment_size: usize) -> Arc<Ncm> {
        Arc::new(Ncm {
            ether,
            port: Arc::new(Port {
                max_segment_size,
                bound: SpinLock::__new(None),
                settings: SpinLock::__new(DEFAULT_SETTINGS),
                notices: SpinLock::__new(Notices {
                    next: Notice::None,
                    is_open: false,
                    request: None,
                }),
            }),
            active: Mutex::__new(false),
        })
    }

    /// The function's network interface.
    pub fn ether(&self) -> &Ether {
        &self.ether
    }

    /// The host's address as the descriptor's string has it
    /// (`gether_get_host_addr_cdc`).
    fn host_address(&self) -> String {
        self.ether
            .host_mac()
            .map(|byte| alloc::format!("{byte:02X}"))
            .concat()
    }

    fn deactivate(&self, active: &mut bool) {
        if core::mem::take(active) {
            self.ether.disconnect();
            *self.port.settings.lock() = DEFAULT_SETTINGS;
        }
    }
}

/// A class descriptor: its length and type before `body`.
fn class(body: &[u8]) -> Descriptor {
    let mut bytes = Vec::from([body.len() as u8 + 2, USB_DT_CS_INTERFACE]);
    bytes.extend(body);
    Descriptor::Other(bytes)
}

/// The descriptors (`ncm_fs_function`, `ncm_hs_function`) with these
/// interfaces, strings and endpoints.
fn descriptors(
    (control, data): (u8, u8),
    [control_name, mac, data_name, name]: [u8; 4],
    max_segment_size: usize,
    [notify, bulk_in, bulk_out]: [EndpointDescriptor; 3],
) -> Vec<Descriptor> {
    // Subtypes of a CDC class descriptor.
    const HEADER: u8 = 0;
    const UNION: u8 = 6;
    const ETHERNET: u8 = 0x0f;
    const NCM: u8 = 0x1a;
    let [size, size_high] = (max_segment_size as u16).to_le_bytes();
    let data_interface = InterfaceDescriptor {
        bInterfaceNumber: data,
        bAlternateSetting: 0,
        bNumEndpoints: 0,
        bInterfaceClass: USB_CLASS_CDC_DATA,
        bInterfaceSubClass: 0,
        bInterfaceProtocol: USB_CDC_NCM_PROTO_NTB,
        iInterface: data_name,
    };
    Vec::from([
        Descriptor::Association(InterfaceAssociation {
            bFirstInterface: control,
            bInterfaceCount: 2,
            bFunctionClass: USB_CLASS_COMM,
            bFunctionSubClass: USB_CDC_SUBCLASS_NCM,
            bFunctionProtocol: USB_CDC_PROTO_NONE,
            iFunction: name,
        }),
        Descriptor::Interface(InterfaceDescriptor {
            bInterfaceNumber: control,
            bAlternateSetting: 0,
            bNumEndpoints: 1,
            bInterfaceClass: USB_CLASS_COMM,
            bInterfaceSubClass: USB_CDC_SUBCLASS_NCM,
            bInterfaceProtocol: USB_CDC_PROTO_NONE,
            iInterface: control_name,
        }),
        // CDC 1.10.
        class(&[HEADER, 0x10, 0x01]),
        class(&[UNION, control, data]),
        // No statistics, no filters of groups or patterns.
        class(&[ETHERNET, mac, 0, 0, 0, 0, size, size_high, 0, 0, 0]),
        // NCM 1.0.
        class(&[NCM, 0x00, 0x01, NCAPS]),
        Descriptor::Endpoint(notify),
        Descriptor::Interface(data_interface),
        Descriptor::Interface(InterfaceDescriptor {
            bAlternateSetting: 1,
            bNumEndpoints: 2,
            ..data_interface
        }),
        Descriptor::Endpoint(bulk_in),
        Descriptor::Endpoint(bulk_out),
    ])
}

impl Function for Ncm {
    fn name(&self) -> &'static str {
        "ncm"
    }

    /// `ncm_bind`.
    fn bind(&self, binding: &mut Binding<'_>) -> Result<Descriptors> {
        let strings = [
            binding.string_id("CDC Network Control Model (NCM)")?,
            binding.string_id(&self.host_address())?,
            binding.string_id("CDC Network Data")?,
            binding.string_id("CDC NCM")?,
        ];
        let interfaces = (binding.interface_id()?, binding.interface_id()?);
        let mut fs_in = EndpointDescriptor {
            bEndpointAddress: USB_DIR_IN,
            bmAttributes: USB_ENDPOINT_XFER_BULK,
            wMaxPacketSize: 0,
            bInterval: 0,
        };
        let mut fs_out = EndpointDescriptor {
            bEndpointAddress: USB_DIR_OUT,
            ..fs_in
        };
        let ep_in = binding.ep(&mut fs_in)?;
        let ep_out = binding.ep(&mut fs_out)?;
        let mut fs_notify = EndpointDescriptor {
            bEndpointAddress: USB_DIR_IN,
            bmAttributes: USB_ENDPOINT_XFER_INT,
            wMaxPacketSize: NCM_STATUS_BYTECOUNT,
            bInterval: NCM_STATUS_INTERVAL_MS,
        };
        let notify = binding.ep(&mut fs_notify)?;
        let port: Weak<Port> = Arc::downgrade(&self.port);
        let complete: Complete = Arc::new(move |_ep, request| {
            if let Some(port) = port.upgrade() {
                port.notified(request);
            }
        });
        let request = notify.alloc_request(usize::from(NCM_STATUS_BYTECOUNT), complete)?;
        self.port.notices.lock().request = Some(request);
        pr_debug!(
            "ncm {}: IN/{} OUT/{} NOTIFY/{}\n",
            self.ether.name(),
            ep_in.name(),
            ep_out.name(),
            notify.name()
        );
        *self.port.bound.lock() = Some(Arc::new(Bound {
            gadget: binding.gadget().clone(),
            control: interfaces.0,
            data: interfaces.1,
            notify,
            ep_in,
            ep_out,
        }));
        let at_high_speed = |desc: EndpointDescriptor| EndpointDescriptor {
            wMaxPacketSize: 512,
            ..desc
        };
        let size = self.port.max_segment_size;
        Ok(Descriptors {
            full: Some(descriptors(
                interfaces,
                strings,
                size,
                [fs_notify, fs_in, fs_out],
            )),
            high: Some(descriptors(
                interfaces,
                strings,
                size,
                [
                    EndpointDescriptor {
                        bInterval: HS_STATUS_INTERVAL,
                        ..fs_notify
                    },
                    at_high_speed(fs_in),
                    at_high_speed(fs_out),
                ],
            )),
        })
    }

    /// `ncm_unbind`.
    fn unbind(&self) {
        *self.port.bound.lock() = None;
        self.port.notices.lock().request = None;
    }

    /// `ncm_set_alt`.
    fn set_alt(&self, on: &Active<'_>, interface: u8, alt: u8) -> Result {
        let bound = self.port.bound()?;
        if interface == bound.control && alt == 0 {
            bound.notify.disable()?;
            on.configure(&bound.notify)?;
            bound.notify.enable()
        } else if interface == bound.data && alt <= 1 {
            {
                let mut active = self.active.lock();
                // Whichever it is, the function starts over.
                self.deactivate(&mut active);
                if alt == 1 {
                    on.configure(&bound.ep_in)?;
                    on.configure(&bound.ep_out)?;
                    self.port.settings.lock().filter = DEFAULT_FILTER;
                    self.ether.connect(Gether {
                        gadget: on.gadget.clone(),
                        ep_in: bound.ep_in.clone(),
                        ep_out: bound.ep_out.clone(),
                        framing: self.port.clone(),
                    })?;
                    *active = true;
                }
            }
            self.port.notify();
            Ok(())
        } else {
            Err(EINVAL)
        }
    }

    /// `ncm_get_alt`.
    fn get_alt(&self, interface: u8) -> Option<u8> {
        let data = self.port.bound().ok()?.data;
        Some(u8::from(interface == data && *self.active.lock()))
    }

    /// `ncm_disable`.
    fn disable(&self) {
        self.deactivate(&mut self.active.lock());
        if let Ok(bound) = self.port.bound() {
            let _ = bound.notify.disable();
        }
    }

    /// `ncm_setup`.
    fn setup(&self, request: &CtrlRequest) -> Result<Setup> {
        const OUT: u8 = USB_DIR_OUT | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
        const IN: u8 = USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
        if request.wIndex != u16::from(self.port.bound()?.control) {
            return Err(EOPNOTSUPP);
        }
        let mut settings = self.port.settings.lock();
        let format = &mut settings.format;
        let flag = |value: bool| Setup::Reply(Vec::from(u16::from(value).to_le_bytes()));
        Ok(
            match (
                request.bRequestType,
                request.bRequest,
                request.wValue,
                request.wLength,
            ) {
                (OUT, USB_CDC_SET_ETHERNET_PACKET_FILTER, filter, 0) => {
                    settings.filter = filter;
                    Setup::Reply(Vec::new())
                }
                (IN, USB_CDC_GET_NTB_PARAMETERS, 0, 1..) => Setup::Reply(ntb_parameters()),
                (IN, USB_CDC_GET_NTB_INPUT_SIZE, 0, 4..) => {
                    Setup::Reply(Vec::from((settings.in_size as u32).to_le_bytes()))
                }
                (OUT, USB_CDC_SET_NTB_INPUT_SIZE, 0, 4) => Setup::Receive,
                (IN, USB_CDC_GET_NTB_FORMAT, 0, 2..) => flag(format.wide),
                (OUT, USB_CDC_SET_NTB_FORMAT, wide @ 0..=1, 0) => {
                    format.wide = wide == 1;
                    Setup::Reply(Vec::new())
                }
                (IN, USB_CDC_GET_CRC_MODE, 0, 2..) => flag(format.crc),
                (OUT, USB_CDC_SET_CRC_MODE, crc @ 0..=1, 0) => {
                    format.crc = crc == 1;
                    Setup::Reply(Vec::new())
                }
                _ => return Err(EOPNOTSUPP),
            },
        )
    }

    /// `ncm_ep0out_complete`: the size of the blocks the host takes.
    fn setup_data(&self, _request: &CtrlRequest, data: &[u8]) -> Result {
        let size = u32::from_le_bytes(data.try_into().map_err(|_| EINVAL)?) as usize;
        if !(USB_CDC_NCM_NTB_MIN_IN_SIZE..=NTB_DEFAULT_IN_SIZE).contains(&size) {
            return Err(EINVAL);
        }
        self.port.settings.lock().in_size = size;
        Ok(())
    }

    fn suspend(&self) {
        self.ether.suspend();
    }

    fn resume(&self) {
        self.ether.resume();
    }
}
