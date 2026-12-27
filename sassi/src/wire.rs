//! Binary wire container for L2 cache backends and other byte-shaped
//! transfers.
//!
//! Sassi values cross runtime, process, and storage boundaries inside a
//! fixed binary header followed by a postcard-encoded body. The header
//! carries a magic prefix, a little-endian wire major, a kind byte, a
//! flags byte, the cached type name from [`Cacheable::cache_type_name`] and,
//! for a type that sets [`WireForm::SCHEMA`], a schema fingerprint: `#` and
//! sixteen hexadecimal digits, counted in the length of the name. Readers
//! validate the header before decoding the body and reject another wire major,
//! kind, type name or schema fingerprint. The check goes no further than the
//! header: a fingerprint covers only what [`WireForm::SCHEMA`] describes, and a
//! change it does not see can still be read as other values. For a derived type
//! it is composed from the [`WireSchema`] of every field.
//!
//! Wire majors are independent of the crate's semver. The current major
//! is exposed as [`WIRE_FORMAT_MAJOR`].
//!
//! The final commit where the beta.1 JSON value envelope was live is
//! `92b77510cb80d98fd749020df3d18571200a315f`
//! (`git show 92b77510cb80d98fd749020df3d18571200a315f:sassi/src/wire.rs`).
//!
//! [`Cacheable::cache_type_name`]: crate::Cacheable::cache_type_name

use crate::cacheable::Cacheable;
use crate::error::WireFormatError;
use serde::{Deserializer, Serialize, Serializer, de::DeserializeOwned};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

mod complete;
mod schema;
use complete::{Complete, Omitted};
pub use sassi_macros::WireSchema;
#[doc(hidden)]
pub use schema::Itself;
pub use schema::{WireSchema, schema};

/// Current Sassi binary wire-format major version.
pub const WIRE_FORMAT_MAJOR: u16 = 1;

const MAGIC: &[u8; 8] = b"SASSI\0W\0";
pub(crate) const KIND_VALUE: u8 = 0x01;
pub(crate) const KIND_FILE_ENTRY: u8 = 0x02;
pub(crate) const KIND_PUNNU_ENTRIES: u8 = 0x03;
pub(crate) const KIND_PUNNU_ENTRIES_WITH_HINTS: u8 = 0x04;
/// First kind byte that the current implementation does not understand.
/// Anything `>=` this value is rejected as an unsupported wire kind so
/// future kinds cannot be silently misread.
const FIRST_RESERVED_KIND: u8 = 0x05;
const HEADER_FIXED_LEN: usize = 14;
/// Room reserved for a body, so that a small one does not grow the buffer.
const BODY_CAPACITY: usize = 128;

/// Separates a cached type's name from its schema fingerprint in the header.
const SCHEMA_SEPARATOR: u8 = b'#';
/// `#` and sixteen lowercase hexadecimal digits.
const SCHEMA_TAG_LEN: usize = 17;

/// How a cached type is written to, and read from, the postcard body.
///
/// Everything that produces or reads wire bytes requires it: [`to_vec`],
/// [`from_slice`], the L2 backends and the `Punnu` snapshots. Keeping a type
/// in L1 does not.
///
/// `#[derive(Cacheable)]` implements it for a type that also derives serde's
/// `Serialize` and `Deserialize`, unless a serde attribute would make the body
/// unreadable or lose a value. Postcard writes values by position, without
/// names, so `skip`, `skip_serializing_if`, `flatten` and one-sided
/// conversions are refused where the type reaches the wire, with an error that
/// names the field. The type of every field must implement [`WireSchema`], which
/// has a derive with the same rules, or have a version on the field.
///
/// For a hand-written [`Cacheable`], implement it with an empty body:
///
/// ```
/// use sassi::{Cacheable, wire::{WireForm, from_slice, to_vec}};
///
/// #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
/// struct User { id: u64, name: String }
///
/// impl Cacheable for User {
///     type Id = u64;
///     type Fields = ();
///     fn id(&self) -> u64 { self.id }
///     fn fields() {}
/// }
/// impl WireForm for User {}
///
/// let user = User { id: 1, name: "Ann".into() };
/// assert_eq!(from_slice::<User>(&to_vec(&user)?)?, user);
/// # Ok::<(), sassi::WireFormatError>(())
/// ```
///
/// The provided methods write the type as serde does. Override both together
/// when the stored form must differ from the serde form, for example because
/// the serde form serves JSON. The two must be inverses, and the reader sees a
/// format that does not describe itself, so `deserialize_any` fails.
pub trait WireForm: Cacheable + Serialize + DeserializeOwned {
    /// Fingerprint of the stored fields, their order and their types.
    ///
    /// When set, the header carries it after the type name and a reader with a
    /// different one rejects the entry instead of reading its positions as
    /// other fields. The derive composes it from the names of the fields and
    /// the [`WireSchema`] of their types.
    ///
    /// A type whose impl keeps the provided `None` has no protection: give it a
    /// new `type_name` whenever its fields change. To have it checked, derive
    /// [`WireSchema`] for the type and write
    /// `const SCHEMA: Option<u64> = Some(<Self as WireSchema>::SCHEMA);`.
    const SCHEMA: Option<u64> = None;

