// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! configfs: kernel objects that user space makes, configures and removes
//! through a file system, under Linux's Rust API (`kernel::configfs`).
//!
//! A [`Subsystem`] is a directory at the top of the tree. A directory
//! shows its object's attributes as files: reading one asks the
//! attribute's [`AttributeOperations::show`] for a page, writing one hands
//! what was written to `store`. A `mkdir` inside a directory whose data
//! implements [`GroupOperations`] asks `make_group` for a [`Group`], which
//! is a directory of its own; `rmdir` takes it away again (`drop_item`
//! first, if the parent has one). None of these is called with a lock of
//! the tree held, so each may sleep.
//!
//! Two things Linux has only in C are here in a form of their own: groups
//! that a group has from the start ([`Group::with_groups`]), which user
//! space cannot remove, and links from one object to another
//! ([`LinkOperations`]), which keep the other from being removed. As
//! Linux's Rust configfs, this has no items that are not groups and no
//! `disconnect_notify`. Linux builds the tree from C structures and raw
//! pointers; here it is a small file system of `kestrel-vfs` inodes holding
//! the objects, which the kernel mounts at `/sys/kernel/config` ([`root`]).

use core::any::Any;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU64, Ordering};

use rust_alloc::collections::BTreeMap;
use rust_alloc::string::{String, ToString};
use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec;
use rust_alloc::vec::Vec;

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{DirEntry, Errno, FileType, FsStats, Inode, Metadata, Times};

use crate::init::PinInit;
use crate::page::PAGE_SIZE;
use crate::prelude::*;
use crate::sync::ArcBorrow;

/// `CONFIGFS_MAGIC`, what `statfs` says the tree is.
pub const CONFIGFS_MAGIC: u64 = 0x6265_6570;

/// The tree's device number (`st_dev`).
const DEVICE: u64 = 0x434f_4e46;

/// The longest name of a group, as on Linux (`NAME_MAX`).
const NAME_MAX: usize = 255;

static NEXT_INODE: AtomicU64 = AtomicU64::new(2);

static ROOT: SpinLock<Option<Arc<Directory>>> = SpinLock::new(None);

fn errno(error: Error) -> Errno {
    Errno(u16::try_from(-error.to_errno()).unwrap_or(5))
}

fn from_errno(errno: Errno) -> Error {
    Error::from_errno(-i32::from(errno.0))
}

fn tree() -> Arc<Directory> {
    ROOT.lock()
        .get_or_insert_with(|| Directory::new("", None, Weak::new(), false))
        .clone()
}

/// The root of the tree, for the kernel to mount. Made on first use.
pub fn root() -> Arc<dyn Inode> {
    tree()
}

/// What a directory stands for: a subsystem or a group, with its
/// attributes and the groups it can make.
trait Object: Send + Sync + Any {
    /// The attributes' names, and whether each takes writes.
    fn attributes(&self) -> Vec<(&'static str, bool)>;
    fn show(&self, index: usize, page: &mut [u8; PAGE_SIZE]) -> Result<usize>;
    fn store(&self, index: usize, page: &[u8]) -> Result;
    /// `mkdir`: `EPERM` for an object that makes no groups.
    fn make_group(&self, name: &CStr) -> Result<Arc<dyn Object>>;
    /// Before `rmdir` takes `child` away.
    fn drop_item(&self, child: &dyn Object);
    /// Whether its directory takes links.
    fn takes_links(&self) -> bool;
    /// `symlink` in the directory to `target`'s.
    fn allow_link(&self, target: &dyn Object) -> Result;
    /// The link to `target` is gone.
    fn drop_link(&self, target: &dyn Object);
    /// The groups in the directory from the start.
    fn default_groups(&self) -> &[DefaultGroup] {
        &[]
    }
    fn as_any(&self) -> &dyn Any;
}

/// What makes a directory's groups: [`GroupOperations::make_group`].
type MakeGroup<Data> = fn(&Data, &CStr) -> Result<Arc<dyn Object>>;

/// What an [`ItemType`] says of its directories.
struct Kind<Data: 'static> {
    attributes: &'static [&'static dyn AnyAttribute<Data>],
    make: Option<MakeGroup<Data>>,
    drop_item: Option<fn(&Data, &dyn Object)>,
    links: Option<Links<Data>>,
}

/// What a directory does about links: [`LinkOperations`].
struct Links<Data: 'static> {
    allow: fn(&Data, &dyn Object) -> Result,
    drop: fn(&Data, &dyn Object),
}

impl<Data> Kind<Data> {
    fn attributes(&self) -> Vec<(&'static str, bool)> {
        self.attributes
            .iter()
            .map(|attribute| (attribute.name(), attribute.writable()))
            .collect()
    }

