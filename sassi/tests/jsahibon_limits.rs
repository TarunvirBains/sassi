//! Limits of the serialized `JSahibON` form, on input nobody vetted.
#![cfg(feature = "serde")]

use sassi::{Cacheable, JObject, JSahibON, wire};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Cacheable, Serialize, Deserialize)]
#[cacheable(type_name = "document")]
struct Document {
    id: u64,
    body: JSahibON,
}

/// A `Document` entry with `body` as the bytes of its second field.
fn entry(body: impl IntoIterator<Item = u8>) -> Vec<u8> {
    let null = Document {
        id: 1,
        body: JSahibON::Null,
    };
    let mut bytes = wire::to_vec(&null).unwrap();
    assert_eq!(bytes.pop(), Some(0));
    bytes.extend(body);
    bytes
}

fn arrays(levels: usize) -> JSahibON {
    (0..levels).fold(JSahibON::Null, |inner, _| JSahibON::Array(vec![inner]))
}

fn objects(levels: usize) -> JSahibON {
    (0..levels).fold(JSahibON::Null, |inner, _| {
        JSahibON::Object(JObject::from_entries([("k".to_owned(), inner)]))
    })
}

#[test]
fn nesting_is_limited_alike_when_writing_and_reading() {
    for nested in [arrays, objects] {
        let row = Document {
            id: 1,
            body: nested(JSahibON::MAX_DEPTH),
        };
        let bytes = wire::to_vec(&row).unwrap();
        assert_eq!(wire::from_slice::<Document>(&bytes).unwrap(), row);

        let deeper = Document {
            id: 1,
            body: nested(JSahibON::MAX_DEPTH + 1),
        };
        wire::to_vec(&deeper).unwrap_err();
    }
}

#[test]
fn deeply_nested_input_is_an_error() {
    // One element per array; one key, `k`, per object.
    for level in [&[6, 1][..], &[7, 1, 1, b'k']] {
        for levels in [JSahibON::MAX_DEPTH + 1, 200_000] {
            let bytes = entry(level.repeat(levels).into_iter().chain([0]));
            wire::from_slice::<Document>(&bytes).unwrap_err();
        }
        let bytes = entry(level.repeat(JSahibON::MAX_DEPTH).into_iter().chain([0]));
        wire::from_slice::<Document>(&bytes).unwrap();
    }
}

/// JSON text spends two or three levels per array or object, and `serde_json`
/// reads fewer than 128. That limit is reached first, and it is an error too.
#[test]
fn json_text_is_limited_earlier_by_serde_json() {
    let reads = |value: &JSahibON| {
        let text = serde_json::to_string(value).unwrap();
        serde_json::from_str::<JSahibON>(&text).is_ok()
    };
    let limit = |nested: fn(usize) -> JSahibON| {
        (1..=JSahibON::MAX_DEPTH)
            .take_while(|levels| reads(&nested(*levels)))
            .last()
    };
    assert_eq!((limit(arrays), limit(objects)), (Some(63), Some(42)));
}

/// The time to read an object must not grow with the square of its size: this
/// one took minutes when each key was compared with all earlier ones.
#[test]
fn a_large_object_is_read_in_linear_time() {
    let object: JObject = (0..400_000)
        .map(|key| (key.to_string(), JSahibON::I64(key)))
        .collect();
    let row = Document {
        id: 1,
        body: JSahibON::Object(object),
    };
    let started = std::time::Instant::now();
    let read: Document = wire::from_slice(&wire::to_vec(&row).unwrap()).unwrap();
    assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
    let JSahibON::Object(read) = read.body else {
        panic!("not an object");
    };
    let keys = read.iter().enumerate();
    assert_eq!(read.len(), 400_000);
    assert!(
        keys.into_iter()
            .all(|(at, (key, _))| *key == at.to_string())
    );
}

#[test]
fn a_repeated_key_keeps_its_place_and_takes_the_last_value() {
    for padding in [0, 100] {
        let object: JObject = [("a", 1), ("b", 2), ("a", 3)]
            .map(|(key, value)| (key.to_owned(), JSahibON::I64(value)))
            .into_iter()
            .chain((0..padding).map(|key| (key.to_string(), JSahibON::Null)))
            .chain([("b".to_owned(), JSahibON::I64(4))])
            .collect();
        assert_eq!(object.len(), 2 + padding);
        let mut entries = object.iter();
        assert_eq!(entries.next(), Some((&"a".to_owned(), &JSahibON::I64(3))));
        assert_eq!(entries.next(), Some((&"b".to_owned(), &JSahibON::I64(4))));
    }
}

/// Every variant, as JSON and as wire bytes.
#[test]
fn the_serialized_form_is_fixed() {
    let object = JObject::from_entries([("k".to_owned(), JSahibON::Bool(true))]);
    let body = JSahibON::Array(vec![
        JSahibON::Null,
        JSahibON::Bool(false),
        JSahibON::I64(-1),
        JSahibON::U64(300),
        JSahibON::try_f64(1.5).unwrap(),
        JSahibON::String("s".to_owned()),
        JSahibON::Array(Vec::new()),
        JSahibON::Object(object),
    ]);
    let json = r#"{"Array":["Null",{"Bool":false},{"I64":-1},{"U64":300},{"F64":1.5},{"String":"s"},{"Array":[]},{"Object":[["k",{"Bool":true}]]}]}"#;
    assert_eq!(serde_json::to_string(&body).unwrap(), json);
    assert_eq!(serde_json::from_str::<JSahibON>(json).unwrap(), body);

    let bytes = entry([
        6, 8, 0, 1, 0, 2, 1, 3, 0xac, 2, 4, 0, 0, 0, 0, 0, 0, 0xf8, 0x3f, 5, 1, b's', 6, 0, 7, 1,
        1, b'k', 1, 1,
    ]);
    let row = Document { id: 1, body };
    assert_eq!(wire::to_vec(&row).unwrap(), bytes);
    assert_eq!(wire::from_slice::<Document>(&bytes).unwrap(), row);
}
