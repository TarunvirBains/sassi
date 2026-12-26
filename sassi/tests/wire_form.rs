//! A type that writes its own body, and the schema fingerprint in the header.
#![cfg(all(
    feature = "serde",
    feature = "runtime-tokio",
    not(target_arch = "wasm32")
))]

use sassi::wire::{self, WireForm};
use sassi::{
    BackendFailureMode, BackendKeyspace, CacheBackend, Cacheable, FileBackend, MemoryBackend,
    Punnu, PunnuConfig, SnapshotMode, WireFormatError,
};
use serde::ser::SerializeTuple;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The serde form serves JSON and leaves out `label` when there is none; the
/// wire form always writes both fields.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Tag {
    id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

const TAG_SCHEMA: u64 = 0x0123_4567_89ab_cdef;

impl Cacheable for Tag {
    type Id = u64;
    type Fields = ();
    fn cache_type_name() -> &'static str {
        "tag"
    }
    fn id(&self) -> u64 {
        self.id
    }
    fn fields() {}
}

impl WireForm for Tag {
    const SCHEMA: Option<u64> = Some(TAG_SCHEMA);

    fn serialize_wire<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut body = serializer.serialize_tuple(2)?;
        body.serialize_element(&self.id)?;
        body.serialize_element(&self.label)?;
        body.end()
    }

    fn deserialize_wire<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (id, label) = Deserialize::deserialize(deserializer)?;
        Ok(Self { id, label })
    }
}

fn tag(label: Option<&str>) -> Tag {
    Tag {
        id: 7,
        label: label.map(str::to_owned),
    }
}

/// A `Tag` value entry whose header carries `name`.
fn entry(name: &str) -> Vec<u8> {
    let mut bytes = b"SASSI\0W\0\x01\0\x01\0".to_vec();
    bytes.extend_from_slice(&u16::try_from(name.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(name.as_bytes());
    bytes.extend_from_slice(&[7, 0]);
    bytes
}

#[test]
fn the_header_carries_the_schema_after_the_name() {
    let bytes = entry("tag#0123456789abcdef");
    assert_eq!(wire::to_vec(&tag(None)).unwrap(), bytes);
    assert_eq!(wire::from_slice::<Tag>(&bytes).unwrap(), tag(None));
}

#[test]
fn another_schema_is_rejected() {
    for (name, found) in [
        ("tag", None),
        ("tag#0123456789abcdee", Some(TAG_SCHEMA - 1)),
    ] {
        let err = wire::from_slice::<Tag>(&entry(name)).unwrap_err();
        let WireFormatError::SchemaMismatch {
            type_name,
            got,
            expected,
        } = err
        else {
            panic!("{name}: {err:?}");
        };
        assert_eq!((type_name, got, expected), ("tag", found, Some(TAG_SCHEMA)));
    }
    for name in ["tags", "tag#", "tag#0123", "ta", "tag#zzzzzzzzzzzzzzzz"] {
        let err = wire::from_slice::<Tag>(&entry(name)).unwrap_err();
        assert!(
            matches!(err, WireFormatError::TypeNameMismatch { .. }),
            "{name}: {err:?}"
        );
    }
}

#[test]
fn a_type_without_a_schema_rejects_an_entry_with_one() {
    #[derive(Serialize, Deserialize, Debug)]
    struct Plain {
        id: u64,
        label: Option<String>,
    }
    impl Cacheable for Plain {
        type Id = u64;
        type Fields = ();
        fn cache_type_name() -> &'static str {
            "tag"
        }
        fn id(&self) -> u64 {
            self.id
        }
        fn fields() {}
    }
    impl WireForm for Plain {}
    let err = wire::from_slice::<Plain>(&entry("tag#0123456789abcdef")).unwrap_err();
    assert_eq!(
        err.to_string(),
        "wire format schema mismatch for tag: got 0123456789abcdef, expected none"
    );
}

/// Without a fingerprint the numbers would change places.
#[test]
fn a_derived_type_with_reordered_fields_is_rejected() {
    macro_rules! size {
        ($version:ident { $($field:ident),* }) => {
            #[derive(Cacheable, Serialize, Deserialize, Debug, PartialEq)]
            #[cacheable(type_name = "size")]
            struct $version { id: u64, $($field: i32),* }
        };
    }
    size!(Before { width, height });
    size!(After { height, width });
    let (id, width, height) = (1, 640, 480);
    let bytes = wire::to_vec(&Before { id, width, height }).unwrap();
    let row = wire::from_slice::<Before>(&bytes).unwrap();
    assert_eq!(row, Before { id, width, height });
    let err = wire::from_slice::<After>(&bytes).unwrap_err();
    assert!(
        matches!(err, WireFormatError::SchemaMismatch { .. }),
        "{err}"
    );
}

#[tokio::test]
async fn every_path_uses_the_wire_form() {
    let dir = tempfile::tempdir().unwrap();
    let memory = MemoryBackend::default();
    let file = FileBackend::new(dir.path());
    let keyspace = BackendKeyspace {
        namespace: None,
        type_name: Tag::cache_type_name(),
    };
    for row in [tag(None), tag(Some("a"))] {
        let backends: [&dyn CacheBackend<Tag>; 2] = [&memory, &file];
        for backend in backends {
            backend.put(&keyspace, &7, &row, None).await.unwrap();
            assert_eq!(backend.get(&keyspace, &7).await.unwrap(), Some(row.clone()));
        }
        for mode in [SnapshotMode::EntriesOnly, SnapshotMode::WithInternalState] {
            let source = Punnu::<Tag>::builder().build();
            source.insert(row.clone()).await.unwrap();
            let bytes = source.snapshot_postcard(mode).unwrap();
            let restored = Punnu::<Tag>::builder().build();
            restored.restore_postcard(&bytes).unwrap();
            assert_eq!(restored.get(&7).as_deref(), Some(&row));
        }
    }
}

/// `Tag` as it was before a column changed.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct OldTag {
    id: u64,
    size: i64,
}

impl Cacheable for OldTag {
    type Id = u64;
    type Fields = ();
    fn cache_type_name() -> &'static str {
        "tag"
    }
    fn id(&self) -> u64 {
        self.id
    }
    fn fields() {}
}
impl WireForm for OldTag {}

#[tokio::test]
async fn an_entry_of_an_older_version_is_a_miss_then_replaced_or_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let old = Punnu::<OldTag>::builder()
        .backend(FileBackend::new(dir.path()))
        .build();
    // One following byte, `01`, that `Tag` could take for `Some`.
    old.insert(OldTag { id: 7, size: -1 }).await.unwrap();

    let strict = Punnu::<Tag>::builder()
        .config(PunnuConfig {
            backend_failure_mode: BackendFailureMode::Error,
            ..Default::default()
        })
        .backend(FileBackend::new(dir.path()))
        .build();
    let err = strict.get_async(&7).await.unwrap_err();
    assert!(err.to_string().contains("schema mismatch"), "{err}");

    let open = || {
        Punnu::<Tag>::builder()
            .backend(FileBackend::new(dir.path()))
            .build()
    };
    assert!(open().get_async(&7).await.unwrap().is_none());
    open().insert(tag(Some("new"))).await.unwrap();
    assert_eq!(
        open().get_async(&7).await.unwrap().as_deref(),
        Some(&tag(Some("new")))
    );
}
