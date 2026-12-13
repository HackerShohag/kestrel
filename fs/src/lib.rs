// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `kestrel-vfs`: the virtual file system.
//!
//! - `inode`: what a file system provides ([`Inode`]).
//! - `vfs`: paths, mounts and open files ([`Vfs`], [`OpenFile`]).
//! - `ramfs`: a file system in memory.
//! - `cpio`: the initramfs format.
//! - `errno`: error numbers with Linux's values.
//!
//! All of it is safe code and pure logic, tested on the host.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod cpio;
pub mod errno;
pub mod inode;
pub mod permission;
pub mod ramfs;
pub mod sparse;
pub mod vfs;

pub use errno::{Errno, Result};
pub use inode::{Change, DirEntry, FileType, FsStats, Inode, Metadata, Times};
pub use permission::{Credentials, Root};
pub use vfs::{Location, OpenFile, OpenOptions, Vfs, Whence};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::Credentials;
    use alloc::string::String;
    use alloc::sync::Arc;
    use alloc::vec::Vec;

    fn tree() -> (Vfs, Arc<Location>) {
        let vfs = Vfs::new(ramfs::new());
        let root = vfs.root();
        (vfs, root)
    }

    fn write(vfs: &Vfs, at: &Arc<Location>, path: &str, data: &[u8]) {
        let options = OpenOptions {
            write: true,
            create: true,
            truncate: true,
            permissions: 0o644,
            ..OpenOptions::default()
        };
        let file = vfs.open(at, path, options).unwrap();
        assert_eq!(file.write(data).unwrap(), data.len());
    }

    fn read(vfs: &Vfs, at: &Arc<Location>, path: &str) -> Vec<u8> {
        let options = OpenOptions {
            read: true,
            ..OpenOptions::default()
        };
        let file = vfs.open(at, path, options).unwrap();
        let mut data = Vec::new();
        let mut chunk = [0; 7];
        loop {
            let read = file.read(&mut chunk).unwrap();
            if read == 0 {
                return data;
            }
            data.extend_from_slice(&chunk[..read]);
        }
    }

    fn mkdir(vfs: &Vfs, at: &Arc<Location>, path: &str) {
        vfs.make_node(at, path, FileType::Directory, 0o755, (0, 0))
            .unwrap();
    }

    /// A counter that shows its value and takes a new one.
    struct Counter(kestrel_core::sync::SpinLock<u32>);

    impl ramfs::Attribute for Counter {
        fn show(&self) -> String {
            let mut value = self.0.lock();
            *value += 1;
            alloc::format!("{}\n", *value)
        }

        fn store(&self, text: &str) -> Result<()> {
            *self.0.lock() = text.trim().parse().map_err(|_| Errno::EINVAL)?;
            Ok(())
        }
    }

    struct Fixed;

    impl ramfs::Attribute for Fixed {
        fn show(&self) -> String {
            String::from("fixed\n")
        }
    }

    #[test]
    fn attribute_files_show_and_store_through_their_object() {
        let (vfs, root) = tree();
        mkdir(&vfs, &root, "/sys");
        let directory = vfs
            .open(
                &root,
                "/sys",
                OpenOptions {
                    read: true,
                    ..OpenOptions::default()
                },
            )
            .unwrap();
        let counter = Arc::new(Counter(kestrel_core::sync::SpinLock::new(41)));
        ramfs::add_attribute(directory.inode(), "count", 0o644, counter.clone()).unwrap();
        ramfs::add_attribute(directory.inode(), "fixed", 0o444, Arc::new(Fixed)).unwrap();
        // Made when read: each open-and-read shows the value then.
        assert_eq!(read(&vfs, &root, "/sys/count"), b"42\n");
        write(&vfs, &root, "/sys/count", b"7\n");
        assert_eq!(*counter.0.lock(), 7);
        assert_eq!(vfs.stat(&root, "/sys/count", true).unwrap().size, 4096);
        assert_eq!(read(&vfs, &root, "/sys/fixed"), b"fixed\n");
        // Without a store a write is refused, even by root.
        let file = vfs
            .open(
                &root,
                "/sys/fixed",
                OpenOptions {
                    write: true,
                    ..OpenOptions::default()
                },
            )
            .unwrap();
        assert_eq!(file.write(b"x"), Err(Errno::EACCES));
        assert_eq!(
            ramfs::add_attribute(directory.inode(), "count", 0o444, Arc::new(Fixed)).err(),
            Some(Errno::EEXIST)
        );
    }

    #[test]
    fn tmpfs_stops_at_its_size() {
        let vfs = Vfs::new(ramfs::tmpfs(3 * 4096));
        let root = vfs.root();
        write(&vfs, &root, "/a", &[1; 8192]);
        let stats = root.inode().statfs().unwrap();
        assert_eq!(
            (stats.kind, stats.blocks, stats.free_blocks),
            (ramfs::TMPFS_MAGIC, 3, 1)
        );
        let create = OpenOptions {
            write: true,
            create: true,
            permissions: 0o644,
            ..OpenOptions::default()
        };
        let file = vfs.open(&root, "/b", create).unwrap();
        assert_eq!(file.write(&[2; 4096]), Ok(4096));
        assert_eq!(file.write(&[2; 1]), Err(Errno::ENOSPC));
        // Truncating and removing give the room back.
        file.inode().truncate(0).unwrap();
        assert_eq!(root.inode().statfs().unwrap().free_blocks, 1);
        drop(file);
        vfs.unlink(&root, "/a", false).unwrap();
        assert_eq!(root.inode().statfs().unwrap().free_blocks, 3);
        assert_eq!(ramfs::size_option("mode=755,size=32M", 0), Some(32 << 20));
        assert_eq!(ramfs::size_option("size=1000", 0), Some(1000));
        assert_eq!(ramfs::size_option("size=50%", 1 << 30), Some(536_870_900));
        assert_eq!(ramfs::size_option("mode=700", 0), None);
    }

    #[test]
    fn credentials_are_checked() {
        use crate::inode::Change;
        let (vfs, root) = tree();
        let user = Credentials {
            uid: 100,
            gid: 100,
            groups: alloc::vec![50],
            privileged: false,
            root: None,
        };
        let other = Credentials {
            uid: 200,
            gid: 200,
            groups: alloc::vec::Vec::new(),
            privileged: false,
            root: None,
        };
        let read_only = OpenOptions {
            read: true,
            ..OpenOptions::default()
        };
        let create = OpenOptions {
            write: true,
            create: true,
            permissions: 0o600,
            ..OpenOptions::default()
        };
        // Root's 0600 file and 0700 directory keep a user out.
        write(&vfs, &root, "/secret", b"x");
        let private = |path: &str, bits: u16| {
            vfs.resolve(&root, path, true)
                .unwrap()
                .inode()
                .set_attributes(&Change {
                    permissions: Some(bits),
                    ..Change::default()
                })
                .unwrap();
        };
        private("/secret", 0o600);
        assert_eq!(
            vfs.open_as(&user, &root, "/secret", read_only).err(),
            Some(Errno::EACCES)
        );
        mkdir(&vfs, &root, "/locked");
        write(&vfs, &root, "/locked/inside", b"y");
        private("/locked", 0o700);
        assert_eq!(
            vfs.stat_as(&user, &root, "/locked/inside", true).err(),
            Some(Errno::EACCES)
        );
        // Not in a 0755 directory of root's, but in a sticky 1777 one,
        // where the file is the user's.
        assert_eq!(
            vfs.open_as(&user, &root, "/new", create).err(),
            Some(Errno::EACCES)
        );
        mkdir(&vfs, &root, "/tmp");
        private("/tmp", 0o1777);
        vfs.open_as(&user, &root, "/tmp/mine", create).unwrap();
        let mine = vfs.stat(&root, "/tmp/mine", true).unwrap();
        assert_eq!((mine.uid, mine.gid, mine.permissions), (100, 100, 0o600));
        // Opened as made, though 0600 is not the other's; the other may
        // not remove it.
        assert_eq!(
            vfs.open_as(&other, &root, "/tmp/mine", read_only).err(),
            Some(Errno::EACCES)
        );
        assert_eq!(
            vfs.unlink_as(&other, &root, "/tmp/mine", false).err(),
            Some(Errno::EPERM)
        );
        // A set-group-ID directory passes its group on, to directories as
        // the bit too.
        mkdir(&vfs, &root, "/shared");
        vfs.resolve(&root, "/shared", true)
            .unwrap()
            .inode()
            .set_attributes(&Change {
                permissions: Some(0o2777),
                gid: Some(50),
                ..Change::default()
            })
            .unwrap();
        vfs.make_node_as(
            &user,
            &root,
            "/shared/sub",
            FileType::Directory,
            0o755,
            (0, 0),
        )
        .unwrap();
        let sub = vfs.stat(&root, "/shared/sub", true).unwrap();
        assert_eq!((sub.gid, sub.permissions & 0o2000), (50, 0o2000));
        // Renaming away from a sticky directory follows the same rule.
        assert_eq!(
            vfs.rename_as(&other, &root, "/tmp/mine", &root, "/tmp/stolen")
                .err(),
            Some(Errno::EPERM)
        );
        vfs.rename_as(&user, &root, "/tmp/mine", &root, "/tmp/moved")
            .unwrap();
        // The forms without credentials are the kernel's: everything goes.
        assert!(vfs.open(&root, "/secret", read_only).is_ok());
    }

    #[test]
    fn files_hold_what_is_written() {
        let (vfs, root) = tree();
        write(&vfs, &root, "/hello", b"hello, world");
        assert_eq!(read(&vfs, &root, "hello"), b"hello, world");
        // Writing past the end leaves a hole of zeros.
        let file = vfs
            .open(
                &root,
                "/hello",
                OpenOptions {
                    read: true,
                    write: true,
                    ..OpenOptions::default()
                },
            )
            .unwrap();
        file.seek(20, Whence::Start).unwrap();
        file.write(b"!").unwrap();
        assert_eq!(vfs.stat(&root, "/hello", true).unwrap().size, 21);
        assert_eq!(&read(&vfs, &root, "/hello")[12..20], &[0; 8]);
        // Appending writes at the end whatever the offset.
        let append = OpenOptions {
            write: true,
            append: true,
            ..OpenOptions::default()
        };
        let file = vfs.open(&root, "/hello", append).unwrap();
        file.write(b"?").unwrap();
        assert_eq!(read(&vfs, &root, "/hello").last(), Some(&b'?'));
        // Even at an offset (pwrite), as Linux does.
        file.write_at(0, b"#").unwrap();
        let after = read(&vfs, &root, "/hello");
        assert_eq!((after[0], after.last()), (b'h', Some(&b'#')));
        // Truncating on open empties it.
        write(&vfs, &root, "/hello", b"x");
        assert_eq!(read(&vfs, &root, "/hello"), b"x");
        assert_eq!(file.seek(-1, Whence::Start), Err(Errno::EINVAL));
        assert_eq!(file.read(&mut [0; 1]), Err(Errno::EBADF));
    }

    #[test]
    fn open_follows_its_options() {
        let (vfs, root) = tree();
        let read_only = OpenOptions {
            read: true,
            ..OpenOptions::default()
        };
        assert_eq!(
            vfs.open(&root, "/missing", read_only).err(),
            Some(Errno::ENOENT)
        );
        let create = OpenOptions {
            write: true,
            create: true,
            exclusive: true,
            ..OpenOptions::default()
        };
        assert!(vfs.open(&root, "/new", create).is_ok());
        assert_eq!(vfs.open(&root, "/new", create).err(), Some(Errno::EEXIST));
        mkdir(&vfs, &root, "/dir");
        let write_only = OpenOptions {
            write: true,
            ..OpenOptions::default()
        };
        assert_eq!(
            vfs.open(&root, "/dir", write_only).err(),
            Some(Errno::EISDIR)
        );
        // O_CREAT on a directory that exists, even for reading only.
        let create_read = OpenOptions {
            read: true,
            create: true,
            ..OpenOptions::default()
        };
        assert_eq!(
            vfs.open(&root, "/dir", create_read).err(),
            Some(Errno::EISDIR)
        );
        let directory = OpenOptions {
            read: true,
            directory: true,
            ..OpenOptions::default()
        };
        assert_eq!(
            vfs.open(&root, "/new", directory).err(),
            Some(Errno::ENOTDIR)
        );
        assert!(vfs.open(&root, "/dir", directory).is_ok());
        assert_eq!(
            vfs.open(&root, "/new/x", create).err(),
            Some(Errno::ENOTDIR)
        );
        assert_eq!(
            vfs.open(&root, "/nowhere/x", create).err(),
            Some(Errno::ENOENT)
        );
    }

    #[test]
    fn paths_resolve_like_linux() {
        let (vfs, root) = tree();
        mkdir(&vfs, &root, "/usr");
        mkdir(&vfs, &root, "/usr/bin");
        write(&vfs, &root, "/usr/bin/sh", b"#!");
        vfs.symlink(&root, "usr/bin", "/bin").unwrap();
        vfs.symlink(&root, "../bin/sh", "/usr/sh").unwrap();
        vfs.symlink(&root, "/loop", "/loop").unwrap();
        assert_eq!(read(&vfs, &root, "/bin/sh"), b"#!");
        assert_eq!(read(&vfs, &root, "/usr/sh"), b"#!");
        assert_eq!(read(&vfs, &root, "/usr/bin/../../usr/./bin//sh"), b"#!");
        // `..` from the root stays there.
        assert_eq!(read(&vfs, &root, "/../../usr/bin/sh"), b"#!");
        // Relative to a starting directory.
        let usr = vfs.resolve(&root, "/usr", true).unwrap();
        assert_eq!(read(&vfs, &usr, "bin/sh"), b"#!");
        assert_eq!(vfs.resolve(&root, "/loop", true).err(), Some(Errno::ELOOP));
        assert_eq!(
            vfs.stat(&root, "/bin", false).unwrap().kind,
            FileType::Symlink
        );
        assert_eq!(
            vfs.stat(&root, "/bin", true).unwrap().kind,
            FileType::Directory
        );
        assert_eq!(
            vfs.stat(&root, "/bin/", false).unwrap().kind,
            FileType::Directory
        );
        assert_eq!(
            vfs.resolve(&root, "/usr/bin/sh/", true).err(),
            Some(Errno::ENOTDIR)
        );
        assert_eq!(
            vfs.resolve(&root, "/usr/bin/sh/x", true).err(),
            Some(Errno::ENOTDIR)
        );
        assert_eq!(vfs.resolve(&root, "", true).err(), Some(Errno::ENOENT));
        let long: String = core::iter::repeat_n('a', 256).collect();
        assert_eq!(
            vfs.resolve(&root, &long, true).err(),
            Some(Errno::ENAMETOOLONG)
        );
    }

    #[test]
    fn names_come_and_go() {
        let (vfs, root) = tree();
        mkdir(&vfs, &root, "/d");
        write(&vfs, &root, "/d/f", b"1");
        assert_eq!(
            vfs.make_node(&root, "/d", FileType::Directory, 0o755, (0, 0))
                .err(),
            Some(Errno::EEXIST)
        );
        assert_eq!(
            vfs.make_node(&root, "/", FileType::Directory, 0o755, (0, 0))
                .err(),
            Some(Errno::EEXIST)
        );
        assert_eq!(vfs.unlink(&root, "/d", true), Err(Errno::ENOTEMPTY));
        assert_eq!(vfs.unlink(&root, "/d", false), Err(Errno::EISDIR));
        assert_eq!(vfs.unlink(&root, "/d/f", true), Err(Errno::ENOTDIR));
        vfs.link(&root, "/d/f", "/g").unwrap();
        assert_eq!(vfs.stat(&root, "/g", true).unwrap().links, 2);
        vfs.unlink(&root, "/d/f", false).unwrap();
        assert_eq!(read(&vfs, &root, "/g"), b"1");
        assert_eq!(vfs.stat(&root, "/g", true).unwrap().links, 1);
        vfs.unlink(&root, "/d", true).unwrap();
        assert_eq!(vfs.stat(&root, "/d", true).err(), Some(Errno::ENOENT));
        assert_eq!(vfs.stat(&root, "/", true).unwrap().links, 2);
    }

    #[test]
    fn directories_list_their_entries() {
        let (vfs, root) = tree();
        mkdir(&vfs, &root, "/d");
        write(&vfs, &root, "/d/b", b"");
        write(&vfs, &root, "/d/a", b"");
        let directory = OpenOptions {
            read: true,
            directory: true,
            ..OpenOptions::default()
        };
        let file = vfs.open(&root, "/d", directory).unwrap();
        // Two at a time, as a small buffer would take them.
        let mut names = Vec::new();
        loop {
            let mut room = 2;
            let entries = file
                .read_dir(|_| {
                    room -= 1;
                    room >= 0
                })
                .unwrap();
            if entries.is_empty() {
                break;
            }
            names.extend(entries.into_iter().map(|entry| entry.name));
        }
        assert_eq!(names, [".", "..", "a", "b"]);
        assert_eq!(vfs.stat(&root, "/d", true).unwrap().links, 2);
    }

    #[test]
    fn immutable_and_append_only_files() {
        use crate::inode::{FS_APPEND_FL, FS_IMMUTABLE_FL};
        use crate::vfs::OpenOptions;
        let (vfs, root) = tree();
        write(&vfs, &root, "/fixed", b"old");
        write(&vfs, &root, "/log", b"one");
        mkdir(&vfs, &root, "/shut");
        let inode = |path: &str| vfs.resolve(&root, path, true).unwrap().inode().clone();
        assert_eq!(
            inode("/fixed").set_attribute_flags(0x80),
            Err(Errno::EOPNOTSUPP)
        );
        inode("/fixed")
            .set_attribute_flags(FS_IMMUTABLE_FL)
            .unwrap();
        inode("/log").set_attribute_flags(FS_APPEND_FL).unwrap();
        inode("/shut").set_attribute_flags(FS_IMMUTABLE_FL).unwrap();
        assert_eq!(inode("/log").attribute_flags(), Some(FS_APPEND_FL));
        let writing = OpenOptions {
            write: true,
            ..OpenOptions::default()
        };
        let appending = OpenOptions {
            append: true,
            ..writing
        };
        let perm = Some(Errno::EPERM);
        assert_eq!(vfs.open(&root, "/fixed", writing).err(), perm);
        assert_eq!(vfs.open(&root, "/log", writing).err(), perm);
        assert!(vfs.open(&root, "/log", appending).is_ok());
        assert_eq!(inode("/fixed").write_at(0, b"x").err(), perm);
        assert_eq!(inode("/log").write_at(0, b"x").err(), perm);
        assert_eq!(inode("/log").write_at(3, b"two"), Ok(3));
        assert_eq!(inode("/fixed").truncate(0).err(), perm);
        assert_eq!(vfs.unlink(&root, "/fixed", false).err(), perm);
        assert_eq!(vfs.unlink(&root, "/log", false).err(), perm);
        assert_eq!(vfs.rename(&root, "/fixed", &root, "/moved").err(), perm);
        assert_eq!(vfs.link(&root, "/log", "/again").err(), perm);
        assert_eq!(
            vfs.open(
                &root,
                "/shut/new",
                OpenOptions {
                    create: true,
                    ..writing
                }
            )
            .err(),
            perm
        );
        // Cleared, it is an ordinary file again.
        inode("/fixed").set_attribute_flags(0).unwrap();
        assert!(vfs.unlink(&root, "/fixed", false).is_ok());
    }

    #[test]
    fn a_copy_has_mounts_of_its_own() {
        let (vfs, root) = tree();
        mkdir(&vfs, &root, "/a");
        mkdir(&vfs, &root, "/b");
        vfs.mount(&root, "/a", ramfs::new()).unwrap();
        write(&vfs, &root, "/a/seen", b"both");
        let copy = vfs.copy();
        // What was mounted is in both; what is mounted after, in one.
        assert_eq!(read(&copy, &root, "/a/seen"), b"both");
        copy.mount(&root, "/b", ramfs::new()).unwrap();
        write(&copy, &root, "/b/only", b"copy");
        assert_eq!(vfs.stat(&root, "/b/only", true).err(), Some(Errno::ENOENT));
        vfs.unmount_as(&crate::permission::ROOT, &root, "/a")
            .unwrap();
        assert_eq!(vfs.stat(&root, "/a/seen", true).err(), Some(Errno::ENOENT));
        assert_eq!(read(&copy, &root, "/a/seen"), b"both");
        assert_eq!(copy.mounts().len(), 3);
    }

    #[test]
    fn mounts_are_crossed_both_ways() {
        let (vfs, root) = tree();
        mkdir(&vfs, &root, "/mnt");
        write(&vfs, &root, "/outside", b"out");
        let other = ramfs::new();
        vfs.mount(&root, "/mnt", other.clone()).unwrap();
        write(&vfs, &root, "/mnt/inside", b"in");
        assert!(other.lookup("inside").is_ok());
        assert_eq!(read(&vfs, &root, "/mnt/../outside"), b"out");
        let inside = vfs.resolve(&root, "/mnt", true).unwrap();
        assert_eq!(read(&vfs, &inside, "../outside"), b"out");
        assert_eq!(vfs.unlink(&root, "/mnt", true), Err(Errno::EBUSY));
        let deep = vfs.resolve(&root, "/mnt/inside", true).unwrap();
        assert_eq!(vfs.path_of(&deep).unwrap(), "/mnt/inside");
        assert_eq!(vfs.path_of(&root).unwrap(), "/");
        // A different device inside.
        assert_ne!(
            vfs.stat(&root, "/mnt", true).unwrap().device,
            vfs.stat(&root, "/", true).unwrap().device
        );
        // A second mount on top hides the first, and `..` still leads out.
        vfs.mount(&root, "/mnt", ramfs::new()).unwrap();
        assert_eq!(
            vfs.stat(&root, "/mnt/inside", true).err(),
            Some(Errno::ENOENT)
        );
        assert_eq!(read(&vfs, &root, "/mnt/../outside"), b"out");
        // Unmounting the top one shows the first again; not a mount point
        // is EINVAL.
        let rights = crate::permission::ROOT;
        vfs.unmount_as(&rights, &root, "/mnt").unwrap();
        assert_eq!(read(&vfs, &root, "/mnt/inside"), b"in");
        assert_eq!(
            vfs.unmount_as(&rights, &root, "/mnt/inside").err(),
            Some(Errno::EINVAL)
        );
        // Busy while something is mounted inside it.
        mkdir(&vfs, &root, "/mnt/sub");
        vfs.mount(&root, "/mnt/sub", ramfs::new()).unwrap();
        assert_eq!(
            vfs.unmount_as(&rights, &root, "/mnt").err(),
            Some(Errno::EBUSY)
        );
        vfs.unmount_as(&rights, &root, "/mnt/sub").unwrap();
        vfs.unmount_as(&rights, &root, "/mnt").unwrap();
        assert_eq!(
            vfs.stat(&root, "/mnt/inside", true).err(),
            Some(Errno::ENOENT)
        );
        assert_eq!(vfs.mounts().len(), 1);
        // Read-only: reading goes, changing is EROFS, until remounted.
        let frozen = ramfs::new();
        vfs.mount_with(&root, "/mnt", frozen, true).unwrap();
        let create = OpenOptions {
            write: true,
            create: true,
            permissions: 0o644,
            ..OpenOptions::default()
        };
        assert_eq!(
            vfs.open(&root, "/mnt/new", create).err(),
            Some(Errno::EROFS)
        );
        assert_eq!(
            vfs.make_node(&root, "/mnt/dir", FileType::Directory, 0o755, (0, 0))
                .err(),
            Some(Errno::EROFS)
        );
        vfs.set_read_only(&root, "/mnt", false).unwrap();
        write(&vfs, &root, "/mnt/new", b"now");
        vfs.set_read_only(&root, "/mnt", true).unwrap();
        assert_eq!(read(&vfs, &root, "/mnt/new"), b"now");
        let write_only = OpenOptions {
            write: true,
            ..OpenOptions::default()
        };
        assert_eq!(
            vfs.open(&root, "/mnt/new", write_only).err(),
            Some(Errno::EROFS)
        );
        assert_eq!(vfs.unlink(&root, "/mnt/new", false), Err(Errno::EROFS));
        // The rest of the tree is not affected.
        write(&vfs, &root, "/outside", b"still");
        vfs.unmount_as(&rights, &root, "/mnt").unwrap();
        // A directory bind-mounted on itself is crossed once, not for ever.
        let itself = vfs.resolve(&root, "/mnt", true).unwrap().inode().clone();
        vfs.mount(&root, "/mnt", itself).unwrap();
        write(&vfs, &root, "/mnt/through", b"bound");
        vfs.unmount_as(&rights, &root, "/mnt").unwrap();
        assert_eq!(read(&vfs, &root, "/mnt/through"), b"bound");
    }

    /// A newc member, as `cpio -o -H newc` writes it.
    fn member(archive: &mut Vec<u8>, name: &str, inode: u32, mode: u32, links: u32, data: &[u8]) {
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
            0,
            0,
            name.len() as u32 + 1,
            0,
        ];
        archive.extend_from_slice(b"070701");
        for field in fields {
            archive.extend_from_slice(alloc::format!("{field:08X}").as_bytes());
        }
        archive.extend_from_slice(name.as_bytes());
        archive.push(0);
        while !archive.len().is_multiple_of(4) {
            archive.push(0);
        }
        archive.extend_from_slice(data);
        while !archive.len().is_multiple_of(4) {
            archive.push(0);
        }
    }

    #[test]
    fn the_initramfs_unpacks() {
        let mut archive = Vec::new();
        member(&mut archive, ".", 1, 0o040755, 2, b"");
        member(&mut archive, "bin", 2, 0o040755, 2, b"");
        member(&mut archive, "bin/busybox", 3, 0o100755, 2, b"");
        member(&mut archive, "bin/ash", 3, 0o100755, 2, b"ELF...");
        member(&mut archive, "bin/sh", 4, 0o120777, 1, b"busybox");
        member(&mut archive, "init", 5, 0o100700, 1, b"#!/bin/sh\n");
        member(&mut archive, "dev", 6, 0o040755, 2, b"");
        let mut console = Vec::new();
        member(&mut console, "dev/console", 7, 0o020600, 1, b"");
        // The device numbers are fields 9 and 10.
        console[6 + 8 * 9..6 + 8 * 11].copy_from_slice(b"0000000500000001");
        archive.extend_from_slice(&console);
        member(&mut archive, "TRAILER!!!", 0, 0, 1, b"");
        archive.extend_from_slice(&[0; 512]);

        let (vfs, root) = tree();
        assert_eq!(cpio::unpack(&vfs, &root, &archive).unwrap(), 8);
        assert_eq!(read(&vfs, &root, "/bin/busybox"), b"ELF...");
        assert_eq!(read(&vfs, &root, "/bin/sh"), b"ELF...");
        assert_eq!(vfs.stat(&root, "/bin/ash", true).unwrap().links, 2);
        let init = vfs.stat(&root, "/init", true).unwrap();
        assert_eq!((init.kind, init.permissions), (FileType::Regular, 0o700));
        let console = vfs.stat(&root, "/dev/console", true).unwrap();
        assert_eq!((console.kind, console.rdev), (FileType::CharDevice, (5, 1)));

        // A second archive on top replaces files and keeps directories.
        let mut more = Vec::new();
        member(&mut more, "init", 9, 0o100755, 1, b"new");
        member(&mut more, "TRAILER!!!", 0, 0, 1, b"");
        cpio::unpack(&vfs, &root, &more).unwrap();
        assert_eq!(read(&vfs, &root, "/init"), b"new");

        // A damaged archive is an error, not a panic, wherever it is cut.
        for cut in 0..archive.len().min(400) {
            let (vfs, root) = tree();
            let _ = cpio::unpack(&vfs, &root, &archive[..cut]);
        }
        let (vfs, root) = tree();
        assert_eq!(
            cpio::unpack(&vfs, &root, b"070707 old binary format"),
            Err(Errno::EINVAL)
        );
    }

    #[test]
    fn exchange_swaps_two_names() {
        let (vfs, root) = tree();
        let creds = crate::permission::ROOT;
        mkdir(&vfs, &root, "/a");
        mkdir(&vfs, &root, "/b");
        write(&vfs, &root, "/a/f", b"one");
        write(&vfs, &root, "/b/g", b"two");
        // Two files in two directories.
        vfs.exchange_as(&creds, &root, "/a/f", &root, "/b/g")
            .unwrap();
        assert_eq!(read(&vfs, &root, "/a/f"), b"two");
        assert_eq!(read(&vfs, &root, "/b/g"), b"one");
        // A directory and a file: the directory's `..` and both parents'
        // link counts follow.
        mkdir(&vfs, &root, "/a/sub");
        write(&vfs, &root, "/a/sub/x", b"x");
        vfs.exchange_as(&creds, &root, "/a/sub", &root, "/b/g")
            .unwrap();
        assert_eq!(read(&vfs, &root, "/b/g/x"), b"x");
        assert_eq!(read(&vfs, &root, "/a/sub"), b"one");
        let parent = vfs.stat(&root, "/b/g/..", true).unwrap();
        assert_eq!(parent.inode, vfs.stat(&root, "/b", true).unwrap().inode);
        assert_eq!(vfs.stat(&root, "/a", true).unwrap().links, 2);
        assert_eq!(vfs.stat(&root, "/b", true).unwrap().links, 3);
        // Both names have to exist; a directory not into itself.
        assert_eq!(
            vfs.exchange_as(&creds, &root, "/a/f", &root, "/a/none"),
            Err(Errno::ENOENT)
        );
        assert_eq!(
            vfs.exchange_as(&creds, &root, "/b", &root, "/b/g/x"),
            Err(Errno::EINVAL)
        );
    }

    #[test]
    fn rename_moves_and_replaces() {
        let (vfs, root) = tree();
        mkdir(&vfs, &root, "/a");
        mkdir(&vfs, &root, "/b");
        write(&vfs, &root, "/a/f", b"one");
        write(&vfs, &root, "/b/g", b"two");
        // Within a directory, and across directories over an existing file.
        vfs.rename(&root, "/a/f", &root, "/a/h").unwrap();
        assert_eq!(vfs.stat(&root, "/a/f", true).err(), Some(Errno::ENOENT));
        vfs.rename(&root, "/a/h", &root, "/b/g").unwrap();
        assert_eq!(read(&vfs, &root, "/b/g"), b"one");
        // A directory moves with its contents; `..` follows it.
        mkdir(&vfs, &root, "/a/sub");
        write(&vfs, &root, "/a/sub/x", b"x");
        vfs.rename(&root, "/a/sub", &root, "/b/sub").unwrap();
        assert_eq!(read(&vfs, &root, "/b/sub/x"), b"x");
        let parent = vfs.stat(&root, "/b/sub/..", true).unwrap();
        assert_eq!(parent.inode, vfs.stat(&root, "/b", true).unwrap().inode);
        assert_eq!(vfs.stat(&root, "/a", true).unwrap().links, 2);
        assert_eq!(vfs.stat(&root, "/b", true).unwrap().links, 3);
        // Not into itself, not over a non-empty directory, not across file
        // systems, not a file over a directory.
        assert_eq!(
            vfs.rename(&root, "/b", &root, "/b/sub/inner"),
            Err(Errno::EINVAL)
        );
        mkdir(&vfs, &root, "/c");
        write(&vfs, &root, "/c/y", b"y");
        assert_eq!(
            vfs.rename(&root, "/b/sub", &root, "/c"),
            Err(Errno::ENOTEMPTY)
        );
        mkdir(&vfs, &root, "/empty");
        vfs.rename(&root, "/c", &root, "/empty").unwrap();
        assert_eq!(read(&vfs, &root, "/empty/y"), b"y");
        assert_eq!(
            vfs.rename(&root, "/b/g", &root, "/b/sub"),
            Err(Errno::EISDIR)
        );
        mkdir(&vfs, &root, "/mnt");
        vfs.mount(&root, "/mnt", ramfs::new()).unwrap();
        assert_eq!(
            vfs.rename(&root, "/b/g", &root, "/mnt/g"),
            Err(Errno::EXDEV)
        );
    }

    #[test]
    fn attributes_and_times() {
        fn clock() -> core::time::Duration {
            core::time::Duration::from_secs(1_000)
        }
        inode::set_clock(clock);
        let (vfs, root) = tree();
        write(&vfs, &root, "/f", b"data");
        let file = vfs.resolve(&root, "/f", true).unwrap();
        let before = file.inode().metadata();
        assert_eq!(before.times.modified.as_secs(), 1_000);
        file.inode()
            .set_attributes(&Change {
                permissions: Some(0o600),
                uid: Some(7),
                gid: Some(8),
                modified: Some(core::time::Duration::from_secs(5)),
                ..Change::default()
            })
            .unwrap();
        let after = file.inode().metadata();
        assert_eq!((after.permissions, after.uid, after.gid), (0o600, 7, 8));
        assert_eq!(after.times.modified.as_secs(), 5);
        // Writing moves the modification time on again.
        file.inode().write_at(0, b"x").unwrap();
        assert_eq!(file.inode().metadata().times.modified.as_secs(), 1_000);
        assert_eq!(root.inode().statfs().unwrap().name_max, 255);
    }
}
