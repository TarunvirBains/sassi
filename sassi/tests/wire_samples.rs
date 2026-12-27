//! Fixed bytes of each container kind, of the schema fingerprint, of both ways
//! an expiry is stored and of `JSahibON`. Current code must decode them and,
//! apart from a file record's clock time, write them again unchanged; a failure
//! here is a wire format change.
#![cfg(feature = "serde")]

use sassi::{Cacheable, JFiniteF64, JObject, JSahibON, wire};
use serde::{Deserialize, Serialize};

/// A `Cacheable` impl written by hand.
macro_rules! entry_v1 {
    ($entry:ident) => {
        impl Cacheable for $entry {
            type Id = u64;
            type Fields = ();
            fn cache_type_name() -> &'static str {
                "entry.v1"
            }
            fn id(&self) -> u64 {
                self.id
            }
            fn fields() {}
        }
        impl wire::WireForm for $entry {}
    };
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct Positional {
    id: u64,
    label: Option<String>,
    following: u8,
}
entry_v1!(Positional);

const POSITIONAL_NONE: &str = "5341535349005700 0100 01 00 0800 656e7472792e7631 010007";
const POSITIONAL_SOME: &str = "5341535349005700 0100 01 00 0800 656e7472792e7631 01010354616707";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A sample as [`hex`] writes it.
fn sample_hex(sample: &str) -> String {
    sample.replace(' ', "")
}

fn unhex(sample: &str) -> Vec<u8> {
    let digits = sample_hex(sample);
    (0..digits.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&digits[at..at + 2], 16).unwrap())
        .collect()
}

fn check<T>(value: T, sample: &str)
where
    T: wire::WireForm + std::fmt::Debug + PartialEq,
{
    assert_eq!(hex(&wire::to_vec(&value).unwrap()), sample_hex(sample));
    assert_eq!(wire::from_slice::<T>(&unhex(sample)).unwrap(), value);
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn positional_values() {
    for (label, sample) in [
        (None, POSITIONAL_NONE),
        (Some("Tag".to_string()), POSITIONAL_SOME),
    ] {
        let entry = Positional {
            id: 1,
            label,
            following: 7,
        };
        check(entry, sample);
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn positional_values_with_the_option_last() {
    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    struct Last {
        id: u64,
        label: Option<String>,
    }
    entry_v1!(Last);
    let header = "5341535349005700 0100 01 00 0800 656e7472792e7631";
    let (id, label) = (1, None);
    check(Last { id, label }, &format!("{header} 0100"));
    let label = Some("Tag".to_string());
    check(Last { id, label }, &format!("{header} 010103546167"));
}

/// The derive adds a fingerprint of the fields to the name. Another way to
/// compute it would reject every entry already stored.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_derived_type() {
    #[derive(Cacheable, Serialize, Deserialize, Debug, PartialEq)]
    #[cacheable(type_name = "entry.v1", wire_portable)]
    struct Derived {
        id: u64,
        label: Option<String>,
        following: u8,
    }
    let entry = Derived {
        id: 1,
        label: None,
        following: 7,
    };
    check(entry, DERIVED);
}

const DERIVED: &str =
    "5341535349005700 0100 01 00 1900 656e7472792e7631 2339313761323634633963643830663563 010007";

/// Stores a number as its decimal text, so that a field has a conversion.
mod as_text {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &u8, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Conversions named in serde attributes are part of the fingerprint: on a
/// field here, on the type below.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_derived_type_with_a_field_conversion() {
    #[derive(Cacheable, Serialize, Deserialize, Debug, PartialEq)]
    #[cacheable(type_name = "entry.v1")]
    struct Converted {
        id: u64,
        #[serde(
            serialize_with = "as_text::serialize",
            deserialize_with = "as_text::deserialize"
        )]
        #[wire_schema(version = "1")]
        following: u8,
    }
    check(
        Converted {
            id: 1,
            following: 7,
        },
        FIELD_CONVERSION,
    );
}

