use sassi::__private::serde::{Deserialize, Serialize};
use sassi::Cacheable;

#[derive(Debug, Clone, Serialize, Deserialize, Cacheable)]
#[serde(crate = "sassi::__private::serde")]
#[cacheable(type_name = "lihaaf.OmittedOnWire")]
struct OmittedOnWire {
    id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

fn main() {
    let value = OmittedOnWire { id: 1, label: None };
    let _ = sassi::wire::to_vec(&value);
}
