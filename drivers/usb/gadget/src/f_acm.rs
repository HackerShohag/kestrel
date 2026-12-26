// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2003 Al Borchers (alborchers@steinerpoint.com)
// Copyright (C) 2008 by David Brownell
// Copyright (C) 2008 by Nokia Corporation
// Copyright (C) 2009 by Samsung Electronics
// Author: Michal Nazarewicz (mina86@mina86.com)

// Translated in part from Linux 7.3.5's
// drivers/usb/gadget/function/f_acm.c, which is GPL-2.0+.

//! A serial port as a USB function: the abstract control model of the
//! communications device class (CDC ACM), which every system has a driver
//! for (Linux's calls the port `/dev/ttyACM0`).
//!
//! The function has two interfaces. The control interface takes the line's
//! settings, which are only remembered, and its interrupt endpoint tells
//! the host whether a program has the port open. The data interface has
//! the port's two bulk endpoints ([`u_serial`](crate::u_serial)).

use alloc::boxed::Box;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use kernel::error::{EINVAL, ENODEV, EOPNOTSUPP, ESHUTDOWN, Result};
use kernel::prelude::*;
use kernel::sync::SpinLock;
use kernel::usb::ch9::*;
use kernel::usb::gadget::{Complete, Ep, Request};

use crate::composite::{Active, Binding, Descriptors, Function, Setup};
use crate::u_serial::{self, Gserial, Line, Protocol};

const USB_CDC_SUBCLASS_ACM: u8 = 0x02;
/// The protocol that says "AT commands", which hosts expect.
pub(crate) const USB_CDC_ACM_PROTO_AT_V25TER: u8 = 1;

const USB_CDC_REQ_SET_LINE_CODING: u8 = 0x20;
const USB_CDC_REQ_GET_LINE_CODING: u8 = 0x21;
const USB_CDC_REQ_SET_CONTROL_LINE_STATE: u8 = 0x22;
const USB_CDC_REQ_SEND_BREAK: u8 = 0x23;

const USB_CDC_NOTIFY_SERIAL_STATE: u8 = 0x20;
const USB_CDC_SERIAL_STATE_DCD: u16 = 1 << 0;
const USB_CDC_SERIAL_STATE_DSR: u16 = 1 << 1;
const USB_CDC_SERIAL_STATE_BREAK: u16 = 1 << 2;

/// The host hears of changes at most this often.
const GS_NOTIFY_INTERVAL_MS: u8 = 32;
/// Eight bytes of notification and two of state.
const GS_NOTIFY_MAXPACKET: u16 = 10;
/// The same interval at high speed: 2^(n-1) microframes
/// (`USB_MS_TO_HS_INTERVAL`).
const HS_NOTIFY_INTERVAL: u8 = (GS_NOTIFY_INTERVAL_MS as u32 * 8).ilog2() as u8 + 1;

/// 9600 baud, 8 data bits, no parity, 1 stop bit
/// (`struct usb_cdc_line_coding`).
const DEFAULT_LINE_CODING: [u8; 7] = [0x80, 0x25, 0, 0, 0, 0, 8];

/// What the function has while it is bound.
struct Bound {
    control: u8,
    data: u8,
    notify: Arc<Ep>,
    ep_in: Arc<Ep>,
    ep_out: Arc<Ep>,
}

struct Notices {
    serial_state: u16,
    /// The one notification, unless it is on its way.
    request: Option<Box<Request>>,
    /// The state changed while it was.
    pending: bool,
}

/// The function, Linux's `struct f_acm`.
pub struct Acm {
    line: Arc<Line>,
    /// The protocol the control interface claims.
    protocol: u8,
    bound: SpinLock<Option<Arc<Bound>>>,
    line_coding: SpinLock<[u8; 7]>,
    /// DTR and RTS as the host set them.
    handshake: SpinLock<u16>,
    notices: SpinLock<Notices>,
    me: Weak<Acm>,
}

impl Acm {
    /// The function with the next free serial port.
    pub fn new() -> Result<Arc<Acm>> {
        let line = Arc::new(u_serial::alloc_line()?);
        Ok(Acm::with_line(line, USB_CDC_ACM_PROTO_AT_V25TER))
    }

    /// The function for the serial port `line`, which several functions can
    /// share as long as the host turns on one at a time.
    pub fn with_line(line: Arc<Line>, protocol: u8) -> Arc<Acm> {
        Arc::new_cyclic(|me| Acm {
            line,
            protocol,
            bound: SpinLock::__new(None),
            line_coding: SpinLock::__new(DEFAULT_LINE_CODING),
            handshake: SpinLock::__new(0),
            notices: SpinLock::__new(Notices {
                serial_state: 0,
                request: None,
                pending: false,
            }),
            me: me.clone(),
        })
    }

    /// The function's serial port.
    pub fn line(&self) -> &Line {
        &self.line
    }

    /// The line's settings as the host left them.
    pub fn line_coding(&self) -> [u8; 7] {
        *self.line_coding.lock()
    }

