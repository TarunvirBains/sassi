//! `WireSchema`: what the schema of a nested type sees, and what it leaves out.
#![cfg(feature = "serde")]
// Most types here are only described, never built.
#![allow(dead_code)]

use sassi::wire::{self, WireForm, WireSchema, schema};
use sassi::{Cacheable, WireFormatError};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::marker::PhantomData;

macro_rules! schema_of {
    ($item:item => $ty:ty) => {{
        #[derive(WireSchema)]
        $item
        <$ty as WireSchema>::SCHEMA
    }};
}

fn assert_all_differ(schemas: &[u64]) {
    for (at, schema) in schemas.iter().enumerate() {
        assert!(!schemas[..at].contains(schema), "number {at}");
    }
}

#[test]
fn a_nested_struct_is_covered() {
    assert_all_differ(&[
        schema_of!(struct Size { width: i32, height: i32 } => Size),
        schema_of!(struct Size { height: i32, width: i32 } => Size),
        schema_of!(struct Size { width: i32, high: i32 } => Size),
        schema_of!(struct Size { width: i32, height: i64 } => Size),
        schema_of!(struct Size { width: i32 } => Size),
        schema_of!(struct Area { width: i32, height: i32 } => Area),
        schema_of!(struct Size(i32, i32); => Size),
        schema_of!(struct Size([i32; 2]); => Size),
        schema_of!(struct Size([i32; 3]); => Size),
        schema_of!(struct Size; => Size),
    ]);
}

#[derive(Clone, WireSchema)]
struct Old(u8);

#[derive(Clone, WireSchema)]
struct New(u8);

#[test]
fn an_enum_is_covered() {
    assert_all_differ(&[
        schema_of!(enum Level { Low, High } => Level),
        schema_of!(enum Level { High, Low } => Level),
        schema_of!(enum Level { Low, High, Top } => Level),
        schema_of!(enum Level { Low, High(u8) } => Level),
        schema_of!(enum Level { Low, High(i8) } => Level),
        schema_of!(enum Level { Low, High { by: u8 } } => Level),
        schema_of!(enum Level { Low, High { to: u8 } } => Level),
    ]);
}

