// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Firmware nodes and their properties.
//!
//! On Kestrel the firmware's description of a machine is the device tree
//! the boot loader passed (ACPI machines have no nodes here yet). Values
//! are read as the device tree stores them: big-endian, in elements of
//! the type asked for (`u32` cells, `u16` and `u8` arrays, `u64` as two
//! cells).

use core::fmt;

use kestrel_core::fdt::{Fdt, Node};
use rust_alloc::string::String;
use rust_alloc::sync::Arc;

use crate::alloc::{GFP_KERNEL, KVec};
use crate::error::{EINVAL, ENODATA, ENOENT, EOVERFLOW, Result};
use crate::str::{CStr, CString};
use crate::sync::aref::{ARef, AlwaysRefCounted};

/// A node of the device tree.
#[derive(Clone)]
pub struct FwNode {
    tree: Fdt<'static>,
    node: Node<'static>,
    /// The full path, `/soc@0/rtc@9010000`, which identifies it in its tree.
    path: Arc<str>,
}

impl AlwaysRefCounted for FwNode {}

impl PartialEq for FwNode {
    fn eq(&self, other: &FwNode) -> bool {
        self.path == other.path && self.tree.is_same(&other.tree)
    }
}

impl FwNode {
    /// The root node of `tree`.
    pub fn root(tree: Fdt<'static>) -> Option<FwNode> {
        Some(FwNode {
            tree,
            node: tree.root()?,
            path: Arc::from("/"),
        })
    }

    /// Always true: Kestrel's nodes come from a device tree.
    pub fn is_of_node(&self) -> bool {
        true
    }

    /// The node's name, with its unit address.
    pub fn display_name(&self) -> impl crate::fmt::Display + '_ {
        self.node.name()
    }

    /// The node's full path.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The device tree node itself.
    pub fn node(&self) -> Node<'static> {
        self.node
    }

    /// The whole device tree.
    pub fn tree(&self) -> Fdt<'static> {
        self.tree
    }

    fn raw(&self, name: &CStr) -> Option<&'static [u8]> {
        self.node.property(name.to_str().ok()?)
    }

    /// Whether the node has property `name`.
    pub fn property_present(&self, name: &CStr) -> bool {
        self.raw(name).is_some()
    }

    /// A boolean property: true if it is there.
    pub fn property_read_bool(&self, name: &CStr) -> bool {
        self.property_present(name)
    }

    /// Where `match_str` is in the string list `name`.
    pub fn property_match_string(&self, name: &CStr, match_str: &CStr) -> Result<usize> {
        let value = self.raw(name).ok_or(EINVAL)?;
        strings(value)
            .position(|entry| entry == match_str.to_bytes())
            .ok_or(ENODATA)
    }

    /// The first `len` elements of array property `name`.
    pub fn property_read_array_vec<'fwnode, 'name, T: PropertyInt>(
        &'fwnode self,
        name: &'name CStr,
        len: usize,
    ) -> Result<PropertyGuard<'fwnode, 'name, KVec<T>>> {
        let inner = (|| {
            let value = self.raw(name).ok_or(EINVAL)?;
            let elements = T::elements(value).ok_or(EINVAL)?;
            if elements < len {
                return Err(EOVERFLOW);
            }
            let mut vec = KVec::with_capacity(len, GFP_KERNEL)?;
            for index in 0..len {
                vec.push(T::element(value, index), GFP_KERNEL)?;
            }
            Ok(vec)
        })();
        Ok(PropertyGuard {
            inner,
            fwnode: self,
            name,
        })
    }

    /// How many elements of type `T` array property `name` holds.
    pub fn property_count_elem<T: PropertyInt>(&self, name: &CStr) -> Result<usize> {
        T::elements(self.raw(name).ok_or(EINVAL)?).ok_or(EINVAL)
    }

    /// Property `name` as a `T`.
    pub fn property_read<'fwnode, 'name, T: Property>(
        &'fwnode self,
        name: &'name CStr,
    ) -> PropertyGuard<'fwnode, 'name, T> {
        PropertyGuard {
            inner: T::read_from_fwnode_property(self, name),
            fwnode: self,
            name,
        }
    }

    fn child(&self, node: Node<'static>) -> FwNode {
        let path = if &*self.path == "/" {
            alloc_path(format_args!("/{}", node.name()))
        } else {
            alloc_path(format_args!("{}/{}", self.path, node.name()))
        };
        FwNode {
            tree: self.tree,
            node,
            path: Arc::from(path),
        }
    }

    /// The child called `name` (with or without its unit address).
    pub fn get_child_by_name(&self, name: &CStr) -> Option<ARef<FwNode>> {
        let name = name.to_str().ok()?;
        self.node
            .children()
            .find(|child| child.name() == name || child.name().split('@').next() == Some(name))
            .map(|child| ARef::from_owned(self.child(child)))
    }

    /// Whether the node is usable: no `status`, or `okay`. Linux's
    /// `fwnode_device_is_available`.
    pub fn is_available(&self) -> bool {
        self.node.is_enabled()
    }

    /// The node's children.
    pub fn children<'a>(&'a self) -> impl Iterator<Item = ARef<FwNode>> + 'a {
        self.node
            .children()
            .map(move |child| ARef::from_owned(self.child(child)))
    }

    /// Entry `index` of a list of references, such as `clocks = <&gcc 5>,
    /// <&rpmhcc 0>`: the node referred to and the arguments after it.
    /// `nargs` says how many arguments each entry has, or which property
    /// of the referred-to node says so (`#clock-cells`).
    pub fn property_get_reference_args(
        &self,
        prop: &CStr,
        nargs: NArgs<'_>,
        index: u32,
    ) -> Result<FwNodeReferenceArgs> {
        let cells: KVec<u32> = {
            let value = self.raw(prop).ok_or(ENOENT)?;
            let mut cells = KVec::new();
            for cell in value.as_chunks::<4>().0 {
                cells.push(u32::from_be_bytes(*cell), GFP_KERNEL)?;
            }
            cells
        };
        let mut at = 0;
        let mut entry = 0;
        while at < cells.len() {
            let phandle = cells[at];
            let target = find_phandle(self.tree, phandle).ok_or(ENOENT)?;
            let count = match nargs {
                NArgs::N(count) => count as usize,
                NArgs::Prop(name) => {
                    let name = name.to_str().map_err(|_| EINVAL)?;
                    target.node.u32(name).ok_or(EINVAL)? as usize
                }
            };
            let args = cells.get(at + 1..at + 1 + count).ok_or(EINVAL)?;
            if entry == index {
                if count > MAX_ARGS {
                    return Err(EINVAL);
                }
                let mut values = [0u64; MAX_ARGS];
                for (slot, &arg) in values.iter_mut().zip(args) {
                    *slot = u64::from(arg);
                }
                return Ok(FwNodeReferenceArgs {
                    node: ARef::from_owned(target),
                    args: values,
                    nargs: count,
                });
            }
            at += 1 + count;
            entry += 1;
        }
        Err(ENOENT)
    }

    /// The node's parent, if it is not the root.
    pub fn parent(&self) -> Option<FwNode> {
        if &*self.path == "/" {
            return None;
        }
        let parent_path = match self.path.rsplit_once('/') {
            Some(("", _)) => "/",
            Some((parent, _)) => parent,
            None => return None,
        };
        find_path(self.tree, parent_path)
    }
}