    /// Write the body.
    ///
    /// # Errors
    ///
    /// Returns the serializer's error.
    fn serialize_wire<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.serialize(serializer)
    }

    /// Read the body [`serialize_wire`](Self::serialize_wire) wrote.
    ///
    /// # Errors
    ///
    /// Returns the deserializer's error, or one for bytes that are not a valid
    /// value.
    #[inline]
    fn deserialize_wire<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::deserialize(deserializer)
    }
}

struct WireOut<'a, T> {
    payload: &'a T,
    omitted: &'a Cell<Option<Omitted>>,
}

impl<T: WireForm> Serialize for WireOut<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.payload
            .serialize_wire(Complete::new(serializer, self.omitted))
    }
}

/// The header text for a schema fingerprint.
const fn schema_tag(schema: u64) -> [u8; SCHEMA_TAG_LEN] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut tag = [SCHEMA_SEPARATOR; SCHEMA_TAG_LEN];
    let mut at = 1;
    while at < SCHEMA_TAG_LEN {
        tag[at] = HEX[((schema >> (4 * (SCHEMA_TAG_LEN - 1 - at))) & 0xf) as usize];
        at += 1;
    }
    tag
}

const fn schema_suffix<T: WireForm>() -> Option<[u8; SCHEMA_TAG_LEN]> {
    match T::SCHEMA {
        Some(schema) => Some(schema_tag(schema)),
        None => None,
    }
}

fn header_suffix<T: WireForm>() -> &'static [u8] {
    const { &schema_suffix::<T>() }
        .as_ref()
        .map_or(&[], |tag| tag.as_slice())
}

/// Conservative marker for component types accepted in Sassi's postcard wire.
///
/// This trait is an allowlist, not a proof about serde internals. Sassi
/// implements it for known postcard-friendly standard types and Sassi-owned
/// portable values. Application crates may add manual impls for audited
/// newtypes, but that manual impl is an assertion by the application.
pub trait SassiWire: Serialize + DeserializeOwned + Send + Sync + 'static {}

/// Marker for complete [`Cacheable`] entry types that opt into the strict wire
/// portability guard.
///
/// `WirePortable` keeps the existing Sassi wire bytes unchanged; it only
/// tightens compile-time admissibility for callers that choose
/// [`to_vec_portable`] and [`from_slice_portable`].
pub trait WirePortable: WireForm + Send + Sync + 'static
where
    <Self as Cacheable>::Id: SassiWire,
{
}

macro_rules! impl_sassi_wire_for_scalars {
    ($($ty:ty),* $(,)?) => {
        $(
            impl SassiWire for $ty {}
        )*
    };
}

impl_sassi_wire_for_scalars!(
    (),
    bool,
    char,
    i8,
    i16,
    i32,
    i64,
    i128,
    u8,
    u16,
    u32,
    u64,
    u128,
    f32,
    f64,
    String,
    crate::JFiniteF64,
    crate::JObject,
    crate::JSahibON,
);

impl<T> SassiWire for Option<T> where T: SassiWire {}

impl<T, E> SassiWire for Result<T, E>
where
    T: SassiWire,
    E: SassiWire,
{
}

impl<T> SassiWire for Vec<T> where T: SassiWire {}

impl<T> SassiWire for Box<T> where T: SassiWire {}

macro_rules! impl_sassi_wire_for_array {
    ($($len:expr),* $(,)?) => {
        $(
            impl<T> SassiWire for [T; $len] where T: SassiWire {}
        )*
    };
}