const FIELD_CONVERSION: &str =
    "5341535349005700 0100 01 00 1900 656e7472792e7631 2363656236363761653530323762626335 010137";

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_derived_type_with_a_type_conversion() {
    #[derive(Cacheable, Serialize, Deserialize, Debug, Clone, PartialEq)]
    #[cacheable(type_name = "entry.v1")]
    #[serde(into = "(u64, u8)", from = "(u64, u8)")]
    struct Paired {
        id: u64,
        following: u8,
    }
    impl From<Paired> for (u64, u8) {
        fn from(paired: Paired) -> Self {
            (paired.id, paired.following)
        }
    }
    impl From<(u64, u8)> for Paired {
        fn from((id, following): (u64, u8)) -> Self {
            Self { id, following }
        }
    }
    check(
        Paired {
            id: 1,
            following: 7,
        },
        TYPE_CONVERSION,
    );
}

const TYPE_CONVERSION: &str =
    "5341535349005700 0100 01 00 1900 656e7472792e7631 2362326264353363316666316361663134 0107";

/// A variant is stored as its position, then its content.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_jsahibon_value() {
    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    struct Document {
        id: u64,
        body: JSahibON,
    }
    entry_v1!(Document);
    let object = JObject::from_entries([
        ("z".to_owned(), JSahibON::Null),
        ("a".to_owned(), JSahibON::Bool(true)),
    ]);
    let body = JSahibON::Array(vec![
        JSahibON::Null,
        JSahibON::Bool(false),
        JSahibON::I64(-2),
        JSahibON::U64(300),
        JSahibON::F64(JFiniteF64::try_new(1.5).unwrap()),
        JSahibON::String("Tag".to_owned()),
        JSahibON::Object(object),
    ]);
    check(Document { id: 1, body }, JSAHIBON);
}

const JSAHIBON: &str = "5341535349005700 0100 01 00 0800 656e7472792e7631 01 0607 00 0100 0203 03ac02 04000000000000f83f 0503546167 0702 017a00 01610101";

/// The hinted snapshot keeps the time an entry has left. The paused clock makes
/// that the whole time to live.
#[cfg(all(not(target_arch = "wasm32"), feature = "runtime-tokio"))]
#[tokio::test(start_paused = true)]
async fn a_snapshot_with_an_expiry() {
    use sassi::{Punnu, PunnuConfig, SnapshotMode};

    // Tag 1, then 60 000 milliseconds, then the recency rank.
    const SAMPLE: &str = "5341535349005700 0100 04 00 0800 656e7472792e7631 010001000000 010007 01 60ea000000000000 00000000";

    let source = Punnu::<Positional>::builder()
        .config(PunnuConfig {
            default_ttl: Some(std::time::Duration::from_secs(60)),
            ..Default::default()
        })
        .build();
    let entry = Positional {
        id: 1,
        label: None,
        following: 7,
    };
    source.insert(entry.clone()).await.unwrap();
    let mode = SnapshotMode::WithInternalState;
    let sample = sample_hex(SAMPLE);
    assert_eq!(hex(&source.snapshot_postcard(mode).unwrap()), sample);

    // The restoring pool has no time to live of its own: what it writes again
    // comes from the sample.
    let restored = Punnu::<Positional>::builder().build();
    restored.restore_postcard(&unhex(SAMPLE)).unwrap();
    assert_eq!(restored.get(&1).as_deref(), Some(&entry));
    assert_eq!(hex(&restored.snapshot_postcard(mode).unwrap()), sample);
}

/// A file record with an expiry: tag 1, then milliseconds since 1970.
#[cfg(all(not(target_arch = "wasm32"), feature = "runtime-tokio"))]
#[tokio::test]
async fn a_file_record_with_an_expiry() {
    use sassi::{BackendKeyspace, CacheBackend, FileBackend};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const HEADER: &str = "5341535349005700 0100 02 00 0800 656e7472792e7631 01";
    const BODY: &str = "010007";
    // Early on 1 January 2100 (UTC), and one second after 1970.
    const AHEAD: &str = "00d86f2dbb030000";
    const PASSED: &str = "e803000000000000";

    fn now_ms() -> u64 {
        u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
    }

    let dir = tempfile::tempdir().unwrap();
    let backend = FileBackend::new(dir.path());
    let keyspace = BackendKeyspace {
        namespace: None,
        type_name: "entry.v1",
    };
    let file = dir
        .path()
        .join("ns_none")
        .join(format!("ty_{}", hex(b"entry.v1")))
        .join("id_01.sassi");
    let entry = Positional {
        id: 1,
        label: None,
        following: 7,
    };

    let ttl = Duration::from_secs(60);
    let before = now_ms();
    backend.put(&keyspace, &1, &entry, Some(ttl)).await.unwrap();
    let after = now_ms();
    let written = hex(&std::fs::read(&file).unwrap());
    let rest = written.strip_prefix(&sample_hex(HEADER)).unwrap();
    let (expiry, body) = rest.split_at(16);
    assert_eq!(body, BODY);
    let expiry = u64::from_le_bytes(unhex(expiry).try_into().unwrap());
    assert!(
        (before + 60_000..=after + 60_000).contains(&expiry),
        "{expiry}"
    );

    std::fs::write(&file, unhex(&format!("{HEADER}{AHEAD}{BODY}"))).unwrap();
    let read: Option<Positional> = backend.get(&keyspace, &1).await.unwrap();
    assert_eq!(read, Some(entry));

    std::fs::write(&file, unhex(&format!("{HEADER}{PASSED}{BODY}"))).unwrap();
    let read: Option<Positional> = backend.get(&keyspace, &1).await.unwrap();
    assert_eq!(read, None);
}

