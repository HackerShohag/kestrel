// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The stack a Linux program starts with: argument and environment
//! strings, then `argc`, `argv`, `envp` and the auxiliary vector, with the
//! stack pointer at `argc`, 16-byte aligned.

use alloc::vec::Vec;

use kestrel_vfs::{Errno, Result};

pub const AT_NULL: u64 = 0;
pub const AT_PHDR: u64 = 3;
pub const AT_PHENT: u64 = 4;
pub const AT_PHNUM: u64 = 5;
pub const AT_PAGESZ: u64 = 6;
pub const AT_BASE: u64 = 7;
pub const AT_FLAGS: u64 = 8;
pub const AT_ENTRY: u64 = 9;
pub const AT_UID: u64 = 11;
pub const AT_EUID: u64 = 12;
pub const AT_GID: u64 = 13;
pub const AT_EGID: u64 = 14;
pub const AT_PLATFORM: u64 = 15;
pub const AT_HWCAP: u64 = 16;
pub const AT_HWCAP2: u64 = 26;
pub const AT_CLKTCK: u64 = 17;
pub const AT_SECURE: u64 = 23;
pub const AT_RANDOM: u64 = 25;
pub const AT_EXECFN: u64 = 31;

/// The most the arguments, environment and vectors may take together
/// (Linux allows a quarter of the stack limit; this is less).
pub const MAX_STACK_IMAGE: usize = 128 * 1024;

/// What goes on the stack besides the arguments and the environment.
pub struct Start<'a> {
    pub arguments: &'a [&'a [u8]],
    pub environment: &'a [&'a [u8]],
    /// Auxiliary vector entries, without the ones that point at strings
    /// placed here (`AT_RANDOM`, `AT_PLATFORM`, `AT_EXECFN`) and `AT_NULL`.
    pub auxiliary: &'a [(u64, u64)],
    pub platform: &'a [u8],
    pub random: [u8; 16],
    pub path: &'a [u8],
}

/// The stack image that ends at `top`: its bytes, which go at the
/// returned stack pointer.
pub fn build(top: u64, start: &Start<'_>) -> Result<(Vec<u8>, u64)> {
    // Strings, from the top down: path, platform, random bytes, then the
    // arguments and the environment.
    let mut strings: Vec<u8> = Vec::new();
    let mut place = |bytes: &[u8], terminate: bool| -> usize {
        let at = strings.len();
        strings.extend_from_slice(bytes);
        if terminate {
            strings.push(0);
        }
        at
    };
    let path = place(start.path, true);
    let platform = place(start.platform, true);
    let random = place(&start.random, false);
    let arguments: Vec<usize> = start
        .arguments
        .iter()
        .map(|argument| place(argument, true))
        .collect();
    let environment: Vec<usize> = start
        .environment
        .iter()
        .map(|variable| place(variable, true))
        .collect();
    let strings_start = (top - strings.len() as u64) & !15;
    let address = |offset: usize| strings_start + offset as u64;

    let mut words: Vec<u64> = Vec::new();
    words.push(start.arguments.len() as u64);
    words.extend(arguments.iter().map(|&offset| address(offset)));
    words.push(0);
    words.extend(environment.iter().map(|&offset| address(offset)));
    words.push(0);
    for &(key, value) in start.auxiliary {
        words.extend([key, value]);
    }
    words.extend([
        AT_RANDOM,
        address(random),
        AT_PLATFORM,
        address(platform),
        AT_EXECFN,
        address(path),
        AT_NULL,
        0,
    ]);

    let pointer = (strings_start - 8 * words.len() as u64) & !15;
    let size = (top - pointer) as usize;
    if size > MAX_STACK_IMAGE {
        return Err(Errno::E2BIG);
    }
    let mut image = alloc::vec![0u8; size];
    for (index, word) in words.iter().enumerate() {
        image[8 * index..8 * index + 8].copy_from_slice(&word.to_le_bytes());
    }
    let strings_at = (strings_start - pointer) as usize;
    image[strings_at..strings_at + strings.len()].copy_from_slice(&strings);
    Ok((image, pointer))
}
