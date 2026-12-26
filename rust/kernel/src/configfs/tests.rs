// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of configfs: what Linux's sample (in `kestrel-samples`)
//! does not reach.

use core::sync::atomic::{AtomicUsize, Ordering};

use rust_alloc::string::String;
use rust_alloc::sync::Arc;

use kestrel_vfs::{Errno, FileType, Inode};

use crate::configfs::{self, AttributeOperations, GroupOperations};
use crate::page::PAGE_SIZE;
use crate::prelude::*;
use crate::sync::ArcBorrow;

static DROPPED: AtomicUsize = AtomicUsize::new(0);
static STORED: AtomicUsize = AtomicUsize::new(0);

struct Top;

struct Leaf;

#[macros::vtable]
impl GroupOperations for Top {
    type Child = Leaf;

    fn make_group(&self, name: &CStr) -> Result<impl PinInit<configfs::Group<Leaf>, Error>> {
        if name.to_bytes() == b"refused" {
            return Err(EINVAL);
        }
        let item_type = crate::configfs_attrs! {
            container: configfs::Group<Leaf>,
            data: Leaf,
            attributes: [
                value: 0,
            ],
        };
        Ok(configfs::Group::new(name.try_into()?, item_type, Leaf))
    }

    fn drop_item(&self, child: ArcBorrow<'_, configfs::Group<Leaf>>) {
        assert!(child.name().to_bytes().starts_with(b"leaf"));
        DROPPED.fetch_add(1, Ordering::SeqCst);
    }
}

#[macros::vtable]
impl AttributeOperations<0> for Top {
    type Data = Top;

    fn show(_data: &Top, _page: &mut [u8; PAGE_SIZE]) -> Result<usize> {
        Err(EIO)
    }
}

#[macros::vtable]
impl AttributeOperations<0> for Leaf {
    type Data = Leaf;

    fn show(_data: &Leaf, page: &mut [u8; PAGE_SIZE]) -> Result<usize> {
        page[..3].copy_from_slice(b"42\n");
        Ok(3)
    }

    fn store(_data: &Leaf, page: &[u8]) -> Result {
        if page.starts_with(b"bad") {
            return Err(EINVAL);
        }
        STORED.store(page.len(), Ordering::SeqCst);
        Ok(())
    }
}

fn subsystem(name: &'static CStr) -> configfs::Subsystem<Top> {
    let item_type = crate::configfs_attrs! {
        container: configfs::Subsystem<Top>,
        data: Top,
        child: Leaf,
        attributes: [
            broken: 0,
        ],
    };
    configfs::Subsystem::new(name, item_type, Top)
        .__pinned_init()
        .unwrap()
}

fn mkdir(directory: &Arc<dyn Inode>, name: &str) -> kestrel_vfs::Result<Arc<dyn Inode>> {
    directory.create(name, FileType::Directory, 0o755, (0, 0))
}

