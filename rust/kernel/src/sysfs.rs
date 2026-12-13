// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The tree the kernel mounts at `/sys`: directories, attribute files and
//! links that drivers and the device classes add by path, as Linux's
//! sysfs (`sysfs_create_dir`, `sysfs_create_file`, `sysfs_create_link`).
//!
//! Linux's Rust crate has no sysfs API; this one is Kestrel's. An
//! attribute is an object implementing [`Attribute`] (`show`, and
//! `store` for writable ones), asked whenever the file is read or
//! written, never with a lock of the file system held. The tree is a RAM
//! file system of `kestrel-vfs`; [`root`] hands it to whoever mounts it,
//! and host tests read it with [`read`].

use rust_alloc::string::String;
use rust_alloc::sync::Arc;

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{FileType, Inode, ramfs};

pub use kestrel_vfs::ramfs::Attribute;

use crate::prelude::*;

static ROOT: SpinLock<Option<Arc<dyn Inode>>> = SpinLock::new(None);

fn from_errno(errno: kestrel_vfs::Errno) -> Error {
    Error::from_errno(-i32::from(errno.0))
}

/// The root of the tree, made on first use.
pub fn root() -> Arc<dyn Inode> {
    ROOT.lock().get_or_insert_with(ramfs::new).clone()
}

/// The parts of `path` (relative to `/sys`, with or without a leading
/// `/`).
fn parts(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|part| !part.is_empty())
}

/// The directory at `path`, made with its parents where missing
/// (`mkdir -p`).
pub fn create_dir_all(path: &str) -> Result<Arc<dyn Inode>> {
    let mut directory = root();
    for part in parts(path) {
        directory = match directory.lookup(part) {
            Ok(found) if found.kind() == FileType::Directory => found,
            Ok(_) => return Err(ENOTDIR),
            Err(kestrel_vfs::Errno::ENOENT) => {
                match directory.create(part, FileType::Directory, 0o755, (0, 0)) {
                    Ok(made) => made,
                    // Made meanwhile by someone else.
                    Err(kestrel_vfs::Errno::EEXIST) => {
                        directory.lookup(part).map_err(from_errno)?
                    }
                    Err(error) => return Err(from_errno(error)),
                }
            }
            Err(error) => return Err(from_errno(error)),
        };
    }
    Ok(directory)
}

/// `path` split into its directory (made where missing) and its name.
fn parent(path: &str) -> Result<(Arc<dyn Inode>, &str)> {
    let trimmed = path.trim_end_matches('/');
    let (directory, name) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
    if name.is_empty() {
        return Err(EINVAL);
    }
    Ok((create_dir_all(directory)?, name))
}

/// Add the attribute file at `path` with `mode` (`0o444` read-only,
/// `0o644` for one root may write), its directory made where missing.
pub fn create_file(path: &str, mode: u16, attribute: Arc<dyn Attribute>) -> Result {
    let (directory, name) = parent(path)?;
    ramfs::add_attribute(&directory, name, mode, attribute)
        .map(|_| ())
        .map_err(from_errno)
}

/// Add the symbolic link at `path` pointing to `target`.
pub fn create_link(path: &str, target: &str) -> Result {
    let (directory, name) = parent(path)?;
    directory
        .symlink(name, target)
        .map(|_| ())
        .map_err(from_errno)
}

/// Remove what is at `path`, a directory with all it holds.
pub fn remove(path: &str) -> Result {
    let (directory, name) = parent(path)?;
    let inode = directory.lookup(name).map_err(from_errno)?;
    if inode.kind() == FileType::Directory {
        let mut names = rust_alloc::vec::Vec::new();
        let mut index = 0;
        while let Some(entry) = inode.read_dir(index).map_err(from_errno)? {
            index += 1;
            if entry.name != "." && entry.name != ".." {
                names.push(entry.name);
            }
        }
        for child in names {
            remove(&rust_alloc::format!(
                "{}/{child}",
                path.trim_end_matches('/')
            ))?;
        }
    }
    directory
        .unlink(name, inode.kind() == FileType::Directory)
        .map_err(from_errno)
}

/// What the file at `path` reads now; for a link, its target.
pub fn read(path: &str) -> Result<String> {
    let mut inode = root();
    for part in parts(path) {
        inode = inode.lookup(part).map_err(from_errno)?;
    }
    if inode.kind() == FileType::Symlink {
        return inode.read_link().map_err(from_errno);
    }
    let mut bytes = rust_alloc::vec::Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        let read = inode
            .read_at(bytes.len() as u64, &mut chunk)
            .map_err(from_errno)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(bytes).map_err(|_| EINVAL)
}

/// Write `text` to the attribute at `path`, as a program's `write` does.
pub fn write(path: &str, text: &str) -> Result {
    let mut inode = root();
    for part in parts(path) {
        inode = inode.lookup(part).map_err(from_errno)?;
    }
    inode
        .write_at(0, text.as_bytes())
        .map(|_| ())
        .map_err(from_errno)
}

/// An attribute made of a function, for values with no object of their
/// own to implement [`Attribute`].
pub struct ShowFn<F: Fn() -> String + Send + Sync>(pub F);

impl<F: Fn() -> String + Send + Sync> Attribute for ShowFn<F> {
    fn show(&self) -> String {
        (self.0)()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_links_and_directories_by_path() {
        create_file(
            "/test-sysfs/a/b/value",
            0o444,
            Arc::new(ShowFn(|| String::from("5\n"))),
        )
        .unwrap();
        assert_eq!(read("test-sysfs/a/b/value").unwrap(), "5\n");
        create_link("test-sysfs/link", "a/b").unwrap();
        assert_eq!(read("/test-sysfs/link").unwrap(), "a/b");
        assert_eq!(write("/test-sysfs/a/b/value", "1"), Err(EACCES));
        assert_eq!(
            create_file("test-sysfs/a/b/value", 0o444, Arc::new(ShowFn(String::new))),
            Err(EEXIST)
        );
        remove("/test-sysfs").unwrap();
        assert_eq!(read("/test-sysfs/a/b/value"), Err(ENOENT));
    }
}
