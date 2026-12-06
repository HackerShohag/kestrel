<!-- SPDX-License-Identifier: GPL-2.0-only -->

<!-- Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com> -->

# Configuring Kestrel

Kestrel is configured the way Linux is. You choose a board and options, the result is written to `.config` at the root of the tree, and every build reads `.config`. The commands, the files and the screens are the ones a Linux developer knows: `make menuconfig`, `make <board>_defconfig`, `make savedefconfig`, `scripts/config`, and so on.

Every `make` target runs `cargo xtask` with the same name, so `make menuconfig` and `cargo xtask menuconfig` are the same thing. Use whichever you prefer; this document writes `make`.

## Quick start

```
make help                          # what there is
make q35_defconfig                 # configure for the PC that QEMU emulates
make menuconfig                    # look around, change options
make test                          # build, boot in QEMU, run the self-test
```

For the OnePlus 6:

```
make oneplus-enchilada_defconfig
make                               # writes target/boards/oneplus-enchilada/boot.img
fastboot boot target/boards/oneplus-enchilada/boot.img
```

Building without a `.config` is an error, as in Linux: configure first.

## The boards

| Board | Architecture | Defconfig | What `make` produces |
| --- | --- | --- | --- |
| PC emulated by QEMU (q35, UEFI firmware) | x86 | `q35_defconfig` | An EFI system partition image that `make run` and `make test` boot |
| ARM machine emulated by QEMU (virt, GICv3) | arm64 | `virt_defconfig` | A flat kernel image that `make run` and `make test` boot |
| OnePlus 6 (enchilada) | arm64 | `oneplus-enchilada_defconfig` | An Android boot image for `fastboot boot` ([notes](../arch/arm64/oneplus-enchilada.md)) |

`make defconfig` configures the default board of an architecture: `make ARCH=x86 defconfig` (the default) gives q35, `make ARCH=arm64 defconfig` gives virt.

## Configuration targets

| Target | What it does |
| --- | --- |
| `make config` | Asks every question in turn, on the command line |
| `make menuconfig` | The full-screen menu program (below) |
| `make oldconfig` | Asks only the questions `.config` has no answer to: options added since it was written |
| `make olddefconfig` | Like `oldconfig`, but gives new options their defaults without asking |
| `make listnewconfig` | Lists the options `.config` has no answer to |
| `make defconfig` | The default board of `ARCH` (x86: q35, arm64: virt) |
| `make <board>_defconfig` | The configuration of a board, from `arch/<arch>/configs/<board>_defconfig` |
| `make savedefconfig` | Writes `./defconfig`: only what differs from the defaults |
| `make allnoconfig` | Every option that can be off is off |
| `make allyesconfig` | Every option that can be on is on |
| `make alldefconfig` | Every option has its default |
| `scripts/config` | Changes options in `.config` from the command line (below) |

Every target that writes `.config` keeps the previous one as `.config.old`.

## menuconfig

`make menuconfig` is a full-screen program that looks and works like Linux's. It needs a terminal that understands ANSI escape codes (any terminal emulator does) and the `stty` command, which every Unix-like system has; nothing has to be installed. It is easiest to use at 80 by 24 characters or more.

The screen shows one menu at a time. The top line names the file and the configuration (`.config - Kestrel/arm64 0.1.0 Kernel Configuration`), the line under it shows where you are in the menus.

What the lines of a menu mean:

| Line | Meaning |
| --- | --- |
| `[*] Option` | A yes/no option that is on |
| `[ ] Option` | A yes/no option that is off |
| `-*- Option` | On, because another option that is on selects it; it cannot be switched off here |
| `(text) Option` | A text option and its value |
| `Board (OnePlus 6 (enchilada))  --->` | A choice: one of several, the one in brackets is chosen. Press Enter to choose another |
| `Submenu  --->` | A submenu; Enter opens it. `----` instead of `--->` means it has nothing to show right now |

Keys:

