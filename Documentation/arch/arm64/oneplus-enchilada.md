<!-- SPDX-License-Identifier: GPL-2.0-only -->

<!-- Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com> -->

# Kestrel on the OnePlus 6

**Status: boots and passes the whole self-test on a OnePlus 6** (first on 2026-11-16, on a phone with OxygenOS installed and the boot loader unlocked; the boot loader reported applying overlay 23 of its `dtbo` partition, `androidboot.dtbo_idx=23`, which is the overlay of the mass-production hardware revision). The kernel starts all eight CPUs, shows its console on the screen, runs the self-test, prints `KESTREL-SELFTEST: PASS`, and restarts the phone two minutes later. The same kernel code passes the same test on QEMU's `virt` machine; only the device tree and the packaging are specific to the phone.

## What you need

- A OnePlus 6 (`enchilada`) with an unlocked boot loader.
- `fastboot` on the computer, and for building: `cpp`, `dtc`, `gzip` and `mkbootimg` (the one from the Android tools).

## Build and start

```
make oneplus-enchilada_defconfig
make
```

The first command configures the kernel for the phone (`.config` at the root of the tree, from `arch/arm64/configs/oneplus-enchilada_defconfig`). The second builds the AArch64 kernel, completes and compiles the device tree, checks it with the kernel's own parser, and writes `target/boards/oneplus-enchilada/boot.img`. Add `--release` for an optimised kernel. The command line comes from `CONFIG_CMDLINE` (`reboot=120` in the defconfig); change it with `scripts/config --set-str CMDLINE "reboot=600"` or `make menuconfig` (General setup), or for one build with `make XTASKFLAGS="--cmdline reboot=600"`.

Put the phone into fastboot mode (power off, then hold volume up and power), connect it, note which slot it boots from, and start the image:

```
fastboot getvar current-slot
fastboot boot target/boards/oneplus-enchilada/boot.img
```

`fastboot boot` loads the image into RAM and starts it. No partition is written, and after the restart the phone boots what it booted before. To have it come back to fastboot mode instead, ready for the next image, give the restart a command: `reboot=30,bootloader` (the PMIC's power-on block keeps the reason across the restart, as with Linux's `reboot bootloader`). Read "If the boot loader refuses the image" below before the first try.

## Trying the keys

With `CONFIG_INPUT_EVBUG=y` (`scripts/config --enable INPUT_EVBUG`) every key press and release is printed on the screen and the USB console, after the self-test too, until the restart: power, volume up and down, the alert slider and the hall sensor (a magnet, or a flip cover):

```
[info] evbug: Event. Dev: input3 (gpio-keys), Type: 1, Code: 115 (KEY_VOLUMEUP), Value: 1
```

Value 1 is a press, 0 a release; the alert slider reports its position (`ABS_SND_PROFILE`, 0 to 2). A longer `reboot=` gives more time, and `reboot=300,bootloader` ends in fastboot mode, ready for the next image.

## The touch screen

It is an input device (`Synaptics S3706B`, 1080 x 2280 units, ten fingers) that programs read from `/dev/input/eventN`. With `CONFIG_INPUT_EVBUG=y` its events are printed too, but there are more of them than the console can print in time.

Phones whose screen was replaced often have a touch controller of another maker, which the driver handles in its own way. The boot log says which it is: "found RMI device, manufacturer: Synaptics" for an original one, "a replacement for a Synaptics S3706B" for the other. Only the latter was tried on a phone so far.

## The battery and the charger

`cat /sys/class/power_supply/bq27411-0/uevent` shows the battery, `cat /sys/class/power_supply/pmi8998-charger/uevent` the charger.

On a cable the battery is charged, slowly: with up to 500 mA, but the phone itself uses most of what it may take from USB, so about 90 mA are left with the screen on and nothing to do, and none when the CPUs are busy. The battery's `current_now` shows what really flows (µA, negative while it discharges). On a wall charger the phone may take up to 1500 mA (`current_max` of the charger shows the limit in force); the battery still gets at most 500 mA.

Kestrel charges only while the battery is between 10 and 45 °C and nothing looks wrong, and says so in the log when that changes (`charging with up to 500 mA`, `not charging: TooHot`). When it stops looking, the charger's watchdog stops the charging within 24 s. After that the charger stays off until Android has run.

From 90 °C on the CPUs slow down (`/sys/class/thermal/cooling_device*/cur_state`); at 110 °C the phone restarts into the boot loader.

## A shell

With `console=ttyGS0 rdinit=/bin/sh` on the command line the kernel starts BusyBox's shell on the USB console (below) instead of running the self-test:

