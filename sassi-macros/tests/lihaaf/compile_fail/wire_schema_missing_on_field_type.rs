use sassi::Cacheable;
use sassi::__private::serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(crate = "sassi::__private::serde")]
struct Address {
    zip: i32,
}

#[derive(Serialize, Deserialize, Cacheable)]
#[serde(crate = "sassi::__private::serde")]
struct User {
    id: i64,
    addresses: Vec<Address>,
}

fn main() {
    let user = User {
        id: 1,
        addresses: vec![Address { zip: 1 }],
    };
    let _ = sassi::wire::to_vec(&user);
}