#[test]
fn groups_are_dropped_by_rmdir_and_when_the_subsystem_ends() {
    let held = subsystem(c"kestrel-test-drop");
    let root = configfs::root();
    assert!(
        configfs::Subsystem::new(c"kestrel-test-drop", &ANOTHER, Top)
            .__pinned_init()
            .is_err()
    );
    let top = root.lookup("kestrel-test-drop").unwrap();
    assert_eq!(top.statfs().unwrap().kind, configfs::CONFIGFS_MAGIC);
    let mut buffer = [0u8; 16];
    assert_eq!(
        top.lookup("broken").unwrap().read_at(0, &mut buffer),
        Err(Errno::EIO)
    );
    // A refused group leaves nothing behind; a name may not shadow an
    // attribute.
    assert_eq!(mkdir(&top, "refused").err(), Some(Errno::EINVAL));
    assert_eq!(top.lookup("refused").err(), Some(Errno::ENOENT));
    assert_eq!(mkdir(&top, "broken").err(), Some(Errno::EEXIST));
    assert_eq!(
        mkdir(&top, &"x".repeat(256)).err(),
        Some(Errno::ENAMETOOLONG)
    );

    let before = DROPPED.load(Ordering::SeqCst);
    let leaf = mkdir(&top, "leaf1").unwrap();
    mkdir(&top, "leaf2").unwrap();
    assert_eq!(top.metadata().links, 4);
    let value = leaf.lookup("value").unwrap();
    assert_eq!(value.read_at(1, &mut buffer), Ok(2));
    assert_eq!(&buffer[..2], b"2\n");
    assert_eq!(value.write_at(0, b"bad"), Err(Errno::EINVAL));
    // A write is stored whole, up to a page less a byte.
    let long = [b'1'; 2 * PAGE_SIZE];
    assert_eq!(value.write_at(0, &long), Ok(PAGE_SIZE - 1));
    assert_eq!(STORED.load(Ordering::SeqCst), PAGE_SIZE - 1);
    assert_eq!(top.unlink("value", false).err(), Some(Errno::ENOENT));
    assert_eq!(top.unlink("leaf1", false), Err(Errno::EISDIR));
    top.unlink("leaf1", true).unwrap();
    assert_eq!(DROPPED.load(Ordering::SeqCst), before + 1);
    // An attribute file still open outlives its group.
    assert_eq!(value.read_at(0, &mut buffer), Ok(3));

    drop(held);
    assert_eq!(DROPPED.load(Ordering::SeqCst), before + 2);
    assert_eq!(root.lookup("kestrel-test-drop").err(), Some(Errno::ENOENT));
    // The name is free again.
    let again = subsystem(c"kestrel-test-drop");
    drop(again);
}

static ANOTHER: configfs::ItemType<configfs::Subsystem<Top>, Top> =
    configfs::ItemType::new::<0>(&[]);

#[test]
fn a_subsystem_name_is_one_directory_name() {
    for name in [c"", c"a/b"] {
        assert!(
            configfs::Subsystem::new(name, &ANOTHER, Top)
                .__pinned_init()
                .is_err()
        );
    }
    let names: String = {
        let root = configfs::root();
        (0..)
            .map_while(|index| root.read_dir(index).unwrap())
            .map(|entry| entry.name + " ")
            .collect()
    };
    assert!(!names.contains("a/b"));
}

/// A group with two that come with it: `parts`, where leaves are made, and
/// `uses`, which takes links to them.
struct Whole;

struct Parts;

static LINKS: AtomicUsize = AtomicUsize::new(0);

struct Uses;

impl configfs::LinkOperations for Uses {
    type Target = Leaf;

    fn allow_link(&self, target: ArcBorrow<'_, configfs::Group<Leaf>>) -> Result {
        if target.name().to_bytes() == b"leaf-no" {
            return Err(EBUSY);
        }
        LINKS.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn drop_link(&self, target: ArcBorrow<'_, configfs::Group<Leaf>>) {
        assert!(target.name().to_bytes().starts_with(b"leaf"));
        LINKS.fetch_sub(1, Ordering::SeqCst);
    }
}

#[macros::vtable]
impl GroupOperations for Parts {
    type Child = Leaf;

    fn make_group(&self, name: &CStr) -> Result<impl PinInit<configfs::Group<Leaf>, Error>> {
        static LEAF: configfs::ItemType<configfs::Group<Leaf>, Leaf> =
            configfs::ItemType::new::<0>(&[]);
        Ok(configfs::Group::new(name.try_into()?, &LEAF, Leaf))
    }

    fn drop_item(&self, child: ArcBorrow<'_, configfs::Group<Leaf>>) {
        if child.name().to_bytes() == b"leaf" {
            assert_eq!(LINKS.load(Ordering::SeqCst), 0, "links go first");
        }
    }
}

#[macros::vtable]
impl GroupOperations for Whole {
    type Child = Whole;

