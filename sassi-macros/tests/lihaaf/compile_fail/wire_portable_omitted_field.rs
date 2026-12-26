use sassi::__private::serde::{Deserialize, Serialize};
use sassi::Cacheable;

#[derive(Debug, Clone, Serialize, Deserialize, Cacheable)]
#[serde(crate = "sassi::__private::serde")]
#[cacheable(type_name = "lihaaf.OmittedField", wire_portable)]
struct OmittedField {
    id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

fn main() {}
