<!-- SPDX-License-Identifier: GPL-2.0-only -->

<!-- Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com> -->

# The Kconfig language

Kestrel's options are declared in `Kconfig` files, in a subset of the language Linux uses for its own. Anything written in this subset means in Kestrel what it means in Linux. This document lists what the subset has; [kconfig.md](kconfig.md) describes how to configure.

## An example

```
menu "Kernel hacking"

config SELFTEST
	bool "Run the self-test at boot"
	default y
	depends on DEBUG_KERNEL
	help
	  The kernel runs its self-test once it is up and reports PASS or
	  FAIL. `make test` needs it.

endmenu
```

Files indent with tabs, as Linux's do. Help text is indented further than the keywords; it ends at the first line that is indented less. Lines starting with `#` are comments.

## Entries

| Entry | Meaning |
| --- | --- |
| `mainmenu "TEXT"` | The title of the configuration. `$(ARCH)` and `$(KERNELVERSION)` in it are filled in |
| `source "PATH"` | Read another `Kconfig` file, given relative to the root of the tree |
| `menu "TITLE"` ... `endmenu` | A submenu. A `depends on` right after `menu` applies to everything in it |
| `config NAME` | An option, called `CONFIG_NAME` in `.config` and in the code. `menuconfig NAME` is accepted and means the same |
| `choice` ... `endchoice` | A group of yes/no options of which exactly one is on. Its members are the `config` entries inside |
| `comment "TEXT"` | A line of text in the menu, shown as `*** TEXT ***` |

## Attributes of a config entry

| Attribute | Meaning |
| --- | --- |
| `bool ["PROMPT"]` | A yes/no option. Without a prompt it cannot be set by hand |
| `string ["PROMPT"]` | A text option |
| `prompt "PROMPT"` | The prompt, on a line of its own |
| `default VALUE [if EXPR]` | The value when nobody has set one: `y` or `n` for a bool, `"text"` for a string. Several may be given; the first whose condition holds applies |
| `depends on EXPR` | The option is shown, and can be on, only while the expression holds. Otherwise it is off (or empty) |
| `select NAME [if EXPR]` | While this option is on, `NAME` is on too, whatever its own dependencies. Only bools select, and only bools are selected |
| `help` | The help text follows, indented |

## Attributes of a choice

| Attribute | Meaning |
| --- | --- |
| `prompt "PROMPT"` | What the menu calls the choice |
| `default NAME` | The member that is on unless the configuration chooses another |
| `depends on EXPR` | The choice, and so all its members, depends on it |
| `help` | Help text |

## Expressions

An expression is a symbol name, `!` before an expression, or expressions joined with `&&` and `||`; `&&` binds tighter. A symbol counts as true when it is `y`. Parentheses are not supported. Only bool symbols may appear in expressions.

## How values are worked out

These are Linux's rules:

1. An option whose dependencies do not hold is off (or empty), whatever the configuration says.
2. An option with a prompt takes the value the configuration gives it, else its default.
3. An option without a prompt always takes its default; the configuration cannot change it. It is how values that follow from other values are written (`CONFIG_BOARD` follows from the board choice).
4. A `select` turns its target on.
5. In a choice, the member the configuration names is on; else the choice's default; else its first member that can be on. All others are off.

The rules are applied until nothing changes any more.

## What is not supported

Compared with Linux: the types `tristate`, `int` and `hex` (and so modules), `range`, `imply`, `visible if`, `def_bool`, `option` and `modules`, parentheses in expressions, comparisons (`=`, `!=`), and macros other than `$(ARCH)` and `$(KERNELVERSION)` in the main menu's title. A file that uses them is refused with the file name and line.
