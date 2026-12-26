//! A serializer that refuses a field left out of a struct.
//!
//! `serde(skip_serializing_if)` reports a missing field to the serializer, and
//! postcard ignores the report: the reader then takes the next field's bytes in
//! its place. The derive refuses the attribute on a cached type itself; this
//! catches it in the types nested in it, for named fields. For a tuple struct or
//! tuple variant serde reports nothing, and it goes unnoticed. The bytes written are postcard's own.

use serde::ser::{
    Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant, SerializeTuple,
    SerializeTupleStruct, SerializeTupleVariant, Serializer,
};
use std::cell::Cell;
use std::fmt::Display;

/// A field that was left out. Postcard's errors carry no text, so it is
/// reported next to them.
#[derive(Clone, Copy)]
pub(super) struct Omitted {
    pub(super) type_name: &'static str,
    pub(super) field: &'static str,
}

type Report<'a> = &'a Cell<Option<Omitted>>;

/// Wraps a serializer, or the state of an open sequence, map or struct.
pub(super) struct Complete<'a, S> {
    inner: S,
    /// The type being written, for structs and struct variants.
    type_name: &'static str,
    report: Report<'a>,
}

/// A nested value, to be written through [`Complete`] again.
struct Nested<'a, T: ?Sized>(&'a T, Report<'a>);

impl<T: Serialize + ?Sized> Serialize for Nested<'_, T> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(Complete::new(serializer, self.1))
    }
}

impl<'a, S> Complete<'a, S> {
    #[inline]
    pub(super) fn new(inner: S, report: Report<'a>) -> Self {
        Self {
            inner,
            type_name: "",
            report,
        }
    }

    #[inline]
    fn open<C>(
        self,
        type_name: &'static str,
        open: impl FnOnce(S) -> Result<C, S::Error>,
    ) -> Result<Complete<'a, C>, S::Error>
    where
        S: Serializer,
    {
        Ok(Complete {
            inner: open(self.inner)?,
            type_name,
            report: self.report,
        })
    }

    #[cold]
    fn omitted<E: serde::ser::Error>(&self, field: &'static str) -> E {
        self.report.set(Some(Omitted {
            type_name: self.type_name,
            field,
        }));
        E::custom("a field was left out")
    }
}

/// Methods that pass one plain value on.
macro_rules! forward {
    ($($method:ident($ty:ty);)*) => {$(
        #[inline]
        fn $method(self, value: $ty) -> Result<S::Ok, S::Error> {
            self.inner.$method(value)
        }
    )*};
}

impl<'a, S: Serializer> Serializer for Complete<'a, S> {
    type Ok = S::Ok;
    type Error = S::Error;
    type SerializeSeq = Complete<'a, S::SerializeSeq>;
    type SerializeTuple = Complete<'a, S::SerializeTuple>;
    type SerializeTupleStruct = Complete<'a, S::SerializeTupleStruct>;
    type SerializeTupleVariant = Complete<'a, S::SerializeTupleVariant>;
    type SerializeMap = Complete<'a, S::SerializeMap>;
    type SerializeStruct = Complete<'a, S::SerializeStruct>;
    type SerializeStructVariant = Complete<'a, S::SerializeStructVariant>;

