//! Schemas of the types a cached type is made of.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, LinkedList, VecDeque};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{Arc, Mutex, RwLock, atomic};

/// Identifies how a type is stored inside a cached type.
///
/// The fingerprint in [`WireForm::SCHEMA`](super::WireForm::SCHEMA) of a derived
/// type is composed from this constant of every field's type, at compile time.
/// A change anywhere below a cached type therefore changes its fingerprint, and
/// entries stored before are rejected instead of read as other values. That
/// includes a changed field of a nested type, an array of another length, and
/// a type alias that names another type.
///
/// Sassi implements it for its own types, for the types of the standard library
/// that serde can write and read back (not for `Weak`, which serde reads as
/// empty). With the feature `watermark-time` it implements it for `time`'s
/// `Date`, `Duration`, `Month`, `OffsetDateTime`, `PrimitiveDateTime`, `Time`,
/// `UtcOffset` and `Weekday`, and with `watermark-chrono` for `chrono`'s
/// `DateTime<Utc>`, `DateTime<FixedOffset>`, `NaiveDate`, `NaiveDateTime` and
/// `NaiveTime`. Other types of these crates need a version, like any type of
/// another crate. Derive it for your own:
///
/// ```
/// use sassi::{Cacheable, wire::{WireSchema, from_slice, to_vec}};
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Debug, PartialEq, Serialize, Deserialize, WireSchema)]
/// enum Size { Small, Custom { width: u32, height: u32 } }
///
/// #[derive(Debug, PartialEq, Serialize, Deserialize, Cacheable)]
/// struct Picture { id: u64, size: Size }
///
/// let picture = Picture { id: 1, size: Size::Custom { width: 640, height: 480 } };
/// assert_eq!(from_slice::<Picture>(&to_vec(&picture)?)?, picture);
/// # Ok::<(), sassi::WireFormatError>(())
/// ```
///
/// For a type of another crate, and for a field with `serde(with)`, state a
/// version on the field. Sassi cannot look into either, so change the version
/// whenever that type or that code stores something else:
///
/// ```
/// # use serde::{Deserialize, Serialize};
/// # mod seconds {
/// #     use super::Duration;
/// #     use serde::{Deserialize, Deserializer, Serialize, Serializer};
/// #     pub fn serialize<S: Serializer>(v: &Duration, s: S) -> Result<S::Ok, S::Error> { v.as_secs().serialize(s) }
/// #     pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> { u64::deserialize(d).map(Duration::from_secs) }
/// # }
/// use sassi::wire::WireSchema;
/// use std::time::Duration;
///
/// #[derive(Serialize, Deserialize, WireSchema)]
/// struct Session {
///     #[serde(with = "seconds")]
///     #[wire_schema(version = "seconds")]
///     length: Duration,
/// }
/// # fn main() {}
/// ```
///
/// When many fields use the same type of another crate, wrap it once and give
/// the wrapper its schema by hand:
///
/// ```
/// # mod palette { #[derive(serde::Serialize, serde::Deserialize)] pub struct Rgb(pub u8, pub u8, pub u8); }
/// use sassi::wire::{WireSchema, schema};
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Serialize, Deserialize)]
/// #[serde(transparent)]
/// struct Colour(palette::Rgb);
///
/// impl WireSchema for Colour {
///     // Change the number when `palette` stores a colour differently.
///     const SCHEMA: u64 = schema("palette::Rgb 1", &[]);
/// }
/// # fn main() {}
/// ```
///
/// The derive refuses the serde attributes that
/// [`WireForm`](super::WireForm) refuses. A version where it would be ignored is
/// an error: on a type or a variant, on a field that is not stored, and on the
/// fields of a type with `into` and `from`.
///
/// A type may contain itself, written by its plain name. A version on a field is needed when it contains
/// itself with other type arguments, and on one of the fields when two types
/// contain each other. The compiler reports the second case as "overflow
/// evaluating the requirement `...: WireSchema`". A type contains every type
/// named in its fields, also one that holds no value: an id typed with
/// `PhantomData<T>` counts as containing `T`.
///
/// The derive does not recognize a path or an alias as the type itself:
/// `Option<Box<crate::User>>` or `self::User` in `User`, or `Vec<Me>` with
/// `type Me = User`, fail with the same overflow error, also in a type that is
/// never stored. Write the plain name, or add a version to the field. `Self`
/// works in a type that derives only `WireSchema`; a type with
/// `#[derive(Cacheable)]` cannot use `Self` in a field type.
///
/// A version on a field is also needed when its type names the struct or enum it
/// belongs to as an argument of a type with a trait bound, such as
/// `parent: Id<User>` in `User` with `struct Id<T: Entity>`, or in a projection
/// such as `<User as Entity>::K`. The derive puts a stand-in where
/// the type names itself, and the stand-in implements none of your traits. This
/// applies to types that are never stored too. The compiler reports it as "the
/// trait bound `sassi::wire::Itself<...>: Entity` is not satisfied".
///
/// ```
/// use sassi::Cacheable;
///
/// trait Entity {
///     type K;
/// }
///
/// struct Id<T: Entity>(T::K);
///
/// #[derive(Cacheable)]
/// struct User {
///     id: u64,
///     #[wire_schema(version = "1")]
///     parent: Option<Id<User>>,
///     #[wire_schema(version = "1")]
///     previous: Option<<User as Entity>::K>,
/// }
///
/// impl Entity for User {
///     type K = u64;
/// }
/// # fn main() {}
/// ```
#[diagnostic::on_unimplemented(
    message = "a change of how `{Self}` is stored would go unnoticed: it has no `WireSchema`",
    label = "needs `WireSchema`, or a version on the field",
    note = "derive it for a type of your own: `#[derive(sassi::wire::WireSchema)]`",
    note = "for a type of another crate add `#[wire_schema(version = \"1\")]` to the field, and change the version when that type stores something else"
)]
pub trait WireSchema {
    /// Fingerprint of the serialized form and its meaning. Build it with
    /// [`schema`].
    const SCHEMA: u64;
}

