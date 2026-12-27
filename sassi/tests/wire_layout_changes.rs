//! A change of the stored form that leaves the text of every field unchanged.
#![cfg(feature = "serde")]

use sassi::{Cacheable, WireFormatError, wire};
use serde::{Deserialize, Serialize};

/// The same cached type twice, with other definitions around it.
macro_rules! versions {
    ({ $($before:item)* } { $($after:item)* } $row:item) => {
        mod before {
            use super::*;
            $($before)*
            $row
        }
        mod after {
            use super::*;
            $($after)*
            $row
        }
    };
}

fn assert_rejected<T: wire::WireForm + std::fmt::Debug>(bytes: &[u8]) {
    let read = wire::from_slice::<T>(bytes);
    assert!(
        matches!(read, Err(WireFormatError::SchemaMismatch { .. })),
        "{read:?}"
    );
}

#[test]
fn an_array_of_another_length_is_rejected() {
    versions! {
        { const N: usize = 2; }
        { const N: usize = 3; }
        #[derive(Debug, Cacheable, Serialize, Deserialize)]
        #[cacheable(type_name = "row")]
        pub struct Row {
            pub id: u64,
            pub xs: [u8; N],
            pub a: u8,
            pub v: Vec<u8>,
        }
    }
    let row = before::Row {
        id: 1,
        xs: [1, 2],
        a: 3,
        v: vec![0],
    };
    let bytes = wire::to_vec(&row).unwrap();
    wire::from_slice::<before::Row>(&bytes).unwrap();
    assert_rejected::<after::Row>(&bytes);
}

#[test]
fn an_alias_for_another_type_is_rejected() {
    versions! {
        { type Amount = u32; }
        { type Amount = i32; }
        #[derive(Debug, Cacheable, Serialize, Deserialize)]
        #[cacheable(type_name = "row")]
        pub struct Row {
            pub id: u64,
            pub amounts: Vec<Option<Amount>>,
        }
    }
    let row = before::Row {
        id: 1,
        amounts: vec![Some(3)],
    };
    let bytes = wire::to_vec(&row).unwrap();
    wire::from_slice::<before::Row>(&bytes).unwrap();
    assert_rejected::<after::Row>(&bytes);
}
