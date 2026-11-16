/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>
 */

/* Kestrel kernel image layout for AArch64.
 *
 * The image is turned into a flat binary and loaded the way a Linux arm64
 * `Image` is: anywhere in memory at a 2 MiB boundary plus 0x80000. Linking
 * at KERNEL_BASE plus the same 0x80000 lets the entry code map the image
 * with 2 MiB blocks. Sections are contiguous, so the flat binary is the
 * image byte for byte up to the end of `.data`; `.bss` follows in memory
 * and is cleared by the entry code. */
OUTPUT_FORMAT(elf64-littleaarch64)
ENTRY(_start)
EXTERN(_start)

KERNEL_BASE = 0xFFFFFFFF80000000;

PHDRS
{
    text   PT_LOAD FLAGS(5); /* R-X */
    rodata PT_LOAD FLAGS(4); /* R-- */
    data   PT_LOAD FLAGS(6); /* RW- */
}

SECTIONS
{
    . = KERNEL_BASE + 0x80000;
    __image_start = .;

    .text : ALIGN(4K) {
        __text_start = .;
        KEEP(*(.text.entry))
        *(.text .text.*)
        . = ALIGN(4K);
        __text_end = .;
    } :text

    .rodata : ALIGN(4K) {
        __rodata_start = .;
        *(.rodata .rodata.*)
        *(.data.rel.ro .data.rel.ro.*)
        *(.got .got.*)
        . = ALIGN(4K);
        __rodata_end = .;
    } :rodata

    .data : ALIGN(4K) {
        __data_start = .;
        *(.data .data.*)
        . = ALIGN(4K);
    } :data

    .bss (NOLOAD) : ALIGN(4K) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(4K);
        __bss_end = .;
        __data_end = .;
    } :data

    __image_end = .;
    __image_size = __image_end - __image_start;

    /DISCARD/ : {
        *(.eh_frame*)
        *(.comment)
        *(.note*)
    }
}