/// Compose a schema from a name and the schemas of the parts, in order.
///
/// For a hand-written [`WireSchema`]. Name the type, and change the name when
/// the stored form changes in a way the parts do not show:
///
/// ```
/// use sassi::wire::{WireSchema, schema};
///
/// struct Tagged<T> { value: T }
///
/// impl<T: WireSchema> WireSchema for Tagged<T> {
///     const SCHEMA: u64 = schema("Tagged 1", &[T::SCHEMA]);
/// }
/// assert_ne!(Tagged::<u8>::SCHEMA, Tagged::<u16>::SCHEMA);
/// ```
#[must_use]
pub const fn schema(name: &str, parts: &[u64]) -> u64 {
    /// 64-bit FNV-1a.
    const fn add(hash: u64, byte: u8) -> u64 {
        (hash ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3)
    }
    let mut hash = 0xcbf2_9ce4_8422_2325;
    let name = name.as_bytes();
    let mut at = 0;
    while at < name.len() {
        hash = add(hash, name[at]);
        at += 1;
    }
    // Occurs in no UTF-8 text, and ends the name.
    hash = add(hash, 0xff);
    at = 0;
    while at < parts.len() * 8 {
        hash = add(hash, parts[at / 8].to_le_bytes()[at % 8]);
        at += 1;
    }
    hash
}

/// Stands for the type being described where it contains itself. `NAME` is the
/// schema of the type's name alone.
#[doc(hidden)]
#[derive(Clone)]
pub struct Itself<const NAME: u64>;

impl<const NAME: u64> WireSchema for Itself<NAME> {
    const SCHEMA: u64 = schema("itself", &[NAME]);
}