    fn show(&self, data: &Data, index: usize, page: &mut [u8; PAGE_SIZE]) -> Result<usize> {
        self.attributes.get(index).ok_or(EINVAL)?.show(data, page)
    }

    fn store(&self, data: &Data, index: usize, page: &[u8]) -> Result {
        self.attributes.get(index).ok_or(EINVAL)?.store(data, page)
    }

    fn make_group(&self, data: &Data, name: &CStr) -> Result<Arc<dyn Object>> {
        (self.make.ok_or(EPERM)?)(data, name)
    }

    fn drop_item(&self, data: &Data, child: &dyn Object) {
        if let Some(drop_item) = self.drop_item {
            drop_item(data, child);
        }
    }

    fn allow_link(&self, data: &Data, target: &dyn Object) -> Result {
        (self.links.as_ref().ok_or(EPERM)?.allow)(data, target)
    }

    fn drop_link(&self, data: &Data, target: &dyn Object) {
        if let Some(links) = &self.links {
            (links.drop)(data, target);
        }
    }
}

/// The shape of a subsystem's or group's directory: its attributes and
/// the kind of group a `mkdir` in it makes. Made by [`configfs_attrs!`].
pub struct ItemType<Container, Data: 'static> {
    kind: Kind<Data>,
    _container: PhantomData<fn() -> Container>,
}

impl<Container, Data> ItemType<Container, Data> {
    #[doc(hidden)]
    pub const fn new<const N: usize>(
        attributes: &'static [&'static dyn AnyAttribute<Data>; N],
    ) -> Self {
        ItemType {
            kind: Kind {
                attributes,
                make: None,
                drop_item: None,
                links: None,
            },
            _container: PhantomData,
        }
    }

    #[doc(hidden)]
    pub const fn new_with_links<const N: usize, Target>(
        attributes: &'static [&'static dyn AnyAttribute<Data>; N],
    ) -> Self
    where
        Data: LinkOperations<Target = Target>,
        Target: Send + Sync + 'static,
    {
        ItemType {
            kind: Kind {
                attributes,
                make: None,
                drop_item: None,
                links: Some(Links {
                    allow: allow_link::<Data, Target>,
                    drop: drop_link::<Data, Target>,
                }),
            },
            _container: PhantomData,
        }
    }

    #[doc(hidden)]
    pub const fn new_with_child_ctor<const N: usize, Child>(
        attributes: &'static [&'static dyn AnyAttribute<Data>; N],
    ) -> Self
    where
        Data: GroupOperations<Child = Child>,
        Child: Send + Sync + 'static,
    {
        ItemType {
            kind: Kind {
                attributes,
                make: Some(make_child::<Data, Child>),
                drop_item: Some(drop_child::<Data, Child>),
                links: None,
            },
            _container: PhantomData,
        }
    }
}

fn make_child<Data, Child>(data: &Data, name: &CStr) -> Result<Arc<dyn Object>>
where
    Data: GroupOperations<Child = Child>,
    Child: Send + Sync + 'static,
{
    let group = data.make_group(name)?.__pinned_init()?;
    let group = crate::sync::Arc::new(group, GFP_KERNEL)?;
    Ok(Arc::new(Held(group)))
}

fn drop_child<Data, Child>(data: &Data, child: &dyn Object)
where
    Data: GroupOperations<Child = Child>,
    Child: Send + Sync + 'static,
{
    if !<Data as GroupOperations>::HAS_DROP_ITEM {
        return;
    }
    if let Some(held) = child.as_any().downcast_ref::<Held<Child>>() {
        data.drop_item(held.0.as_arc_borrow());
    }
}

fn allow_link<Data, Target>(data: &Data, target: &dyn Object) -> Result
where
    Data: LinkOperations<Target = Target>,
    Target: Send + Sync + 'static,
{
    // Whatever else user space points at is not for this directory.
    let target = target.as_any().downcast_ref::<Held<Target>>();
    data.allow_link(target.ok_or(EINVAL)?.0.as_arc_borrow())
}

fn drop_link<Data, Target>(data: &Data, target: &dyn Object)
where
    Data: LinkOperations<Target = Target>,
    Target: Send + Sync + 'static,
{
    if let Some(target) = target.as_any().downcast_ref::<Held<Target>>() {
        data.drop_link(target.0.as_arc_borrow());
    }
}

/// A configfs subsystem: the top of a hierarchy, a directory at the top of
/// the tree named as given, for as long as this lives.
pub struct Subsystem<Data: Send + Sync + 'static> {
    directory: Arc<Directory>,
    _data: PhantomData<fn() -> Data>,
    name: &'static CStr,
}

struct SubsystemObject<Data: 'static> {
    kind: &'static Kind<Data>,
    data: Data,
}