| Key | What it does |
| --- | --- |
| Up, Down, Page Up, Page Down, Home, End | Move in the menu |
| Enter | Run the highlighted button (normally `<Select>`): open a submenu or a choice, edit a text option, switch a yes/no option |
| Space | Switch a yes/no option; open a choice or a text option |
| `y`, `n` | Switch a yes/no option on or off |
| A letter or digit | Jump to the next line whose highlighted letter it is |
| Tab, Left, Right | Move between the buttons at the bottom |
| `?` | Help for the highlighted option: its text, symbol name, type, where it is defined, what it depends on and what selects it |
| `/` | Search for options by name (with or without `CONFIG_`) or by prompt |
| Esc Esc | Leave the menu; in the main menu, leave the program |

The buttons: `<Select>`, `< Exit >` (leave the menu), `< Help >`, `< Save >` (write the configuration to a file of your choice; `.config` is offered) and `< Load >` (read one).

When you leave the main menu after changing something, menuconfig asks whether to save the new configuration. Answer `<Yes>` to write `.config`, `<No>` to leave it as it was, or press Esc Esc to go back.

In the help and search screens, the arrow keys and Page Up/Down scroll, and Enter or Esc closes the screen.

## config and oldconfig

`make config` asks one question per option, in menu order, the way Linux's does:

```
Run the self-test at boot (SELFTEST) [Y/n/?]
```

The capital letter is the current answer, which Enter keeps. `?` shows the help. A text option shows its value in brackets, a choice lists its members and marks the current one with `>`. `make oldconfig` asks the same questions, but only those `.config` has no answer to, and marks them `(NEW)`.

Answers can come from a file or a pipe, for scripts: `printf 'y\n\n' | make oldconfig`. When the input ends, the remaining questions keep their current answers.

## scripts/config

`scripts/config` changes `.config` without questions, like Linux's script of the same name:

```
scripts/config --enable SELFTEST --disable FB_CONSOLE
scripts/config --set-str CMDLINE "reboot=60"
scripts/config --state BOARD
```

| Command | What it does |
| --- | --- |
| `--enable OPTION`, `-e OPTION` | Switch a yes/no option on (for a member of a choice: choose it) |
| `--disable OPTION`, `-d OPTION` | Switch a yes/no option off |
| `--set-str OPTION TEXT` | Set a text option |
| `--state OPTION`, `-s OPTION` | Print the value: `y`, `n`, the text, or `undef` |

Options are written with or without `CONFIG_`. Unlike Linux's script, this one checks every change against the `Kconfig` files and works the configuration out again, so no `make olddefconfig` is needed afterwards.

## The options

| Option | Menu | What it does |
| --- | --- | --- |
| `CONFIG_LOCALVERSION` | General setup | Appended to the version in the kernel's banner |
| `CONFIG_CMDLINE` | General setup | The kernel command line, put where the board's boot path takes it from |
| `CONFIG_BOARD_Q35`, `CONFIG_BOARD_VIRT`, `CONFIG_BOARD_ONEPLUS_ENCHILADA` | Platform selection | The board, a choice of one |
| `CONFIG_BOARD` | (none) | The board's name; follows from the choice |
| `CONFIG_X86`, `CONFIG_ARM64` | (none) | The architecture; selected by the board |
| `CONFIG_FB_CONSOLE` | Device Drivers, Graphics support | The console on a boot loader's framebuffer |
| `CONFIG_INPUT_EVBUG` | Device Drivers, Input device support | Print every input event on the console (debugging) |
| `CONFIG_QCOM_WDT` | Device Drivers, Watchdog Timer Support | Stop the watchdog a Qualcomm boot loader left running (arm64 only) |
| `CONFIG_DEBUG_KERNEL` | Kernel hacking | Debug build, with assertions and the lock-order checker; off is a release build |
| `CONFIG_SELFTEST` | Kernel hacking | Run the self-test at boot; `make test` needs it |

The help screens of `menuconfig` (`?`) say more about each.

## The .config file

`.config` is written as Linux writes it, menu titles included:

```
#
# Automatically generated file; DO NOT EDIT.
# Kestrel/arm64 0.1.0 Kernel Configuration
#

#
# Platform selection
#
# CONFIG_BOARD_Q35 is not set
# CONFIG_BOARD_VIRT is not set
CONFIG_BOARD_ONEPLUS_ENCHILADA=y
CONFIG_BOARD="oneplus-enchilada"
# end of Platform selection
```