impl_sassi_wire_for_array!(
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31, 32,
);

impl<K, V> SassiWire for BTreeMap<K, V>
where
    K: SassiWire + Ord,
    V: SassiWire,
{
}

impl<T> SassiWire for BTreeSet<T> where T: SassiWire + Ord {}

macro_rules! impl_sassi_wire_for_tuple {
    ($($name:ident),+ $(,)?) => {
        impl<$($name),+> SassiWire for ($($name,)+)
        where
            $($name: SassiWire,)+
        {
        }
    };
}

impl_sassi_wire_for_tuple!(A);
impl_sassi_wire_for_tuple!(A, B);
impl_sassi_wire_for_tuple!(A, B, C);
impl_sassi_wire_for_tuple!(A, B, C, D);
impl_sassi_wire_for_tuple!(A, B, C, D, E);
impl_sassi_wire_for_tuple!(A, B, C, D, E, F);
impl_sassi_wire_for_tuple!(A, B, C, D, E, F, G);
impl_sassi_wire_for_tuple!(A, B, C, D, E, F, G, H);
impl_sassi_wire_for_tuple!(A, B, C, D, E, F, G, H, I);
impl_sassi_wire_for_tuple!(A, B, C, D, E, F, G, H, I, J);
impl_sassi_wire_for_tuple!(A, B, C, D, E, F, G, H, I, J, K);
impl_sassi_wire_for_tuple!(A, B, C, D, E, F, G, H, I, J, K, L);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WireKind {
    Value,
    FileEntry,
    PunnuEntries,
    PunnuEntriesWithHints,
}

impl WireKind {
    pub(crate) fn as_u8(self) -> u8 {
        match self {
            Self::Value => KIND_VALUE,
            Self::FileEntry => KIND_FILE_ENTRY,
            Self::PunnuEntries => KIND_PUNNU_ENTRIES,
            Self::PunnuEntriesWithHints => KIND_PUNNU_ENTRIES_WITH_HINTS,
        }
    }
}

pub(crate) fn encode_header<T: WireForm>(
    kind: WireKind,
    out: &mut Vec<u8>,
) -> Result<(), WireFormatError> {
    let type_name = T::cache_type_name().as_bytes();
    let schema = header_suffix::<T>();
    let len: u16 = (type_name.len() + schema.len()).try_into().map_err(|_| {
        WireFormatError::MalformedHeader("cache type name exceeds u16 length".into())
    })?;

    out.reserve(HEADER_FIXED_LEN + usize::from(len) + BODY_CAPACITY);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&WIRE_FORMAT_MAJOR.to_le_bytes());
    out.push(kind.as_u8());
    out.push(0);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(type_name);
    out.extend_from_slice(schema);
    Ok(())
}

#[inline]
pub(crate) fn decode_header<T: WireForm>(
    bytes: &[u8],
    expected: WireKind,
) -> Result<&[u8], WireFormatError> {
    // Beta.1 wrote JSON envelopes that always started with `{`. Surface
    // those as a wire-major mismatch rather than `InvalidMagic` so the
    // upgrade story stays focused on "the major changed."
    if bytes.first() == Some(&b'{') {
        return Err(WireFormatError::VersionMismatch {
            got: 0,
            expected: WIRE_FORMAT_MAJOR,
        });
    }
    if bytes.len() < HEADER_FIXED_LEN {
        return Err(WireFormatError::MalformedHeader("header too short".into()));
    }
    if &bytes[..8] != MAGIC {
        return Err(WireFormatError::InvalidMagic);
    }

    let major = u16::from_le_bytes([bytes[8], bytes[9]]);
    if major != WIRE_FORMAT_MAJOR {
        return Err(WireFormatError::VersionMismatch {
            got: major,
            expected: WIRE_FORMAT_MAJOR,
        });
    }

    let kind = bytes[10];
    // The current implementation understands `Value`, `FileEntry`,
    // `PunnuEntries`, and `PunnuEntriesWithHints`. Anything at or above
    // [`FIRST_RESERVED_KIND`] is future-only and must be rejected so a
    // forward kind cannot be silently misread as one of the supported
    // shapes. Reading still pre-checks the kind byte before any
    // type-name or body decode work.
    if kind >= FIRST_RESERVED_KIND {
        return Err(WireFormatError::UnsupportedKind { kind });
    }
    if kind != expected.as_u8() {
        return Err(WireFormatError::KindMismatch {
            got: kind,
            expected: expected.as_u8(),
        });
    }

    let flags = bytes[11];
    if flags != 0 {
        return Err(WireFormatError::UnsupportedFlags { flags });
    }

    let name_len = u16::from_le_bytes([bytes[12], bytes[13]]) as usize;
    let name_start = HEADER_FIXED_LEN;
    let name_end = name_start + name_len;
    if bytes.len() < name_end {
        return Err(WireFormatError::MalformedHeader(
            "type name extends past input".into(),
        ));
    }
    let got = &bytes[name_start..name_end];
    let expected = T::cache_type_name();
    if got.strip_prefix(expected.as_bytes()) != Some(header_suffix::<T>()) {
        return Err(name_mismatch::<T>(got, expected));
    }

    Ok(&bytes[name_end..])
}