fn alloc_path(args: fmt::Arguments<'_>) -> String {
    let mut path = String::new();
    let _ = fmt::Write::write_fmt(&mut path, args);
    path
}

/// The node with `phandle`, with its path.
pub(crate) fn find_phandle(tree: Fdt<'static>, phandle: u32) -> Option<FwNode> {
    find(tree, &mut |node| {
        node.u32("phandle") == Some(phandle) || node.u32("linux,phandle") == Some(phandle)
    })
}

/// The node at `path`.
pub(crate) fn find_path(tree: Fdt<'static>, path: &str) -> Option<FwNode> {
    let mut node = FwNode::root(tree)?;
    for component in path.split('/').filter(|component| !component.is_empty()) {
        let child = node
            .node
            .children()
            .find(|child| child.name() == component)?;
        node = node.child(child);
    }
    Some(node)
}

/// The first node, in tree order, for which `wanted` is true.
pub(crate) fn find(
    tree: Fdt<'static>,
    wanted: &mut dyn FnMut(Node<'static>) -> bool,
) -> Option<FwNode> {
    fn walk(node: FwNode, wanted: &mut dyn FnMut(Node<'static>) -> bool) -> Option<FwNode> {
        if wanted(node.node) {
            return Some(node);
        }
        node.node
            .children()
            .find_map(|child| walk(node.child(child), wanted))
    }
    walk(FwNode::root(tree)?, wanted)
}

fn strings(value: &[u8]) -> impl Iterator<Item = &[u8]> {
    value
        .strip_suffix(&[0])
        .unwrap_or(value)
        .split(|&byte| byte == 0)
}

impl crate::fmt::Display for FwNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.path)
    }
}

impl fmt::Debug for FwNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FwNode({})", self.path)
    }
}

/// How many arguments follow each reference in a list.
pub enum NArgs<'a> {
    /// The referred-to node's property of this name says.
    Prop(&'a CStr),
    /// This many.
    N(u32),
}

