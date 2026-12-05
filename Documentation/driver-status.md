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
| Regulators | `kernel::regulator`: consumers (Linux's Rust API) and providers (Kestrel's, shaped like Linux's C API) with Linux's rules for machine constraints, enable counts, voltage requests, loads and modes, supplies, enable GPIOs | 5.5 | done in host tests; phone run pending. Coupled regulators, suspend states, protection limits and late cleanup of unused regulators left out |
| Interrupt domains | `kernel::irq::domain`: interrupt controllers behind the GIC, virtual interrupt numbers, level and edge flows, device tree mapping | 5.5 | done in host tests; phone run pending |
| Pin control and GPIO | `kernel::pinctrl` (pin ownership, mux and generic configuration from the device tree, states selected by the platform bus before probe, hogs) and `kernel::gpio` (chips, consumer descriptors with Linux's polarity rules, reserved lines, lines locked as interrupts) | 5.5 | done in host tests; phone run pending |
| SPMI bus | PMIC register access | 5.6 | todo |
| Input | Key events, `/dev/input/event*` | 5.6 | todo |
| I2C bus | I2C controllers and clients | 5.7 | todo |
| Serial | UART drivers and the tty layer | 5.7 | todo |
| IOMMU (SMMUv2) | DMA confinement on the phone (in the core) | 5.8 | todo |
| SCSI disk, partitions | UFS logical units as block devices, GPT | 5.9 | todo |
| Thermal, cpufreq, OPP | Temperature zones and trips, CPU frequency scaling | 5.10 | todo |
| virtio | PCI transport, virtqueues | 5.12 | todo |
| Block (multi-queue) API of `kestrel-rfl` | For `rnull` and later NVMe | 5.13 | todo |
| Network PHY API | For Linux's Rust PHY drivers | 5.14 | todo |
| USB stack, gadget, Type-C | The phone's USB, which replaces the USB console in the core | after 5.16 | later |
| DRM/KMS | Display, and the GPU drivers (Nova, Tyr) | after 5.16 | later |

## OnePlus 6 (SDM845): boots, usable from a shell

All Route B from Linux 7.3.5 unless noted.

| Driver | Linux source | Needed for | Milestone | State |
| --- | --- | --- | --- | --- |
| Command DB | `drivers/soc/qcom/cmd-db.c` | RPMh resource addresses | 5.4 | done, works on the phone |
| RPMh (RSC) | `drivers/soc/qcom/rpmh-rsc.c`, `rpmh.c` | Votes for shared clocks, power and regulators | 5.4 | done, works on the phone (RSC v1.1, 8 TCSes); sleep/wake flush at cluster power-down left out |
| RPMh clocks | `drivers/clk/qcom/clk-rpmh.c` | XO and other shared clocks | 5.4 | done, works on the phone (crystal vote acknowledged); SDM845 table only |
| Global clock controller | `drivers/clk/qcom/gcc-sdm845.c` and the Qualcomm clock common code (`common.c`, `clk-branch.c`, `clk-rcg2.c`, `clk-alpha-pll.c`, `reset.c`) | Clocks and block resets of every peripheral | 5.4 | done, works on the phone (binds; GPLL0 at 600 MHz). SDM845 tables only, LPASS clocks left out |
| GDSC power domains | `drivers/clk/qcom/gdsc.c` | Power for UFS, USB and others | 5.4 | done, registered on the phone. Supplies, memory retention bits and I/O clamps left out (no SDM845 GCC switch has them) |
| RPMh regulators | `drivers/regulator/qcom-rpmh-regulator.c` | Supplies for UFS and its PHY | 5.5 | done in host tests; phone run pending. PM8998, PMI8998 and PM8005 tables only |
| Fixed regulators | `drivers/regulator/fixed.c` | The battery rail, the always-on 1.8 V rail, the panel and touchscreen load switches | 5.5 | done in host tests; phone run pending. `regulator-fixed` only (not the clock or power domain variants); no under-voltage interrupt, no shared enable GPIOs |
| RPMh power domains | `drivers/pmdomain/qcom/rpmhpd.c` | CX/MX power levels | 5.4 | done, binds on the phone; held at the highest level (no `sync_state` yet) |
| TLMM pin control and GPIO | `drivers/pinctrl/qcom/pinctrl-msm.c`, `pinctrl-sdm845.c` | Pins of every peripheral, GPIO interrupts | 5.5 | done in host tests; phone run pending. GPIO wakeup through the PDC and the PS_HOLD restart handler left out |
| SPMI controller | `drivers/spmi/spmi-pmic-arb.c` | PMIC access | 5.6 | todo |
| PMIC power key and volume down | `drivers/input/misc/pm8941-pwrkey.c` | Keys | 5.6 | todo |
| PMIC GPIO and volume up | `drivers/pinctrl/qcom/pinctrl-spmi-gpio.c`, `drivers/input/keyboard/gpio_keys.c` | Keys | 5.6 | todo |
| PMIC RTC | `drivers/rtc/rtc-pm8xxx.c` | Wall clock | 5.6 | todo |
| PMIC restart reason | `drivers/power/reset/qcom-pon.c` | Restart into fastboot | 5.6 | todo |
| GENI serial engine | `drivers/soc/qcom/qcom-geni-se.c` | UART and I2C | 5.7 | todo |
| GENI UART | `drivers/tty/serial/qcom_geni_serial.c` | Serial console on the debug pins | 5.7 | todo |
| GENI I2C | `drivers/i2c/busses/i2c-qcom-geni.c` | Touch and charger (next tier) | 5.7 | todo |
| SMMUv2 (MMU-500) | `drivers/iommu/arm/arm-smmu/arm-smmu.c`, `arm-smmu-qcom.c` | Safe DMA (in the core) | 5.8 | todo |
| SCM firmware calls | `drivers/firmware/qcom/qcom_scm.c` | Firmware services, where a driver needs them (in the core) | 5.8 | todo |
| UFS host controller | `drivers/ufs/core/ufshcd.c`, `drivers/ufs/host/ufs-qcom.c` | Storage | 5.9 | todo |
| UFS PHY | `drivers/phy/qualcomm/phy-qcom-qmp-ufs.c` | Storage | 5.9 | todo |
| Thermal sensors | `drivers/thermal/qcom/tsens.c`, `tsens-v2.c` | Temperature, throttling | 5.10 | todo |
| CPU frequency | `drivers/cpufreq/qcom-cpufreq-hw.c` | Speed and power | 5.10 | todo |
| Framebuffer console | Own (`drivers/fbcon`), on the boot loader's framebuffer | Screen | P.6 | done |
| USB serial console | Own, in the core (`kernel/core/src/usbcon.rs`), debugging only | Console over USB until the USB stack exists | port | done (to be removed) |
| Watchdog pet | Own (`init/src/board.rs`) | Keeps the boot loader's watchdog quiet | port | done |

## OnePlus 6: later tiers

| Driver | Linux source | Tier | State |
| --- | --- | --- | --- |
| DWC3 USB controller, QUSB2 and QMP USB PHYs, USB gadget (CDC-ACM, ECM) | `drivers/usb/dwc3/`, `drivers/phy/qualcomm/` | usable device | later |
| USB Type-C role switching | `drivers/usb/typec/` | usable device | later |
| Touch screen (Synaptics RMI4) | `drivers/input/rmi4/` | usable device | later |
| Battery and charger (PMI8998) | `drivers/power/supply/qcom_*` | usable device | later |
| Display (DPU, DSI, panel) | `drivers/gpu/drm/msm/` | complete phone | later |
| Adreno 630 GPU | `drivers/gpu/drm/msm/adreno/` | complete phone | later |
| Wi-Fi (ath10k) and the remote processors, QMI, QRTR | `drivers/net/wireless/ath/ath10k/`, `drivers/remoteproc/`, `net/qrtr/` | complete phone | later |
| Audio (Q6, WCD934x) | `sound/soc/qcom/`, `sound/soc/codecs/` | complete phone | later |
| Bluetooth, modem (IPA), sensors | various | complete phone | later |

## QEMU and PCs

| Driver | Linux source | Route | Machine | Milestone | State |
| --- | --- | --- | --- | --- | --- |
| PL031 RTC | `drivers/rtc/rtc-pl031.c` | B | `virt` | 5.3 | done (ST v2 variant left out) |
| CMOS RTC | `drivers/rtc/rtc-cmos.c`, `rtc-mc146818-lib.c` | B | `q35` | 5.3 | done (time, alarm a day ahead; no HPET, ACPI wake-up or FADT century yet) |
| virtio PCI transport and rings | `drivers/virtio/virtio_pci_modern*.c`, `virtio_ring.c` | B | both | 5.12 | todo |
| virtio-blk | `drivers/block/virtio_blk.c` | B | both | 5.13 | todo |
| virtio-net | `drivers/net/virtio_net.c` | B | both | 5.14 | todo |
| NVMe, AHCI, xHCI, e1000e, Intel ice/ixgbe, mlx5, PCIe AER, ACPI | various | B | PC | after 5.16 | later |
| Serial console (16550, PL011), framebuffer console | Own, in the core and `drivers/fbcon` | own | both | 1.3, P.4 | done |

## Linux's Rust drivers (Route A)

Every Rust driver in Linux 7.3.5 and when it can come over.

| Driver | Linux source | Hardware | Useful for | Needs | State |
| --- | --- | --- | --- | --- | --- |
| Platform driver sample | `samples/rust/rust_driver_platform.rs` | none | proves the foundation | platform bus, properties | done (5.2): builds unchanged, host test |
| cpufreq-dt | `drivers/cpufreq/rcpufreq_dt.rs` | boards with OPP tables | API check (the phone uses cpufreq-hw) | cpufreq, OPP, clocks, regulators | todo (5.10) |
| Null block | `drivers/block/rnull/` | none | block API, benchmarks | block multi-queue API, configfs | todo (5.13) |
| ASIX AX88796B PHY, QT2025 PHY | `drivers/net/phy/ax88796b_rust.rs`, `qt2025.rs` | Ethernet PHYs | PHY API | phylib, firmware loading | todo (5.14) |
| DRM panic QR code | `drivers/gpu/drm/drm_panic_qr.rs` | none | panic screen | DRM panic | later |
| TH1520 PWM | `drivers/pwm/pwm_th1520.rs` | T-Head TH1520 | none of our machines | PWM API | later |
| Binder | `drivers/android/binder/` | none | Android programs | Binder's kernel services | later |
| Nova (nova-core, nova-drm) | `drivers/gpu/nova-core/`, `drivers/gpu/drm/nova/` | NVIDIA GPUs (Turing and newer) | PC graphics | DRM, GEM, PCI, firmware | later |
| Tyr | `drivers/gpu/drm/tyr/` | Arm Mali CSF GPUs | ARM boards (not the OnePlus 6 or the Redmi 9) | DRM, GEM, GPU VM | later |

## Other phones

- **Redmi 9 (`lancelot`, MediaTek Helio G80, MT6769):** after the OnePlus 6 tiers. Mainline Linux barely supports this chip, so most drivers would be translated from Xiaomi's vendor kernel. Its USB controller is not a DWC3, so the USB console does not carry over.