#[cold]
fn name_mismatch<T: WireForm>(got: &[u8], expected: &'static str) -> WireFormatError {
    let got = match std::str::from_utf8(got) {
        Ok(got) => got,
        Err(err) => return WireFormatError::MalformedHeader(err.to_string()),
    };
    let schema = got.strip_prefix(expected).and_then(|rest| {
        match rest.strip_prefix(char::from(SCHEMA_SEPARATOR)) {
            None => rest.is_empty().then_some(None),
            Some(hex) if hex.len() == SCHEMA_TAG_LEN - 1 => {
                u64::from_str_radix(hex, 16).ok().map(Some)
            }
            Some(_) => None,
        }
    });
    match schema {
        Some(got) => WireFormatError::SchemaMismatch {
            type_name: expected,
            got,
            expected: T::SCHEMA,
        },
        None => WireFormatError::TypeNameMismatch {
            got: got.to_owned(),
            expected,
        },
    }
}

/// Read one value from the front of `body`; returns it with the rest.
#[inline]
pub(crate) fn take_value<T: WireForm>(body: &[u8]) -> Result<(T, &[u8]), WireFormatError> {
    // No `Deserialize` wrapper for `postcard::take_from_bytes`, and `#[inline]`
    // on every step of a read: with several codegen units, as in Cargo's
    // default release profile, the calls cost more than reading a small row.
    let mut deserializer = postcard::Deserializer::from_bytes(body);
    T::deserialize_wire(&mut deserializer)
        .and_then(|value| Ok((value, deserializer.finalize()?)))
        .map_err(|err| WireFormatError::Codec(err.to_string()))
}

#[inline]
pub(crate) fn decode_value_exact<T: WireForm>(body: &[u8]) -> Result<T, WireFormatError> {
    let (value, trailing) = take_value(body)?;
    if !trailing.is_empty() {
        return Err(WireFormatError::Codec(
            "trailing bytes after postcard body".into(),
        ));
    }
    Ok(value)
}

/// Serialize a cacheable payload into Sassi's binary value wire container.
///
/// The output starts with a fixed binary header (magic, wire major,
/// kind byte, flags, and `T::cache_type_name()`) followed by a
/// postcard-encoded body. Readers can validate the header before
/// decoding the body, so payloads that name a different cached type
/// or use an incompatible wire major are rejected without touching the
/// body bytes.
///
/// # Errors
///
/// Returns [`WireFormatError::MalformedHeader`] if `T::cache_type_name()`
/// exceeds the header's `u16` length budget, or
/// [`WireFormatError::Codec`] if postcard fails to encode the payload.
pub fn to_vec<T>(payload: &T) -> Result<Vec<u8>, WireFormatError>
where
    T: WireForm,
{
    let mut out = Vec::new();
    encode_header::<T>(WireKind::Value, &mut out)?;
    append_value(payload, &mut out)?;
    Ok(out)
}

/// Append one value's body. On an error `out` is left empty.
pub(crate) fn append_value<T: WireForm>(
    payload: &T,
    out: &mut Vec<u8>,
) -> Result<(), WireFormatError> {
    let omitted = Cell::new(None);
    *out = postcard::to_extend(
        &WireOut {
            payload,
            omitted: &omitted,
        },
        std::mem::take(out),
    )
    .map_err(|err| {
        WireFormatError::Codec(match omitted.get() {
            Some(Omitted { type_name, field }) => format!(
                "field `{field}` of `{type_name}` was left out, and the wire has no place for a \
                 missing field; remove its `serde(skip_serializing_if)`"
            ),
            None => err.to_string(),
        })
    })?;
    Ok(())
}