    /// DTR (bit 0) and RTS (bit 1) as the host left them.
    pub fn handshake(&self) -> u16 {
        *self.handshake.lock()
    }

    fn bound(&self) -> Result<Arc<Bound>> {
        self.bound.lock().clone().ok_or(ENODEV)
    }

    /// Tell the host the state of the port (`acm_notify_serial_state`).
    fn notify(&self) {
        let Ok(bound) = self.bound() else { return };
        let request = {
            let mut notices = self.notices.lock();
            let Some(mut request) = notices.request.take() else {
                notices.pending = true;
                return;
            };
            notices.pending = false;
            let mut message = Vec::from([
                USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE,
                USB_CDC_NOTIFY_SERIAL_STATE,
                0,
                0,
                bound.control,
                0,
                2,
                0,
            ]);
            message.extend(notices.serial_state.to_le_bytes());
            request.fill(&message);
            request
        };
        // Not configured any more: the host learns the state next time.
        if let Err(failed) = bound.notify.queue(request) {
            self.notices.lock().request = Some(failed.request);
        }
    }

    /// `acm_cdc_notify_complete`.
    fn notified(&self, request: Box<Request>) {
        let again = {
            let mut notices = self.notices.lock();
            let gone = request.status == Err(ESHUTDOWN);
            notices.request = Some(request);
            notices.pending && !gone
        };
        if again {
            self.notify();
        }
    }

    fn change_state(&self, set: u16, clear: u16) {
        {
            let mut notices = self.notices.lock();
            notices.serial_state = notices.serial_state & !clear | set;
        }
        self.notify();
    }
}

/// Tells the host whether the port is open (`acm_connect`,
/// `acm_disconnect`).
struct Notifier(Weak<Acm>);

const PORT_OPEN: u16 = USB_CDC_SERIAL_STATE_DSR | USB_CDC_SERIAL_STATE_DCD;

impl Protocol for Notifier {
    fn connect(&self) {
        if let Some(acm) = self.0.upgrade() {
            acm.change_state(PORT_OPEN, 0);
        }
    }

    fn disconnect(&self) {
        if let Some(acm) = self.0.upgrade() {
            acm.change_state(0, PORT_OPEN);
        }
    }
}

/// A class descriptor: its length and type before `body`.
fn class(body: &[u8]) -> Descriptor {
    let mut bytes = Vec::from([body.len() as u8 + 2, USB_DT_CS_INTERFACE]);
    bytes.extend(body);
    Descriptor::Other(bytes)
}

/// The descriptors (`acm_fs_function`, `acm_hs_function`) with these
/// interfaces, strings and endpoints.
fn descriptors(
    protocol: u8,
    (control, data): (u8, u8),
    [control_name, data_name, name]: [u8; 3],
    [notify, bulk_in, bulk_out]: [EndpointDescriptor; 3],
) -> Vec<Descriptor> {
    // Subtypes of a CDC class descriptor.
    const HEADER: u8 = 0;
    const CALL_MANAGEMENT: u8 = 1;
    const ACM: u8 = 2;
    const UNION: u8 = 6;
    /// It knows the line's settings and state (`USB_CDC_CAP_LINE`).
    const CAP_LINE: u8 = 2;
    Vec::from([
        Descriptor::Association(InterfaceAssociation {
            bFirstInterface: control,
            bInterfaceCount: 2,
            bFunctionClass: USB_CLASS_COMM,
            bFunctionSubClass: USB_CDC_SUBCLASS_ACM,
            bFunctionProtocol: protocol,
            iFunction: name,
        }),
        Descriptor::Interface(InterfaceDescriptor {
            bInterfaceNumber: control,
            bAlternateSetting: 0,
            bNumEndpoints: 1,
            bInterfaceClass: USB_CLASS_COMM,
            bInterfaceSubClass: USB_CDC_SUBCLASS_ACM,
            bInterfaceProtocol: protocol,
            iInterface: control_name,
        }),
        // CDC 1.10.
        class(&[HEADER, 0x10, 0x01]),
        class(&[CALL_MANAGEMENT, 0, data]),
        class(&[ACM, CAP_LINE]),
        class(&[UNION, control, data]),
        Descriptor::Endpoint(notify),
        Descriptor::Interface(InterfaceDescriptor {
            bInterfaceNumber: data,
            bAlternateSetting: 0,
            bNumEndpoints: 2,
            bInterfaceClass: USB_CLASS_CDC_DATA,
            bInterfaceSubClass: 0,
            bInterfaceProtocol: 0,
            iInterface: data_name,
        }),
        Descriptor::Endpoint(bulk_in),
        Descriptor::Endpoint(bulk_out),
    ])
}

