// A version that would be ignored is an error where it stands. Without the
// error its author would change it, and old entries would still be read.
use sassi::Cacheable;
use sassi::__private::serde::{Deserialize, Serialize};
use sassi::wire::WireSchema;

#[derive(Serialize, Deserialize, WireSchema)]
#[serde(crate = "sassi::__private::serde")]
#[wire_schema(version = "1")]
struct OnTheType(u8);

#[derive(Serialize, Deserialize, Cacheable)]
#[serde(crate = "sassi::__private::serde")]
#[wire_schema(version = "1")]
struct OnTheCachedType {
    id: i64,
}

#[derive(Serialize, Deserialize, WireSchema)]
#[serde(crate = "sassi::__private::serde")]
enum OnAVariant {
    #[wire_schema(version = "1")]
    First(u8),
}

#[derive(Clone, Serialize, Deserialize, WireSchema)]
#[serde(crate = "sassi::__private::serde", into = "u8", from = "u8")]
struct Converted(#[wire_schema(version = "1")] u8);

impl From<u8> for Converted {
    fn from(value: u8) -> Self {
        Self(value)
    }
}

impl From<Converted> for u8 {
    fn from(value: Converted) -> Self {
        value.0
    }
}

#[derive(Serialize, Deserialize, Cacheable)]
#[serde(crate = "sassi::__private::serde")]
struct NotStored {
    id: i64,
    #[serde(skip)]
    #[wire_schema(version = "1")]
    hidden: u8,
}

fn main() {}
