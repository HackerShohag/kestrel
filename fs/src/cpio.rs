// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The initramfs: a cpio archive in the "newc" format, as Linux takes it,
//! unpacked into a file system at boot.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;

use crate::errno::{Errno, Result};
use crate::inode::{FileType, Inode};
use crate::vfs::{Location, OpenOptions, Vfs};

const HEADER: usize = 110;

/// One member of an archive.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Member<'a> {
    pub name: &'a str,
    pub inode: u32,
    pub mode: u32,
    pub links: u32,
    pub rdev: (u32, u32),
    pub data: &'a [u8],
}

fn hex(field: &[u8]) -> Option<u32> {
    let text = core::str::from_utf8(field).ok()?;
    u32::from_str_radix(text, 16).ok()
}

fn align4(offset: usize) -> usize {
    offset.next_multiple_of(4)
}

/// The members of `archive`, up to the trailer. A damaged archive ends with
/// `Err(EINVAL)` after the members before the damage.
pub fn members(archive: &[u8]) -> impl Iterator<Item = Result<Member<'_>>> {
    let mut at = 0;
    let mut done = false;
    core::iter::from_fn(move || {
        if done {
            return None;
        }
        // Archives may be padded with zeros, also between concatenated ones.
        while archive.get(at..at + 4) == Some(&[0; 4]) {
            at += 4;
        }
        if at >= archive.len() {
            return None;
        }
        let member = parse(archive, &mut at);
        match &member {
            Ok(Some(_)) => {}
            Ok(None) => {
                done = true;
                return None;
            }
            Err(_) => done = true,
        }
        Some(member.map(|member| member.expect("handled above")))
    })
}

fn parse<'a>(archive: &'a [u8], at: &mut usize) -> Result<Option<Member<'a>>> {
    let header = archive.get(*at..*at + HEADER).ok_or(Errno::EINVAL)?;
    if &header[..6] != b"070701" && &header[..6] != b"070702" {
        return Err(Errno::EINVAL);
    }
    let field = |index: usize| hex(&header[6 + 8 * index..14 + 8 * index]).ok_or(Errno::EINVAL);
    let (inode, mode, links) = (field(0)?, field(1)?, field(4)?);
    let size = field(6)? as usize;
    let rdev = (field(9)?, field(10)?);
    let name_size = field(11)? as usize;
    let name_start = *at + HEADER;
    let name = archive
        .get(name_start..name_start + name_size)
        .and_then(|name| name.strip_suffix(&[0]))
        .and_then(|name| core::str::from_utf8(name).ok())
        .ok_or(Errno::EINVAL)?;
    let data_start = align4(name_start + name_size);
    let data = archive
        .get(data_start..data_start + size)
        .ok_or(Errno::EINVAL)?;
    *at = align4(data_start + size);
    if name == "TRAILER!!!" {
        return Ok(None);
    }
    Ok(Some(Member {
        name,
        inode,
        mode,
        links,
        rdev,
        data,
    }))
}

/// Unpack `archive` into `vfs` under `at`. Directories that exist are
/// kept; files are replaced. Returns how many members there were.
pub fn unpack(vfs: &Vfs, at: &Arc<Location>, archive: &[u8]) -> Result<usize> {
    // Hard-linked files: the first name made for each inode number.
    let mut linked: BTreeMap<u32, String> = BTreeMap::new();
    let mut count = 0;
    for member in members(archive) {
        let member = member?;
        count += 1;
        let name = member.name.trim_start_matches("./").trim_start_matches('/');
        if name.is_empty() || name == "." {
            continue;
        }
        let kind = FileType::from_mode(member.mode).ok_or(Errno::EINVAL)?;
        let permissions = (member.mode & 0o7777) as u16;
        match kind {
            FileType::Directory => match vfs.make_node(at, name, kind, permissions, (0, 0)) {
                Ok(_) | Err(Errno::EEXIST) => {}
                Err(error) => return Err(error),
            },
            FileType::Symlink => {
                let target = core::str::from_utf8(member.data).map_err(|_| Errno::EINVAL)?;
                replace(vfs, at, name)?;
                vfs.symlink(at, target, name)?;
            }
            FileType::Regular => {
                if member.links > 1 {
                    if let Some(first) = linked.get(&member.inode) {
                        replace(vfs, at, name)?;
                        vfs.link(at, first, name)?;
                        if !member.data.is_empty() {
                            write_file(vfs, at, name, member.data, permissions)?;
                        }
                        continue;
                    }
                    linked.insert(member.inode, String::from(name));
                }
                replace(vfs, at, name)?;
                write_file(vfs, at, name, member.data, permissions)?;
            }
            _ => {
                replace(vfs, at, name)?;
                vfs.make_node(at, name, kind, permissions, member.rdev)?;
            }
        }
    }
    Ok(count)
}

/// Remove what is at `name`, if it is not a directory.
fn replace(vfs: &Vfs, at: &Arc<Location>, name: &str) -> Result<()> {
    match vfs.unlink(at, name, false) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(error) => Err(error),
    }
}

fn write_file(
    vfs: &Vfs,
    at: &Arc<Location>,
    name: &str,
    data: &[u8],
    permissions: u16,
) -> Result<()> {
    let options = OpenOptions {
        write: true,
        create: true,
        permissions,
        ..OpenOptions::default()
    };
    let file = vfs.open(at, name, options)?;
    let inode: &Arc<dyn Inode> = file.inode();
    inode.truncate(0)?;
    let mut done = 0;
    while done < data.len() {
        done += file.write(&data[done..])?;
    }
    Ok(())
}