impl Function for Acm {
    fn name(&self) -> &'static str {
        "acm"
    }

    /// `acm_bind`.
    fn bind(&self, binding: &mut Binding<'_>) -> Result<Descriptors> {
        let strings = [
            binding.string_id("CDC Abstract Control Model (ACM)")?,
            binding.string_id("CDC ACM Data")?,
            binding.string_id("CDC Serial")?,
        ];
        let interfaces = (binding.interface_id()?, binding.interface_id()?);
        let bulk = EndpointDescriptor {
            bEndpointAddress: USB_DIR_IN,
            bmAttributes: USB_ENDPOINT_XFER_BULK,
            wMaxPacketSize: 0,
            bInterval: 0,
        };
        let mut fs_in = bulk;
        let ep_in = binding.ep(&mut fs_in)?;
        let mut fs_out = EndpointDescriptor {
            bEndpointAddress: USB_DIR_OUT,
            ..bulk
        };
        let ep_out = binding.ep(&mut fs_out)?;
        let mut fs_notify = EndpointDescriptor {
            bEndpointAddress: USB_DIR_IN,
            bmAttributes: USB_ENDPOINT_XFER_INT,
            wMaxPacketSize: GS_NOTIFY_MAXPACKET,
            bInterval: GS_NOTIFY_INTERVAL_MS,
        };
        let notify = binding.ep(&mut fs_notify)?;
        let me = self.me.clone();
        let complete: Complete = Arc::new(move |_ep, request| {
            if let Some(acm) = me.upgrade() {
                acm.notified(request);
            }
        });
        let request = notify.alloc_request(usize::from(GS_NOTIFY_MAXPACKET), complete)?;
        self.notices.lock().request = Some(request);
        pr_debug!(
            "acm ttyGS{}: IN/{} OUT/{} NOTIFY/{}\n",
            self.line.number(),
            ep_in.name(),
            ep_out.name(),
            notify.name()
        );
        *self.bound.lock() = Some(Arc::new(Bound {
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
        Ok(Descriptors {
            full: Some(descriptors(
                self.protocol,
                interfaces,
                strings,
                [fs_notify, fs_in, fs_out],
            )),
            high: Some(descriptors(
                self.protocol,
                interfaces,
                strings,
                [
                    EndpointDescriptor {
                        bInterval: HS_NOTIFY_INTERVAL,
                        ..fs_notify
                    },
                    at_high_speed(fs_in),
                    at_high_speed(fs_out),
                ],
            )),
        })
    }

    /// `acm_unbind`.
    fn unbind(&self) {
        *self.bound.lock() = None;
        self.notices.lock().request = None;
    }

    /// `acm_set_alt`.
    fn set_alt(&self, active: &Active<'_>, interface: u8, _alt: u8) -> Result {
        let bound = self.bound()?;
        if interface == bound.control {
            bound.notify.disable()?;
            active.configure(&bound.notify)?;
            bound.notify.enable()
        } else if interface == bound.data {
            self.line.disconnect();
            active.configure(&bound.ep_in)?;
            active.configure(&bound.ep_out)?;
            self.line.connect(Gserial {
                gadget: active.gadget.clone(),
                ep_in: bound.ep_in.clone(),
                ep_out: bound.ep_out.clone(),
                protocol: Arc::new(Notifier(self.me.clone())),
            })
        } else {
            Err(EINVAL)
        }
    }

    /// `acm_disable`.
    fn disable(&self) {
        self.line.disconnect();
        if let Ok(bound) = self.bound() {
            let _ = bound.notify.disable();
        }
    }

    /// `acm_setup`.
    fn setup(&self, request: &CtrlRequest) -> Result<Setup> {
        const OUT: u8 = USB_DIR_OUT | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
        const IN: u8 = USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
        if request.wIndex != u16::from(self.bound()?.control) {
            return Err(EOPNOTSUPP);
        }
        match (request.bRequestType, request.bRequest) {
            (OUT, USB_CDC_REQ_SET_LINE_CODING)
                if usize::from(request.wLength) == DEFAULT_LINE_CODING.len() =>
            {
                Ok(Setup::Receive)
            }
            (IN, USB_CDC_REQ_GET_LINE_CODING) => Ok(Setup::Reply(Vec::from(self.line_coding()))),
            (OUT, USB_CDC_REQ_SET_CONTROL_LINE_STATE) => {
                *self.handshake.lock() = request.wValue;
                Ok(Setup::Reply(Vec::new()))
            }
            // The host may well ask the device to say that it sees a break.
            (OUT, USB_CDC_REQ_SEND_BREAK) => {
                if request.wValue != 0 {
                    self.change_state(USB_CDC_SERIAL_STATE_BREAK, 0);
                } else {
                    self.change_state(0, USB_CDC_SERIAL_STATE_BREAK);
                }
                Ok(Setup::Reply(Vec::new()))
            }
            _ => Err(EOPNOTSUPP),
        }
    }

    /// `acm_complete_set_line_coding`: remember it.
    fn setup_data(&self, _request: &CtrlRequest, data: &[u8]) -> Result {
        *self.line_coding.lock() = data.try_into().map_err(|_| EINVAL)?;
        Ok(())
    }

    fn suspend(&self) {
        self.line.suspend();
    }

    fn resume(&self) {
        self.line.resume();
    }
}