#[cfg(all(not(target_arch = "wasm32"), feature = "runtime-tokio"))]
#[tokio::test]
async fn snapshots() {
    use sassi::{Punnu, SnapshotMode};

    const POSITIONAL_ENTRIES: &str =
        "5341535349005700 0100 03 00 0800 656e7472792e7631 01000000010007";
    const POSITIONAL_WITH_HINTS: &str = "5341535349005700 0100 04 00 0800 656e7472792e7631 01000100000001000700000000000000000000000000";

    async fn check<T>(value: T, mode: SnapshotMode, sample: &str)
    where
        T: wire::WireForm + std::fmt::Debug + PartialEq + Clone,
    {
        let source = Punnu::<T>::builder().build();
        source.insert(value.clone()).await.unwrap();
        assert_eq!(
            hex(&source.snapshot_postcard(mode).unwrap()),
            sample.replace(' ', "")
        );
        let restored = Punnu::<T>::builder().build();
        restored.restore_postcard(&unhex(sample)).unwrap();
        assert_eq!(restored.get(&value.id()).as_deref(), Some(&value));
    }
    let positional = Positional {
        id: 1,
        label: None,
        following: 7,
    };
    check(
        positional.clone(),
        SnapshotMode::EntriesOnly,
        POSITIONAL_ENTRIES,
    )
    .await;
    check(
        positional,
        SnapshotMode::WithInternalState,
        POSITIONAL_WITH_HINTS,
    )
    .await;
}

/// The record a `FileBackend` leaves on disk. Its expiry prefix is a tag byte
/// and eight bytes, all zero for an entry that does not expire.
#[cfg(all(not(target_arch = "wasm32"), feature = "runtime-tokio"))]
#[tokio::test]
async fn file_records() {
    use sassi::{BackendKeyspace, CacheBackend, FileBackend};

    const POSITIONAL_FILE: &str =
        "5341535349005700 0100 02 00 0800 656e7472792e7631 000000000000000000 010007";

    async fn check<T>(value: T, sample: &str)
    where
        T: wire::WireForm + std::fmt::Debug + PartialEq,
        T::Id: Serialize + serde::de::DeserializeOwned,
    {
        let dir = tempfile::tempdir().unwrap();
        let backend = FileBackend::new(dir.path());
        let keyspace = BackendKeyspace {
            namespace: None,
            type_name: T::cache_type_name(),
        };
        let id = value.id();
        backend.put(&keyspace, &id, &value, None).await.unwrap();
        // Namespace, type name and Postcard id, the last two in hexadecimal.
        let file = dir
            .path()
            .join("ns_none")
            .join(format!("ty_{}", hex(T::cache_type_name().as_bytes())))
            .join(format!(
                "id_{}.sassi",
                hex(&postcard::to_allocvec(&id).unwrap())
            ));
        assert_eq!(hex(&std::fs::read(&file).unwrap()), sample.replace(' ', ""));
        std::fs::write(&file, unhex(sample)).unwrap();
        assert_eq!(backend.get(&keyspace, &id).await.unwrap(), Some(value));
    }

    let positional = Positional {
        id: 1,
        label: None,
        following: 7,
    };
    check(positional, POSITIONAL_FILE).await;
}