```
cargo xtask bootimg --defconfig oneplus-enchilada --cmdline "reboot=30,bootloader console=ttyGS0 rdinit=/bin/sh"
fastboot boot target/boards/oneplus-enchilada/boot.img
picocom /dev/ttyACM0
```

Any terminal program does (`screen /dev/ttyACM0` too); with picocom, Ctrl-A Ctrl-X leaves it. The shell prompt follows the boot messages once the drivers have started. `exit` ends the shell, and the phone restarts after the `reboot=` delay, here into fastboot mode.

What it has, as tried on one phone (2026-12-14):

- Storage: `cat /proc/partitions` lists the six UFS logical units (`sda` to `sdf`) and their GPT partitions. Everything is read-only but `userdata` with `rw_partitions=userdata` (see below). The link runs at HS-G3: `dd if=/dev/sda17 of=/dev/null bs=1M count=256` reads at 32 MB/s.
- Time: `date` and `hwclock -r` read the PMIC's real-time clock, which shows a day in February 1970. That is the PMIC's raw counter: Android keeps the offset to the real date elsewhere (an nvmem cell or a UEFI variable), the device tree names neither, and mainline Linux shows the same date on this tree. Setting the clock is refused, as in Linux without `allow-set-time`.
- Keys: `/dev/input/event0` to `event3` are the four input devices (the power key, the volume keys, the alert slider and the hall sensor); `hexdump` on one of them shows the events as keys are pressed.
- Temperatures and frequencies: `/sys/class/thermal/thermal_zone*` (21 zones, about 40 °C at rest, with their trip points), and `/sys/devices/system/cpu/cpufreq/policy0` (the small cores) and `policy4` (the big ones) with the `schedutil` governor. Writing a lower `scaling_max_freq` takes effect at once.
- I2C: `i2cdetect -l` lists the buses, `/dev/i2c-N` reaches them.

## Writing the user data partition

The kernel reads the phone's storage but does not write it: the same chip holds the boot loaders, the modem's firmware and the phone's calibration (`persist`), which a reflash cannot bring back. One partition may be opened for writes, `userdata`, Android's data, which the boot loader recreates with `fastboot -w`: add `rw_partitions=userdata` to the command line, for example `cargo xtask bootimg --defconfig oneplus-enchilada --cmdline "reboot=30,bootloader rw_partitions=userdata"`. The kernel refuses any other name. Only `userdata` becomes writable; the disk around it stays read-only, and the SCSI layer refuses any write command that reaches past it.

With the option, the self-test writes three blocks in the middle of `userdata`, reads them back through the partition and through the whole disk, and puts back what was there, so Android still finds its data. If the phone stops between the write and the restore, Android may find those blocks damaged; `fastboot -w` makes the partition afresh, and Android starts as after a factory reset.

## What you should see

White text on black, filling the screen from the top and starting again at the top when it reaches the bottom; the newest text is the block that ends above the blank line. It ends with:

```
KESTREL-SELFTEST: PASS
restarting in 120 s
```

Three tests print `(no PL031 clock on this machine; not exercised)`: they need a device the phone does not have. The `[lock checker]` reports in the middle are provoked on purpose by the test of the lock-order checker. The command line the kernel prints has `androidboot.*` options after its own: the boot loader adds them, and the kernel ignores them.

| What happens | What it means |
| --- | --- |
| The text above, and the phone restarts two minutes later | Everything works. |
| Text, but `FAIL` lines or a `KERNEL PANIC` report | The kernel runs and something in it does not work on this hardware. The text says what; a photo of the screen is the bug report. |
| The boot loader's logo stays, and the phone restarts by itself after a bit more than two minutes | The kernel booted, kept time and finished, but the screen is not showing what is written to it. |
| The phone stays in fastboot mode and still answers `fastboot getvar product` | The boot loader refused the image. See below. |
| The logo stays for good | The kernel stopped early, before it could show anything. |

## If the boot loader refuses the image

Two things about this phone's boot loader, learned the hard way.

**It merges an overlay into every device tree.** While the phone's `dtbo` partition holds a valid overlay (it does on any phone with an Android-style system installed), the boot loader merges that overlay into the tree a boot image brings, and declines to boot if the tree lacks a label the overlay refers to. It still answers `OKAY` to `fastboot boot`; the phone just stays in fastboot mode. A plain mainline-style tree fails this way, which is why mainline distributions for this phone have their users erase `dtbo`.

