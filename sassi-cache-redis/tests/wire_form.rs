//! A type with its own wire form and a schema, stored in Redis.
//!
//! Needs `REDIS_URL`; without it the test returns early.

use sassi::wire::WireForm;
use sassi::{BackendKeyspace, CacheBackend, Cacheable};
use sassi_cache_redis::RedisBackend;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::time::Duration;

/// Two versions of one cached type: `V` is the schema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Row<const V: u64> {
    id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    size: i64,
}

impl<const V: u64> Cacheable for Row<V> {
    type Id = u64;
    type Fields = ();
    fn cache_type_name() -> &'static str {
        "row"
    }
    fn id(&self) -> u64 {
        self.id
    }
    fn fields() {}
}

impl<const V: u64> WireForm for Row<V> {
    const SCHEMA: Option<u64> = Some(V);

    fn serialize_wire<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (self.id, &self.label, self.size).serialize(serializer)
    }

    fn deserialize_wire<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (id, label, size) = Deserialize::deserialize(deserializer)?;
        Ok(Self { id, label, size })
    }
}

#[tokio::test]
async fn a_stored_row_comes_back_and_another_schema_is_rejected() {
    let Ok(url) = std::env::var("REDIS_URL") else {
        return;
    };
    let client = redis::Client::open(url).unwrap();
    let backend = RedisBackend::<Row<1>>::new(client.clone());
    let newer = RedisBackend::<Row<2>>::new(client);
    let keyspace = BackendKeyspace {
        namespace: Some(format!("sassi-wire-form-{}", std::process::id()).into()),
        type_name: "row",
    };
    let ttl = Some(Duration::from_secs(60));
    for (id, label) in [(1, None), (2, Some("a".to_owned()))] {
        let row = Row::<1> {
            id,
            label,
            size: -1,
        };
        backend.put(&keyspace, &id, &row, ttl).await.unwrap();
        assert_eq!(backend.get(&keyspace, &id).await.unwrap(), Some(row));

        let err = newer.get(&keyspace, &id).await.unwrap_err();
        assert!(err.to_string().contains("schema mismatch"), "{err}");
    }
}
