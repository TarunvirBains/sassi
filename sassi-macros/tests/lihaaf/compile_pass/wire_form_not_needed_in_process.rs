// A refused type, and one without serde, stay usable in the in-process cache.
use sassi::__private::serde::{Deserialize, Serialize};
use sassi::{Cacheable, Punnu};

#[derive(Debug, Clone, Serialize, Deserialize, Cacheable)]
#[serde(crate = "sassi::__private::serde")]
struct Hidden {
    id: i64,
    #[serde(skip)]
    secret: String,
}

#[derive(Debug, Clone, Cacheable)]
struct NoSerde {
    id: i64,
}

fn main() {
    let _ = Punnu::<Hidden>::builder().build().get(&1);
    let _ = Punnu::<NoSerde>::builder().build().get(&1);
}