Kestrel's image does not need that. `cargo xtask bootimg` adds a `__symbols__` node with every label in `sdm845-oneplus-enchilada.overlay-labels`, all resolving to one node, `kestrel,overlay-sink`, that the kernel never looks at. The overlay merges, everything it adds or changes lands in that node, and the nodes the kernel reads stay as they were. The list holds the 246 labels that the overlays of all OxygenOS releases refer to; the file says how it was made. If a phone carries an overlay with a label that is not in the list (another system's `dtbo`, say), the image is refused, and the label has to be added. To check an overlay on the computer: `fdtoverlay -i target/boards/oneplus-enchilada/kestrel.dtb -o /dev/null <overlay>`.

**A refused attempt can change the active slot.** After declining an image this boot loader can mark the slot it was going to boot as unbootable and switch to the other one. The phone then restarts into fastboot instead of its system. Nothing is lost; put the slot back with

```
fastboot set_active a
```

(or `b`: whichever `current-slot` showed before the attempt). A second attempt in the same fastboot session also behaves differently from a first; use `fastboot reboot bootloader` between attempts.

Once (2026-11-30) the boot loader answered `fastboot boot` with `FAILED (remote: 'Failed to load/authenticate boot image: Load Error')` for an image it booted after `fastboot reboot bootloader`; the slot had not changed. So restart into fastboot mode before reading anything more into that message.

## What is still unverified

- **Other units and systems.** One phone has been tried. Hardware revisions and systems other than OxygenOS may carry other overlays.
- **Where the kernel is loaded.** The entry code needs the image at a 2 MiB boundary plus `0x80000`, which is what the image header asks for and what this boot loader does.
- **The watchdog.** If the boot loader leaves it running the kernel stops it (`init/src/board.rs`). Whether it was running has not been looked at; the kernel ran for more than two minutes undisturbed either way.

## No serial console

The phone has a debug UART (GENI, `uart9` in the device tree). Its driver (milestone 5.7) makes it a terminal for programs, and `console=ttyMSM0,115200n8` puts the kernel console on it once the drivers have started. Before that nothing uses it: the core's own serial console only drives PL011s, and this one's clock may be off when the boot loader hands over, and on this chip touching the registers of a peripheral without a clock hangs the bus. The screen and the USB console are the consoles. The screen scrolls like a terminal: when the text reaches the bottom, every line moves up and the new line is written at the bottom. The framebuffer is mapped write-combining and the console keeps a copy of the screen in ordinary memory, so a scroll costs one write of the screen. Whoever prints waits for that: about 7 ms a line once the screen is full.

## Console over USB serial