#[test]
fn parameters_are_covered() {
    #[derive(WireSchema)]
    struct Key<T>(u64, PhantomData<T>);
    #[derive(WireSchema)]
    struct Fixed<const SCALE: u8>(i64);
    #[derive(WireSchema)]
    struct Wide<const LIMIT: u128>;
    #[derive(WireSchema)]
    struct Signed<const LIMIT: i128>;
    struct Foreign<T>(T);
    #[derive(WireSchema)]
    struct Versioned<T>(#[wire_schema(version = "1")] Foreign<T>);
    #[derive(WireSchema)]
    struct Page<'a, T: Clone + 'a>
    where
        [T]: ToOwned,
    {
        items: Vec<T>,
        title: Cow<'a, str>,
    }
    let _ = (
        Key::<u8>(1, PhantomData).0,
        Fixed::<1>(1).0,
        Page {
            items: vec![1],
            title: "a".into(),
        }
        .items,
        Page {
            items: vec![1],
            title: "a".into(),
        }
        .title,
    );
    assert_all_differ(&[
        Key::<Old>::SCHEMA,
        Key::<New>::SCHEMA,
        Fixed::<2>::SCHEMA,
        Fixed::<3>::SCHEMA,
        Wide::<1>::SCHEMA,
        Wide::<{ 1 + (1 << 64) }>::SCHEMA,
        Signed::<1>::SCHEMA,
        Signed::<{ 1 - (1 << 64) }>::SCHEMA,
        // The version stands for `Foreign`, not for what it holds.
        Versioned::<Old>::SCHEMA,
        Versioned::<New>::SCHEMA,
        Page::<Old>::SCHEMA,
        Page::<New>::SCHEMA,
        Old::SCHEMA,
        Option::<Old>::SCHEMA,
        Vec::<Old>::SCHEMA,
        <(Old, New)>::SCHEMA,
        <(New, Old)>::SCHEMA,
        BTreeMap::<Old, New>::SCHEMA,
        BTreeMap::<New, Old>::SCHEMA,
        Result::<New, Old>::SCHEMA,
    ]);
}

/// Spelling, visibility and pointers do not matter.
#[test]
fn what_is_stored_alike_has_the_same_schema() {
    type Number = i32;
    let base = schema_of!(struct Size { width: i32, name: String } => Size);
    for same in [
        schema_of!(pub struct Size { pub width: Number, r#name: std::string::String } => Size),
        schema_of!(struct Size { width: Box<i32>, name: Cow<'static, str> } => Size),
    ] {
        assert_eq!(same, base);
    }
    assert_eq!(
        HashMap::<String, u8>::SCHEMA,
        BTreeMap::<Box<str>, u8>::SCHEMA
    );
}

/// A cached type is named by its `type_name`, so renaming the struct keeps its
/// entries.
#[test]
fn the_name_of_the_cached_struct_does_not_count() {
    macro_rules! row {
        ($name:ident) => {
            #[derive(Debug, Cacheable, Serialize, Deserialize)]
            #[cacheable(type_name = "row")]
            struct $name {
                id: u64,
            }
        };
    }
    row!(Before);
    row!(After);
    assert_eq!(<Before as WireForm>::SCHEMA, <After as WireForm>::SCHEMA);
    let bytes = wire::to_vec(&Before { id: 3 }).unwrap();
    assert_eq!(wire::from_slice::<After>(&bytes).unwrap().id, 3);
}

#[test]
fn a_change_below_a_cached_type_is_rejected() {
    macro_rules! version {
        ($module:ident: $($field:ident),*) => {
            mod $module {
                use super::*;
                #[derive(Debug, PartialEq, Serialize, Deserialize, WireSchema)]
                pub struct Size { $(pub $field: i32),* }
                #[derive(Debug, PartialEq, Serialize, Deserialize, WireSchema)]
                pub enum Part { Empty, Sized(Size) }
                #[derive(Debug, PartialEq, Cacheable, Serialize, Deserialize)]
                #[cacheable(type_name = "picture")]
                pub struct Picture {
                    pub id: u64,
                    pub parts: Option<Vec<(u8, Part)>>,
                }
            }
        };
    }
    version!(before: width, height);
    version!(after: height, width);
    let size = before::Size {
        width: 640,
        height: 480,
    };
    let picture = before::Picture {
        id: 1,
        parts: Some(vec![
            (0, before::Part::Empty),
            (1, before::Part::Sized(size)),
        ]),
    };
    let bytes = wire::to_vec(&picture).unwrap();
    assert_eq!(
        wire::from_slice::<before::Picture>(&bytes).unwrap(),
        picture
    );
    let err = wire::from_slice::<after::Picture>(&bytes).unwrap_err();
    assert!(
        matches!(err, WireFormatError::SchemaMismatch { .. }),
        "{err}"
    );
}

/// The documented way to protect a type with a hand-written `Cacheable`.
#[test]
fn a_hand_written_wire_form_can_use_the_derived_schema() {
    macro_rules! row {
        ($name:ident: $($field:ident),*) => {
            #[derive(Debug, Serialize, Deserialize, WireSchema)]
            struct $name { $($field: u64),* }
            impl Cacheable for $name {
                type Id = u64;
                type Fields = ();
                fn id(&self) -> u64 {
                    self.id
                }
                fn fields() -> Self::Fields {}
                fn cache_type_name() -> &'static str {
                    "row"
                }
            }
            impl WireForm for $name {
                const SCHEMA: Option<u64> = Some(<Self as WireSchema>::SCHEMA);
            }
        };
    }
    row!(Before: id, a, b);
    row!(After: id, b, a);
    let bytes = wire::to_vec(&Before { id: 1, a: 2, b: 3 }).unwrap();
    assert_eq!(wire::from_slice::<Before>(&bytes).unwrap().a, 2);
    let read = wire::from_slice::<After>(&bytes);
    assert!(
        matches!(read, Err(WireFormatError::SchemaMismatch { .. })),
        "{read:?}"
    );
}

#[test]
fn a_version_replaces_the_schema_of_a_field() {
    struct Foreign;
    assert_all_differ(&[
        schema_of!(struct Row { #[wire_schema(version = "1")] a: Foreign } => Row),
        schema_of!(struct Row { #[wire_schema(version = "2")] a: Foreign } => Row),
        schema_of!(struct Row { #[wire_schema(version = "1")] a: Vec<Foreign> } => Row),
        schema_of!(struct Row { a: u8 } => Row),
    ]);
}

#[test]
fn a_type_may_contain_itself() {
    #[derive(Debug, PartialEq, Serialize, Deserialize, WireSchema)]
    enum Tree {
        Leaf(u8),
        Node { left: Box<Tree>, right: Box<Self> },
    }
    #[derive(Debug, PartialEq, Cacheable, Serialize, Deserialize)]
    #[cacheable(type_name = "thread")]
    struct Thread {
        id: u64,
        replies: Vec<Thread>,
        tree: Option<Tree>,
    }
    let leaf = |value| Box::new(Tree::Leaf(value));
    let thread = |id, replies| Thread {
        id,
        replies,
        tree: Some(Tree::Node {
            left: leaf(1),
            right: leaf(2),
        }),
    };
    let row = thread(1, vec![thread(2, vec![]), thread(3, vec![])]);
    let bytes = wire::to_vec(&row).unwrap();
    assert_eq!(wire::from_slice::<Thread>(&bytes).unwrap(), row);
    assert_all_differ(&[
        Tree::SCHEMA,
        schema_of!(enum Tree { Leaf(u8), Node { left: Box<Tree>, right: Box<Old> } } => Tree),
        schema_of!(enum Tree { Leaf(u8), Node { left: Vec<Tree>, right: Box<Self> } } => Tree),
    ]);
}

/// Two types that contain themselves stay apart when one is inside the other.
#[test]
fn a_type_inside_itself_keeps_its_name() {
    macro_rules! outer {
        ($first:ty, $second:ty) => {{
            #[derive(WireSchema)]
            struct Link<T> {
                first: Option<Box<$first>>,
                second: Option<Box<$second>>,
            }
            #[derive(WireSchema)]
            struct Outer {
                links: Vec<Link<Outer>>,
            }
            Outer::SCHEMA
        }};
    }
    assert_ne!(outer!(T, Link<T>), outer!(Link<T>, T));
}

/// Every type of the standard library that serde can write and read back.
#[test]
fn the_standard_library_is_covered() {
    use std::{cell, collections, ffi, num, ops, sync};
    fn schemas<A: WireSchema, B: WireSchema>() -> [u64; 2] {
        [A::SCHEMA, B::SCHEMA]
    }
    assert_all_differ(
        &[
            schemas::<collections::BinaryHeap<u8>, Vec<u8>>(),
            schemas::<ffi::CString, ffi::OsString>(),
            schemas::<num::NonZeroI128, num::Saturating<u8>>(),
            schemas::<ops::RangeFrom<u8>, ops::Bound<u8>>(),
        ]
        .concat(),
    );
    // These store what they hold.
    for schema in [
        schemas::<cell::Cell<u8>, cell::RefCell<u8>>(),
        schemas::<sync::Mutex<u8>, sync::RwLock<u8>>(),
        schemas::<sync::atomic::AtomicU8, Box<u8>>(),
    ]
    .concat()
    {
        assert_eq!(schema, u8::SCHEMA);
    }
}

/// Another way to compute it would reject every entry already stored.
#[test]
fn the_computation_is_fixed() {
    assert_eq!(schema("", &[]), 0xaf64_724c_8602_eb6e);
    assert_eq!(schema("a", &[1, u64::MAX]), 0x901a_4f80_30ec_dde0);
    assert_ne!(schema("ab", &[]), schema("a", &[u64::from(b'b')]));
}
