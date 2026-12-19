// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the RSC and the RPMh client API against a simulated
//! RSC.

use std::boxed::Box;
use std::sync::Mutex;

use kernel::device::Core;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;

use crate::rpmh;
use crate::rpmh_rsc::{RpmhState, TcsCmd};

use crate::testing::{fake_rsc, rsc_tree, sent};

const TCS_BASE: usize = 0xd00;
const TCS_STRIDE: usize = 672;

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    rsc_tree(|tree| {
        tree.begin("clock-controller");
        tree.strings("compatible", &["test,rpmh-client"]);
        tree.end();
    })
}

static CLIENT_RESULT: Mutex<Option<core::result::Result<u32, Error>>> = Mutex::new(None);

struct Client;

kernel::of_device_table!(
    CLIENT_TABLE,
    (),
    [(kernel::of::DeviceId::new(c"test,rpmh-client"), ())]
);

impl platform::Driver for Client {
    type IdInfo = ();
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<kernel::of::IdTable<()>> = Some(&CLIENT_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        let dev = pdev.as_ref();
        let result = (|| {
            let vote = [
                TcsCmd {
                    addr: 0x30000,
                    data: 3,
                    wait: false,
                },
                TcsCmd {
                    addr: 0x30010,
                    data: 1,
                    wait: true,
                },
            ];
            rpmh::rpmh_write(dev, RpmhState::ActiveOnly, &vote)?;
            // Sleep and wake votes are only cached.
            rpmh::rpmh_write(
                dev,
                RpmhState::Sleep,
                &[TcsCmd {
                    addr: 0x30000,
                    data: 0,
                    wait: false,
                }],
            )?;
            let mut read = TcsCmd {
                addr: 0x30020,
                data: 0,
                wait: false,
            };
            rpmh::rpmh_read(dev, &mut read)?;
            Ok(read.data)
        })();
        *CLIENT_RESULT.lock().unwrap() = Some(result);
        Ok(())
    }
}

static CLIENT: Adapter<Client> = Adapter::new("rpmh-client");

#[test]
fn clients_vote_through_the_rsc() {
    let _region = fake_rsc();
    crate::cmd_db::tests::install_test_db();

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&CLIENT);
    bus.populate(tree());
    crate::rpmh_rsc::THIS_MODULE.init_on(bus);
    let devices = bus.devices();
    assert!(
        devices.iter().any(|(name, _, driver)| name.to_str() == Ok("179c0000.rsc") && *driver == Some("rpmh")),
        "{:?}",
        devices.iter().map(|(name, _, driver)| (name.clone(), *driver)).collect::<Vec<_>>()
    );
    assert_eq!(*CLIENT_RESULT.lock().unwrap(), Some(Ok(0x1234)));
    let sent = sent();
    // TCSes are numbered in the order of qcom,tcs-config: active 0-1,
    // sleep 2-4, wake 5-7.
    assert_eq!(sent[0], (0, 0x30000, 3));
    assert_eq!(sent[1], (0, 0x30010, 1));
    assert_eq!(
        sent.len(),
        3,
        "the sleep vote is cached, not sent: {sent:?}"
    );

    // The cached sleep vote and its wake value go to the sleep and wake
    // TCSes on a flush.
    let drv = crate::rpmh_rsc::controller("/rsc@179c0000").unwrap();
    crate::rpmh::rpmh_flush(&drv).unwrap();
    let command = |tcs: usize, reg: usize| _region.get(TCS_BASE + tcs * TCS_STRIDE + reg, 4) as u32;
    assert_eq!(
        (command(2, 0x34), command(2, 0x38)),
        (0x30000, 0),
        "sleep set"
    );
    assert_eq!(
        (command(5, 0x34), command(5, 0x38)),
        (0x30000, 3),
        "wake set"
    );
    assert_eq!(command(2, 0x1c) & 1, 1, "the sleep command is enabled");
}