macro_rules! leaf {
    ($($(#[$attr:meta])* $ty:ty => $name:literal),* $(,)?) => {$(
        $(#[$attr])*
        impl WireSchema for $ty {
            const SCHEMA: u64 = schema($name, &[]);
        }
    )*};
}

leaf! {
    () => "unit",
    bool => "bool",
    char => "char",
    str => "str",
    String => "str",
    i8 => "i8",
    i16 => "i16",
    i32 => "i32",
    i64 => "i64",
    i128 => "i128",
    isize => "isize",
    u8 => "u8",
    u16 => "u16",
    u32 => "u32",
    u64 => "u64",
    u128 => "u128",
    usize => "usize",
    f32 => "f32",
    f64 => "f64",
    std::num::NonZeroI8 => "nonzero i8",
    std::num::NonZeroI16 => "nonzero i16",
    std::num::NonZeroI32 => "nonzero i32",
    std::num::NonZeroI64 => "nonzero i64",
    std::num::NonZeroI128 => "nonzero i128",
    std::num::NonZeroIsize => "nonzero isize",
    std::num::NonZeroU8 => "nonzero u8",
    std::num::NonZeroU16 => "nonzero u16",
    std::num::NonZeroU32 => "nonzero u32",
    std::num::NonZeroU64 => "nonzero u64",
    std::num::NonZeroU128 => "nonzero u128",
    std::num::NonZeroUsize => "nonzero usize",
    std::time::Duration => "duration",
    std::time::SystemTime => "system time",
    std::net::IpAddr => "ip",
    std::net::Ipv4Addr => "ipv4",
    std::net::Ipv6Addr => "ipv6",
    std::net::SocketAddr => "socket",
    std::net::SocketAddrV4 => "socket v4",
    std::net::SocketAddrV6 => "socket v6",
    std::ffi::CStr => "c string",
    std::ffi::CString => "c string",
    std::ffi::OsStr => "os string",
    std::ffi::OsString => "os string",
    std::path::Path => "path",
    std::path::PathBuf => "path",
    crate::JFiniteF64 => "sassi::JFiniteF64",
    crate::JObject => "sassi::JObject",
    crate::JSahibON => "sassi::JSahibON",
    #[cfg(feature = "watermark-time")]
    time::Date => "time::Date",
    #[cfg(feature = "watermark-time")]
    time::Duration => "time::Duration",
    #[cfg(feature = "watermark-time")]
    time::Month => "time::Month",
    #[cfg(feature = "watermark-time")]
    time::OffsetDateTime => "time::OffsetDateTime",
    #[cfg(feature = "watermark-time")]
    time::PrimitiveDateTime => "time::PrimitiveDateTime",
    #[cfg(feature = "watermark-time")]
    time::Time => "time::Time",
    #[cfg(feature = "watermark-time")]
    time::UtcOffset => "time::UtcOffset",
    #[cfg(feature = "watermark-time")]
    time::Weekday => "time::Weekday",
    #[cfg(feature = "watermark-chrono")]
    chrono::DateTime<chrono::FixedOffset> => "chrono::DateTime<FixedOffset>",
    #[cfg(feature = "watermark-chrono")]
    chrono::DateTime<chrono::Utc> => "chrono::DateTime<Utc>",
    #[cfg(feature = "watermark-chrono")]
    chrono::NaiveDate => "chrono::NaiveDate",
    #[cfg(feature = "watermark-chrono")]
    chrono::NaiveDateTime => "chrono::NaiveDateTime",
    #[cfg(feature = "watermark-chrono")]
    chrono::NaiveTime => "chrono::NaiveTime",
}

/// Containers of one type. The same name for two of them says that either reads
/// what the other wrote, with the same meaning.
macro_rules! container {
    ($($ty:ty => $name:literal),* $(,)?) => {$(
        impl<T: WireSchema> WireSchema for $ty {
            const SCHEMA: u64 = schema($name, &[T::SCHEMA]);
        }
    )*};
}

container! {
    Option<T> => "option",
    [T] => "seq",
    Vec<T> => "seq",
    VecDeque<T> => "seq",
    LinkedList<T> => "seq",
    BTreeSet<T> => "set",
    BinaryHeap<T> => "heap",
    PhantomData<T> => "phantom",
    std::cmp::Reverse<T> => "reverse",
    std::num::Wrapping<T> => "wrapping",
    std::num::Saturating<T> => "saturating",
    std::ops::Bound<T> => "bound",
    std::ops::Range<T> => "range",
    std::ops::RangeFrom<T> => "range from",
    std::ops::RangeInclusive<T> => "range inclusive",
    std::ops::RangeTo<T> => "range to",
}

impl<T: WireSchema, S> WireSchema for HashSet<T, S> {
    const SCHEMA: u64 = schema("set", &[T::SCHEMA]);
}

impl<K: WireSchema, V: WireSchema> WireSchema for BTreeMap<K, V> {
    const SCHEMA: u64 = schema("map", &[K::SCHEMA, V::SCHEMA]);
}

impl<K: WireSchema, V: WireSchema, S> WireSchema for HashMap<K, V, S> {
    const SCHEMA: u64 = schema("map", &[K::SCHEMA, V::SCHEMA]);
}

impl<T: WireSchema, E: WireSchema> WireSchema for Result<T, E> {
    const SCHEMA: u64 = schema("result", &[T::SCHEMA, E::SCHEMA]);
}

impl<T: WireSchema, const N: usize> WireSchema for [T; N] {
    const SCHEMA: u64 = schema("array", &[N as u64, T::SCHEMA]);
}

/// Pointers and cells are stored as what they hold.
macro_rules! pointer {
    ($($ty:ty),*) => {$(
        impl<T: WireSchema + ?Sized> WireSchema for $ty {
            const SCHEMA: u64 = T::SCHEMA;
        }
    )*};
}

pointer!(
    Box<T>,
    Rc<T>,
    Arc<T>,
    Cell<T>,
    RefCell<T>,
    Mutex<T>,
    RwLock<T>
);

macro_rules! atomic {
    ($($width:literal: $($ty:ident => $inner:ty),*;)*) => {$($(
        #[cfg(target_has_atomic = $width)]
        impl WireSchema for atomic::$ty {
            const SCHEMA: u64 = <$inner as WireSchema>::SCHEMA;
        }
    )*)*};
}

atomic! {
    "8": AtomicBool => bool, AtomicI8 => i8, AtomicU8 => u8;
    "16": AtomicI16 => i16, AtomicU16 => u16;
    "32": AtomicI32 => i32, AtomicU32 => u32;
    "64": AtomicI64 => i64, AtomicU64 => u64;
    "ptr": AtomicIsize => isize, AtomicUsize => usize;
}

impl<T: WireSchema + ToOwned + ?Sized> WireSchema for Cow<'_, T> {
    const SCHEMA: u64 = T::SCHEMA;
}

macro_rules! tuple {
    ($($($name:ident)+;)*) => {$(
        impl<$($name: WireSchema),+> WireSchema for ($($name,)+) {
            const SCHEMA: u64 = schema("tuple", &[$($name::SCHEMA),+]);
        }
    )*};
}

tuple! {
    A; A B; A B C; A B C D; A B C D E; A B C D E F; A B C D E F G; A B C D E F G H;
    A B C D E F G H I; A B C D E F G H I J; A B C D E F G H I J K; A B C D E F G H I J K L;
    A B C D E F G H I J K L M; A B C D E F G H I J K L M N; A B C D E F G H I J K L M N O;
    A B C D E F G H I J K L M N O P;
}
