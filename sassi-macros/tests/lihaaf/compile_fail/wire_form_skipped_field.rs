use sassi::__private::serde::{Deserialize, Serialize};
use sassi::Cacheable;

#[derive(Debug, Clone, Serialize, Deserialize, Cacheable)]
#[serde(crate = "sassi::__private::serde")]
#[cacheable(type_name = "lihaaf.SkippedOnWire")]
struct SkippedOnWire {
    id: i64,
    #[serde(skip)]
    secret: String,
}

fn main() {
    let _ = sassi::Punnu::<SkippedOnWire>::builder().backend(sassi::MemoryBackend::default());
}
