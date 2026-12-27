//! An update that cannot be encoded must not leave the row it replaces in the
//! backend, where another pool would read it as current.
#![cfg(all(
    feature = "serde",
    feature = "runtime-tokio",
    not(target_arch = "wasm32")
))]

use async_trait::async_trait;
use sassi::{
    BackendError, BackendFailureMode, BackendInvalidation, BackendInvalidationStream,
    BackendKeyspace, CacheBackend, Cacheable, FileBackend, InsertError, JSahibON, Punnu,
    PunnuConfig,
};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::broadcast;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Address {
    #[serde(skip_serializing_if = "Option::is_none")]
    line2: Option<String>,
    zip: i32,
}

#[derive(Clone, Debug, PartialEq, Cacheable, Serialize, Deserialize)]
#[cacheable(type_name = "order")]
struct Order {
    id: u64,
    #[wire_schema(version = "1")]
    address: Address,
    note: JSahibON,
}

fn order(line2: Option<&str>, nested: usize) -> Order {
    Order {
        id: 1,
        address: Address {
            line2: line2.map(str::to_owned),
            zip: 5,
        },
        note: (0..nested).fold(JSahibON::Null, |inner, _| JSahibON::Array(vec![inner])),
    }
}

/// Updates of `order(Some("a"), 0)` that have no stored form.
fn unencodable() -> [Order; 2] {
    [order(None, 0), order(Some("a"), JSahibON::MAX_DEPTH + 1)]
}

fn pool(mode: BackendFailureMode, backend: impl CacheBackend<Order> + 'static) -> Punnu<Order> {
    Punnu::builder()
        .config(PunnuConfig {
            backend_failure_mode: mode,
            ..Default::default()
        })
        .backend(backend)
        .build()
}

const BEST_EFFORT: [BackendFailureMode; 2] = [
    BackendFailureMode::L1Only,
    BackendFailureMode::Retry { attempts: 3 },
];

#[tokio::test]
async fn the_replaced_row_is_removed_from_the_backend() {
    for mode in BEST_EFFORT {
        for update in unencodable() {
            let dir = tempfile::tempdir().unwrap();
            let writer = pool(mode, FileBackend::new(dir.path()));
            let reader = || pool(mode, FileBackend::new(dir.path()));
            let old = order(Some("a"), 0);
            writer.insert(old.clone()).await.unwrap();
            assert_eq!(reader().get_async(&1).await.unwrap().as_deref(), Some(&old));

            writer.insert(update.clone()).await.unwrap();
            assert_eq!(reader().get_async(&1).await.unwrap(), None, "{mode:?}");
            assert_eq!(writer.get(&1).as_deref(), Some(&update));

            writer.insert(old.clone()).await.unwrap();
            assert_eq!(reader().get_async(&1).await.unwrap().as_deref(), Some(&old));
        }
    }
}

#[tokio::test]
async fn strict_mode_reports_the_error_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let writer = pool(BackendFailureMode::Error, FileBackend::new(dir.path()));
    let old = order(Some("a"), 0);
    writer.insert(old.clone()).await.unwrap();
    for update in unencodable() {
        let err = writer.insert(update).await.unwrap_err();
        assert!(matches!(err, InsertError::BackendFailed(_)), "{err:?}");
        assert_eq!(writer.get(&1).as_deref(), Some(&old));
        let reader = pool(BackendFailureMode::Error, FileBackend::new(dir.path()));
        assert_eq!(reader.get_async(&1).await.unwrap().as_deref(), Some(&old));
    }
}

/// A file backend whose removals can fail, and which announces those that
/// succeed to every pool, the one that asked for them included. Redis does the
/// same.
struct Announcing {
    files: FileBackend,
    channel: broadcast::Sender<u64>,
    broken: &'static AtomicBool,
}

impl Announcing {
    fn new(dir: &Path, channel: &broadcast::Sender<u64>, broken: &'static AtomicBool) -> Self {
        Self {
            files: FileBackend::new(dir),
            channel: channel.clone(),
            broken,
        }
    }
}

#[async_trait]
impl CacheBackend<Order> for Announcing {
    async fn get(
        &self,
        keyspace: &BackendKeyspace,
        id: &u64,
    ) -> Result<Option<Order>, BackendError> {
        self.files.get(keyspace, id).await
    }

    async fn put(
        &self,
        keyspace: &BackendKeyspace,
        id: &u64,
        value: &Order,
        ttl: Option<Duration>,
    ) -> Result<(), BackendError> {
        self.files.put(keyspace, id, value, ttl).await
    }

    async fn invalidate(&self, keyspace: &BackendKeyspace, id: &u64) -> Result<(), BackendError> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(BackendError::Network("down".to_owned()));
        }
        CacheBackend::<Order>::invalidate(&self.files, keyspace, id).await?;
        self.channel.send(*id).ok();
        Ok(())
    }

    async fn invalidate_all(&self, keyspace: &BackendKeyspace) -> Result<(), BackendError> {
        CacheBackend::<Order>::invalidate_all(&self.files, keyspace).await
    }

    fn invalidation_stream(&self, _: BackendKeyspace) -> BackendInvalidationStream<u64> {
        let receiver = self.channel.subscribe();
        Box::pin(futures::stream::unfold(receiver, |mut receiver| async {
            let id = receiver.recv().await.ok()?;
            Some((Ok(BackendInvalidation::Id(id)), receiver))
        }))
    }
}

/// The writer's own copy goes too: a miss, not an old row.
#[tokio::test]
async fn an_announced_removal_reaches_every_pool() {
    static BROKEN: AtomicBool = AtomicBool::new(false);
    let dir = tempfile::tempdir().unwrap();
    let (channel, _keep) = broadcast::channel(16);
    let backend = || Announcing::new(dir.path(), &channel, &BROKEN);
    let writer = pool(BackendFailureMode::L1Only, backend());
    let reader = pool(BackendFailureMode::L1Only, backend());
    // Each pool subscribes in a task of its own; `_keep` is the third.
    while channel.receiver_count() < 3 {
        tokio::task::yield_now().await;
    }
    writer.insert(order(Some("a"), 0)).await.unwrap();
    reader.get_async(&1).await.unwrap().unwrap();

    writer.insert(order(None, 0)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while writer.get(&1).is_some() || reader.get(&1).is_some() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(writer.get_async(&1).await.unwrap(), None);
    assert_eq!(reader.get_async(&1).await.unwrap(), None);
}

/// When the old row cannot be removed either, the writer stops reading it.
#[tokio::test]
async fn the_writer_does_not_read_a_row_it_could_not_remove() {
    static BROKEN: AtomicBool = AtomicBool::new(true);
    let dir = tempfile::tempdir().unwrap();
    let (channel, _keep) = broadcast::channel(16);
    let writer = pool(
        BackendFailureMode::L1Only,
        Announcing::new(dir.path(), &channel, &BROKEN),
    );
    let ttl = Duration::from_millis(1);
    writer.insert(order(Some("a"), 0)).await.unwrap();
    writer.insert_with_ttl(order(None, 0), ttl).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(writer.get(&1), None);
    assert_eq!(writer.get_async(&1).await.unwrap(), None);
}
