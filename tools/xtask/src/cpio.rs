// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Writing cpio archives in the "newc" format, the initramfs format of
//! Linux and of Kestrel.

/// What an archive member is.
pub enum Kind<'a> {
    Directory,
    File(&'a [u8]),
    Symlink(&'a str),
    /// A character device with this major and minor number.
    CharDevice(u32, u32),
}

/// An archive being written.
#[derive(Default)]
pub struct Archive {
    bytes: Vec<u8>,
    next_inode: u32,
}

impl Archive {
    /// Add `name` (without a leading slash) with `permissions`.
    pub fn add(&mut self, name: &str, kind: Kind<'_>, permissions: u32) -> &mut Self {
        self.next_inode += 1;
        let (mode, data, rdev, links): (u32, &[u8], (u32, u32), u32) = match kind {
            Kind::Directory => (0o040000, &[], (0, 0), 2),
            Kind::File(data) => (0o100000, data, (0, 0), 1),
            Kind::Symlink(target) => (0o120000, target.as_bytes(), (0, 0), 1),
            Kind::CharDevice(major, minor) => (0o020000, &[], (major, minor), 1),
        };
        self.member(name, self.next_inode, mode | permissions, links, rdev, data);
        self
    }

    fn member(
        &mut self,
        name: &str,
        inode: u32,
        mode: u32,
        links: u32,
        rdev: (u32, u32),
        data: &[u8],
    ) {
        let fields = [
            inode,
            mode,
            0,
            0,
            links,
            0,
            data.len() as u32,
            0,
            0,
            rdev.0,
            rdev.1,
            name.len() as u32 + 1,
            0,
        ];
        self.bytes.extend_from_slice(b"070701");
        for field in fields {
            self.bytes
                .extend_from_slice(format!("{field:08X}").as_bytes());
        }
        self.bytes.extend_from_slice(name.as_bytes());
        self.bytes.push(0);
        self.pad();
        self.bytes.extend_from_slice(data);
        self.pad();
    }

    fn pad(&mut self) {
        while !self.bytes.len().is_multiple_of(4) {
            self.bytes.push(0);
        }
    }

    /// The archive, with its trailer.
    pub fn finish(mut self) -> Vec<u8> {
        self.member("TRAILER!!!", 0, 0, 1, (0, 0), &[]);
        self.bytes
    }
}
