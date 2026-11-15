<!-- SPDX-License-Identifier: GPL-2.0-only -->
<!-- Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com> -->

# Kestrel on the OnePlus 6

**Status: the phone's boot loader does not start the image yet; the kernel
has never run on the phone.** Everything below the boot loader hand-over is
the same code that passes the self-test on QEMU's `virt` machine. What is
specific to the phone (the device tree, the boot image, the screen) has only
been checked as far as that is possible without the hardware.

**Read "First attempt on a phone" below before trying it.** A boot attempt
that the boot loader refuses is not free of side effects.

## What it does

The kernel boots, starts all eight CPUs, shows its console on the screen,
runs the self-test (well under a minute), prints `KESTREL-SELFTEST: PASS` or
`FAIL`, and restarts the phone two minutes later.

`fastboot boot` loads the image into RAM and starts it; no partition is
written. But see below: when the boot loader refuses an image, it can change
which slot the phone boots from.

## What you need

- A OnePlus 6 (`enchilada`) with an unlocked boot loader.
- `fastboot` on the computer, and for building: `dtc`, `gzip` and `mkbootimg`
  (the one from the Android tools).

## Build and start

```
cargo xtask bootimg
```

This builds the AArch64 kernel, compiles `kestrel.dts`, checks the device tree
with the kernel's own parser, and writes
`target/boards/oneplus-enchilada/boot.img`. Add `--release` for an optimised
kernel and `--cmdline "reboot=600"` (for example) for a different command line.

Put the phone into fastboot mode (power off, then hold volume up and power),
connect it, and run:

```
fastboot boot target/boards/oneplus-enchilada/boot.img
```

## What you should see, and what it means if you do not

| What happens | What it means |
| --- | --- |
| White text on black, ending in `KESTREL-SELFTEST: PASS` and `restarting in 120 s`; the phone restarts two minutes later | Everything works. |
| Text, but `FAIL` lines or a `KERNEL PANIC` report | The kernel runs and something in it does not work on this hardware. The text says what; a photo of the screen is the bug report. |
| The boot loader's logo stays, and the phone restarts by itself after a bit more than two minutes | The kernel booted, kept time and finished. Only the screen is not showing what is written to it (see below). |
| The phone restarts at once, or returns to fastboot mode | The boot loader refused the image, or the kernel failed within its first moments. |
| The logo stays for good | The kernel stopped early, before it could show anything. |

The console starts again at the top when it reaches the bottom of the screen
instead of scrolling. The newest text is the block that ends above the blank
line.

## First attempt on a phone (2026-11-15)

Tried on a OnePlus 6 with Ubuntu Touch installed, boot loader unlocked.

- `fastboot boot` answers `OKAY`, and the phone stays in fastboot mode. The
  boot loader loaded the image and then declined to start it. The kernel
  never ran.
- The same happens, from a freshly restarted boot loader, with the boot
  image a mainline-kernel distribution publishes for this phone. So the
  refusal is not about Kestrel's image. That image and ours are packed the
  same way and carry the same identifiers.
- The likely reason: the phone still has the `dtbo` partition of its
  Android-style system. While that partition holds a valid overlay, the boot
  loader merges it into whatever device tree the boot image brings, and a
  tree without the labels the overlay refers to cannot be merged. This is
  why the install instructions of mainline distributions for this phone
  have the user erase `dtbo`, which in turn stops an Android-style system
  from booting until `dtbo` is written back.
- **Side effect.** After a refused boot attempt this boot loader can mark
  the active slot as unbootable and switch to the other slot. The phone then
  restarts into fastboot instead of its system. Nothing is lost; the slot
  flags are put back with `fastboot set_active a` (or `b`: whichever
  `fastboot getvar current-slot` showed before the attempt). Note the
  current slot before trying, and avoid further attempts until the device
  tree question is settled.

Ways forward, none of them tried yet:

1. Make Kestrel's tree mergeable: read the phone's `dtbo` partition (from
   the installed system, as root), list the labels its overlays refer to,
   and give the tree a `__symbols__` node that has them all, pointing at a
   node the kernel ignores. Nothing on the phone changes.
2. Erase `dtbo`, as the mainline distributions do, after saving a copy to
   write back later.

## What could go wrong

These are the things that could not be verified without the phone.

- **The screen.** The kernel draws into the memory the boot loader's splash
  screen is shown from (`simple-framebuffer` in the device tree, 1080 by 2280
  pixels at `0x9d400000`). The Linux device tree for this phone declares the
  same framebuffer, so it is expected to work, but if the panel only takes a
  new picture when the display controller is told to send one, the logo will
  stay. The timed restart exists for that case.
- **The boot loader's device tree handling.** It picks the tree by
  `qcom,msm-id` and `qcom,board-id`, fills in the memory size and the command
  line, and applies the overlay from the phone's `dtbo` partition if there is
  one. That is where the first attempt ended; see above. Do not erase
  partitions to get around it without a backup; the installed system needs
  them.
- **Where the kernel is loaded.** The entry code needs the image at a 2 MiB
  boundary plus `0x80000`, which is what the image header asks for and what
  this boot loader does for Linux. Anywhere else, it stops at once.
- **The watchdog.** If the boot loader leaves it running the kernel stops it
  (`crates/kernel/src/board.rs`). If that does not work, the phone restarts
  earlier than the two minutes.

## No serial console

The phone has a debug UART, but it is not in the device tree on purpose: its
clock may be off when the boot loader hands over, and on this chip touching
the registers of a peripheral without a clock hangs the bus. The screen is the
console.

## Where the numbers come from

- Hardware addresses, reserved memory and identifiers: the Linux device tree
  for this phone (`sdm845.dtsi`, `sdm845-oneplus-common.dtsi`,
  `sdm845-oneplus-enchilada.dts`), in mainline and in the `sdm845-mainline`
  fork that phone distributions ship; the two agree on everything used here.
- Boot image layout (page size 4096, kernel offset `0x8000`, device tree
  appended to the compressed kernel): what those distributions use for this
  phone.

## Files

- `kestrel.dts`: the device tree. Only what the kernel uses.
- `xtask/src/board.rs`: packaging and the device tree check.
- `crates/fbcon`: the console on the framebuffer.
- `crates/core/src/arch/aarch64`: everything else the phone has in common
  with QEMU's `virt` machine.
