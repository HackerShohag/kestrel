<!-- SPDX-License-Identifier: GPL-2.0-only -->

<!-- Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com> -->

# Driver status

This page tracks every driver and driver framework Kestrel has or plans, so that it is easy to see what works on which machine and what comes next. Update it with every driver that lands.

## How drivers come to Kestrel

- **Route A (`kestrel-rfl`):** Linux's Rust drivers, built against `kestrel-rfl`, Kestrel's own implementation of the API of Linux's Rust `kernel` crate. They come over with small patches: Kestrel allows `unsafe` only in its core, so the few `unsafe` calls in such a driver are replaced with safe equivalents, and the patches are listed with the driver.
- **Route B (translated):** a Linux C driver rewritten by hand in safe Rust, keeping its structure, from Linux 7.3.5 (`cargo xtask linux-source`). New translations are written against the `kestrel-rfl` API, so they look like Linux's Rust drivers.
- **Own:** written for Kestrel, not from a Linux driver.

The plan, chosen on 2026-12-01: first `kestrel-rfl`, then the OnePlus 6 drivers needed to boot and use a shell, then the virtio drivers for QEMU (the exit gate of Stage 5), then everything else.

States: **done** (merged and tested on the target), **in progress**, **todo**, **later** (planned after the current tier).

## Frameworks (`kestrel-rfl` and Kestrel's own)