    #[inline]
    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }

    forward! {
        serialize_bool(bool);
        serialize_i8(i8);
        serialize_i16(i16);
        serialize_i32(i32);
        serialize_i64(i64);
        serialize_i128(i128);
        serialize_u8(u8);
        serialize_u16(u16);
        serialize_u32(u32);
        serialize_u64(u64);
        serialize_u128(u128);
        serialize_f32(f32);
        serialize_f64(f64);
        serialize_char(char);
        serialize_str(&str);
        serialize_bytes(&[u8]);
    }

    #[inline]
    fn serialize_none(self) -> Result<S::Ok, S::Error> {
        self.inner.serialize_none()
    }

    #[inline]
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<S::Ok, S::Error> {
        self.inner.serialize_some(&Nested(value, self.report))
    }

    #[inline]
    fn serialize_unit(self) -> Result<S::Ok, S::Error> {
        self.inner.serialize_unit()
    }

    #[inline]
    fn serialize_unit_struct(self, name: &'static str) -> Result<S::Ok, S::Error> {
        self.inner.serialize_unit_struct(name)
    }

    #[inline]
    fn serialize_unit_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
    ) -> Result<S::Ok, S::Error> {
        self.inner.serialize_unit_variant(name, index, variant)
    }

    #[inline]
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<S::Ok, S::Error> {
        self.inner
            .serialize_newtype_struct(name, &Nested(value, self.report))
    }

    #[inline]
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<S::Ok, S::Error> {
        self.inner
            .serialize_newtype_variant(name, index, variant, &Nested(value, self.report))
    }

    #[inline]
    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, S::Error> {
        self.open("", |inner| inner.serialize_seq(len))
    }

    #[inline]
    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, S::Error> {
        self.open("", |inner| inner.serialize_tuple(len))
    }

    #[inline]
    fn serialize_tuple_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct, S::Error> {
        self.open(name, |inner| inner.serialize_tuple_struct(name, len))
    }

    #[inline]
    fn serialize_tuple_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant, S::Error> {
        self.open(name, |inner| {
            inner.serialize_tuple_variant(name, index, variant, len)
        })
    }

    #[inline]
    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, S::Error> {
        self.open("", |inner| inner.serialize_map(len))
    }

    #[inline]
    fn serialize_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, S::Error> {
        self.open(name, |inner| inner.serialize_struct(name, len))
    }

    #[inline]
    fn serialize_struct_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStructVariant, S::Error> {
        self.open(name, |inner| {
            inner.serialize_struct_variant(name, index, variant, len)
        })
    }

    #[inline]
    fn collect_str<T: Display + ?Sized>(self, value: &T) -> Result<S::Ok, S::Error> {
        self.inner.collect_str(value)
    }
}

/// Open sequences and tuples: every element is a nested value.
macro_rules! elements {
    ($($open:ident::$method:ident;)*) => {$(
        impl<S: $open> $open for Complete<'_, S> {
            type Ok = S::Ok;
            type Error = S::Error;

            #[inline]
            fn $method<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), S::Error> {
                self.inner.$method(&Nested(value, self.report))
            }

            #[inline]
            fn end(self) -> Result<S::Ok, S::Error> {
                self.inner.end()
            }
        }
    )*};
}
elements! {
    SerializeSeq::serialize_element;
    SerializeTuple::serialize_element;
    SerializeTupleStruct::serialize_field;
    SerializeTupleVariant::serialize_field;
}

impl<S: SerializeMap> SerializeMap for Complete<'_, S> {
    type Ok = S::Ok;
    type Error = S::Error;

    #[inline]
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), S::Error> {
        self.inner.serialize_key(&Nested(key, self.report))
    }

    #[inline]
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), S::Error> {
        self.inner.serialize_value(&Nested(value, self.report))
    }

    #[inline]
    fn end(self) -> Result<S::Ok, S::Error> {
        self.inner.end()
    }
}

/// Open structs: the one place where a field can be left out.
macro_rules! fields {
    ($($open:ident;)*) => {$(
        impl<S: $open> $open for Complete<'_, S> {
            type Ok = S::Ok;
            type Error = S::Error;

            #[inline]
            fn serialize_field<T: Serialize + ?Sized>(
                &mut self,
                key: &'static str,
                value: &T,
            ) -> Result<(), S::Error> {
                self.inner.serialize_field(key, &Nested(value, self.report))
            }

            fn skip_field(&mut self, key: &'static str) -> Result<(), S::Error> {
                Err(self.omitted(key))
            }

            #[inline]
            fn end(self) -> Result<S::Ok, S::Error> {
                self.inner.end()
            }
        }
    )*};
}
fields! {
    SerializeStruct;
    SerializeStructVariant;
}