impl<Data: Send + Sync + 'static> Subsystem<Data> {
    /// An initialiser of a subsystem called `name`, whose directory has
    /// the attributes of `item_type` and whose data `data` makes. Fails
    /// with `EEXIST` if another subsystem has the name.
    pub fn new(
        name: &'static CStr,
        item_type: &'static ItemType<Subsystem<Data>, Data>,
        data: impl PinInit<Data, Error>,
    ) -> impl PinInit<Self, Error> {
        crate::init::pin_init_from_fn(move || {
            let text = name.to_str().map_err(|_| EINVAL)?;
            if text.is_empty() || text.contains('/') || text.len() > NAME_MAX {
                return Err(EINVAL);
            }
            let object = Arc::new(SubsystemObject {
                kind: &item_type.kind,
                data: data.__pinned_init()?,
            });
            let root = tree();
            let directory = Directory::new(text, Some(object), Arc::downgrade(&root), false);
            root.insert(text, Child::Directory(directory.clone()), true)
                .map_err(from_errno)?;
            Ok(Subsystem {
                directory,
                name,
                _data: PhantomData,
            })
        })
    }
}

impl<Data: Send + Sync + 'static> Drop for Subsystem<Data> {
    fn drop(&mut self) {
        // Linux refuses to unload a module while its groups exist; a
        // subsystem that ends takes them away, deepest first.
        let root = tree();
        if let Ok(text) = self.name.to_str() {
            root.take(text, &self.directory);
        }
        self.directory.drop_links();
        self.directory.detach();
    }
}

impl<Data: Send + Sync + 'static> Object for SubsystemObject<Data> {
    fn attributes(&self) -> Vec<(&'static str, bool)> {
        self.kind.attributes()
    }

    fn show(&self, index: usize, page: &mut [u8; PAGE_SIZE]) -> Result<usize> {
        self.kind.show(&self.data, index, page)
    }

    fn store(&self, index: usize, page: &[u8]) -> Result {
        self.kind.store(&self.data, index, page)
    }

    fn make_group(&self, name: &CStr) -> Result<Arc<dyn Object>> {
        self.kind.make_group(&self.data, name)
    }

    fn drop_item(&self, child: &dyn Object) {
        self.kind.drop_item(&self.data, child);
    }

    fn takes_links(&self) -> bool {
        self.kind.links.is_some()
    }

    fn allow_link(&self, target: &dyn Object) -> Result {
        self.kind.allow_link(&self.data, target)
    }

    fn drop_link(&self, target: &dyn Object) {
        self.kind.drop_link(&self.data, target);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A configfs group: a directory that a `mkdir` made (through
/// [`GroupOperations::make_group`]), with the attributes of its item type.
pub struct Group<Data: 'static> {
    name: CString,
    kind: &'static Kind<Data>,
    data: Data,
    groups: Vec<DefaultGroup>,
}

/// A group that another has from the start, as Linux's
/// `configfs_add_default_group` makes: it comes and goes with the other
/// and cannot be removed by itself.
pub struct DefaultGroup {
    name: String,
    object: Arc<dyn Object>,
}

impl DefaultGroup {
    /// The default group with the name, attributes and data of `group`.
    pub fn new<Data: Send + Sync + 'static>(
        group: impl PinInit<Group<Data>, Error>,
    ) -> Result<DefaultGroup> {
        let group = crate::sync::Arc::new(group.__pinned_init()?, GFP_KERNEL)?;
        Ok(DefaultGroup {
            name: group.name.to_str().map_err(|_| EINVAL)?.to_string(),
            object: Arc::new(Held(group)),
        })
    }
}

impl<Data> Group<Data> {
    /// An initialiser of a group called `name`, whose directory has the
    /// attributes of `item_type` and whose data `data` makes.
    pub fn new(
        name: CString,
        item_type: &'static ItemType<Group<Data>, Data>,
        data: impl PinInit<Data, Error>,
    ) -> impl PinInit<Self, Error> {
        Self::with_groups(name, item_type, data, Vec::new())
    }

    /// [`new`](Group::new), with `groups` in its directory from the start.
    pub fn with_groups(
        name: CString,
        item_type: &'static ItemType<Group<Data>, Data>,
        data: impl PinInit<Data, Error>,
        groups: Vec<DefaultGroup>,
    ) -> impl PinInit<Self, Error> {
        crate::init::pin_init_from_fn(move || {
            Ok(Group {
                name,
                kind: &item_type.kind,
                data: data.__pinned_init()?,
                groups,
            })
        })
    }

    /// What the group is about.
    pub fn data(&self) -> &Data {
        &self.data
    }

    /// The group's name, the directory's.
    pub fn name(&self) -> &CStr {
        &self.name
    }
}