/// Deserialize a cacheable payload from Sassi's binary value wire container.
///
/// Validates the header before decoding the body. The header guards
/// against version drift, kind confusion (e.g., decoding a file-entry
/// body as a value), corrupt flag bits, and type-name mismatch. After
/// the header passes, the body is decoded with postcard and any trailing
/// bytes after the payload are rejected as a codec error.
///
/// # Errors
///
/// - [`WireFormatError::VersionMismatch`] when the wire major differs
///   from [`WIRE_FORMAT_MAJOR`] (including beta.1 JSON bytes, which
///   start with `{` and are reported as version `0`).
/// - [`WireFormatError::InvalidMagic`] when the leading magic bytes do
///   not match Sassi's prefix.
/// - [`WireFormatError::KindMismatch`] /
///   [`WireFormatError::UnsupportedKind`] when the kind byte is not the
///   expected value-wire kind.
/// - [`WireFormatError::UnsupportedFlags`] when the header flags are
///   non-zero.
/// - [`WireFormatError::TypeNameMismatch`] when the header names a
///   different cached type than `T::cache_type_name()`.
/// - [`WireFormatError::SchemaMismatch`] when the entry was written by
///   another version of the type than [`WireForm::SCHEMA`] describes.
/// - [`WireFormatError::MalformedHeader`] when the header or
///   variable type-name segment is truncated or non-UTF-8.
/// - [`WireFormatError::Codec`] when postcard fails to decode the body
///   or trailing bytes are present after the payload.
#[inline]
pub fn from_slice<T>(bytes: &[u8]) -> Result<T, WireFormatError>
where
    T: WireForm,
{
    let body = decode_header::<T>(bytes, WireKind::Value)?;
    decode_value_exact(body)
}

/// Serialize a wire-portable cacheable payload with the existing Sassi wire.
///
/// This is byte-identical to [`to_vec`]; the only difference is the stricter
/// [`WirePortable`] bound, which transitively requires
/// `<T as Cacheable>::Id: SassiWire` (and, via the
/// `#[cacheable(wire_portable)]` derive, that every named field type also
/// implements [`SassiWire`]).
pub fn to_vec_portable<T>(payload: &T) -> Result<Vec<u8>, WireFormatError>
where
    T: WirePortable,
    <T as Cacheable>::Id: SassiWire,
{
    to_vec(payload)
}

/// Deserialize a wire-portable cacheable payload with the existing Sassi wire.
///
/// This validates and decodes bytes exactly like [`from_slice`]; the only
/// difference is the stricter [`WirePortable`] bound.
pub fn from_slice_portable<T>(bytes: &[u8]) -> Result<T, WireFormatError>
where
    T: WirePortable,
    <T as Cacheable>::Id: SassiWire,
{
    from_slice(bytes)
}

/// Encode a Punnu entries snapshot body.
///
/// The body shape is `<little-endian u32 count> <count × postcard(T)>`
/// after the shared binary header. Borrowed `&T` values keep the
/// caller-owned `Arc<T>` snapshot alive during serialization without
/// requiring `T: Clone`.
pub(crate) fn encode_punnu_entries<T>(entries: &[&T]) -> Result<Vec<u8>, WireFormatError>
where
    T: WireForm,
{
    let mut out = Vec::new();
    encode_header::<T>(WireKind::PunnuEntries, &mut out)?;
    let count = u32::try_from(entries.len())
        .map_err(|_| WireFormatError::Codec("too many punnu entries".into()))?;
    out.extend_from_slice(&count.to_le_bytes());
    for entry in entries {
        append_value(*entry, &mut out)?;
    }
    Ok(out)
}

/// Decode the entries-snapshot header and entry-count prefix without
/// touching the per-entry postcard bytes.
///
/// Returns the decoded entry count and the slice positioned at the
/// first per-entry postcard payload. Splitting the count from the
/// per-entry decode lets callers reject oversized snapshots before
/// allocating or deserializing every entry.
pub(crate) fn decode_punnu_entries_len<T>(bytes: &[u8]) -> Result<(usize, &[u8]), WireFormatError>
where
    T: WireForm,
{
    let body = decode_header::<T>(bytes, WireKind::PunnuEntries)?;
    if body.len() < 4 {
        return Err(WireFormatError::MalformedHeader(
            "punnu entries body missing count".into(),
        ));
    }
    let count = u32::from_le_bytes(body[..4].try_into().expect("slice length checked")) as usize;
    Ok((count, &body[4..]))
}

