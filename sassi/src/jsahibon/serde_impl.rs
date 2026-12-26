//! Serde for [`JSahibON`] and [`JObject`]: the form serde would derive, with a
//! limit on nesting.

use super::{JObject, JSahibON};
use serde::de::{self, DeserializeSeed, EnumAccess, SeqAccess, VariantAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer, ser};
use std::fmt;

const NAME: &str = "JSahibON";
/// By position in the enum, which postcard writes.
const VARIANTS: &[&str] = &[
    "Null", "Bool", "I64", "U64", "F64", "String", "Array", "Object",
];

#[derive(Deserialize)]
#[serde(variant_identifier)]
enum Variant {
    Null,
    Bool,
    I64,
    U64,
    F64,
    String,
    Array,
    Object,
}

/// How many more arrays and objects may be opened.
#[derive(Clone, Copy)]
struct Room(usize);

impl Room {
    const ALL: Self = Self(JSahibON::MAX_DEPTH);

    fn open(self) -> Result<Self, &'static str> {
        match self.0.checked_sub(1) {
            Some(rest) => Ok(Self(rest)),
            None => Err("a JSON value has more than 128 nested arrays and objects"),
        }
    }
}

struct ValueOut<'a>(&'a JSahibON, Room);
struct ArrayOut<'a>(&'a [JSahibON], Room);
struct ObjectOut<'a>(&'a JObject, Room);

impl Serialize for ValueOut<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Self(value, room) = *self;
        match value {
            JSahibON::Null => serializer.serialize_unit_variant(NAME, 0, VARIANTS[0]),
            JSahibON::Bool(value) => {
                serializer.serialize_newtype_variant(NAME, 1, VARIANTS[1], value)
            }
            JSahibON::I64(value) => {
                serializer.serialize_newtype_variant(NAME, 2, VARIANTS[2], value)
            }
            JSahibON::U64(value) => {
                serializer.serialize_newtype_variant(NAME, 3, VARIANTS[3], value)
            }
            JSahibON::F64(value) => {
                serializer.serialize_newtype_variant(NAME, 4, VARIANTS[4], value)
            }
            JSahibON::String(value) => {
                serializer.serialize_newtype_variant(NAME, 5, VARIANTS[5], value)
            }
            JSahibON::Array(values) => serializer.serialize_newtype_variant(
                NAME,
                6,
                VARIANTS[6],
                &ArrayOut(values, room.open().map_err(ser::Error::custom)?),
            ),
            JSahibON::Object(object) => serializer.serialize_newtype_variant(
                NAME,
                7,
                VARIANTS[7],
                &ObjectOut(object, room.open().map_err(ser::Error::custom)?),
            ),
        }
    }
}

impl Serialize for ArrayOut<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|value| ValueOut(value, self.1)))
    }
}

impl Serialize for ObjectOut<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let entries = self.0.entries.iter();
        serializer.collect_seq(entries.map(|(key, value)| (key, ValueOut(value, self.1))))
    }
}

impl Serialize for JSahibON {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ValueOut(self, Room::ALL).serialize(serializer)
    }
}

impl Serialize for JObject {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let room = Room::ALL.open().map_err(ser::Error::custom)?;
        ObjectOut(self, room).serialize(serializer)
    }
}

struct ValueIn(Room);
struct ArrayIn(Room);
struct ObjectIn(Room);
struct EntryIn(Room);

/// A capacity for `seq` that a false length cannot make large.
fn capacity<'de>(seq: &impl SeqAccess<'de>) -> usize {
    seq.size_hint().unwrap_or(0).min(256)
}

impl<'de> DeserializeSeed<'de> for ValueIn {
    type Value = JSahibON;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<JSahibON, D::Error> {
        deserializer.deserialize_enum(NAME, VARIANTS, self)
    }
}

impl<'de> Visitor<'de> for ValueIn {
    type Value = JSahibON;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("enum JSahibON")
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<JSahibON, A::Error> {
        let (variant, content) = data.variant()?;
        Ok(match variant {
            Variant::Null => {
                content.unit_variant()?;
                JSahibON::Null
            }
            Variant::Bool => JSahibON::Bool(content.newtype_variant()?),
            Variant::I64 => JSahibON::I64(content.newtype_variant()?),
            Variant::U64 => JSahibON::U64(content.newtype_variant()?),
            Variant::F64 => JSahibON::F64(content.newtype_variant()?),
            Variant::String => JSahibON::String(content.newtype_variant()?),
            Variant::Array => {
                let room = self.0.open().map_err(de::Error::custom)?;
                JSahibON::Array(content.newtype_variant_seed(ArrayIn(room))?)
            }
            Variant::Object => {
                let room = self.0.open().map_err(de::Error::custom)?;
                JSahibON::Object(content.newtype_variant_seed(ObjectIn(room))?)
            }
        })
    }
}

impl<'de> DeserializeSeed<'de> for ArrayIn {
    type Value = Vec<JSahibON>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for ArrayIn {
    type Value = Vec<JSahibON>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a sequence of JSON values")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut values = Vec::with_capacity(capacity(&seq));
        while let Some(value) = seq.next_element_seed(ValueIn(self.0))? {
            values.push(value);
        }
        Ok(values)
    }
}

impl<'de> DeserializeSeed<'de> for ObjectIn {
    type Value = JObject;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<JObject, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for ObjectIn {
    type Value = JObject;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a sequence of keys and JSON values")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<JObject, A::Error> {
        let mut entries = Vec::with_capacity(capacity(&seq));
        while let Some(entry) = seq.next_element_seed(EntryIn(self.0))? {
            entries.push(entry);
        }
        Ok(JObject::from_entries(entries))
    }
}

impl<'de> DeserializeSeed<'de> for EntryIn {
    type Value = (String, JSahibON);

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_tuple(2, self)
    }
}

impl<'de> Visitor<'de> for EntryIn {
    type Value = (String, JSahibON);

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a key and a JSON value")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let key = seq
            .next_element()?
            .ok_or_else(|| de::Error::invalid_length(0, &self))?;
        let value = seq
            .next_element_seed(ValueIn(self.0))?
            .ok_or_else(|| de::Error::invalid_length(1, &"a key and a JSON value"))?;
        Ok((key, value))
    }
}

impl<'de> Deserialize<'de> for JSahibON {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        ValueIn(Room::ALL).deserialize(deserializer)
    }
}

impl<'de> Deserialize<'de> for JObject {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let room = Room::ALL.open().map_err(de::Error::custom)?;
        ObjectIn(room).deserialize(deserializer)
    }
}