/// A group, as the tree holds it.
struct Held<Data: 'static>(crate::sync::Arc<Group<Data>>);

impl<Data: Send + Sync + 'static> Object for Held<Data> {
    fn attributes(&self) -> Vec<(&'static str, bool)> {
        self.0.kind.attributes()
    }

    fn show(&self, index: usize, page: &mut [u8; PAGE_SIZE]) -> Result<usize> {
        self.0.kind.show(&self.0.data, index, page)
    }

    fn store(&self, index: usize, page: &[u8]) -> Result {
        self.0.kind.store(&self.0.data, index, page)
    }

    fn make_group(&self, name: &CStr) -> Result<Arc<dyn Object>> {
        self.0.kind.make_group(&self.0.data, name)
    }

    fn drop_item(&self, child: &dyn Object) {
        self.0.kind.drop_item(&self.0.data, child);
    }

    fn takes_links(&self) -> bool {
        self.0.kind.links.is_some()
    }

    fn allow_link(&self, target: &dyn Object) -> Result {
        self.0.kind.allow_link(&self.0.data, target)
    }

    fn drop_link(&self, target: &dyn Object) {
        self.0.kind.drop_link(&self.0.data, target);
    }

    fn default_groups(&self) -> &[DefaultGroup] {
        &self.0.groups
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// What a group or subsystem whose directory takes `mkdir` implements.
#[macros::vtable]
pub trait GroupOperations {
    /// The data of the groups it makes.
    type Child: 'static;

    /// `mkdir name` in the directory: the initialiser of the new group,
    /// or the error that refuses it.
    fn make_group(&self, name: &CStr) -> Result<impl PinInit<Group<Self::Child>, Error>>;

    /// Before `rmdir` takes `child` away: the group's last chance to let
    /// go of what it holds. The tree drops its reference after.
    fn drop_item(&self, _child: ArcBorrow<'_, Group<Self::Child>>) {}
}

/// What a group implements whose directory takes links to other groups,
/// Linux's `allow_link` and `drop_link`. `configfs_attrs!` with `links`
/// makes its item type.
pub trait LinkOperations {
    /// The data of the groups it takes links to; `EINVAL` for any others.
    type Target: 'static;

    /// `symlink` in the directory: take the link, or say why not. The
    /// target cannot be removed while the link is there.
    fn allow_link(&self, target: ArcBorrow<'_, Group<Self::Target>>) -> Result;

    /// The link was removed.
    fn drop_link(&self, target: ArcBorrow<'_, Group<Self::Target>>);
}

/// The operations of attribute `ID` of the directories whose data is
/// `Data`, as Linux's.
#[macros::vtable]
pub trait AttributeOperations<const ID: u64 = 0> {
    /// The data the attribute shows.
    type Data;

    /// Write the attribute's value into `page`; how many bytes.
    fn show(data: &Self::Data, page: &mut [u8; PAGE_SIZE]) -> Result<usize>;

    /// Take a value written to the attribute (one write, at most a page
    /// less a byte). Attributes without `store` are read-only.
    fn store(_data: &Self::Data, _page: &[u8]) -> Result {
        Err(EACCES)
    }
}

/// An attribute of the directories whose data is `Data`, whatever its
/// number.
#[doc(hidden)]
pub trait AnyAttribute<Data>: Sync {
    fn name(&self) -> &'static str;
    fn writable(&self) -> bool;
    fn show(&self, data: &Data, page: &mut [u8; PAGE_SIZE]) -> Result<usize>;
    fn store(&self, data: &Data, page: &[u8]) -> Result;
}

/// A configfs attribute: a file named `name` whose operations are `O`'s
/// implementation of [`AttributeOperations`] number `ID`. Made by
/// [`configfs_attrs!`].
pub struct Attribute<const ID: u64, O, Data> {
    name: &'static str,
    _operations: PhantomData<fn() -> (O, Data)>,
}

impl<const ID: u64, O, Data> Attribute<ID, O, Data> {
    #[doc(hidden)]
    pub const fn new(name: &'static str) -> Self {
        Attribute {
            name,
            _operations: PhantomData,
        }
    }
}

impl<const ID: u64, O, Data> AnyAttribute<Data> for Attribute<ID, O, Data>
where
    O: AttributeOperations<ID, Data = Data>,
{
    fn name(&self) -> &'static str {
        self.name
    }

    fn writable(&self) -> bool {
        O::HAS_STORE
    }

    fn show(&self, data: &Data, page: &mut [u8; PAGE_SIZE]) -> Result<usize> {
        O::show(data, page)
    }

    fn store(&self, data: &Data, page: &[u8]) -> Result {
        if !O::HAS_STORE {
            return Err(EACCES);
        }
        O::store(data, page)
    }
}

/// Declare the attributes of a subsystem's or group's directory, as
/// Linux's macro: each name becomes a file whose operations are the
/// data's implementation of [`AttributeOperations`] with that number;
/// with `child`, a `mkdir` makes groups of that data; with `links`, the
/// directory takes links to groups of that data. Gives a
/// `&'static ItemType`.
#[macro_export]
macro_rules! configfs_attrs {
    (
        container: $container:ty,
        data: $data:ty,
        attributes: [$($name:ident: $attr:literal),* $(,)?] $(,)?
    ) => {{
        static ATTRIBUTES: [&'static dyn $crate::configfs::AnyAttribute<$data>;
            $crate::configfs_attrs!(@count $($name)*)] = [$(
            &$crate::configfs::Attribute::<$attr, $data, $data>::new(::core::stringify!($name)),
        )*];
        static ITEM_TYPE: $crate::configfs::ItemType<$container, $data> =
            $crate::configfs::ItemType::<$container, $data>::new(&ATTRIBUTES);
        &ITEM_TYPE
    }};
    (
        container: $container:ty,
        data: $data:ty,
        child: $child:ty,
        attributes: [$($name:ident: $attr:literal),* $(,)?] $(,)?
    ) => {{
        static ATTRIBUTES: [&'static dyn $crate::configfs::AnyAttribute<$data>;
            $crate::configfs_attrs!(@count $($name)*)] = [$(
            &$crate::configfs::Attribute::<$attr, $data, $data>::new(::core::stringify!($name)),
        )*];
        static ITEM_TYPE: $crate::configfs::ItemType<$container, $data> =
            $crate::configfs::ItemType::<$container, $data>::new_with_child_ctor::<_, $child>(
                &ATTRIBUTES,
            );
        &ITEM_TYPE
    }};
    (
        container: $container:ty,
        data: $data:ty,
        links: $target:ty,
        attributes: [$($name:ident: $attr:literal),* $(,)?] $(,)?
    ) => {{
        static ATTRIBUTES: [&'static dyn $crate::configfs::AnyAttribute<$data>;
            $crate::configfs_attrs!(@count $($name)*)] = [$(
            &$crate::configfs::Attribute::<$attr, $data, $data>::new(::core::stringify!($name)),
        )*];
        static ITEM_TYPE: $crate::configfs::ItemType<$container, $data> =
            $crate::configfs::ItemType::<$container, $data>::new_with_links::<_, $target>(
                &ATTRIBUTES,
            );
        &ITEM_TYPE
    }};
    (@count) => { 0usize };
    (@count $head:ident $($rest:ident)*) => { 1usize + $crate::configfs_attrs!(@count $($rest)*) };
}

pub use crate::configfs_attrs;

/// A directory of the tree: the root, a subsystem or a group.
struct Directory {
    inode: u64,
    name: String,
    /// It came with its parent and goes with it.
    default: bool,
    /// `None` for the root.
    object: Option<Arc<dyn Object>>,
    parent: Weak<Directory>,
    this: Weak<Directory>,
    times: Times,
    state: SpinLock<DirectoryState>,
    /// The attribute files, made with the directory.
    files: Vec<(&'static str, Arc<AttributeFile>)>,
}

struct DirectoryState {
    children: BTreeMap<String, Child>,
    /// Links to this from elsewhere, which keep it.
    links: usize,
    /// Taken away: nothing more is made in it.
    removed: bool,
}

/// What user space made in a directory, or what came with it.
#[derive(Clone)]
enum Child {
    Directory(Arc<Directory>),
    Link(Arc<Link>),
}

impl Child {
    fn directory(&self) -> Option<&Arc<Directory>> {
        match self {
            Child::Directory(directory) => Some(directory),
            Child::Link(_) => None,
        }
    }
}

impl Directory {
    fn new(
        name: &str,
        object: Option<Arc<dyn Object>>,
        parent: Weak<Directory>,
        default: bool,
    ) -> Arc<Directory> {
        let files = object.as_ref().map_or_else(Vec::new, |object| {
            object
                .attributes()
                .into_iter()
                .enumerate()
                .map(|(index, (name, writable))| {
                    let file = Arc::new(AttributeFile {
                        inode: NEXT_INODE.fetch_add(1, Ordering::Relaxed),
                        object: object.clone(),
                        index,
                        writable,
                        times: Times::now(),
                    });
                    (name, file)
                })
                .collect()
        });
        Arc::new_cyclic(|this| {
            let groups = object.as_ref().map_or(&[][..], |o| o.default_groups());
            let children = groups
                .iter()
                .map(|group| {
                    let object = Some(group.object.clone());
                    let child = Directory::new(&group.name, object, this.clone(), true);
                    (group.name.clone(), Child::Directory(child))
                })
                .collect();
            Directory {
                inode: NEXT_INODE.fetch_add(1, Ordering::Relaxed),
                name: name.to_string(),
                default,
                object,
                parent,
                this: this.clone(),
                times: Times::now(),
                state: SpinLock::new(DirectoryState {
                    children,
                    links: 0,
                    removed: false,
                }),
                files,
            }
        })
    }

    /// The names from a subsystem's directory down to this one.
    fn path(&self) -> Vec<String> {
        let mut path = self.parent.upgrade().map_or(Vec::new(), |up| up.path());
        // The root has no name.
        if self.object.is_some() {
            path.push(self.name.clone());
        }
        path
    }

    /// Add `child` as `name`: `EEXIST` if the name is taken (also by an
    /// attribute), `ENOENT` if this was taken away meanwhile.
    fn insert(&self, name: &str, child: Child, root: bool) -> kestrel_vfs::Result<()> {
        if self.files.iter().any(|(file, _)| *file == name) {
            return Err(Errno::EEXIST);
        }
        let mut state = self.state.lock();
        if state.removed && !root {
            return Err(Errno::ENOENT);
        }
        if state.children.contains_key(name) {
            return Err(Errno::EEXIST);
        }
        state.children.insert(name.to_string(), child);
        Ok(())
    }

    /// Take `child` away from under `name`, if it is still there.
    fn take(&self, name: &str, child: &Arc<Directory>) -> bool {
        let mut state = self.state.lock();
        let same = state
            .children
            .get(name)
            .and_then(Child::directory)
            .is_some_and(|found| Arc::ptr_eq(found, child));
        if same {
            state.children.remove(name);
        }
        same
    }

    /// The directories in this one.
    fn directories(&self) -> Vec<Arc<Directory>> {
        let state = self.state.lock();
        let children = state.children.values();
        children.filter_map(Child::directory).cloned().collect()
    }

    /// Take away every link below, before what they lead to goes.
    fn drop_links(&self) {
        let links: Vec<Arc<Link>> = {
            let mut state = self.state.lock();
            state.removed = true;
            let gone = state
                .children
                .extract_if(.., |_, child| matches!(child, Child::Link(_)));
            gone.filter_map(|(_, child)| match child {
                Child::Link(link) => Some(link),
                Child::Directory(_) => None,
            })
            .collect()
        };
        for link in links {
            self.dropped_link(&link);
        }
        for child in self.directories() {
            child.drop_links();
        }
    }

    /// Take away everything below, deepest first, as a subsystem that
    /// ends does.
    fn detach(&self) {
        let children = {
            let mut state = self.state.lock();
            state.removed = true;
            core::mem::take(&mut state.children)
        };
        for child in children.values().filter_map(Child::directory) {
            child.detach();
            if let (Some(object), Some(gone), false) = (&self.object, &child.object, child.default)
            {
                object.drop_item(gone.as_ref());
            }
        }
    }

    /// `mkdir name`: a group the object makes.
    fn make(&self, name: &str) -> kestrel_vfs::Result<Arc<dyn Inode>> {
        let object = self.object.as_ref().ok_or(Errno::EPERM)?;
        if name.len() > NAME_MAX {
            return Err(Errno::ENAMETOOLONG);
        }
        if self.lookup(name).is_ok() {
            return Err(Errno::EEXIST);
        }
        if self.state.lock().removed {
            return Err(Errno::ENOENT);
        }
        let text = CString::try_from_str(name).map_err(|_| Errno::EINVAL)?;
        // Made without the tree's locks: `make_group` may sleep.
        let made = object.make_group(&text).map_err(errno)?;
        let child = Directory::new(name, Some(made.clone()), self.this.clone(), false);
        if let Err(error) = self.insert(name, Child::Directory(child.clone()), false) {
            // Somebody made the name meanwhile: this group never showed.
            object.drop_item(made.as_ref());
            return Err(error);
        }
        Ok(child)
    }

    /// Mark this and the groups that came with it as removed, if nobody
    /// needs them (`configfs_detach_prep`). `marked` gets what was marked.
    fn prepare_removal(&self, marked: &mut Vec<Arc<Directory>>) -> kestrel_vfs::Result<()> {
        {
            let mut state = self.state.lock();
            if state.removed {
                return Err(Errno::ENOENT);
            }
            if state.links > 0 {
                return Err(Errno::EBUSY);
            }
            let came_along = |child: &Child| child.directory().is_some_and(|d| d.default);
            if !state.children.values().all(came_along) {
                return Err(Errno::ENOTEMPTY);
            }
            state.removed = true;
            marked.extend(self.this.upgrade());
        }
        self.directories()
            .iter()
            .try_for_each(|child| child.prepare_removal(marked))
    }

    /// `rmdir name`: a group in which nothing was made and to which no
    /// link leads.
    fn remove(&self, name: &str) -> kestrel_vfs::Result<()> {
        if self.files.iter().any(|(file, _)| *file == name) {
            return Err(Errno::ENOTDIR);
        }
        let child = match self.state.lock().children.get(name) {
            Some(Child::Directory(child)) => child.clone(),
            Some(Child::Link(_)) => return Err(Errno::ENOTDIR),
            None => return Err(Errno::ENOENT),
        };
        // A subsystem is the kernel's to take away.
        let object = self.object.as_ref().ok_or(Errno::EPERM)?;
        if child.default {
            return Err(Errno::EPERM);
        }
        let mut marked = Vec::new();
        if let Err(error) = child.prepare_removal(&mut marked) {
            for directory in marked {
                directory.state.lock().removed = false;
            }
            return Err(error);
        }
        // Only who marked it gets here.
        self.take(name, &child);
        if let Some(gone) = &child.object {
            object.drop_item(gone.as_ref());
        }
        Ok(())
    }

    /// `symlink name` to the directory `target` finds
    /// (`configfs_symlink`).
    fn link(
        &self,
        name: &str,
        target: &dyn Fn() -> kestrel_vfs::Result<Arc<dyn Inode>>,
    ) -> kestrel_vfs::Result<Arc<dyn Inode>> {
        if self.lookup(name).is_ok() {
            return Err(Errno::EEXIST);
        }
        let object = self.object.as_ref().filter(|object| object.takes_links());
        let object = object.ok_or(Errno::EPERM)?;
        let target = target()?;
        if target.kind() != FileType::Directory {
            return Err(Errno::ENOTDIR);
        }
        let target = target.as_any().downcast_ref::<Directory>();
        let target = target.ok_or(Errno::EPERM)?;
        // The root stands for nothing.
        let theirs = target.object.as_ref().ok_or(Errno::EPERM)?;
        let target = target.this.upgrade().ok_or(Errno::ENOENT)?;
        let body = "../".repeat(self.path().len()) + &target.path().join("/");
        // From here on the target stays.
        {
            let mut state = target.state.lock();
            if state.removed {
                return Err(Errno::ENOENT);
            }
            state.links += 1;
        }
        if let Err(error) = object.allow_link(theirs.as_ref()) {
            target.state.lock().links -= 1;
            return Err(errno(error));
        }
        let link = Arc::new(Link {
            inode: NEXT_INODE.fetch_add(1, Ordering::Relaxed),
            target,
            body,
            times: Times::now(),
        });
        if let Err(error) = self.insert(name, Child::Link(link.clone()), false) {
            self.dropped_link(&link);
            return Err(error);
        }
        Ok(link)
    }

    /// `link` is no longer in this directory: tell the object, then let the
    /// target go.
    fn dropped_link(&self, link: &Link) {
        if let (Some(object), Some(theirs)) = (&self.object, &link.target.object) {
            object.drop_link(theirs.as_ref());
        }
        link.target.state.lock().links -= 1;
    }

    /// `unlink name`, a link.
    fn unlink_link(&self, name: &str) -> kestrel_vfs::Result<()> {
        let link = {
            let mut state = self.state.lock();
            match state.children.get(name) {
                Some(Child::Link(link)) => {
                    let link = link.clone();
                    state.children.remove(name);
                    link
                }
                Some(Child::Directory(_)) => return Err(Errno::EISDIR),
                None if self.files.iter().any(|(file, _)| *file == name) => {
                    return Err(Errno::EPERM);
                }
                None => return Err(Errno::ENOENT),
            }
        };
        self.dropped_link(&link);
        Ok(())
    }
}

/// A link from one object to another. It names the other by a path from
/// its own directory, as Linux's do, whatever user space wrote.
struct Link {
    inode: u64,
    target: Arc<Directory>,
    body: String,
    times: Times,
}

impl Inode for Link {
    fn metadata(&self) -> Metadata {
        Metadata {
            device: DEVICE,
            inode: self.inode,
            kind: FileType::Symlink,
            permissions: 0o777,
            links: 1,
            uid: 0,
            gid: 0,
            size: self.body.len() as u64,
            rdev: (0, 0),
            times: self.times,
        }
    }

    fn read_link(&self) -> kestrel_vfs::Result<String> {
        Ok(self.body.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Inode for Directory {
    fn metadata(&self) -> Metadata {
        let groups = self.directories().len() as u32;
        Metadata {
            device: DEVICE,
            inode: self.inode,
            kind: FileType::Directory,
            permissions: 0o755,
            links: 2 + groups,
            uid: 0,
            gid: 0,
            size: 0,
            rdev: (0, 0),
            times: self.times,
        }
    }

    fn lookup(&self, name: &str) -> kestrel_vfs::Result<Arc<dyn Inode>> {
        if let Some((_, file)) = self.files.iter().find(|(file, _)| *file == name) {
            return Ok(file.clone());
        }
        self.state
            .lock()
            .children
            .get(name)
            .map(|child| match child {
                Child::Directory(directory) => directory.clone() as Arc<dyn Inode>,
                Child::Link(link) => link.clone(),
            })
            .ok_or(Errno::ENOENT)
    }

    fn create(
        &self,
        name: &str,
        kind: FileType,
        _permissions: u16,
        _rdev: (u32, u32),
    ) -> kestrel_vfs::Result<Arc<dyn Inode>> {
        match kind {
            FileType::Directory => self.make(name),
            // Linux's configfs makes no files (`EACCES` from `open`) and
            // no nodes (`EPERM` from `mknod`).
            FileType::Regular => Err(Errno::EACCES),
            _ => Err(Errno::EPERM),
        }
    }

    fn unlink(&self, name: &str, directory: bool) -> kestrel_vfs::Result<()> {
        if directory {
            self.remove(name)
        } else {
            self.unlink_link(name)
        }
    }

    fn symlink_object(
        &self,
        name: &str,
        target: &dyn Fn() -> kestrel_vfs::Result<Arc<dyn Inode>>,
    ) -> Option<kestrel_vfs::Result<Arc<dyn Inode>>> {
        Some(self.link(name, target))
    }

    fn read_dir(&self, index: usize) -> kestrel_vfs::Result<Option<DirEntry>> {
        let entry = |name: &str, inode: u64, kind: FileType| DirEntry {
            name: name.to_string(),
            inode,
            kind,
        };
        Ok(match index {
            0 => Some(entry(".", self.inode, FileType::Directory)),
            1 => Some(entry(
                "..",
                self.parent
                    .upgrade()
                    .map_or(self.inode, |parent| parent.inode),
                FileType::Directory,
            )),
            _ if index - 2 < self.files.len() => {
                let (name, file) = &self.files[index - 2];
                Some(entry(name, file.inode, FileType::Regular))
            }
            _ => self
                .state
                .lock()
                .children
                .iter()
                .nth(index - 2 - self.files.len())
                .map(|(name, child)| match child {
                    Child::Directory(child) => entry(name, child.inode, FileType::Directory),
                    Child::Link(link) => entry(name, link.inode, FileType::Symlink),
                }),
        })
    }

    fn statfs(&self) -> kestrel_vfs::Result<FsStats> {
        Ok(FsStats {
            kind: CONFIGFS_MAGIC,
            block_size: PAGE_SIZE as u64,
            blocks: 0,
            free_blocks: 0,
            files: 0,
            free_files: 0,
            name_max: NAME_MAX as u64,
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// An attribute's file.
struct AttributeFile {
    inode: u64,
    object: Arc<dyn Object>,
    index: usize,
    writable: bool,
    times: Times,
}

impl Inode for AttributeFile {
    fn metadata(&self) -> Metadata {
        Metadata {
            device: DEVICE,
            inode: self.inode,
            kind: FileType::Regular,
            permissions: if self.writable { 0o644 } else { 0o444 },
            links: 1,
            uid: 0,
            gid: 0,
            // What Linux's configfs says of every attribute.
            size: PAGE_SIZE as u64,
            rdev: (0, 0),
            times: self.times,
        }
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> kestrel_vfs::Result<usize> {
        let mut page = vec![0u8; PAGE_SIZE];
        let page: &mut [u8; PAGE_SIZE] =
            page.as_mut_slice().try_into().map_err(|_| Errno::ENOMEM)?;
        let shown = self.object.show(self.index, page).map_err(errno)?;
        if shown > PAGE_SIZE {
            return Err(Errno::EIO);
        }
        let start = offset.min(shown as u64) as usize;
        let len = buffer.len().min(shown - start);
        buffer[..len].copy_from_slice(&page[start..start + len]);
        Ok(len)
    }

    /// Each write is stored whole, wherever it is written: at most a page
    /// less a byte of it, as Linux's configfs does.
    fn write_at(&self, _offset: u64, data: &[u8]) -> kestrel_vfs::Result<usize> {
        if !self.writable {
            return Err(Errno::EACCES);
        }
        let len = data.len().min(PAGE_SIZE - 1);
        self.object.store(self.index, &data[..len]).map_err(errno)?;
        Ok(len)
    }

    /// Opening with `O_TRUNC` (`echo 1 > file`) changes nothing.
    fn truncate(&self, _len: u64) -> kestrel_vfs::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests;