    fn make_group(&self, name: &CStr) -> Result<impl PinInit<configfs::Group<Whole>, Error>> {
        static WHOLE: configfs::ItemType<configfs::Group<Whole>, Whole> =
            configfs::ItemType::new::<0>(&[]);
        let parts = crate::configfs_attrs! {
            container: configfs::Group<Parts>,
            data: Parts,
            child: Leaf,
            attributes: [],
        };
        let uses = crate::configfs_attrs! {
            container: configfs::Group<Uses>,
            data: Uses,
            links: Leaf,
            attributes: [],
        };
        let groups = rust_alloc::vec![
            configfs::DefaultGroup::new(configfs::Group::new(c"parts".try_into()?, parts, Parts))?,
            configfs::DefaultGroup::new(configfs::Group::new(c"uses".try_into()?, uses, Uses))?,
        ];
        Ok(configfs::Group::with_groups(
            name.try_into()?,
            &WHOLE,
            Whole,
            groups,
        ))
    }
}

#[test]
fn links_hold_their_target_and_default_groups_stay() {
    let item_type = crate::configfs_attrs! {
        container: configfs::Subsystem<Whole>,
        data: Whole,
        child: Whole,
        attributes: [],
    };
    let held = configfs::Subsystem::new(c"kestrel-test-links", item_type, Whole)
        .__pinned_init()
        .unwrap();
    let root = configfs::root();
    let top = root.lookup("kestrel-test-links").unwrap();
    let whole = mkdir(&top, "one").unwrap();
    let parts = whole.lookup("parts").unwrap();
    let uses = whole.lookup("uses").unwrap();
    assert_eq!(whole.metadata().links, 4);
    assert_eq!(whole.unlink("parts", true), Err(Errno::EPERM));
    // It makes nothing itself.
    assert_eq!(mkdir(&whole, "x").err(), Some(Errno::EPERM));
    assert_eq!(mkdir(&uses, "x").err(), Some(Errno::EPERM));

    let leaf = mkdir(&parts, "leaf").unwrap();
    mkdir(&parts, "leaf-no").unwrap();
    let to = |inode: &Arc<dyn Inode>| {
        let inode = inode.clone();
        move || Ok(inode.clone())
    };
    let link = uses.symlink_object("a", &to(&leaf)).unwrap().unwrap();
    assert_eq!(link.kind(), FileType::Symlink);
    // Three directories up from the link's is the root of the tree.
    assert_eq!(
        link.read_link().unwrap(),
        "../../../kestrel-test-links/one/parts/leaf"
    );
    let error = |directory: &Arc<dyn Inode>, name: &str, target: &Arc<dyn Inode>| {
        directory
            .symlink_object(name, &to(target))
            .unwrap()
            .err()
            .unwrap()
    };
    assert_eq!(error(&uses, "a", &leaf), Errno::EEXIST);
    assert_eq!(error(&uses, "b", &parts), Errno::EINVAL);
    assert_eq!(error(&uses, "b", &root), Errno::EPERM);
    assert_eq!(error(&uses, "b", &link), Errno::ENOTDIR);
    assert_eq!(error(&parts, "b", &leaf), Errno::EPERM);
    let no = parts.lookup("leaf-no").unwrap();
    assert_eq!(error(&uses, "b", &no), Errno::EBUSY);
    assert_eq!(LINKS.load(Ordering::SeqCst), 1);
    // The refused link left nothing that holds the target.
    parts.unlink("leaf-no", true).unwrap();
    assert_eq!(error(&uses, "b", &no), Errno::ENOENT);

    assert_eq!(parts.unlink("leaf", true), Err(Errno::EBUSY));
    assert_eq!(uses.unlink("a", true), Err(Errno::ENOTDIR));
    // What was made in a group that came along keeps the whole, and trying
    // changed nothing.
    assert_eq!(top.unlink("one", true), Err(Errno::ENOTEMPTY));
    mkdir(&parts, "leaf-more").unwrap();
    parts.unlink("leaf-more", true).unwrap();
    uses.unlink("a", false).unwrap();
    assert_eq!(LINKS.load(Ordering::SeqCst), 0);
    assert_eq!(uses.lookup("a").err(), Some(Errno::ENOENT));
    parts.unlink("leaf", true).unwrap();
    top.unlink("one", true).unwrap();
    assert_eq!(mkdir(&parts, "leaf").err(), Some(Errno::ENOENT));

    // The end of the subsystem takes links before what they lead to.
    let whole = mkdir(&top, "two").unwrap();
    let leaf = mkdir(&whole.lookup("parts").unwrap(), "leaf").unwrap();
    let uses = whole.lookup("uses").unwrap();
    uses.symlink_object("a", &to(&leaf)).unwrap().unwrap();
    drop(held);
    assert_eq!(LINKS.load(Ordering::SeqCst), 0);
}
