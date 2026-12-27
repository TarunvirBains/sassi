// Every way a field's type can take part in the schema of a stored type.
use sassi::Cacheable;
use sassi::__private::serde::{Deserialize, Deserializer, Serialize, Serializer};
use sassi::wire::WireSchema;
use std::collections::HashMap;

mod cents {
    use super::*;
    pub fn serialize<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
        value.serialize(serializer)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
        i64::deserialize(deserializer)
    }
}

// Stands for a type of another crate.
#[derive(Clone, Serialize, Deserialize)]
#[serde(crate = "sassi::__private::serde")]
struct Foreign(u8);

#[derive(Clone, Serialize, Deserialize, WireSchema)]
#[serde(crate = "sassi::__private::serde")]
enum Part {
    Empty,
    Many(Vec<Part>),
    Named { sizes: HashMap<String, [u16; 4]> },
}

// Two types that contain each other need a version on one side.
#[derive(Clone, Serialize, Deserialize, WireSchema)]
#[serde(crate = "sassi::__private::serde")]
struct Folder {
    files: Vec<File>,
}

#[derive(Clone, Serialize, Deserialize, WireSchema)]
#[serde(crate = "sassi::__private::serde")]
struct File {
    #[wire_schema(version = "1")]
    links: Vec<Folder>,
}

#[derive(Clone, Serialize, Deserialize, Cacheable)]
#[serde(crate = "sassi::__private::serde")]
struct Row {
    id: i64,
    part: Part,
    folder: Folder,
    #[wire_schema(version = "1")]
    foreign: Option<Foreign>,
    wrapped: Vec<Wrapped>,
    #[serde(with = "cents")]
    #[wire_schema(version = "1")]
    amount: i64,
}

// In process no field type needs a schema.
#[derive(Clone, Cacheable)]
struct InProcess {
    id: i64,
    foreign: Foreign,
}

// Neither is stored nor has serde impls. One version ends the circle.
#[derive(Clone, Cacheable)]
struct Author {
    id: i64,
    books: Vec<Book>,
}

#[derive(Clone, Cacheable)]
struct Book {
    id: i64,
    #[wire_schema(version = "1")]
    author: Option<Box<Author>>,
}

// A type of another crate that many fields use: one wrapper, one schema.
#[derive(Clone, Serialize, Deserialize)]
#[serde(crate = "sassi::__private::serde", transparent)]
struct Wrapped(Foreign);

impl WireSchema for Wrapped {
    const SCHEMA: u64 = sassi::wire::schema("other_crate::Foreign 1", &[]);
}

// Where a type names itself as an argument of a type with a bound, or in a
// projection, the derive's stand-in does not meet the bound: state a version.
trait Entity {
    type K;
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(crate = "sassi::__private::serde", transparent)]
struct Id<T: Entity> {
    key: i64,
    #[serde(skip)]
    of: std::marker::PhantomData<T>,
}

#[derive(Clone, Serialize, Deserialize, Cacheable)]
#[serde(crate = "sassi::__private::serde")]
struct Member {
    id: i64,
    #[wire_schema(version = "1")]
    parent: Option<Id<Member>>,
    #[wire_schema(version = "1")]
    previous: Option<<Member as Entity>::K>,
}

impl Entity for Member {
    type K = i64;
}

fn main() {
    let _ = sassi::Punnu::<Member>::builder()
        .backend(sassi::MemoryBackend::default())
        .build();
    let _ = sassi::Punnu::<Row>::builder()
        .backend(sassi::MemoryBackend::default())
        .build();
    let _ = sassi::Punnu::<InProcess>::builder().build();
    let _ = sassi::Punnu::<Author>::builder().build();
}
