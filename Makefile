# SPDX-License-Identifier: GPL-2.0-only

# Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

#
# The targets a kernel developer expects: `make menuconfig`, `make
# <board>_defconfig`, `make`, `make help`. Each runs `cargo xtask`, which
# does the work; the two are interchangeable.
#
#   ARCH=x86|arm64        for `defconfig`: the architecture whose default
#                         board to configure; for the targets that build:
#                         use that architecture's QEMU board for this
#                         command only, without touching .config
#   XTASKFLAGS="..."      more options for the targets that build, for
#                         example XTASKFLAGS="--release --smp 8 --kvm"
#

# The name of the release, as Linux's Makefile has one. Nothing uses it.
# The version number is in Cargo.toml (workspace.package.version).
NAME = Jumpy Cat

XTASK := cargo xtask
ifneq ($(ARCH),)
ARCHFLAGS := --arch $(ARCH)
endif

CONFIG_TARGETS := config menuconfig oldconfig olddefconfig listnewconfig \
	savedefconfig allnoconfig allyesconfig alldefconfig
BUILD_TARGETS := build run test crash bootimg

.PHONY: all help check clean mrproper distclean defconfig audit miri linux-source \
	$(CONFIG_TARGETS) $(BUILD_TARGETS)

all: build

$(CONFIG_TARGETS):
	@$(XTASK) $@

defconfig:
	@$(XTASK) defconfig $(ARCHFLAGS)

%_defconfig:
	@$(XTASK) $@

$(BUILD_TARGETS):
	@$(XTASK) $@ $(ARCHFLAGS) $(XTASKFLAGS)

audit miri help linux-source:
	@$(XTASK) $@

check:
	cargo test -p kestrel-core
	cargo test -p kestrel-fbcon
	cargo test -p kestrel-fbdev
	cargo test -p kestrel-driver
	cargo test -p kestrel-vfs
	cargo test -p kestrel-blk
	cargo test -p kestrel-lfs
	cargo test -p kestrel-ext2
	cargo test -p kestrel-net
	cargo test -p kestrel-linux
	cargo test -p kestrel-rfl
	cargo test -p kestrel-samples
	cargo test -p kestrel-rtc
	cargo test -p kestrel-pstore
	cargo test -p kestrel-qcom-soc
	cargo test -p kestrel-qcom-clk
	cargo test -p kestrel-nvmem
	cargo test -p kestrel-qcom-phy
	cargo test -p kestrel-qcom-pinctrl
	cargo test -p kestrel-qcom-pmdomain
	cargo test -p kestrel-regulator
	cargo test -p kestrel-spmi
	cargo test -p kestrel-mfd
	cargo test -p kestrel-power-reset
	cargo test -p kestrel-input
	cargo test -p kestrel-gpio
	cargo test -p kestrel-i2c
	cargo test -p kestrel-serial
	cargo test -p kestrel-ufs
	cargo test -p kestrel-power-supply
	cargo test -p kestrel-qcom-thermal
	cargo test -p kestrel-cpufreq
	cargo test -p kestrel-virtio
	cargo test -p kestrel-block-drivers
	cargo test -p kestrel-net-drivers
	cargo test -p kestrel-dwc3
	cargo test -p kestrel-usb-gadget
	cargo test -p kestrel-xhci
	cargo test -p kestrel-usb-storage
	cargo test -p kestrel-usbhid
	cargo test -p kestrel-nvme
	cargo test -p xtask

clean:
	cargo clean

mrproper distclean: clean
	rm -f .config .config.old defconfig