/// Linux's limit on arguments per reference.
const MAX_ARGS: usize = 16;

/// A reference and its arguments, see
/// [`FwNode::property_get_reference_args`].
pub struct FwNodeReferenceArgs {
    node: ARef<FwNode>,
    args: [u64; MAX_ARGS],
    nargs: usize,
}

impl FwNodeReferenceArgs {
    /// The arguments.
    pub fn as_slice(&self) -> &[u64] {
        &self.args[..self.nargs]
    }

    /// How many arguments there are.
    pub fn len(&self) -> usize {
        self.nargs
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.nargs == 0
    }

    /// The node referred to.
    pub fn fwnode(&self) -> &FwNode {
        &self.node
    }
}

impl fmt::Debug for FwNodeReferenceArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.as_slice())
    }
}

mod sealed {
    pub trait Sealed {}
}

/// Types a property can be read as.
pub trait Property: Sized + sealed::Sealed {
    /// Read property `name` of `fwnode`.
    fn read_from_fwnode_property(fwnode: &FwNode, name: &CStr) -> Result<Self>;
}

impl sealed::Sealed for CString {}

impl Property for CString {
    fn read_from_fwnode_property(fwnode: &FwNode, name: &CStr) -> Result<CString> {
        let value = fwnode.raw(name).ok_or(EINVAL)?;
        let first = strings(value).next().ok_or(EINVAL)?;
        let text = core::str::from_utf8(first)?;
        CString::try_from_str(text)
    }
}

/// Integer types a property's elements can be read as.
pub trait PropertyInt: Copy + sealed::Sealed {
    /// How many elements of this type `value` holds, if it divides evenly.
    #[doc(hidden)]
    fn elements(value: &[u8]) -> Option<usize>;
    /// Element `index` of `value`, which has more than `index` elements.
    #[doc(hidden)]
    fn element(value: &[u8], index: usize) -> Self;
}

macro_rules! property_int {
    ($($type:ty),*) => {
        $(
            impl sealed::Sealed for $type {}

            impl PropertyInt for $type {
                fn elements(value: &[u8]) -> Option<usize> {
                    const SIZE: usize = core::mem::size_of::<$type>();
                    value.len().is_multiple_of(SIZE).then_some(value.len() / SIZE)
                }

                fn element(value: &[u8], index: usize) -> $type {
                    const SIZE: usize = core::mem::size_of::<$type>();
                    let mut bytes = [0u8; SIZE];
                    bytes.copy_from_slice(&value[index * SIZE..(index + 1) * SIZE]);
                    <$type>::from_be_bytes(bytes)
                }
            }

            impl Property for $type {
                fn read_from_fwnode_property(fwnode: &FwNode, name: &CStr) -> Result<$type> {
                    let value = fwnode.raw(name).ok_or(EINVAL)?;
                    match <$type as PropertyInt>::elements(value) {
                        Some(0) | None => Err(EOVERFLOW),
                        Some(_) => Ok(<$type as PropertyInt>::element(value, 0)),
                    }
                }
            }

            impl<const N: usize> sealed::Sealed for [$type; N] {}

            impl<const N: usize> Property for [$type; N] {
                fn read_from_fwnode_property(fwnode: &FwNode, name: &CStr) -> Result<[$type; N]> {
                    let value = fwnode.raw(name).ok_or(EINVAL)?;
                    let elements = <$type as PropertyInt>::elements(value).ok_or(EINVAL)?;
                    if elements < N {
                        return Err(EOVERFLOW);
                    }
                    Ok(core::array::from_fn(|index| <$type as PropertyInt>::element(value, index)))
                }
            }
        )*
    };
}

property_int!(u8, u16, u32, u64, i8, i16, i32, i64);

/// A property that was read, and whether it has to be there.
pub struct PropertyGuard<'fwnode, 'name, T> {
    inner: Result<T>,
    fwnode: &'fwnode FwNode,
    name: &'name CStr,
}

impl<T> PropertyGuard<'_, '_, T> {
    /// The value, which `dev` requires: a missing one is reported.
    pub fn required_by(self, dev: &super::Device) -> Result<T> {
        if self.inner.is_err() {
            crate::dev_err!(
                dev,
                "{}: property '{}' is missing\n",
                self.fwnode,
                self.name
            );
        }
        self.inner
    }

    /// The value, if it is there.
    pub fn optional(self) -> Option<T> {
        self.inner.ok()
    }

    /// The value, or `default` if it is missing.
    pub fn or(self, default: T) -> T {
        self.inner.unwrap_or(default)
    }
}

impl<T: Default> PropertyGuard<'_, '_, T> {
    /// The value, or the type's default if it is missing.
    pub fn or_default(self) -> T {
        self.inner.unwrap_or_default()
    }
}
