//! Types nested in a cached type that have no `WireSchema`: a version vouches
//! for them, and a field they leave out is still an error when writing.
#![cfg(feature = "serde")]

use sassi::{Cacheable, WireFormatError, wire};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Address {
    line1: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    line2: Option<String>,
    zip: i32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Destination {
    Shop(u8),
    Home {
        #[serde(skip_serializing_if = "Option::is_none")]
        floor: Option<u8>,
        address: Address,
    },
    Pair(Address, Address),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Unit;

/// `Address` in every place serde can nest a value.
#[derive(Clone, Debug, PartialEq, Cacheable, Serialize, Deserialize)]
#[cacheable(type_name = "order")]
struct Order {
    id: u64,
    #[wire_schema(version = "1")]
    address: Option<Address>,
    #[wire_schema(version = "1")]
    more: Vec<(u8, Address)>,
    #[wire_schema(version = "1")]
    named: BTreeMap<String, Address>,
    #[wire_schema(version = "1")]
    to: Destination,
    #[wire_schema(version = "1")]
    unit: Unit,
    total: (i8, i128, f32, char, [u16; 2]),
}

fn address(line2: Option<&str>) -> Address {
    Address {
        line1: "a".to_owned(),
        line2: line2.map(str::to_owned),
        zip: 0,
    }
}

fn order() -> Order {
    Order {
        id: 1,
        address: None,
        more: Vec::new(),
        named: BTreeMap::new(),
        to: Destination::Shop(1),
        unit: Unit,
        total: (-1, i128::MIN, 0.5, 'x', [1, 300]),
    }
}

#[test]
fn an_omitted_nested_field_is_an_error_when_writing() {
    let omitted = || address(None);
    let home = |floor, address| Destination::Home { floor, address };
    let orders = [
        Order {
            address: Some(omitted()),
            ..order()
        },
        Order {
            more: vec![(1, address(Some("b"))), (2, omitted())],
            ..order()
        },
        Order {
            named: BTreeMap::from([("home".to_owned(), omitted())]),
            ..order()
        },
        Order {
            to: home(Some(1), omitted()),
            ..order()
        },
        Order {
            to: Destination::Pair(address(Some("b")), omitted()),
            ..order()
        },
    ];
    for order in orders {
        let err = wire::to_vec(&order).unwrap_err();
        assert!(matches!(err, WireFormatError::Codec(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("`line2` of `Address`"), "{text}");
    }
    let order = Order {
        to: home(None, address(Some("b"))),
        ..order()
    };
    let text = wire::to_vec(&order).unwrap_err().to_string();
    assert!(text.contains("`floor` of `Destination`"), "{text}");
}

#[test]
fn nested_values_keep_their_bytes() {
    let full = || address(Some("b"));
    let order = Order {
        address: Some(full()),
        more: vec![(1, full())],
        named: BTreeMap::from([("home".to_owned(), full())]),
        to: Destination::Home {
            floor: Some(3),
            address: full(),
        },
        ..order()
    };
    let bytes = wire::to_vec(&order).unwrap();
    assert_eq!(wire::from_slice::<Order>(&bytes).unwrap(), order);
    // Fourteen bytes, the name, and `#` with sixteen digits.
    let header = 14 + "order".len() + 17;
    assert_eq!(bytes[header..], postcard::to_allocvec(&order).unwrap());
}
