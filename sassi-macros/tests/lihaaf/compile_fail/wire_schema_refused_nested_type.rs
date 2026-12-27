use sassi::Cacheable;
use sassi::__private::serde::{Deserialize, Serialize};
use sassi::wire::WireSchema;

// Serde does not tell the serializer that a tuple field is missing.
#[derive(Serialize, Deserialize, WireSchema)]
#[serde(crate = "sassi::__private::serde")]
struct Pair(
    #[serde(skip_serializing_if = "Option::is_none")] Option<i32>,
    i32,
);

#[derive(Serialize, Deserialize, Cacheable)]
#[serde(crate = "sassi::__private::serde")]
struct Row {
    id: i64,
    pair: Pair,
}

fn main() {
    let row = Row {
        id: 1,
        pair: Pair(None, 2),
    };
    let _ = sassi::wire::to_vec(&row);
}
