use sassi::__private::serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(crate = "sassi::__private::serde")]
struct Manual {
    id: i64,
}

impl sassi::cacheable::Cacheable for Manual {
    type Id = i64;
    type Fields = ();
    fn id(&self) -> i64 {
        self.id
    }
    fn fields() {}
}

fn main() {
    let _ = sassi::wire::to_vec(&Manual { id: 1 });
}