/// Decode `count` postcard-encoded entries from a snapshot body slice.
///
/// `count` is decoded from the wire format and is treated as untrusted
/// even after the caller's `count <= lru_size` rejection: a consumer
/// may legitimately configure a very large `lru_size`, and a malformed
/// or hostile snapshot can declare a count near that bound while
/// providing little or no body. To prevent a process-level abort or
/// capacity-overflow panic on the speculative allocation, this function
/// uses [`Vec::try_reserve_exact`] so allocator failure becomes a
/// recoverable [`WireFormatError::Codec`] rather than a panic.
///
/// Trailing bytes after the final entry are rejected as a codec error
/// so a body that promises N entries but contains stray bytes cannot
/// be silently accepted.
pub(crate) fn decode_punnu_entries_body<T>(
    mut body: &[u8],
    count: usize,
) -> Result<Vec<T>, WireFormatError>
where
    T: WireForm,
{
    let mut entries: Vec<T> = Vec::new();
    entries.try_reserve_exact(count).map_err(|err| {
        WireFormatError::Codec(format!(
            "could not reserve capacity for {count} punnu entries: {err}"
        ))
    })?;
    for _ in 0..count {
        let (entry, rest) = take_value(body)?;
        entries.push(entry);
        body = rest;
    }
    if !body.is_empty() {
        return Err(WireFormatError::Codec(
            "trailing bytes after punnu entries body".into(),
        ));
    }
    Ok(entries)
}

/// Peek at the kind byte of a Sassi wire container without validating
/// the type name or decoding the body.
///
/// The header is still validated for magic and wire-major before the
/// kind byte is returned, so callers cannot accidentally treat a
/// non-Sassi byte stream or a future major as a known kind. The
/// returned byte is the raw kind discriminator; map it to a
/// [`WireKind`] internally if dispatching.
///
/// Used by the snapshot/restore wrapper to dispatch between
/// entries-only and internal-state restore paths from one byte stream.
pub(crate) fn peek_kind(bytes: &[u8]) -> Result<u8, WireFormatError> {
    if bytes.first() == Some(&b'{') {
        return Err(WireFormatError::VersionMismatch {
            got: 0,
            expected: WIRE_FORMAT_MAJOR,
        });
    }
    if bytes.len() < HEADER_FIXED_LEN {
        return Err(WireFormatError::MalformedHeader("header too short".into()));
    }
    if &bytes[..8] != MAGIC {
        return Err(WireFormatError::InvalidMagic);
    }
    let major = u16::from_le_bytes([bytes[8], bytes[9]]);
    if major != WIRE_FORMAT_MAJOR {
        return Err(WireFormatError::VersionMismatch {
            got: major,
            expected: WIRE_FORMAT_MAJOR,
        });
    }
    let kind = bytes[10];
    if kind >= FIRST_RESERVED_KIND {
        return Err(WireFormatError::UnsupportedKind { kind });
    }
    Ok(kind)
}

/// Decode the with-hints snapshot header and return the body slice.
///
/// Validates the shared header fields (magic, wire major, kind, flags,
/// type name) for the [`WireKind::PunnuEntriesWithHints`] kind byte.
/// The body shape (envelope version, entry count, hint payload) is the
/// internal-state contract owned by [`crate::punnu`] and decoded there.
pub(crate) fn decode_punnu_entries_with_hints<T>(bytes: &[u8]) -> Result<&[u8], WireFormatError>
where
    T: WireForm,
{
    decode_header::<T>(bytes, WireKind::PunnuEntriesWithHints)
}

/// Encode the shared binary header for a with-hints snapshot.
///
/// Appends only the header segment to `out`. Callers append their own
/// internal-state body (entry count, per-entry hint payload, etc.) after
/// this prefix.
pub(crate) fn encode_punnu_entries_with_hints_header<T>(
    out: &mut Vec<u8>,
) -> Result<(), WireFormatError>
where
    T: WireForm,
{
    encode_header::<T>(WireKind::PunnuEntriesWithHints, out)
}
