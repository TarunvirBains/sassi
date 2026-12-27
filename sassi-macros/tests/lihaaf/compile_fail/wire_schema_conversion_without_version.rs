use sassi::Cacheable;
use sassi::__private::serde::{Deserialize, Deserializer, Serialize, Serializer};

mod cents {
    use super::*;
    pub fn serialize<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
        value.serialize(serializer)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
        i64::deserialize(deserializer)
    }
}

#[derive(Serialize, Deserialize, Cacheable)]
#[serde(crate = "sassi::__private::serde")]
struct Price {
    id: i64,
    #[serde(with = "cents")]
    amount: i64,
}

fn main() {
    let _ = sassi::wire::to_vec(&Price { id: 1, amount: 5 });
}