`CONFIG_USB_CDC_COMPOSITE` (on in this board's defconfig) makes the phone a USB serial device and a network interface ("Network over USB" below), as Linux's `g_cdc` does (`1d6b:0104`); `CONFIG_USB_G_SERIAL` leaves the network out (`0525:a4a7`). `/dev/ttyGS0` on the phone is `/dev/ttyACM0` on the computer it is plugged into (`ttyACM1` if another program still holds `ttyACM0`). With `console=ttyGS0` on the command line the kernel console is on that port:

```
cargo xtask bootimg --defconfig oneplus-enchilada --cmdline "reboot=300,bootloader console=ttyGS0"
fastboot boot target/boards/oneplus-enchilada/boot.img
picocom /dev/ttyACM0
```

The user needs to be in the `uucp` or `dialout` group. Lines end in carriage return and line feed, as a terminal program wants them; `cat` shows an empty line after each. What was printed before the computer opens the device is kept for it, the last 64 KiB; if more was printed, the console says how many bytes are lost. What is typed reaches the kernel's console as input, so a shell runs on it ("A shell" above). A program on the phone may open `/dev/ttyGS0` too; what is typed goes to it until it closes the port.

On the computer the phone shows up with the device tree's model as its product, manufacturer "Kestrel", and the phone's own serial number, the one `fastboot devices` lists, from the boot loader's `androidboot.serialno`. All are read at boot, as the kernel finds them. While the phone's `dtbo` partition holds OnePlus's overlay, the boot loader overwrites the tree's model "OnePlus 6" with the overlay's, so the product reads "Qualcomm Technologies, Inc. SDM845 v2.1 MTP PVT", as it would under Linux; without that overlay it reads "OnePlus 6".

Three things to know when it stays silent:

- The port works once the drivers have started. A kernel that stops before that shows why on the screen only.
- A panic's message goes to the screen only: sending over USB takes a task, and none runs after a panic. `panic=30` restarts the phone then.
- When a program on the computer opens the port, Linux echoes what arrives until the program turns that off, so a few words of the log can come back as if typed. A shell answers them with "not found".

It is made of safe drivers, translated from Linux: the QUSB2 PHY with its calibration fuse (`qfprom`), Qualcomm's glue and the DWC3 controller (version 3.00a) at high speed, and the serial gadget. The boot loader leaves the controller configured for device mode but stopped, and the PHY powered down; the drivers reset both and take nothing over. The controller's DMA goes through the SMMU (stream `0x740`), into its driver's buffers and nothing else. On one phone, 20 MiB written to `/dev/ttyGS0` arrive at 24.8 MB/s.

## Network over USB

With `CONFIG_USB_CDC_COMPOSITE` the phone has an interface `usb0`, and the computer gets one too (Linux names it after its address, `enx` and twelve digits). Give the phone an address on the command line:

```
cargo xtask bootimg --defconfig oneplus-enchilada --cmdline "reboot=300,bootloader console=ttyGS0 rdinit=/bin/sh ip=172.16.42.1:::255.255.255.0::usb0"
```

The computer needs an address of the same network, set by hand (`ip addr add 172.16.42.2/24 dev enx…` as root) or from a DHCP server on the phone. BusyBox's `udhcpd` works; let it name no router and no name server (`option router` and `option dns`), or the computer sends its internet traffic to the phone. For example, in `/etc/udhcpd.conf`:

```
start 172.16.42.2
end 172.16.42.2
interface usb0
option subnet 255.255.255.0
```

The function is CDC NCM, which Linux (`cdc_ncm`), Windows 11 and macOS have drivers for. At high speed TCP moves 27 to 40 MB/s to the computer and 16 to 37 MB/s to the phone, in most boots, and a ping takes about 2 ms.

User space can make the device instead, with the usual configfs scripts. The device that is there from boot holds the controller, so turn it off in the configuration (`CONFIG_USB_CDC_COMPOSITE` and `CONFIG_USB_G_SERIAL` both off; `CONFIG_USB_CONFIGFS` is on), and mount nothing: configfs is already at `/sys/kernel/config`.

```
cd /sys/kernel/config/usb_gadget; mkdir g1; cd g1
echo 0x1d6b > idVendor; echo 0x0104 > idProduct
mkdir strings/0x409; echo Kestrel > strings/0x409/manufacturer
mkdir functions/ncm.usb0 functions/acm.gs0 configs/c.1
ln -s functions/ncm.usb0 functions/acm.gs0 configs/c.1
ls /sys/class/udc > UDC
ifconfig usb0 172.16.42.1 netmask 255.255.255.0
```

## Where the numbers come from

- Hardware addresses, reserved memory and identifiers: the Linux device tree for this phone (`sdm845.dtsi`, `sdm845-oneplus-common.dtsi`, `sdm845-oneplus-enchilada.dts`), in mainline and in the `sdm845-mainline` fork that phone distributions ship; the two agree on everything used here.
- Boot image layout (page size 4096, kernel offset `0x8000`, device tree appended to the compressed kernel): what those distributions use for this phone.
- Overlay labels: OnePlus's published kernel sources for the phone.

## Files

- `sdm845-oneplus-enchilada.dts` and the files it includes (`sdm845-oneplus-common.dtsi`, `sdm845.dtsi`, `sdm845-wcd9340.dtsi`, `pm8998.dtsi`, `pmi8998.dtsi`, and the headers under `include/dt-bindings/`): Linux 7.3.5's own files, unchanged (listed in `FROM-LINUX`), so that every device of the phone is described as Linux describes it. `cargo xtask bootimg` runs them through `cpp` and `dtc`, as Linux's build does, and adds the overlay sink.
- `sdm845-oneplus-enchilada.overlay-labels`: the labels the phone's overlays refer to.
- `sdm845-oneplus-enchilada-kestrel.dtsi`: Kestrel's own, always included. It names the panel's supplies (`vreg_l14a_1p88`, `panel_vci_3v3`, `panel_vddi_poc_1p8`) on the `simple-framebuffer` node, whose driver then holds them on: the panel has no driver, and the late regulator cleanup would otherwise turn them off 30 s after boot and blank the screen.
- `arch/arm64/configs/oneplus-enchilada_defconfig`: the phone's configuration.
- `tools/xtask/src/board.rs`: packaging, the overlay sink, the device tree check.
- `drivers/fbcon`: the console on the framebuffer.
- `arch/arm64/kernel`: everything else the phone has in common with QEMU's `virt` machine.