`CONFIG_NAME=y` is on, `# CONFIG_NAME is not set` is off, `CONFIG_NAME="text"` is a text value. Change it with the targets above rather than by hand; if you do edit it, run `make olddefconfig` afterwards. It is not in git.

## Defconfigs

A defconfig, `arch/<arch>/configs/<board>_defconfig`, holds only what differs from the defaults, for example the OnePlus 6's:

```
CONFIG_BOARD_ONEPLUS_ENCHILADA=y
CONFIG_CMDLINE="reboot=120"
CONFIG_QCOM_WDT=y
```

To change a board's defaults: configure the board, change what you want, run `make savedefconfig`, and move `./defconfig` over the board's file.

## Building with a configuration

`make` (or `make build`, `make run`, `make test`, `make crash`) reads `.config`. Two variables change that for a single command, without touching `.config`:

- `ARCH=x86` or `ARCH=arm64` uses the QEMU board of that architecture. This is how to test both architectures, whatever `.config` says: `make test ARCH=x86`, `make test ARCH=arm64`.
- `XTASKFLAGS="..."` passes more options: `--release` (a release build), `--cmdline TEXT` (instead of `CONFIG_CMDLINE`), `--defconfig NAME`, and for QEMU `--smp N`, `--mem MIB`, `--kvm`, `--cpu MODEL`. Example: `make test XTASKFLAGS="--smp 8 --kvm"`.

With `cargo xtask` the same options are written directly: `cargo xtask test --arch arm64 --smp 8`.

## How the kernel sees the options

Before building, `xtask` copies the configuration to `target/kestrel/config` and points the kernel image's build script (`init/build.rs`) at it. The build script reads the `Kconfig` files with the same reader as `xtask` and, as Linux does for its Rust code, turns each yes/no option that is on into a cfg and each text option into a compile-time environment variable:

```rust
#[cfg(CONFIG_FB_CONSOLE)]
kestrel_fbcon::init();

info!("Kestrel {}{}", env!("CARGO_PKG_VERSION"), env!("CONFIG_LOCALVERSION"));
```

So an option that is off leaves its code out of the image altogether. A plain `cargo build` or `cargo clippy` of the kernel uses `.config` if there is one, and the defaults otherwise.

## Adding an option

1. Declare it in the `Kconfig` file of the part of the tree it belongs to, in the right menu, with a prompt, a default and help text. [kconfig-language.md](kconfig-language.md) describes the language.
2. Use it in the code: `#[cfg(CONFIG_NAME)]` for a yes/no option, `env!("CONFIG_NAME")` for text.
3. Say `y` to it in the defconfigs of the boards that need it.
4. Check: `make allyesconfig`, `make allnoconfig` and each board's defconfig should all build (`cargo clippy -p kestrel-kernel --target ...` is quickest).

## Adding a board

1. Add a member to the board choice in `arch/Kconfig` that selects the architecture, and a `default` for `CONFIG_BOARD`.
2. Add the board to the list in `tools/xtask/src/config.rs` (and, for a real machine, how its boot image is packaged, in `tools/xtask/src/board.rs`).
3. Write `arch/<arch>/configs/<board>_defconfig`.

## Files

| File | What it is |
| --- | --- |
| `Kconfig`, `init/Kconfig`, `arch/Kconfig`, `arch/<arch>/Kconfig`, `drivers/Kconfig`, `lib/Kconfig.debug` | The options |
| `arch/<arch>/configs/*_defconfig` | The boards' configurations |
| `.config`, `.config.old` | The configuration, and the one before |
| `Makefile` | The `make` targets |
| `scripts/config` | Changing `.config` from the command line |
| `tools/xtask/src/kconfig.rs` | Reading `Kconfig` and `.config` files |
| `tools/xtask/src/config.rs` | The configuration targets |
| `tools/xtask/src/menuconfig.rs` | The full-screen program |
| `init/build.rs` | Turning the configuration into cfgs for the kernel |
