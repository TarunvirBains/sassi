//! Fixed bytes of every wire form. Current code must decode them and must
//! write them again unchanged; a failure here is a wire format change.
#![cfg(feature = "serde")]

use sassi::{Cacheable, wire};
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

fn unhex(sample: &str) -> Vec<u8> {
    let digits = sample.replace(' ', "");
    (0..digits.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&digits[at..at + 2], 16).unwrap())
        .collect()
}

fn check<T>(value: T, sample: &str)
where
    T: wire::WireForm + std::fmt::Debug + PartialEq,
{
    assert_eq!(hex(&wire::to_vec(&value).unwrap()), sample.replace(' ', ""));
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
    "5341535349005700 0100 01 00 1900 656e7472792e7631 2366333236366633386466363437666631 010007";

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
        let file = record_in(dir.path());
        assert_eq!(hex(&std::fs::read(&file).unwrap()), sample.replace(' ', ""));
        std::fs::write(&file, unhex(sample)).unwrap();
        assert_eq!(backend.get(&keyspace, &id).await.unwrap(), Some(value));
    }

    /// The only `.sassi` file below `dir`.
    fn record_in(dir: &std::path::Path) -> std::path::PathBuf {
        let mut dirs = vec![dir.to_path_buf()];
        let mut found = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "sassi") {
                    found.push(path);
                }
            }
        }
        assert_eq!(found.len(), 1, "{found:?}");
        found.remove(0)
    }

    let positional = Positional {
        id: 1,
        label: None,
        following: 7,
    };
    check(positional, POSITIONAL_FILE).await;
}