| Framework | What it provides | Milestone | State |
| --- | --- | --- | --- |
| `kestrel-driver` (`drivers/base`) | Typed registers and DMA memory, PCI matching and probe, MSI/MSI-X/INTx | 5.1 | done |
| `kestrel-rfl` foundation (`rust/kernel`, `rust/macros`) | Errors, allocation, strings and formatting, printing, initialisers, locks, devices and properties, OF/ACPI tables, platform bus, `Devres`, `IoMem`, interrupts, delays | 5.2 | done |
| RTC class | `kernel::rtc`, `/dev/rtcN`, the wall clock | 5.3 | done |
| Clock framework | `kernel::clk`: consumers (Linux's Rust API) and providers (Kestrel's, shaped like Linux's `clk_ops`), fixed clocks from the device tree | 5.4 | done |
| Register maps | `kernel::regmap` (Kestrel's, shaped like Linux's C `regmap`): MMIO and bus backends | 5.4 | done |
| Reset controllers, power domains | `kernel::reset` and `kernel::pm_domain` (Kestrel's, shaped like Linux's C APIs): controllers and consumers, generic power domains with subdomains and performance votes, attached by the platform bus before probe | 5.4 | done |
| Regulators | `kernel::regulator`: consumers (Linux's Rust API) and providers (Kestrel's, shaped like Linux's C API) with Linux's rules for machine constraints, enable counts, voltage requests, loads and modes, supplies, enable GPIOs | 5.5 | done, works on the phone. Coupled regulators, suspend states, protection limits and late cleanup of unused regulators left out |
| Interrupt domains | `kernel::irq::domain`: interrupt controllers behind the GIC, virtual interrupt numbers, level and edge flows, device tree mapping | 5.5 | done, works on the phone |
| Pin control and GPIO | `kernel::pinctrl` (pin ownership, mux and generic configuration from the device tree, states selected by the platform bus before probe, hogs) and `kernel::gpio` (chips, consumer descriptors with Linux's polarity rules, reserved lines, lines locked as interrupts) | 5.5 | done, works on the phone |
| SPMI bus | `kernel::spmi` (Kestrel's, shaped like Linux's C API): controllers, devices by USID, register access, and a regmap over it | 5.6 | done, works on the phone |
| Input | `kernel::input` (Kestrel's, shaped like Linux's input core): keys, switches and absolute axes with Linux's event filtering and frames; `/dev/input/eventN` with Linux's evdev ioctls | 5.6 | done, end to end on QEMU `virt` (the power button); binds on the phone. Multi-touch slots and autorepeat since 5.19. Force feedback left out; devices registered after boot get no `/dev/input` node yet |
| Reboot notifiers, reboot mode | `kernel::reboot` (`register_reboot_notifier`, `kernel_restart`) and the reboot-mode library (`mode-*` properties) | 5.6 | done, works on the phone (`reboot=30,bootloader` restarts into fastboot). No sysfs |
| I2C bus | `kernel::i2c`: adapters numbered from their `i2cN` aliases, clients from the device tree, `i2c_transfer`, SMBus emulated over messages, Linux's Rust I2C client API (its two samples unchanged); `/dev/i2c-N` in `kestrel-linux` | 5.7 | done, works on the phone (fuel gauge read on i2c-10). No interrupts for I2C clients yet, no `i2c-stub` |
| Serial | `kernel::serial`: UART drivers and ports, a transmit buffer, received bytes handed on without calling back into the driver, settings and modem lines; ports as terminals (`/dev/ttyMSM0`, `/dev/ttyHSn`) in `kestrel-linux` | 5.7 | done, works on the phone (debug UART in loopback). No kernel console on a port, no `TIOCMGET`/`TIOCMSET` ioctls yet |
| IOMMU (SMMUv2) | DMA confinement on the phone (in the core); `kernel::dma` (Linux's Rust DMA API: coherent allocations and masks) on top | 5.8 | done, works on the phone (the GENI engines' DMA; a read of a freed buffer is blocked and reported) |
| PCI drivers | `kernel::pci` (Linux's Rust PCI API): drivers and ID tables, BARs, bus mastering, interrupt vectors, configuration space, DMA through the IOMMU | 5.9 | done, drives QEMU's `edu` and UFS (MSI on x86, the pin on AArch64) |
| SCSI disk, partitions | `kernel::scsi` (Kestrel's, shaped like Linux's midlayer: hosts, commands, LUN scans, error handling, read-only hosts) with `sd` translated in part; `kestrel-blk` GPT partitions (from Linux's `efi.c`), read-only disks, disks by name (`genhd`) | 5.9 | done, works on the phone (six logical units, 103 partitions) and on QEMU's UFS disk |
| Generic PHYs | `kernel::phy` (Kestrel's, shaped like Linux's generic PHY framework): providers by node, consumers by name, Linux's init and power counts | 5.9 | done, works on the phone |
| Thermal, cpufreq, OPP | `kernel::thermal` (Kestrel's, shaped like Linux's thermal core: zones from `thermal-zones`, trips, `step_wise`, cooling maps), `kernel::cpufreq`, `kernel::opp`, `kernel::cpu`, `kernel::cpumask` (Linux's Rust APIs; governors including `schedutil`; OPP `required-opps` voted in power domains), `kernel::sysfs` | 5.10 | done, works on the phone |
| `sync_state`, late cleanups | `kernel::driver::sync_state` (fw_devlink's `sync_state`, strict), and what Linux turns off late in boot: unused clocks (`clk_disable_unused`), power domains (`genpd_power_off_unused`, with `stay_on` until `sync_state`) and regulators (`regulator_late_cleanup`, 30 s on) | 5.11 | done, works on the phone (23 unused clocks off; the power domains wait for `sync_state`; no regulator is left unused) |
| virtio | `kernel::virtio` (Kestrel's, shaped like Linux's C virtio API: the bus, drivers, feature negotiation, configuration reads) and `kernel::virtio::ring` (the split ring, translated from `virtio_ring.c`) | 5.12, 5.15 | done, drives QEMU's virtio-rng in the self-test. Only virtio 1.0 devices behind the IOMMU. Split and packed rings, indirect descriptors, one queue reset alone, shutdown before the machine goes down (5.15) |
| Block (multi-queue) API of `kestrel-rfl` | For `rnull`, virtio-blk and NVMe: `kernel::block::mq` (Linux's Rust API on `kestrel-blk`), with `kernel::configfs` and `module!` for `rnull` | 5.13 | done: virtio-blk and Linux's `rnull` run on it |
| Network PHY API | For Linux's Rust PHY drivers: `kernel::net::phy` on a translation of phylib's generic code, Kestrel's MDIO bus side | 5.14 | done, in host tests and the self-test (no machine of ours has an MDIO bus). Left out: EEE, BASE-T1, master/slave, cable tests, paged access, PHY interrupts, SFP |
| USB gadget | `kernel::usb::gadget` (Kestrel's, shaped like Linux's C gadget API: controllers, endpoints, owned requests, gadget drivers) and `kestrel-usb-gadget` (composite devices, CDC-ACM, CDC-NCM with its network interface, `g_serial`, `g_cdc`, gadgets through configfs, translated from `drivers/usb/gadget`) | 5.17, 5.18 | done, works on the phone. Left out: streams, isochronous endpoints, scatter lists, SuperSpeed, OTG, OS descriptors, WebUSB, the other functions |
| USB host stack, Type-C | Devices plugged into the phone, and its port's role | after 5.17 | later |
| DRM/KMS | Display, and the GPU drivers (Nova, Tyr) | after 5.16 | later |

## OnePlus 6 (SDM845): boots, usable from a shell

All Route B from Linux 7.3.5 unless noted. The tier is complete (milestone 5.11): every driver below binds on the phone, and BusyBox's shell runs on the USB console with the storage, the real-time clock, the keys, the temperatures and the CPU frequencies (`Documentation/arch/arm64/oneplus-enchilada.md`, "A shell").

| Driver | Linux source | Needed for | Milestone | State |
| --- | --- | --- | --- | --- |
| Command DB | `drivers/soc/qcom/cmd-db.c` | RPMh resource addresses | 5.4 | done, works on the phone |
| RPMh (RSC) | `drivers/soc/qcom/rpmh-rsc.c`, `rpmh.c` | Votes for shared clocks, power and regulators | 5.4 | done, works on the phone (RSC v1.1, 8 TCSes); sleep/wake flush at cluster power-down left out |
| RPMh clocks | `drivers/clk/qcom/clk-rpmh.c` | XO and other shared clocks | 5.4 | done, works on the phone (crystal vote acknowledged); SDM845 table only |
| Global clock controller | `drivers/clk/qcom/gcc-sdm845.c` and the Qualcomm clock common code (`common.c`, `clk-branch.c`, `clk-rcg2.c`, `clk-alpha-pll.c`, `reset.c`) | Clocks and block resets of every peripheral | 5.4 | done, works on the phone (binds; GPLL0 at 600 MHz). SDM845 tables only, LPASS clocks left out |
| GDSC power domains | `drivers/clk/qcom/gdsc.c` | Power for UFS, USB and others | 5.4 | done, registered on the phone. Supplies, memory retention bits and I/O clamps left out (no SDM845 GCC switch has them) |
| RPMh regulators | `drivers/regulator/qcom-rpmh-regulator.c` | Supplies for UFS and its PHY | 5.5 | done, works on the phone. PM8998, PMI8998 and PM8005 tables only |
| Fixed regulators | `drivers/regulator/fixed.c` | The battery rail, the always-on 1.8 V rail, the panel and touchscreen load switches | 5.5 | done, works on the phone. `regulator-fixed` only (not the clock or power domain variants); no under-voltage interrupt, no shared enable GPIOs |
| RPMh power domains | `drivers/pmdomain/qcom/rpmhpd.c` | CX/MX power levels | 5.4 | done, binds on the phone. Held at the highest level until `sync_state` (5.11), which on the phone waits for drivers of the modem, the video codec and the display, as it would on Linux without them |
| TLMM pin control and GPIO | `drivers/pinctrl/qcom/pinctrl-msm.c`, `pinctrl-sdm845.c` | Pins of every peripheral, GPIO interrupts | 5.5 | done, works on the phone. GPIO wakeup through the PDC and the PS_HOLD restart handler left out |
| SPMI controller | `drivers/spmi/spmi-pmic-arb.c` | PMIC access | 5.6 | done, works on the phone (arbiter v5, four slaves). Versions 1 and 7+ refused |
| PMICs | `drivers/mfd/qcom-spmi-pmic.c` | The PM8998 and PMI8998 and their functions | 5.6 | done, works on the phone (revisions read: PM8998 v2.0, PMI8998 v2.1) |
| PMIC power key | `drivers/input/misc/pm8941-pwrkey.c` | Keys | 5.6 | done, binds on the phone (power key; the RESIN input is disabled in the phone's device tree). No suspend or wake-up |
| PMIC GPIO, volume keys, alert slider, hall sensor | `drivers/pinctrl/qcom/pinctrl-spmi-gpio.c`, `drivers/input/keyboard/gpio_keys.c` | Keys | 5.6 | done, binds on the phone (both PMIC GPIO blocks, three gpio-keys devices). The PMIC GPIOs are not an interrupt controller for `interrupts` properties (no hierarchical domain); gpio-keys has no autorepeat or wake-up |
| PMIC RTC | `drivers/rtc/rtc-pm8xxx.c` | Wall clock | 5.6 | done, works on the phone (reads, alarm fires). No offset from nvmem or UEFI, so the clock reads the PMIC counter as is and setting it is refused on the phone, as in Linux without `allow-set-time` |
| PMIC restart reason | `drivers/power/reset/qcom-pon.c`, `reboot-mode.c` | Restart into fastboot | 5.6 | done, works on the phone |
| GENI serial engine | `drivers/soc/qcom/qcom-geni-se.c` | UART and I2C | 5.7 | done, works on the phone (both QUP wrappers and the six engines the device tree enables bind; their DMA goes through the SMMU), and in host tests (simulated QUP with DMA). FIFO and SE DMA modes, GPI DMA refused (no GPI driver); CX level votes through the engines' OPP tables (seen on the phone), no interconnect votes, no runtime PM; register access refused while the clocks are off |
| GENI UART | `drivers/tty/serial/qcom_geni_serial.c` | Serial console on the debug pins | 5.7 | done, works on the phone (UART 9 receives 100 bytes it sends at 115200 baud in internal loopback), and in host tests (simulated engine in internal loopback: watermark-fed transmit, stale-flushed receive, settings). `qcom,geni-uart` ports use DMA, as in Linux (the Bluetooth UART arms its receive DMA through the SMMU on the phone); no kernel console, earlycon, SysRq or RS-485; clocks on only while open (no OPP or interconnect votes); a Bluetooth chip on the port is not probed (plain tty) |
| GENI I2C | `drivers/i2c/busses/i2c-qcom-geni.c` | Touch and charger (next tier) | 5.7 | done, works on the phone (reads the fuel gauge; a bus held low by an unpowered device times out and is cancelled, as in Linux), and in host tests (simulated engine with chips: FIFO watermarks, NACK, cancel, DMA). Messages of 32 bytes or more by DMA, as in Linux (a 32-byte fuel gauge read on the phone matches the FIFO read); GPI DMA refused, no runtime PM, no `shutdown` |
| SMMUv2 (MMU-500) | `drivers/iommu/arm/arm-smmu/arm-smmu.c`, `arm-smmu-qcom.c` | Safe DMA (in the core) | 5.8 | done, works on the phone: a context bank per DMA space, every device tree stream blocked until its device is attached, the boot loader's groups replaced (the display keeps an identity-mapped space of its framebuffer), Qualcomm's wait-safe toggle through SCM; faults are read from the banks. `nosmmu` falls back to the boot loader's setup. Not used for the Adreno GPU's own SMMU |
| SCM firmware calls | `drivers/firmware/qcom/qcom_scm.c` | Firmware services, where a driver needs them (in the core) | 5.8 | done, works on the phone (the firmware answers the ARM64 convention; the SMMU's wait-safe toggle). Only named calls with checked arguments; others come with the drivers that need them |
| UFS host controller | `drivers/ufs/core/ufshcd.c`, `drivers/ufs/host/ufs-qcom.c`, `ufshcd-pltfrm.c` | Storage | 5.9 | done, works on the phone, read-only except `userdata` with `rw_partitions=userdata` (written, read back and restored) (UFSHCI 2.1, controller 3.1.1, the link at gear 1 on two lanes; six logical units with their GPT partitions read; writes refused before the device), and on QEMU's PCI UFS (`ufshcd-pci.c`), read and written. Left out: power mode change (stays at PWM gear 1), inline crypto, clock scaling and gating, runtime PM, MCQ |
| QFPROM fuses | `drivers/nvmem/qfprom.c`, `core.c` | Calibration of the USB PHY | 5.17 | done, in host tests. Read only: writing would blow fuses |
| UFS PHY | `drivers/phy/qualcomm/phy-qcom-qmp-ufs.c` | Storage | 5.9 | done, works on the phone (SDM845 tables; the PCS reports ready), and in host tests. Left out: the symbol clocks it outputs |
| Thermal sensors | `drivers/thermal/qcom/tsens.c`, `tsens-v2.c` | Temperature, throttling | 5.10 | done, works on the phone (two v2.4 controllers, 13 and 8 sensors, 21 zones read). Versions before 2 left out; the watchdog left as the firmware set it |
| CPU frequency | `drivers/cpufreq/qcom-cpufreq-hw.c` | Speed and power | 5.10 | done, works on the phone (silver 300 to 1766.4 MHz, gold 825.6 to 2803.2 MHz; a timed loop runs 5.8 and 3.2 times faster at the top). LMh throttling, interconnect votes and the energy model left out |
| Framebuffer console | Own (`drivers/fbcon`), on the boot loader's framebuffer | Screen | P.6 | done |
| Simple framebuffer | `drivers/video/fbdev/simplefb.c` (in part: the clocks, supplies and power domains it holds) | Keeps the boot loader's display powered once unused regulators are turned off | 5.11 | done, works on the phone (holds the panel's three supplies, which Kestrel's own device tree file names on the framebuffer) |
| Console log across a restart (ramoops) | `fs/pstore/ram.c`, `ram_core.c`, `lib/reed_solomon` | What the console showed before a crash | 5.17 | done, in host tests. On the phone the log does not survive: the firmware's restart cuts the power to memory. Console zone only |
| USB high-speed PHY | `drivers/phy/qualcomm/phy-qcom-qusb2.c` | The USB controller | 5.17 | done, works on the phone (SDM845 table). Left out: runtime suspend with wake-up interrupts |
| USB controller (DWC3), as a device | `drivers/usb/dwc3/core.c`, `gadget.c`, `ep0.c`, `dwc3-qcom-legacy.c` | The phone as a USB device | 5.17 | done, works on the phone (high speed, 24.8 MB/s from the phone to the computer). Left out: host mode, SuperSpeed, streams, isochronous endpoints, scatter lists, runtime suspend, wake-up interrupts, extcon, interconnect votes |
| Kernel console on a serial port | Own (`drivers/tty/serial/src/console.rs`), in place of Linux's `gs_console` | `console=ttyGS0`: the kernel console over USB, or on another serial port (`ttyMSM0`), for reading and typing | 5.17 | done, works on the phone. A panic's message does not reach it |
| Watchdog pet | Own (`init/src/board.rs`) | Keeps the boot loader's watchdog quiet | port | done |

## OnePlus 6: later tiers

| Driver | Linux source | Tier | State |
| --- | --- | --- | --- |
| DWC3 host mode, QMP USB PHY (SuperSpeed), more USB gadget functions (mass storage, HID) | `drivers/usb/dwc3/`, `drivers/phy/qualcomm/`, `drivers/usb/gadget/function/` | usable device | later |
| USB Type-C role switching | `drivers/usb/typec/` | usable device | later |
| Touch screen (Synaptics RMI4) | `drivers/input/rmi4/` | usable device | 5.19: done, works on the phone, whose replacement screen has a controller Linux 7.3.5 does not run; Synaptics' own chips in host tests only (simulated). F01 and F12 on I2C; no firmware update, diagnosis, buttons, SMBus, SPI or suspend |
| Battery and charger (bq27411, PMI8998) | `drivers/power/supply/bq27xxx_battery.c`, `qcom_smbx.c` | usable device | 5.20: done, works on the phone, and in host tests (simulated chips). The gauge is only read. Charges with up to 500 mA while the gauge finds the battery in range, with the charger's watchdog armed; up to 1500 mA from a wall charger; the charging voltage, and the input limit on other ports, stay as the boot loader set them. No USB current and voltage (the PMIC's ADC, `qcom-spmi-rradc.c`), no interrupts, no uevents |
| Display (DPU, DSI, panel) | `drivers/gpu/drm/msm/` | complete phone | later |
| Adreno 630 GPU | `drivers/gpu/drm/msm/adreno/` | complete phone | later |
| Wi-Fi (ath10k) and the remote processors, QMI, QRTR | `drivers/net/wireless/ath/ath10k/`, `drivers/remoteproc/`, `net/qrtr/` | complete phone | later |
| Audio (Q6, WCD934x) | `sound/soc/qcom/`, `sound/soc/codecs/` | complete phone | later |
| Bluetooth, modem (IPA), sensors | various | complete phone | later |

## QEMU and PCs

| Driver | Linux source | Route | Machine | Milestone | State |
| --- | --- | --- | --- | --- | --- |
| PL031 RTC | `drivers/rtc/rtc-pl031.c` | B | `virt` | 5.3 | done (ST v2 variant left out) |
| PL061 GPIO, power button | `drivers/gpio/gpio-pl061.c`, `drivers/input/keyboard/gpio_keys.c` | B | `virt` | 5.6 | done: `system_powerdown` reaches `/dev/input/eventN` in the self-test (no suspend or wake-up) |
| CMOS RTC | `drivers/rtc/rtc-cmos.c`, `rtc-mc146818-lib.c` | B | `q35` | 5.3 | done (time, alarm a day ahead; no HPET, ACPI wake-up or FADT century yet) |
| virtio PCI transport and rings | `drivers/virtio/virtio_pci_modern*.c`, `virtio_pci_common.c`, `virtio_ring.c` | B | both | 5.12, 5.15 | done (`kestrel-virtio`): MSI-X on x86, the pin on AArch64; modern devices only; queue reset (5.15). Runs in a domain of its own with the driver of its device, restarted when it fails (5.16). Its register accesses match Linux 7.3.5's in `cargo xtask difftrace` |
| virtio-blk | `drivers/block/virtio_blk.c` | B | both | 5.13, 5.15 | done (`kestrel-block-drivers`): read, write, flush, discard and write zeroes, a queue per CPU, Linux's queue limits, large direct reads and writes in the program's own pages, else buffers kept and reads lent without a copy; BusyBox boots from it with `root=/dev/vda`. In a domain: a fault costs time, no request (5.16). Features, registers and requests match Linux 7.3.5's in `cargo xtask difftrace`. No zoned devices or resizing |
| virtio-net | `drivers/net/virtio_net.c` | B | both | 5.14, 5.15 | done (`kestrel-net-drivers`): one queue pair with NAPI, carrier from the status field, the control queue (receive modes, VLAN filters, MAC address, announcements, guest offloads) and mergeable receive buffers (5.15), buffers used again; in a domain: the interface stays through a fault, without a carrier (5.16); BusyBox `wget` fetches and posts 1 MiB through QEMU's user network. Features, registers, frames and the receive filter match Linux 7.3.5's in `cargo xtask difftrace`. No offloads themselves, multiqueue or MTU feature |
| NVMe | `drivers/nvme/host/pci.c`, `core.c` | B | both | 5.21 | done (`kestrel-nvme`), in QEMU; not tried on a real disk yet. A queue per CPU, scatter gather lists or page lists, shadow doorbells, discard and write zeroes, namespaces that come and go; BusyBox boots from it with `root=/dev/nvme0n1`. In a domain: a fault costs time, no request. The requests match Linux 7.3.5's in `cargo xtask difftrace`. Left out: metadata, zoned namespaces, memory buffers, power states, polled queues, character devices, sensors, multipath, fabrics |
| xHCI (USB controllers of PCs) and the USB core | `drivers/usb/host/xhci*.c`, `drivers/usb/core/hub.c`, `config.c`, `message.c` | B | both | 5.22 | done (`kestrel-xhci`, `kernel::usb`), in QEMU; not tried on a real controller yet. Hubs, low speed to SuperSpeed, control, bulk and interrupt transfers. In a domain: after a fault every device is found again. Commands and requests match Linux 7.3.5's in `cargo xtask difftrace`, but for listed differences. Left out: isochronous transfers, streams, SuperSpeedPlus, power management |
| USB sticks and disks | `drivers/usb/storage/transport.c`, `usb.c`, `scsiglue.c` | B | both | 5.22 | done (`kestrel-usb-storage`), in QEMU; BusyBox boots from one with `root=/dev/sdb rootwait`. No UAS and no list of devices with quirks |
| USB keyboards and mice | `drivers/hid/usbhid/usbkbd.c`, `usbmouse.c` | B | both | 5.22 | done (`kestrel-usbhid`), in QEMU: the boot protocol. No LEDs, no HID reports |
| Intel gigabit cards (e1000e) | `drivers/net/ethernet/intel/e1000e/` | B | both | 5.23 | done for the 82571, 82572, 82573, 82574 and 82583 with copper ports (`kestrel-net-drivers`), in QEMU as the 82574; not tried on a real card yet. MSI-X, MSI or the pin, interrupt throttling, flow control, VLAN and multicast filters, a transmitter that hangs is reset. In a domain: the interface stays through a fault, without a carrier. How it sets the card matches Linux 7.3.5's driver in `cargo xtask difftrace`, but for listed differences. Left out: the chipsets' I217 to I219 (`ich8lan.c`, not in QEMU), fibre and backplane ports, checksums and segmentation by the card, jumbo frames, time stamps, ethtool, Wake-on-LAN and power management |
| AHCI, Intel ice/ixgbe, mlx5, PCIe AER, ACPI | various | B | PC | after 5.16 | later |
| Serial console (16550, PL011), framebuffer console | Own, in the core and `drivers/fbcon` | own | both | 1.3, P.4 | done |

## Linux's Rust drivers (Route A)

Every Rust driver in Linux 7.3.5 and when it can come over.

| Driver | Linux source | Hardware | Useful for | Needs | State |
| --- | --- | --- | --- | --- | --- |
| Platform driver sample | `samples/rust/rust_driver_platform.rs` | none | proves the foundation | platform bus, properties | done (5.2): builds unchanged, host test |
| I2C driver and client registration samples | `samples/rust/rust_driver_i2c.rs`, `rust_i2c_client.rs` | none | proves the I2C API | I2C core | done (5.7): build unchanged, host test |
| PCI driver sample | `samples/rust/rust_driver_pci.rs` | QEMU's `pci-testdev` | proves the PCI API | PCI bus (done, 5.9), `kernel::io::register!` and `kernel::num::Bounded` for its register definitions | todo |
| cpufreq-dt | `drivers/cpufreq/rcpufreq_dt.rs` | boards with OPP tables | API check (the phone uses cpufreq-hw) | cpufreq, OPP, clocks, regulators | done (5.10): builds without its three `unsafe` blocks, host test |
| Null block | `drivers/block/rnull/` | none | block API, benchmarks | block multi-queue API, configfs | done (5.13): Linux's files, unchanged, in `kestrel-block-drivers`; disks made through `/sys/kernel/config/rnull` |
| ASIX AX88796B PHY, QT2025 PHY | `drivers/net/phy/ax88796b_rust.rs`, `qt2025.rs` | Ethernet PHYs | PHY API | phylib, firmware loading | done (5.14): Linux's files, unchanged, in `kestrel-net-drivers`; host tests on simulated PHYs and one in the self-test |
| DRM panic QR code | `drivers/gpu/drm/drm_panic_qr.rs` | none | panic screen | DRM panic | later |
| TH1520 PWM | `drivers/pwm/pwm_th1520.rs` | T-Head TH1520 | none of our machines | PWM API | later |
| Binder | `drivers/android/binder/` | none | Android programs | Binder's kernel services | later |
| Nova (nova-core, nova-drm) | `drivers/gpu/nova-core/`, `drivers/gpu/drm/nova/` | NVIDIA GPUs (Turing and newer) | PC graphics | DRM, GEM, PCI, firmware | later |
| Tyr | `drivers/gpu/drm/tyr/` | Arm Mali CSF GPUs | ARM boards (not the OnePlus 6 or the Redmi 9) | DRM, GEM, GPU VM | later |

## Other phones

- **Redmi 9 (`lancelot`, MediaTek Helio G80, MT6769):** after the OnePlus 6 tiers. Mainline Linux barely supports this chip, so most drivers would be translated from Xiaomi's vendor kernel. Its USB controller is not a DWC3, so a USB console needs a driver for it first.
