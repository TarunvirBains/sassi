//! [`Punnu<T>`] — the typed in-memory pool.
//!
//! Holds `Arc<PunnuInner<T>>` so the public `Punnu<T>` is cheap to
//! clone and shareable across tasks; every clone observes the same
//! identity map, the same event stream, and the same configuration.
//!
//! # Concurrency
//!
//! L1 uses immutable snapshots published through [`arc_swap::ArcSwap`].
//! Reads load one snapshot and never coordinate with writers; writes
//! prepare a new snapshot under a small synchronous coordinator and
//! publish it atomically.

#[cfg(feature = "serde")]
use crate::backend::{BackendInvalidation, BackendKeyspace, BackendRuntime, CacheBackend};
use crate::cacheable::Cacheable;
use crate::error::BackendError;
use crate::error::{FetchError, InsertError};
#[cfg(feature = "serde")]
use crate::error::{PunnuSnapshotError, WireFormatError};
use crate::executor::{DefaultExecutor, PunnuExecutor};
use crate::predicate::MemQ;
#[cfg(feature = "serde")]
use crate::punnu::config::retry_delay_for_attempt;
use crate::punnu::config::{
    BackendFailureMode, CacheTier, OnConflict, PunnuConfig, record_metric_safely,
};
use crate::punnu::delta::{DeltaApplyStats, DeltaResult};
#[cfg(any(
    all(feature = "runtime-tokio", not(target_arch = "wasm32")),
    all(feature = "runtime-wasm", target_arch = "wasm32"),
))]
use crate::punnu::delta_refresh::RefreshSubscription;
use crate::punnu::delta_refresh::{DeltaPunnuFetcher, DeltaRefreshHandle};
use crate::punnu::events::{EventReason, InvalidationReason, PunnuEvent};
use crate::punnu::eviction::choose_sampled_lru_victim;
use crate::punnu::refresh::{PunnuFetcher, RefreshHandle, RefreshMode};
use crate::punnu::scope::PunnuScope;
use crate::punnu::single_flight::InFlightRegistry;
use crate::punnu::state::{Entry, L1State};
#[cfg(any(
    all(feature = "runtime-tokio", not(target_arch = "wasm32")),
    all(feature = "runtime-wasm", target_arch = "wasm32"),
))]
use crate::punnu::ttl::spawn_sweep;
use crate::punnu::write::PreparedWrite;
use crate::time::Instant;
use crate::watermark::DeltaSyncCacheable;
#[cfg(feature = "serde")]
use crate::wire::WireForm;
use arc_swap::ArcSwap;
#[cfg(feature = "serde")]
use futures::{FutureExt, StreamExt};
#[cfg(feature = "serde")]
use serde::{Serialize, de::DeserializeOwned};
#[cfg(feature = "serde")]
use std::collections::BTreeSet;
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
#[cfg(any(
    feature = "serde",
    all(feature = "runtime-tokio", not(target_arch = "wasm32")),
    all(feature = "runtime-wasm", target_arch = "wasm32"),
))]
use tokio::sync::Notify;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

#[cfg(test)]
type AfterPublishHook = Arc<dyn Fn() + Send + Sync + 'static>;
#[cfg(test)]
type BeforeL1StoreHook = Arc<dyn Fn() + Send + Sync + 'static>;
#[cfg(test)]
type BeforeFetchL1CommitHook = Arc<dyn Fn() + Send + Sync + 'static>;
#[cfg(all(test, feature = "serde"))]
type BeforeRestoreEnterCoordHook = Arc<dyn Fn() + Send + Sync + 'static>;

#[cfg(feature = "serde")]
const BACKEND_LISTENER_OWNER_CHECK_INTERVAL: Duration = Duration::from_millis(50);

#[cfg(all(
    test,
    any(
        all(feature = "runtime-tokio", not(target_arch = "wasm32")),
        all(feature = "runtime-wasm", target_arch = "wasm32"),
    )
))]
struct SweepCandidatePause {
    collected: Arc<Notify>,
    resume: Arc<Notify>,
}

/// Typed in-memory pool — the cache primitive. See module-level docs
/// for concurrency and identity-map contract.
///
/// `Punnu<T>` is a thin handle around an `Arc<PunnuInner<T>>`; cloning
/// a `Punnu<T>` clones the `Arc`, not the underlying state. Multiple
/// clones observe the same identity map, the same event stream, and
/// the same configuration. This is the intended sharing pattern —
/// hand `Punnu<T>` clones to request handlers, background tasks, and
/// scopes alike.
///
/// # Lifecycle
///
/// 1. Construct via [`Punnu::builder`].
/// 2. [`Punnu::insert`] (uses [`PunnuConfig::default_ttl`]) or
///    [`Punnu::insert_with_ttl`] (per-entry TTL override) entries.
/// 3. [`Punnu::get`] entries by id (synchronous; lazy TTL check).
/// 4. [`Punnu::invalidate`] entries explicitly, or let LRU / TTL
///    pressure evict them.
/// 5. Subscribe to [`Punnu::events`] for an observability stream.
///
/// Drop the last `Punnu<T>` clone to release the inner state — the
/// optional background TTL sweep task uses `Arc::downgrade` and
/// exits cleanly when the strong count reaches zero.
pub struct Punnu<T: Cacheable> {
    inner: Arc<PunnuInner<T>>,
}

impl<T: Cacheable> Clone for Punnu<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

/// Internal shared state — held behind `Arc` so `Punnu<T>` is cheaply
/// cloneable.
///
/// `pub(crate)` so the sweep task and the (future) scope handle can
/// observe state directly without going through `Punnu<T>`.
pub(crate) struct PunnuInner<T: Cacheable> {
    /// Published L1 identity-map snapshot. Readers load this directly
    /// and never acquire the write coordinator.
    pub(crate) l1: ArcSwap<L1State<T>>,

    /// Serialises externally observable commits: snapshot publish,
    /// event broadcast, and metrics recording. Writers acquire this
    /// before `write_coord`, which prevents a later writer from
    /// publishing or emitting ahead of an earlier committed mutation.
    pub(crate) commit_coord: Mutex<()>,

    /// Serialises the short snapshot state write so each mutation
    /// prepares from the latest committed state and publishes exactly
    /// one successor.
    pub(crate) write_coord: Mutex<()>,

    /// Test-only hook fired after publishing a snapshot and before
    /// emitting its events. Unit tests use this to deterministically
    /// exercise commit/event ordering races without exposing a public
    /// synchronization surface.
    #[cfg(test)]
    after_publish_hook: Mutex<Option<AfterPublishHook>>,
    #[cfg(test)]
    before_l1_store_hook: Mutex<Option<BeforeL1StoreHook>>,
    #[cfg(test)]
    before_fetch_l1_commit_hook: Mutex<Option<BeforeFetchL1CommitHook>>,
    /// Test-only hook fired by `restore_entries_postcard` after the
    /// decoded snapshot has been normalized but before the restore
    /// enters its checked write coordinator. Lets unit tests acquire a
    /// strict backend insert reservation between validation and the
    /// in-coordinator strict-reservation re-check.
    #[cfg(all(test, feature = "serde"))]
    before_restore_enter_coord_hook: Mutex<Option<BeforeRestoreEnterCoordHook>>,

    /// Monotonic access marker used by sampled-LRU eviction.
    pub(crate) access_clock: AtomicU64,

    /// RNG used only by snapshot writers when capacity pressure needs
    /// a sampled-LRU victim.
    pub(crate) eviction_rng: Mutex<fastrand::Rng>,

    /// Lossy-by-design event channel; see
    /// [`crate::punnu::PunnuEvent`].
    pub(crate) events: broadcast::Sender<PunnuEvent<T>>,

    /// Configuration captured at build time. Held by reference via
    /// [`Punnu::config`]; not mutated after construction.
    pub(crate) config: PunnuConfig,

    /// Runtime primitives — `spawn`, `sleep`, `now`. Kept behind a trait so
    /// native and WASM targets can share scheduling and clock call sites.
    pub(crate) executor: Arc<dyn PunnuExecutor>,

    /// Optional L2 backend adapter. `None` is the default L1-only
    /// shape.
    #[cfg(feature = "serde")]
    pub(crate) backend: Option<Arc<dyn BackendRuntime<T>>>,

    /// Same-id reservation table for strict backend write-through.
    ///
    /// Used only while `BackendFailureMode::Error` is performing the
    /// backend write before publishing to L1. It prevents a same-id
    /// public insert from winning L1 while the first writer is waiting
    /// on L2, which would otherwise let a returned `Conflict` leave a
    /// mutated backend behind.
    #[cfg(feature = "serde")]
    backend_strict_insert_ids: Mutex<BTreeSet<T::Id>>,
    #[cfg(feature = "serde")]
    backend_strict_insert_released: Notify,

    /// Ids whose L2 backend value is locally untrusted after a best-effort
    /// invalidation failure. Suppresses `get_async` backend rehydration until a
    /// later backend write/delete for that id succeeds, independent of L1 LRU
    /// capacity.
    #[cfg(feature = "serde")]
    backend_read_suppressed_ids: Mutex<BTreeSet<T::Id>>,

    /// Readiness signal fired on the sweep task's first poll, *before*
    /// the first sleep. Tests `await` this before
    /// `tokio::time::advance(...)` to guarantee the sleep is
    /// registered against the test's virtual clock. `None` when no
    /// sweep is configured (the field is still allocated to keep the
    /// struct shape stable; `pub(crate)` so the test-helper accessor
    /// on `Punnu<T>` can reach it). Closes
    /// <https://github.com/TarunvirBains/sassi/issues/4>.
    #[cfg(any(
        all(feature = "runtime-tokio", not(target_arch = "wasm32")),
        all(feature = "runtime-wasm", target_arch = "wasm32"),
    ))]
    pub(crate) sweep_initialised: Option<Arc<Notify>>,

    /// Test-only pause point for the candidate-then-prepare sweep race.
    /// When set, the next sweep tick that collects at least one expired
    /// candidate notifies `collected` and waits on `resume` before it
    /// enters the coordinated prepare path.
    #[cfg(all(
        test,
        any(
            all(feature = "runtime-tokio", not(target_arch = "wasm32")),
            all(feature = "runtime-wasm", target_arch = "wasm32"),
        )
    ))]
    sweep_candidate_pause: Mutex<Option<SweepCandidatePause>>,

    /// Single-flight in-flight fetch registry — deduplicates
    /// concurrent [`Punnu::get_or_fetch`] callers for the same id so
    /// the consumer's fetcher closure runs exactly once per cold
    /// fetch. See [`crate::punnu::single_flight`] for the cancellation
    /// contract.
    pub(crate) in_flight: InFlightRegistry<T>,
}

/// Counts returned after a successful Punnu entries restore.
///
/// Restore replaces the receiving pool's L1 entries from a snapshot
/// using whole-pool replace semantics. The counts describe the visible
/// effect on the resident identity map at publish time:
///
/// - `inserted` — ids absent before restore that the snapshot installed.
/// - `updated` — non-expired resident ids whose value was replaced by the
///   snapshot's entry.
/// - `removed` — non-expired resident ids dropped because the snapshot
///   did not include them.
///
/// Resident ids whose TTL had already elapsed before restore are not
/// counted as `removed` — they were already absent to readers and the
/// restore reclaims their slots silently.
#[cfg(feature = "serde")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PunnuRestoreStats {
    /// Number of ids that were absent before restore and present after restore.
    pub inserted: usize,
    /// Number of ids that were present before restore and replaced during restore.
    pub updated: usize,
    /// Number of non-expired resident ids removed because they were absent from the snapshot.
    pub removed: usize,
}

/// Snapshot shape selector for [`Punnu::snapshot_postcard`].
///
/// The default is [`SnapshotMode::EntriesOnly`], which produces a
/// values-only byte stream identical to
/// [`Punnu::export_entries_postcard`]. Adopters that need to preserve
/// the source pool's remaining TTLs and sampled-LRU recency across the
/// snapshot boundary can opt in to
/// [`SnapshotMode::WithInternalState`].
///
/// Marked `#[non_exhaustive]` so future modes can be added without a
/// breaking change.
#[cfg(feature = "serde")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum SnapshotMode {
    /// Entries only. The snapshot carries values; TTL deadlines, LRU
    /// epochs, and other process-local state are *not* exported. The
    /// receiving pool applies its own [`PunnuConfig::default_ttl`] and
    /// fresh LRU epochs to every restored entry. This is the default
    /// because it is the right shape for typical "save my cached
    /// values" workflows.
    ///
    /// [`PunnuConfig::default_ttl`]: crate::punnu::PunnuConfig::default_ttl
    #[default]
    EntriesOnly,

    /// Entries plus per-entry internal-state hints (remaining TTL and
    /// relative sampled-LRU recency rank).
    ///
    /// On restore, an entry's remaining TTL is added to the receiving
    /// pool's monotonic clock to derive a new absolute deadline; the
    /// receiving pool's [`PunnuConfig::default_ttl`] is *not* applied
    /// when an explicit hint is present. Relative LRU ranks are mapped
    /// into the receiving pool's access-clock space so the snapshot's
    /// sampled-LRU eviction priority survives the boundary.
    ///
    /// Internal-state hints are advisory: backend handles, listeners,
    /// single-flight in-flight registry entries, watermark/refresh
    /// handle state, and other runtime-bound state are intentionally
    /// not part of the snapshot. See [`Punnu::snapshot_postcard`] for
    /// the complete boundary.
    ///
    /// [`PunnuConfig::default_ttl`]: crate::punnu::PunnuConfig::default_ttl
    WithInternalState,
}

/// Internal-state envelope version. Independent from
/// [`crate::wire::WIRE_FORMAT_MAJOR`]: the wire major guards the shared
/// header (magic, kind discriminator, type name); the envelope version
/// guards the body shape so internal-state evolution can be released without
/// rejecting entries-only snapshots that share the same wire major.
#[cfg(feature = "serde")]
const PUNNU_INTERNAL_SNAPSHOT_VERSION: u16 = 1;

#[cfg(feature = "serde")]
const REMAINING_TTL_TAG_NONE: u8 = 0;
#[cfg(feature = "serde")]
const REMAINING_TTL_TAG_MILLIS: u8 = 1;
#[cfg(feature = "serde")]
const HINT_METADATA_LEN: usize = 1 /* tag */ + 8 /* ms */ + 4 /* rank */;

impl<T: Cacheable> Punnu<T> {
    /// Begin building a [`Punnu<T>`]. See [`PunnuBuilder`].
    ///
    /// # Example
    ///
    /// ```
    /// use sassi::Punnu;
    ///
    /// # struct User { id: i64 }
    /// # impl sassi::Cacheable for User {
    /// #     type Id = i64;
    /// #     type Fields = UserFields;
    /// #     fn id(&self) -> i64 { self.id }
    /// #     fn fields() -> UserFields { UserFields }
    /// # }
    /// # #[derive(Default)] struct UserFields;
    /// let pool: Punnu<User> = Punnu::builder().build();
    /// ```
    pub fn builder() -> PunnuBuilder<T> {
        PunnuBuilder::new()
    }

    /// Insert a value into the pool.
    ///
    /// Identity-map semantics: the entry is keyed by `value.id()`.
    /// Expired resident entries are treated as absent during the
    /// write, removed silently from the new snapshot, and do not
    /// trigger conflict handling or TTL events. If a non-expired
    /// entry with the same id is already cached, behaviour follows
    /// [`PunnuConfig::on_conflict`]:
    ///
    /// - [`OnConflict::LastWriteWins`] (default) — the new value
    ///   replaces the existing one; emits
    ///   [`PunnuEvent::Insert`].
    /// - [`OnConflict::Reject`] — returns
    ///   [`InsertError::Conflict`]; the existing entry is left in
    ///   place.
    /// - [`OnConflict::Update`] — the new value replaces the existing
    ///   one; emits [`PunnuEvent::Update`] carrying both the old and
    ///   the new value.
    ///
    /// If the insert pushes the LRU past `lru_size`, sampled-LRU
    /// pressure evicts a resident entry and an
    /// [`EventReason::LruEvict`] event fires before the
    /// `Insert` / `Update` event.
    ///
    /// `async` because attached L2 backend write-through is async; the
    /// L1-only path resolves immediately.
    ///
    /// # Errors
    ///
    /// - [`InsertError::Conflict`] if [`OnConflict::Reject`] is
    ///   configured and a non-expired entry with the id already
    ///   exists.
    /// - [`InsertError::BackendFailed`] / [`InsertError::Serialization`]
    ///   when an attached L2 backend fails under a strict failure mode.
    ///
    /// # TTL
    ///
    /// Uses [`PunnuConfig::default_ttl`] when set, otherwise the entry
    /// has no expiry deadline. Per-entry overrides go through
    /// [`Punnu::insert_with_ttl`].
    pub async fn insert(&self, value: T) -> Result<Arc<T>, InsertError> {
        let ttl = self.inner.config.default_ttl;
        let arc = Arc::new(value);
        self.insert_arc_internal(arc, ttl).await
    }

    /// Insert with an explicit TTL — overrides
    /// [`PunnuConfig::default_ttl`] for this entry. Pass any large
    /// duration (e.g., `Duration::MAX`) to effectively disable TTL
    /// for this entry without touching the pool's default; durations
    /// that exceed the target clock's representable range saturate to
    /// "no expiry."
    ///
    /// All other semantics match [`Punnu::insert`] — identity-map,
    /// `OnConflict` policy, LRU pressure, event emission. The `ttl`
    /// is added to `Instant::now()` at the moment of insert; clock
    /// adjustments after insert do not change the deadline.
    pub async fn insert_with_ttl(&self, value: T, ttl: Duration) -> Result<Arc<T>, InsertError> {
        let arc = Arc::new(value);
        self.insert_arc_internal(arc, Some(ttl)).await
    }

    /// Deserialize a value from Sassi's binary wire container and
    /// insert it into the pool.
    ///
    /// This is the entry point for bytes that crossed a process,
    /// runtime, or transport boundary. The payload must be encoded by
    /// [`crate::wire::to_vec`]; incompatible wire-format majors,
    /// kind/type-name mismatches, and unsupported flags are rejected
    /// from the fixed binary header before any postcard payload bytes
    /// are decoded.
    ///
    /// All normal [`Punnu::insert`] semantics still apply after
    /// deserialization: conflict handling, TTL defaults, LRU pressure,
    /// backend write-through, events, and metrics.
    ///
    /// # Errors
    ///
    /// - [`InsertError::WireFormat`] if the bytes are not a valid
    ///   Sassi binary wire container for `T`, or if the wire major,
    ///   kind, flags, or type name reject the payload at the header.
    /// - Any error that [`Punnu::insert`] can return after the value
    ///   has been deserialized.
    #[cfg(feature = "serde")]
    pub async fn insert_serialized(&self, bytes: &[u8]) -> Result<Arc<T>, InsertError>
    where
        T: WireForm,
    {
        let value = crate::wire::from_slice(bytes)?;
        self.insert(value).await
    }

    /// Internal insert — shared by `insert` and `insert_with_ttl`.
    /// `ttl` is the absolute TTL applied to this entry (`None` means
    /// no expiry).
    async fn insert_arc_internal(
        &self,
        arc: Arc<T>,
        ttl: Option<Duration>,
    ) -> Result<Arc<T>, InsertError> {
        #[cfg(feature = "serde")]
        if let Some(backend) = &self.inner.backend {
            let id = arc.id();
            let keyspace = self.backend_keyspace();
            if matches!(
                self.inner.config.backend_failure_mode,
                BackendFailureMode::Error
            ) {
                let _guard = self.acquire_backend_strict_insert(&id).await;
                if self.live_conflict_for_reject(&id) {
                    return Err(InsertError::Conflict);
                }
                backend
                    .put(&keyspace, &id, arc.as_ref(), ttl)
                    .await
                    .map_err(InsertError::BackendFailed)?;
                self.clear_backend_read_suppression(&id);
                return self.insert_arc_l1(arc, ttl).await;
            }

            let inserted = self.insert_arc_l1(arc.clone(), ttl).await?;
            let backend_is_current = self
                .write_backend_after_l1(backend.as_ref(), &keyspace, &id, arc.as_ref(), ttl)
                .await;
            if backend_is_current {
                self.clear_backend_read_suppression(&id);
            }
            return Ok(inserted);
        }

        self.insert_arc_l1(arc, ttl).await
    }

    async fn insert_arc_l1(
        &self,
        arc: Arc<T>,
        ttl: Option<Duration>,
    ) -> Result<Arc<T>, InsertError> {
        let expires_at = self.expiry_deadline(ttl);
        let epoch = self.next_access_epoch();
        self.with_write_coordinator(|state| self.prepare_insert(state, arc, expires_at, epoch))
    }

    /// Synchronous L1 lookup. Returns `Some(Arc<T>)` if the id is
    /// cached and unexpired; `None` if it isn't cached **or** the
    /// entry's TTL has elapsed.
    ///
    /// On hit, refreshes the entry's sampled-LRU epoch with one
    /// relaxed atomic store on the snapshot entry.
    ///
    /// # TTL semantics (lazy expiry path)
    ///
    /// If the entry exists but `expires_at <= Instant::now()`:
    ///
    /// `None` is returned. The expired entry is left in the published
    /// snapshot until a writer or the background sweep removes it.
    /// Lazy expiry records miss/eviction metrics but emits no event.
    pub fn get(&self, id: &T::Id) -> Option<Arc<T>> {
        let snapshot = self.inner.l1.load();
        let Some(entry) = snapshot.get(id) else {
            self.metrics_record_miss();
            return None;
        };

        // Per-entry TTLs can override the pool default. Only read the
        // clock for a hit with a deadline.
        if entry
            .expires_at
            .is_some_and(|deadline| deadline <= self.inner.executor.now())
        {
            self.metrics_record_eviction(EventReason::TtlExpired);
            self.metrics_record_miss();
            return None;
        }

        entry.bump_access_epoch(self.next_access_epoch());
        self.metrics_record_hit(CacheTier::L1);
        Some(entry.value.clone())
    }

    /// Drop a single entry by id. No-op if the id is not cached.
    /// Emits [`PunnuEvent::Invalidate`] with the supplied reason
    /// (lifted into the wider [`EventReason`] taxonomy) when an entry
    /// was actually removed.
    ///
    /// Accepts only the [`InvalidationReason`] subset
    /// (`Manual` / `OnSave` / `OnDelete`) — system-internal reasons
    /// like LRU eviction or TTL expiry are constructed by sassi itself
    /// and surface on the event stream as [`EventReason::LruEvict`] /
    /// [`EventReason::TtlExpired`], not via this entry point.
    ///
    /// `async` because attached L2 backend invalidation is async; the
    /// L1-only path resolves immediately.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] only when an attached backend is
    /// configured with [`BackendFailureMode::Error`] and backend
    /// invalidation fails. In that strict mode L1 is left unchanged.
    /// In the default [`BackendFailureMode::L1Only`] and
    /// [`BackendFailureMode::Retry`] modes, backend invalidation
    /// failures are logged/recorded and the L1 invalidation remains
    /// successful. When that best-effort backend invalidation fails, this
    /// process suppresses future `get_async` L2 rehydration for the id until a
    /// later local backend write or local backend invalidation for the same id
    /// succeeds.
    pub async fn invalidate(
        &self,
        id: &T::Id,
        reason: InvalidationReason,
    ) -> Result<(), BackendError> {
        let reason = EventReason::from(reason);

        #[cfg(feature = "serde")]
        if self.strict_backend_errors_enabled() {
            let _guard = self.acquire_backend_strict_insert(id).await;
            self.invalidate_backend_strict(id).await?;
            self.clear_backend_read_suppression(id);
            self.invalidate_l1(id, reason);
            return Ok(());
        }

        #[cfg(feature = "serde")]
        let id_for_backend = id.clone();
        #[cfg(feature = "serde")]
        if self.inner.backend.is_some() {
            self.suppress_backend_read(&id_for_backend);
        }
        self.invalidate_internal(id, reason).await;
        #[cfg(feature = "serde")]
        if self.invalidate_backend_after_l1(&id_for_backend).await {
            self.clear_backend_read_suppression(&id_for_backend);
        }
        Ok(())
    }

    /// Internal invalidation entry point — accepts the full
    /// [`EventReason`] taxonomy so sassi-internal call sites (future
    /// backend-driven invalidation) can emit system-internal reasons
    /// without going through [`InvalidationReason`].
    ///
    /// Identical L1 semantics to [`Punnu::invalidate`] otherwise.
    /// `pub(crate)` so it cannot be used by external callers — that
    /// would defeat the public-vs-internal split that motivates the
    /// two enums.
    pub(crate) async fn invalidate_internal(&self, id: &T::Id, reason: EventReason) {
        #[cfg(feature = "serde")]
        let _guard = if self.strict_backend_errors_enabled() {
            Some(self.acquire_backend_strict_insert(id).await)
        } else {
            None
        };

        self.invalidate_l1(id, reason);
    }

    #[cfg(feature = "serde")]
    pub(crate) async fn invalidate_all_internal(&self, reason: EventReason) {
        self.wait_for_backend_strict_inserts_empty().await;
        self.with_write_coordinator(|state| self.prepare_invalidate_all(state, reason));
    }

    fn invalidate_l1(&self, id: &T::Id, reason: EventReason) {
        let id = id.clone();
        self.with_write_coordinator(|state| self.prepare_invalidate(state, &id, reason));
    }

    /// Async lookup that checks L1 first, then the configured L2 backend.
    ///
    /// Backend hits are validated against the requested canonical id
    /// before they can enter L1. A backend that returns the wrong id is
    /// treated as corrupt data for this key and does not contaminate the
    /// resident identity map. If a prior best-effort invalidation failed for
    /// this id, the local pool treats the backend value as untrusted and returns
    /// `Ok(None)` without touching L2 until a later backend write or
    /// invalidation for the same id succeeds.
    #[cfg(feature = "serde")]
    pub async fn get_async(&self, id: &T::Id) -> Result<Option<Arc<T>>, BackendError> {
        if let Some(arc) = self.get(id) {
            return Ok(Some(arc));
        }

        let Some(backend) = &self.inner.backend else {
            return Ok(None);
        };
        if self.backend_read_suppressed(id) {
            return Ok(None);
        }
        let keyspace = self.backend_keyspace();
        let Some(value) = self
            .read_backend_with_policy(backend.as_ref(), &keyspace, id)
            .await?
        else {
            return Ok(None);
        };

        if value.id() != *id {
            return Err(BackendError::Serialization(format!(
                "backend returned mismatched id for {}",
                std::any::type_name::<T>()
            )));
        }

        self.metrics_record_hit(CacheTier::L2);
        Ok(Some(self.insert_arc_or_existing(Arc::new(value)).await))
    }

    /// Atomically apply a delta-sync batch to the L1 identity map.
    ///
    /// `items` are upserted by canonical id and `tombstones` are true
    /// deletes against the whole resident identity map. Absence from
    /// `items` never deletes a resident entry; use a tombstone for
    /// source-of-truth deletes. When the same id appears in both
    /// collections, the tombstone wins and the item is skipped before
    /// conflict checks, event emission, or `applied_items` accounting.
    ///
    /// The delta is prepared from one snapshot and published with one
    /// atomic snapshot store. Events are emitted only after the new
    /// snapshot is visible, using the same commit path as inserts and
    /// invalidations.
    ///
    /// Duplicate item ids within one delta are coalesced before conflict
    /// checks; the last item wins unless its id is tombstoned. Under
    /// [`OnConflict::Reject`], only the live entry from the pre-delta
    /// snapshot is considered a conflict, so duplicate ids inside the
    /// same delta do not reject each other. `applied_items` and
    /// insert/update events describe values that survive into the final
    /// published snapshot after sampled-LRU pressure. `lru_evictions`
    /// counts previously visible resident ids removed by sampled-LRU;
    /// transient delta candidates dropped before publication are not
    /// observable and are not counted.
    ///
    /// If a strict L2 write-through insert is in flight for any id in
    /// the batch, the batch is left unapplied and
    /// [`DeltaApplyStats::backend_reserved_skips`] reports the number
    /// of blocked ids. Retry the delta later if the source is
    /// authoritative.
    pub fn apply_delta(&self, delta: DeltaResult<T>) -> DeltaApplyStats {
        self.with_write_coordinator(|state| self.prepare_apply_delta(state, delta))
    }

    pub(crate) fn apply_delta_recovering(
        &self,
        delta: DeltaResult<T>,
        recovered_ids: &HashSet<T::Id>,
    ) -> DeltaApplyStats
    where
        T: DeltaSyncCacheable,
    {
        self.with_write_coordinator(|state| {
            self.prepare_apply_delta_with_filter(state, delta, |state, id, value| {
                recovered_ids.contains(id)
                    && state
                        .get(id)
                        .is_some_and(|entry| entry.value.watermark() > value.watermark())
            })
        })
    }

    /// Start a fixed-interval refresh task for this pool.
    ///
    /// Scheduled ticks fetch and apply values in the background; fetch
    /// errors are logged and skipped so a transient source outage does
    /// not stop later ticks. [`RefreshHandle::refresh_now`] runs
    /// through the same background task and returns the fetch/apply
    /// result to the caller.
    ///
    /// [`RefreshMode::UpsertOnly`] is absence-safe for partial
    /// pollers: fetched rows are inserted or updated and absent
    /// resident ids are left in place. It is not same-id query
    /// isolation; if two refreshers return the same id, the pool keeps
    /// one canonical value according to [`PunnuConfig::on_conflict`].
    /// [`RefreshMode::Replace`] treats the fetched result as the
    /// complete authoritative set for the whole `Punnu<T>` and removes
    /// resident ids that are absent from the fetch.
    ///
    /// This helper updates the in-process L1 identity map. It does not
    /// publish L2 backend invalidations; backend-driven invalidation
    /// remains a namespace/type-wide mechanism, not a query refresh
    /// signal.
    ///
    /// # Panics
    ///
    /// Panics if `interval` is zero. On native `runtime-tokio` builds,
    /// panics if called outside an active Tokio runtime. If no target-
    /// compatible runtime feature is enabled, panics with a runtime-feature
    /// diagnostic. The required feature is `runtime-tokio` on native and
    /// `runtime-wasm` on wasm32.
    pub fn start_periodic_refresh<F>(
        &self,
        interval: Duration,
        fetcher: F,
        mode: RefreshMode,
    ) -> RefreshHandle
    where
        F: PunnuFetcher<T>,
    {
        assert!(
            !interval.is_zero(),
            "periodic refresh interval must be non-zero"
        );
        #[cfg(not(any(
            all(feature = "runtime-tokio", not(target_arch = "wasm32")),
            all(feature = "runtime-wasm", target_arch = "wasm32"),
        )))]
        {
            let _ = (&fetcher, mode);
            panic!(
                "Punnu::start_periodic_refresh requires `runtime-tokio` on native targets or \
                 `runtime-wasm` on wasm32"
            );
        }
        #[cfg(any(
            all(feature = "runtime-tokio", not(target_arch = "wasm32")),
            all(feature = "runtime-wasm", target_arch = "wasm32"),
        ))]
        {
            #[cfg(all(feature = "runtime-tokio", not(target_arch = "wasm32")))]
            if tokio::runtime::Handle::try_current().is_err() {
                panic!("Punnu::start_periodic_refresh requires an active Tokio runtime");
            }

            let fetcher = Arc::new(fetcher);
            let weak = Arc::downgrade(&self.inner);
            let (cancel_tx, cancel_rx) = watch::channel(false);
            let (trigger_tx, trigger_rx) = mpsc::channel(8);

            self.inner.executor.spawn(Box::pin(run_periodic_refresh(
                weak, fetcher, interval, mode, cancel_rx, trigger_rx,
            )));

            RefreshHandle {
                cancel: cancel_tx,
                trigger: trigger_tx,
            }
        }
    }

    /// Start a delta-sync refresh subscription for this pool.
    ///
    /// Each subscription owns its own watermark and in-flight slot. This
    /// lets multiple query-shaped fetchers upsert into the same identity
    /// map without a narrow query advancing another query's progress.
    /// Fetchers must treat delta watermarks as inclusive source cursors:
    /// query `>= since`, return boundary rows for identity deduplication,
    /// return rows that leave a query filter as updated items rather than
    /// tombstones, and use [`DeltaResult::with_high_watermark`] for
    /// delete-only progress.
    ///
    /// The watermark records source progress, not whether every fetched
    /// row remains resident in L1 after sampled-LRU or conflict policy.
    /// If the delta stream is authoritative for cached values, prefer
    /// [`OnConflict::LastWriteWins`] or [`OnConflict::Update`] over
    /// [`OnConflict::Reject`].
    ///
    /// # Panics
    ///
    /// Panics if `interval` is zero. On native `runtime-tokio` builds,
    /// panics if called outside an active Tokio runtime. If no target-
    /// compatible runtime feature is enabled, panics with a runtime-feature
    /// diagnostic. The required feature is `runtime-tokio` on native and
    /// `runtime-wasm` on wasm32.
    pub fn start_delta_refresh<F>(&self, interval: Duration, fetcher: F) -> DeltaRefreshHandle<T>
    where
        T: crate::DeltaSyncCacheable,
        F: DeltaPunnuFetcher<T>,
    {
        assert!(
            !interval.is_zero(),
            "delta refresh interval must be non-zero"
        );
        #[cfg(not(any(
            all(feature = "runtime-tokio", not(target_arch = "wasm32")),
            all(feature = "runtime-wasm", target_arch = "wasm32"),
        )))]
        {
            let _ = &fetcher;
            panic!(
                "Punnu::start_delta_refresh requires `runtime-tokio` on native targets or \
                 `runtime-wasm` on wasm32"
            );
        }
        #[cfg(any(
            all(feature = "runtime-tokio", not(target_arch = "wasm32")),
            all(feature = "runtime-wasm", target_arch = "wasm32"),
        ))]
        {
            #[cfg(all(feature = "runtime-tokio", not(target_arch = "wasm32")))]
            if tokio::runtime::Handle::try_current().is_err() {
                panic!("Punnu::start_delta_refresh requires an active Tokio runtime");
            }

            RefreshSubscription::spawn(self.clone(), interval, fetcher)
        }
    }

    /// Get-or-fetch convenience for the lazy-fetch-on-miss pattern.
    ///
    /// On L1 hit, returns the cached `Arc<T>` immediately (no fetcher
    /// invocation). On miss, calls `fetcher`; if it returns
    /// `Some(value)`, inserts the value into L1 (so a subsequent
    /// `get` is a hit) and returns `Some(arc)`. If the fetcher
    /// returns `None`, the cache is left untouched and `None` is
    /// returned — distinct from "fetch failed".
    ///
    /// # Canonical identity contract
    ///
    /// `get_or_fetch` is an identity fetch helper, not a query-result
    /// membership helper. The fetcher must resolve the requested
    /// canonical id. If it returns `Some(value)` where `value.id()`
    /// does not equal the requested id, Sassi returns
    /// [`FetchError::IdentityMismatch`] and does not cache the value.
    /// Auth-filtered, paginated, tenant-filtered, or query-specific fetchers
    /// should use caller-owned pool selection, a distinct wrapper type, a
    /// deliberately tenant-qualified id type, or the refresh/subscription APIs
    /// that carry explicit query state.
    ///
    /// # Single-flight coalescing
    ///
    /// Concurrent `get_or_fetch` calls for the same `id` deduplicate:
    /// exactly one fetcher runs per cold fetch, even when N callers
    /// race. Subsequent in-flight callers `await` the same
    /// [`futures::future::Shared`] future. On completion the registry
    /// slot is cleared and the result lands in L1.
    ///
    /// # Cancellation contract
    ///
    /// Four owner-loss cases, all deterministic:
    ///
    /// 1. **Originating caller drops, peers polling.** The fetch
    ///    stays alive while ≥1 peer awaits.
    /// 2. **All awaiters drop simultaneously.** Fetch is cancelled;
    ///    registry slot is cleared. Subsequent calls retry from cold.
    /// 3. **Fetcher panics.** Every awaiter receives
    ///    [`crate::error::FetchError::FetcherPanic`]. The registry
    ///    slot is cleared.
    /// 4. **Caller-imposed deadline.** Punnu does not impose one.
    ///    Wrap the call in `tokio::time::timeout(...)` for case 4 —
    ///    that surfaces as case 1 from the registry's perspective.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use sassi::Punnu;
    /// # struct User { id: i64 }
    /// # impl sassi::Cacheable for User {
    /// #     type Id = i64;
    /// #     type Fields = UserFields;
    /// #     fn id(&self) -> i64 { self.id }
    /// #     fn fields() -> UserFields { UserFields }
    /// # }
    /// # #[derive(Default)] struct UserFields;
    /// # async fn run(p: Punnu<User>) -> Result<(), sassi::FetchError> {
    /// let user = p.get_or_fetch(&42, |id| async move {
    ///     // Pretend this is a database call.
    ///     Ok::<_, sassi::FetchError>(Some(User { id }))
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub async fn get_or_fetch<F, Fut>(
        &self,
        id: &T::Id,
        fetcher: F,
    ) -> Result<Option<Arc<T>>, FetchError>
    where
        F: FnOnce(T::Id) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Option<T>, FetchError>> + Send + 'static,
    {
        // L1 fast path — also runs the lazy TTL check via `get`.
        if let Some(arc) = self.get(id) {
            return Ok(Some(arc));
        }

        // Time the fetch path end-to-end (registry attach + fetcher
        // run + L1 insert) so the latency includes coalescing
        // overhead. `record_fetch_latency` fires for
        // every `get_or_fetch` invocation that hits the slow path
        // (L1 miss). Hits don't pay fetch latency, so they don't
        // emit the histogram point.
        let start = self.inner.executor.now();

        // Single-flight coalescing on miss. The L1 insert runs
        // **inside** the shared future body via the `on_fetched`
        // callback — exactly once per fetch, regardless of how many
        // peers attached. Without this, every coalesced peer would
        // re-run `insert_arc_or_existing` after the await, multiplying
        // events / TTL deadlines / OnConflict evaluations.
        //
        // `on_fetched` returns the canonical `Arc<T>`: the freshly-
        // fetched one on the success path, or the already-cached
        // value when a non-expired entry beat us to the slot during
        // the fetch. The atomic `insert_arc_or_existing` handles
        // both the "fresh insert" and "existing entry, return it"
        // cases under one coordinated snapshot write — no expired-
        // conflict race.
        // `OnConflict` policy does not apply on this path:
        // `get_or_fetch`'s contract is "ensure the cache has
        // SOMETHING at this id, return it," not "follow the
        // configured insert policy on a fresh fetch."
        let inner_weak = Arc::downgrade(&self.inner);
        let on_fetched = move |_id: T::Id, arc: Arc<T>| {
            let inner_weak = inner_weak.clone();
            async move {
                // If the Punnu was dropped during the fetch, just
                // return the freshly-fetched Arc — it'll never reach
                // L1, but the originating caller still sees their
                // value.
                let Some(inner) = inner_weak.upgrade() else {
                    return arc;
                };
                Punnu { inner }.insert_arc_or_existing(arc).await
            }
        };
        let result = self
            .inner
            .in_flight
            .get_or_fetch(id, fetcher, on_fetched)
            .await;

        let elapsed = self.inner.executor.now() - start;
        self.metrics_record_fetch_latency(elapsed);

        result
    }

    /// Batch get-or-fetch. Splits `ids` into "already cached"
    /// (returned immediately) and "missing" (passed to
    /// `batch_fetcher` as a single call). Avoids N round-trips when
    /// the consumer naturally has a list of ids to resolve.
    ///
    /// # Single-flight semantics
    ///
    /// Within a single batch call, missing ids are deduplicated
    /// before the batch fetcher is invoked (input may contain dupes).
    /// Across concurrent batch calls, batch-level deduplication is
    /// **not** implemented in v0.1.0-beta.4 — two concurrent
    /// `get_or_fetch_many(&[1, 2, 3])` calls invoke the batch fetcher
    /// twice for the same set. Per-id single-flight coalescing across
    /// concurrent *individual* `get_or_fetch` calls still applies as
    /// usual; only the batch path skips the cross-batch dedup.
    ///
    /// # Result ordering
    ///
    /// The returned `Vec<Arc<T>>` does **not** preserve the input
    /// `ids` order. Hits come first (in the order they were found
    /// in L1), then fetched entries (in the order the batch fetcher
    /// returned them). Consumers needing positional lookup should
    /// build a `HashMap<T::Id, Arc<T>>` from the result.
    ///
    /// # Canonical identity contract
    ///
    /// `get_or_fetch_many` is a batch canonical-id fetch helper. The
    /// batch fetcher may return any subset of the requested missing
    /// ids, but every returned `T::id()` must be in that missing-id
    /// set. If the fetcher returns an unsolicited id, Sassi returns
    /// [`FetchError::IdentityMismatch`] before mutating L1. Duplicate
    /// returned ids are deduplicated deterministically before insert.
    /// Do not use this API to encode query/page/filter membership; use
    /// caller-owned pool selection, a distinct wrapper type, a deliberately
    /// tenant-qualified id type, or the refresh APIs that carry explicit query
    /// state.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use sassi::Punnu;
    /// # struct User { id: i64 }
    /// # impl sassi::Cacheable for User {
    /// #     type Id = i64;
    /// #     type Fields = UserFields;
    /// #     fn id(&self) -> i64 { self.id }
    /// #     fn fields() -> UserFields { UserFields }
    /// # }
    /// # #[derive(Default)] struct UserFields;
    /// # async fn run(p: Punnu<User>) -> Result<(), sassi::FetchError> {
    /// let users = p.get_or_fetch_many(&[1, 2, 3, 4, 5], |missing| async move {
    ///     // Pretend this is one batched DB call.
    ///     Ok::<_, sassi::FetchError>(missing.into_iter().map(|id| User { id }).collect())
    /// }).await?;
    /// # let _ = users; Ok(()) }
    /// ```
    pub async fn get_or_fetch_many<F, Fut>(
        &self,
        ids: &[T::Id],
        batch_fetcher: F,
    ) -> Result<Vec<Arc<T>>, FetchError>
    where
        F: FnOnce(Vec<T::Id>) -> Fut + Send,
        Fut: Future<Output = Result<Vec<T>, FetchError>> + Send,
    {
        // Split cached vs missing. We dedup the `missing` list so the
        // batch fetcher isn't asked for the same id twice within one
        // call (consumers may pass dupes; batch backends rarely
        // dedupe themselves).
        let mut hits = Vec::new();
        let mut missing: Vec<T::Id> = Vec::new();
        let mut seen_missing: std::collections::HashSet<T::Id> = std::collections::HashSet::new();
        for id in ids {
            if let Some(arc) = self.get(id) {
                hits.push(arc);
            } else if seen_missing.insert(id.clone()) {
                missing.push(id.clone());
            }
        }

        if missing.is_empty() {
            return Ok(hits);
        }

        // One batch fetch covers every missing id in this call. Separate batch
        // calls do not share in-flight work.
        let missing_set = seen_missing;
        let fetched = batch_fetcher(missing).await?;
        let mut deduped_fetched = Vec::with_capacity(fetched.len());
        let mut seen_returned: std::collections::HashSet<T::Id> = std::collections::HashSet::new();
        for value in fetched {
            let id = value.id();
            if !missing_set.contains(&id) {
                return Err(FetchError::IdentityMismatch {
                    type_name: std::any::type_name::<T>(),
                });
            }
            if seen_returned.insert(id) {
                deduped_fetched.push(value);
            }
        }

        if deduped_fetched.is_empty() {
            return Ok(hits);
        }

        let fetched_arcs = self.insert_many_for_fetch(deduped_fetched).await?;
        hits.extend(fetched_arcs);
        Ok(hits)
    }

    /// Insert a pre-built `Arc<T>` into L1 without cloning the
    /// inner value. Used by [`Punnu::get_or_fetch`] after a
    /// single-flight fetch — the fetcher returns `T`, single-flight
    /// wraps it in an `Arc<T>` for cheap multi-awaiter sharing, and
    /// this method threads the arc into L1 using the
    /// single-flight-specific "insert if absent or expired, otherwise
    /// return existing" policy.
    ///
    /// `pub(crate)` because consumers should use `insert` (which
    /// handles boxing); this is the internal escape hatch for the
    /// single-flight path.
    /// Single-flight insert variant: insert `arc` into L1 if the slot
    /// is empty *or holds an expired entry*; otherwise return the
    /// already-cached non-expired `Arc<T>`. Atomic under the write
    /// coordinator and one snapshot publish — no expired-conflict race
    /// window.
    ///
    /// Used by [`Punnu::get_or_fetch`]'s `on_fetched` callback.
    /// Resolves the BLOCK-M2 corner case where the consumer's
    /// `OnConflict::Reject` policy would otherwise collide with an
    /// entry that is expired but still resident: this method treats
    /// expired entries as absent and inserts the freshly-fetched
    /// value, satisfying `get_or_fetch`'s documented post-condition
    /// that a subsequent `get` hits.
    ///
    /// Returns the canonical `Arc<T>` — the freshly-inserted one if
    /// the slot was empty/expired, the existing one if a non-expired
    /// entry was present.
    ///
    /// `OnConflict` policy does not apply here. The behaviour is
    /// always "insert if absent or expired; else return existing" —
    /// `get_or_fetch`'s contract is "ensure the cache has SOMETHING
    /// at this id, return it," not "follow the configured insert
    /// policy."
    pub(crate) async fn insert_arc_or_existing(&self, arc: Arc<T>) -> Arc<T> {
        #[cfg(feature = "serde")]
        self.wait_for_backend_strict_insert(&arc.id()).await;
        loop {
            #[cfg(test)]
            self.run_before_fetch_l1_commit_hook();
            let ttl = self.inner.config.default_ttl;
            let expires_at = self.expiry_deadline(ttl);
            let epoch = self.next_access_epoch();
            match self.with_write_coordinator(|state| {
                self.prepare_insert_or_existing(state, arc.clone(), expires_at, epoch)
            }) {
                FetchInsertResult::Ready(arc) => return arc,
                FetchInsertResult::Blocked(id) => {
                    #[cfg(feature = "serde")]
                    self.wait_for_backend_strict_insert(&id).await;
                    #[cfg(not(feature = "serde"))]
                    {
                        let _ = id;
                    }
                }
            }
        }
    }

    async fn insert_many_for_fetch(&self, values: Vec<T>) -> Result<Vec<Arc<T>>, InsertError> {
        let values = values.into_iter().map(Arc::new).collect::<Vec<_>>();
        #[cfg(feature = "serde")]
        for value in &values {
            self.wait_for_backend_strict_insert(&value.id()).await;
        }

        loop {
            #[cfg(test)]
            self.run_before_fetch_l1_commit_hook();
            let prepared_values = values
                .iter()
                .map(|value| {
                    let value = value.clone();
                    let ttl = self.inner.config.default_ttl;
                    let expires_at = self.expiry_deadline(ttl);
                    let epoch = self.next_access_epoch();
                    (value, expires_at, epoch)
                })
                .collect::<Vec<_>>();

            match self
                .with_write_coordinator(|state| self.prepare_insert_many(state, prepared_values))
            {
                FetchManyInsertResult::Ready(result) => return result,
                FetchManyInsertResult::Blocked(id) => {
                    #[cfg(feature = "serde")]
                    self.wait_for_backend_strict_insert(&id).await;
                    #[cfg(not(feature = "serde"))]
                    {
                        let _ = id;
                    }
                }
            }
        }
    }

    #[cfg(test)]
    #[cfg_attr(
        not(all(feature = "serde", feature = "runtime-tokio")),
        allow(dead_code)
    )]
    fn set_before_fetch_l1_commit_hook(&self, hook: Option<BeforeFetchL1CommitHook>) {
        *self
            .inner
            .before_fetch_l1_commit_hook
            .lock()
            .expect("Punnu before-fetch-L1-commit test hook lock poisoned") = hook;
    }

    #[cfg(test)]
    fn run_before_fetch_l1_commit_hook(&self) {
        let hook = self
            .inner
            .before_fetch_l1_commit_hook
            .lock()
            .expect("Punnu before-fetch-L1-commit test hook lock poisoned")
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Number of entries currently in the L1.
    ///
    /// Snapshots the current size; concurrent inserts / invalidates
    /// against another `Punnu<T>` clone may change the value before
    /// the caller reads it. Suitable for diagnostics and tests, not
    /// for "is the entry I just inserted definitely visible?" checks
    /// — use `get` for that.
    pub fn len(&self) -> usize {
        self.inner.l1.load().len()
    }

    /// `true` iff [`Punnu::len`] is zero. Convenience predicate; same
    /// snapshot semantics as `len`.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Subscribe to the broadcast event stream.
    ///
    /// Each subscriber gets a fresh `Receiver` that observes events
    /// from this point forward — backfill of past events is not
    /// supported. Lossy under load: if the subscriber lags past
    /// [`PunnuConfig::event_channel_capacity`], the channel drops the
    /// oldest events and the next `recv` returns
    /// `RecvError::Lagged(skipped)`. The producer never blocks.
    pub fn events(&self) -> broadcast::Receiver<PunnuEvent<T>> {
        self.inner.events.subscribe()
    }

    /// Borrow the captured configuration.
    pub fn config(&self) -> &PunnuConfig {
        &self.inner.config
    }

    pub(crate) fn executor(&self) -> Arc<dyn PunnuExecutor> {
        self.inner.executor.clone()
    }

    /// Build an owned query scope over this pool.
    ///
    /// The scope captures a cloned `Punnu<T>` handle, not a borrow, so
    /// callers can move the query handle freely. The supplied
    /// operations remain lazy until a terminal method such as
    /// [`PunnuScope::collect`] or [`PunnuScope::iter`] runs.
    pub fn scope(&self, ops: impl Into<Vec<MemQ<T>>>) -> PunnuScope<T> {
        PunnuScope::new(Arc::new(self.clone()), ops)
    }

    /// Snapshot unexpired entries for an owned query scope.
    ///
    /// Scope collection is read-shaped: it skips expired entries but
    /// does not perform TTL cleanup or emit invalidation events. The
    /// public `get` path has the same no-cleanup lazy-expiry
    /// contract; physical removal is left to writers or the
    /// background sweep.
    pub(crate) fn snapshot_unexpired(&self) -> Vec<Arc<T>> {
        let now = self.inner.executor.now();
        let snapshot = self.inner.l1.load_full();
        snapshot
            .iter()
            .filter(|(_, entry)| !entry.is_expired_at(now))
            .map(|(_, entry)| entry.value.clone())
            .collect()
    }

    pub(crate) fn contains_unexpired(&self, id: &T::Id) -> bool {
        self.inner.l1.load().get(id).is_some_and(|entry| {
            entry
                .expires_at
                .is_none_or(|deadline| deadline > self.inner.executor.now())
        })
    }

    /// Test-only readiness handshake — resolves once the background
    /// TTL sweep task has been polled the first time and is parked on
    /// its initial `executor.sleep(interval)`. Tests `await` this
    /// before calling `tokio::time::advance(...)` so the sleep is
    /// guaranteed to be registered against the test's virtual clock.
    ///
    /// Returns `None` when no sweep was configured
    /// (`PunnuConfig::ttl_sweep_interval == None`) — the readiness
    /// signal only exists when there's a sweep to be ready about.
    ///
    /// `#[doc(hidden)]` because this is a test-helper escape hatch,
    /// not part of the v0.1 public surface. Tests in this crate
    /// import it; downstream code shouldn't.
    /// Closes <https://github.com/TarunvirBains/sassi/issues/4>.
    #[cfg(any(
        all(feature = "runtime-tokio", not(target_arch = "wasm32")),
        all(feature = "runtime-wasm", target_arch = "wasm32"),
    ))]
    #[doc(hidden)]
    pub fn _test_sweep_initialised(&self) -> Option<Arc<Notify>> {
        self.inner.sweep_initialised.clone()
    }

    #[cfg(all(
        test,
        any(
            all(feature = "runtime-tokio", not(target_arch = "wasm32")),
            all(feature = "runtime-wasm", target_arch = "wasm32"),
        )
    ))]
    fn pause_next_sweep_after_candidates_for_test(
        &self,
        collected: Arc<Notify>,
        resume: Arc<Notify>,
    ) {
        *self
            .inner
            .sweep_candidate_pause
            .lock()
            .expect("Punnu sweep-candidate test hook lock poisoned") =
            Some(SweepCandidatePause { collected, resume });
    }

    fn with_write_coordinator<R>(
        &self,
        prepare: impl FnOnce(L1State<T>) -> PreparedWrite<T, R>,
    ) -> R {
        let _commit_guard = self.inner.commit_coord.lock().expect(
            "Punnu L1 commit coordinator poisoned — a previous panic interrupted event emission",
        );
        let (events, result, post_len) = {
            let _guard = self.inner.write_coord.lock().expect(
                "Punnu L1 write coordinator poisoned — a previous panic interrupted a write",
            );
            let current = self.inner.l1.load_full();
            let prepared = prepare((*current).clone());
            #[cfg(debug_assertions)]
            prepared.state().assert_invariants();
            #[cfg(test)]
            self.run_before_l1_store_hook();
            let post_len = prepared.state().len();
            let (state, events, result) = prepared.into_parts();
            self.inner.l1.store(Arc::new(state));
            (events, result, post_len)
        };

        #[cfg(test)]
        self.run_after_publish_hook();
        self.emit_committed_events(events, post_len);
        result
    }

    #[cfg(test)]
    fn set_after_publish_hook(&self, hook: Option<AfterPublishHook>) {
        *self
            .inner
            .after_publish_hook
            .lock()
            .expect("Punnu after-publish test hook lock poisoned") = hook;
    }

    #[cfg(test)]
    #[cfg_attr(not(feature = "serde"), allow(dead_code))]
    fn set_before_l1_store_hook(&self, hook: Option<BeforeL1StoreHook>) {
        *self
            .inner
            .before_l1_store_hook
            .lock()
            .expect("Punnu before-L1-store test hook lock poisoned") = hook;
    }

    #[cfg(test)]
    fn run_before_l1_store_hook(&self) {
        let hook = self
            .inner
            .before_l1_store_hook
            .lock()
            .expect("Punnu before-L1-store test hook lock poisoned")
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    fn run_after_publish_hook(&self) {
        let hook = self
            .inner
            .after_publish_hook
            .lock()
            .expect("Punnu after-publish test hook lock poisoned")
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    fn prepare_insert(
        &self,
        mut state: L1State<T>,
        value: Arc<T>,
        expires_at: Option<Instant>,
        epoch: u64,
    ) -> PreparedWrite<T, Result<Arc<T>, InsertError>> {
        let id = value.id();
        let now = self.inner.executor.now();
        Self::remove_expired_entry(&mut state, &id, now);

        let existing = state.get(&id).cloned();
        if existing.is_some() && matches!(self.inner.config.on_conflict, OnConflict::Reject) {
            return PreparedWrite::new(state, Vec::new(), Err(InsertError::Conflict));
        }

        let entry = Arc::new(Entry::new(value.clone(), expires_at, epoch));
        state.insert_entry(id.clone(), entry);

        let write_event = match (existing, self.inner.config.on_conflict) {
            (Some(old), OnConflict::Update) => PunnuEvent::Update {
                old: old.value.clone(),
                new: value.clone(),
            },
            _ => PunnuEvent::Insert {
                value: value.clone(),
            },
        };

        let mut events = Vec::new();
        self.remove_expired_entries_for_capacity(&mut state, now);
        self.evict_to_capacity(&mut state, &mut events, Some(&id));
        events.push(write_event);

        PreparedWrite::new(state, events, Ok(value))
    }

    fn prepare_insert_many(
        &self,
        mut state: L1State<T>,
        values: Vec<(Arc<T>, Option<Instant>, u64)>,
    ) -> PreparedWrite<T, FetchManyInsertResult<T>> {
        let now = self.inner.executor.now();
        let original_state = state.clone();
        let mut events = Vec::new();
        let mut accepted = Vec::with_capacity(values.len());

        for (value, expires_at, epoch) in values {
            let id = value.id();
            Self::remove_expired_entry(&mut state, &id, now);

            #[cfg(feature = "serde")]
            if self.backend_strict_insert_reserved(&id) {
                return PreparedWrite::new(
                    original_state,
                    Vec::new(),
                    FetchManyInsertResult::Blocked(id),
                );
            }

            let existing = state.get(&id).cloned();
            if existing.is_some() && matches!(self.inner.config.on_conflict, OnConflict::Reject) {
                return PreparedWrite::new(
                    original_state,
                    Vec::new(),
                    FetchManyInsertResult::Ready(Err(InsertError::Conflict)),
                );
            }

            let entry = Arc::new(Entry::new(value.clone(), expires_at, epoch));
            state.insert_entry(id.clone(), entry);
            accepted.push((id, value, existing.map(|entry| entry.value.clone())));
        }

        self.remove_expired_entries_for_capacity(&mut state, now);
        let lru_victims = self.evict_ids_to_capacity(&mut state, None);
        events.extend(Self::visible_lru_events(&original_state, lru_victims, now));

        for (id, value, old) in &accepted {
            if state.get(id).is_none() {
                continue;
            }
            events.push(match (old, self.inner.config.on_conflict) {
                (Some(old), OnConflict::Update) => PunnuEvent::Update {
                    old: old.clone(),
                    new: value.clone(),
                },
                _ => PunnuEvent::Insert {
                    value: value.clone(),
                },
            });
        }

        let inserted = accepted
            .into_iter()
            .map(|(_id, value, _old)| value)
            .collect();

        PreparedWrite::new(state, events, FetchManyInsertResult::Ready(Ok(inserted)))
    }

    fn prepare_insert_or_existing(
        &self,
        mut state: L1State<T>,
        value: Arc<T>,
        expires_at: Option<Instant>,
        epoch: u64,
    ) -> PreparedWrite<T, FetchInsertResult<T>> {
        let id = value.id();
        let now = self.inner.executor.now();
        Self::remove_expired_entry(&mut state, &id, now);

        if let Some(existing) = state.get(&id).map(|entry| entry.value.clone()) {
            return PreparedWrite::new(state, Vec::new(), FetchInsertResult::Ready(existing));
        }

        #[cfg(feature = "serde")]
        if self.backend_strict_insert_reserved(&id) {
            return PreparedWrite::new(state, Vec::new(), FetchInsertResult::Blocked(id));
        }

        let entry = Arc::new(Entry::new(value.clone(), expires_at, epoch));
        state.insert_entry(id.clone(), entry);

        let mut events = Vec::new();
        self.remove_expired_entries_for_capacity(&mut state, now);
        self.evict_to_capacity(&mut state, &mut events, Some(&id));
        events.push(PunnuEvent::Insert {
            value: value.clone(),
        });

        PreparedWrite::new(state, events, FetchInsertResult::Ready(value))
    }

    fn prepare_invalidate(
        &self,
        mut state: L1State<T>,
        id: &T::Id,
        reason: EventReason,
    ) -> PreparedWrite<T, bool> {
        let now = self.inner.executor.now();
        if Self::remove_expired_entry(&mut state, id, now) {
            return PreparedWrite::new(state, Vec::new(), false);
        }

        let removed = state.remove_entry(id).is_some();
        let events = if removed {
            vec![PunnuEvent::Invalidate {
                id: id.clone(),
                reason,
            }]
        } else {
            Vec::new()
        };

        PreparedWrite::new(state, events, removed)
    }

    #[cfg(feature = "serde")]
    fn prepare_invalidate_all(
        &self,
        mut state: L1State<T>,
        reason: EventReason,
    ) -> PreparedWrite<T, usize> {
        let ids = state.keys.iter().cloned().collect::<Vec<_>>();
        let mut events = Vec::with_capacity(ids.len());
        for id in ids {
            if state.remove_entry(&id).is_some() {
                events.push(PunnuEvent::Invalidate { id, reason });
            }
        }
        let removed = events.len();
        PreparedWrite::new(state, events, removed)
    }

    fn prepare_apply_delta(
        &self,
        state: L1State<T>,
        delta: DeltaResult<T>,
    ) -> PreparedWrite<T, DeltaApplyStats> {
        self.prepare_apply_delta_with_filter(state, delta, |_, _, _| false)
    }

    fn prepare_apply_delta_with_filter(
        &self,
        mut state: L1State<T>,
        delta: DeltaResult<T>,
        mut skip_item: impl FnMut(&L1State<T>, &T::Id, &T) -> bool,
    ) -> PreparedWrite<T, DeltaApplyStats> {
        let now = self.inner.executor.now();
        let original_state = state.clone();
        let mut events = Vec::new();
        let mut stats = DeltaApplyStats::default();
        let DeltaResult {
            items, tombstones, ..
        } = delta;
        let mut normalized_items = BTreeMap::new();

        for value in items {
            let id = value.id();
            if !tombstones.contains(&id) {
                normalized_items.insert(id, value);
            }
        }

        #[cfg(feature = "serde")]
        {
            let reserved_skips = normalized_items
                .keys()
                .filter(|id| self.backend_strict_insert_reserved(id))
                .count()
                + tombstones
                    .iter()
                    .filter(|id| self.backend_strict_insert_reserved(id))
                    .count();
            if reserved_skips > 0 {
                stats.backend_reserved_skips = reserved_skips;
                return PreparedWrite::new(original_state, Vec::new(), stats);
            }
        }

        let mut accepted_items = BTreeMap::new();

        for (id, value) in normalized_items {
            Self::remove_expired_entry(&mut state, &id, now);

            let existing = state.get(&id).cloned();
            if existing.is_some() && matches!(self.inner.config.on_conflict, OnConflict::Reject) {
                continue;
            }
            if skip_item(&state, &id, &value) {
                continue;
            }

            let value = Arc::new(value);
            let expires_at = self.expiry_deadline(self.inner.config.default_ttl);
            let epoch = self.next_access_epoch();
            state.insert_entry(
                id.clone(),
                Arc::new(Entry::new(value.clone(), expires_at, epoch)),
            );
            accepted_items.insert(id, existing.map(|entry| entry.value.clone()));
        }

        let mut tombstone_events = Vec::new();
        for id in tombstones {
            if Self::remove_expired_entry(&mut state, &id, now) {
                continue;
            }
            if state.remove_entry(&id).is_some() {
                stats.tombstones_evicted += 1;
                tombstone_events.push(PunnuEvent::Invalidate {
                    id,
                    reason: EventReason::OnDelete,
                });
            }
        }

        self.remove_expired_entries_for_capacity(&mut state, now);
        let lru_victims = self.evict_ids_to_capacity(&mut state, None);
        let lru_events = Self::visible_lru_events(&original_state, lru_victims, now);
        stats.lru_evictions = lru_events.len();

        events.extend(tombstone_events);
        events.extend(lru_events);
        for (id, old) in accepted_items {
            let Some(final_entry) = state.get(&id) else {
                continue;
            };
            let value = final_entry.value.clone();
            stats.applied_items += 1;
            events.push(match (old, self.inner.config.on_conflict) {
                (Some(old), OnConflict::Update) => PunnuEvent::Update { old, new: value },
                _ => PunnuEvent::Insert { value },
            });
        }

        PreparedWrite::new(state, events, stats)
    }

    fn apply_refresh_items(&self, items: Vec<T>, mode: RefreshMode) -> bool {
        self.with_write_coordinator(|state| match mode {
            RefreshMode::UpsertOnly => self.prepare_refresh_upsert(state, items),
            RefreshMode::Replace => self.prepare_refresh_replace(state, items),
        })
    }

    fn prepare_refresh_upsert(
        &self,
        mut state: L1State<T>,
        items: Vec<T>,
    ) -> PreparedWrite<T, bool> {
        let now = self.inner.executor.now();
        let original_state = state.clone();
        let mut normalized_items = BTreeMap::new();
        for value in items {
            normalized_items.insert(value.id(), value);
        }

        #[cfg(feature = "serde")]
        if normalized_items
            .keys()
            .any(|id| self.backend_strict_insert_reserved(id))
        {
            return PreparedWrite::new(original_state, Vec::new(), true);
        }

        let mut accepted_items = BTreeMap::new();
        for (id, value) in normalized_items {
            Self::remove_expired_entry(&mut state, &id, now);
            let existing = state.get(&id).cloned();
            if existing.is_some() && matches!(self.inner.config.on_conflict, OnConflict::Reject) {
                continue;
            }
            let value = Arc::new(value);
            let expires_at = self.expiry_deadline(self.inner.config.default_ttl);
            let epoch = self.next_access_epoch();
            state.insert_entry(
                id.clone(),
                Arc::new(Entry::new(value.clone(), expires_at, epoch)),
            );
            accepted_items.insert(id, existing.map(|entry| entry.value.clone()));
        }

        self.remove_expired_entries_for_capacity(&mut state, now);
        let lru_victims = self.evict_ids_to_capacity(&mut state, None);
        let mut events = Self::visible_lru_events(&original_state, lru_victims, now);

        for (id, old) in accepted_items {
            let Some(final_entry) = state.get(&id) else {
                continue;
            };
            let value = final_entry.value.clone();
            events.push(self.refresh_write_event(old, value));
        }

        PreparedWrite::new(state, events, false)
    }

    fn prepare_refresh_replace(
        &self,
        mut state: L1State<T>,
        items: Vec<T>,
    ) -> PreparedWrite<T, bool> {
        let now = self.inner.executor.now();
        let original_state = state.clone();
        let mut normalized_items = BTreeMap::new();
        for value in items {
            normalized_items.insert(value.id(), value);
        }

        #[cfg(feature = "serde")]
        if normalized_items
            .keys()
            .any(|id| self.backend_strict_insert_reserved(id))
        {
            return PreparedWrite::new(original_state, Vec::new(), true);
        }

        let mut events = Vec::new();
        let resident_ids = state.keys.iter().cloned().collect::<Vec<_>>();
        for id in resident_ids {
            #[cfg(feature = "serde")]
            if self.backend_strict_insert_reserved(&id) {
                return PreparedWrite::new(original_state, Vec::new(), true);
            }
            if normalized_items.contains_key(&id) {
                continue;
            }
            if Self::remove_expired_entry(&mut state, &id, now) {
                continue;
            }
            if state.remove_entry(&id).is_some() {
                events.push(PunnuEvent::Invalidate {
                    id,
                    reason: EventReason::Manual,
                });
            }
        }

        let mut accepted_items = BTreeMap::new();
        for (id, value) in normalized_items {
            Self::remove_expired_entry(&mut state, &id, now);
            let existing = state.get(&id).cloned();
            if existing.is_some() && matches!(self.inner.config.on_conflict, OnConflict::Reject) {
                continue;
            }
            let value = Arc::new(value);
            let expires_at = self.expiry_deadline(self.inner.config.default_ttl);
            let epoch = self.next_access_epoch();
            state.insert_entry(
                id.clone(),
                Arc::new(Entry::new(value.clone(), expires_at, epoch)),
            );
            accepted_items.insert(id, existing.map(|entry| entry.value.clone()));
        }

        self.remove_expired_entries_for_capacity(&mut state, now);
        let lru_victims = self.evict_ids_to_capacity(&mut state, None);
        events.extend(Self::visible_lru_events(&original_state, lru_victims, now));

        for (id, old) in accepted_items {
            let Some(final_entry) = state.get(&id) else {
                continue;
            };
            let value = final_entry.value.clone();
            events.push(self.refresh_write_event(old, value));
        }

        PreparedWrite::new(state, events, false)
    }

    fn refresh_write_event(&self, old: Option<Arc<T>>, value: Arc<T>) -> PunnuEvent<T> {
        match (old, self.inner.config.on_conflict) {
            (Some(old), OnConflict::Update) => PunnuEvent::Update { old, new: value },
            _ => PunnuEvent::Insert { value },
        }
    }

    fn remove_expired_entry(state: &mut L1State<T>, id: &T::Id, now: Instant) -> bool {
        let expired = state.get(id).is_some_and(|entry| entry.is_expired_at(now));
        if expired {
            state.remove_entry(id);
        }
        expired
    }

    fn remove_expired_entries_for_capacity(&self, state: &mut L1State<T>, now: Instant) {
        if state.len() <= self.inner.config.lru_size {
            return;
        }

        let expired_ids = state
            .iter()
            .filter(|(_, entry)| entry.is_expired_at(now))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();

        for id in expired_ids {
            state.remove_entry(&id);
        }
    }

    fn evict_to_capacity(
        &self,
        state: &mut L1State<T>,
        events: &mut Vec<PunnuEvent<T>>,
        protected_id: Option<&T::Id>,
    ) -> usize {
        let victim_ids = self.evict_ids_to_capacity(state, protected_id);
        let evictions = victim_ids.len();
        events.extend(victim_ids.into_iter().map(|id| PunnuEvent::Invalidate {
            id,
            reason: EventReason::LruEvict,
        }));
        evictions
    }

    fn evict_ids_to_capacity(
        &self,
        state: &mut L1State<T>,
        protected_id: Option<&T::Id>,
    ) -> Vec<T::Id> {
        let mut victim_ids = Vec::new();
        while state.len() > self.inner.config.lru_size {
            let Some(victim_id) = self.choose_eviction_victim(state, protected_id) else {
                break;
            };
            state.remove_entry(&victim_id);
            victim_ids.push(victim_id);
        }
        victim_ids
    }

    fn visible_lru_events(
        original_state: &L1State<T>,
        victim_ids: Vec<T::Id>,
        now: Instant,
    ) -> Vec<PunnuEvent<T>> {
        victim_ids
            .into_iter()
            .filter(|id| {
                original_state
                    .get(id)
                    .is_some_and(|entry| !entry.is_expired_at(now))
            })
            .map(|id| PunnuEvent::Invalidate {
                id,
                reason: EventReason::LruEvict,
            })
            .collect()
    }

    fn choose_eviction_victim(
        &self,
        state: &L1State<T>,
        protected_id: Option<&T::Id>,
    ) -> Option<T::Id> {
        let sampled = {
            let mut rng = self
                .inner
                .eviction_rng
                .lock()
                .expect("Punnu L1 eviction RNG lock poisoned");
            choose_sampled_lru_victim(state, &mut rng)
        };

        match sampled {
            Some(id) if Self::is_protected(protected_id, &id) && state.len() > 1 => state
                .iter()
                .filter(|(candidate_id, _)| !Self::is_protected(protected_id, candidate_id))
                .min_by_key(|(_, entry)| entry.access_epoch())
                .map(|(candidate_id, _)| candidate_id.clone()),
            other => other,
        }
    }

    fn is_protected(protected_id: Option<&T::Id>, id: &T::Id) -> bool {
        matches!(protected_id, Some(protected) if protected == id)
    }

    fn expiry_deadline(&self, ttl: Option<Duration>) -> Option<Instant> {
        ttl.and_then(|d| self.inner.executor.now().checked_add(d))
    }

    fn emit_committed_events(&self, events: Vec<PunnuEvent<T>>, post_len: usize) {
        let mut record_lru_size = false;
        for event in events {
            let eviction_reason = match &event {
                PunnuEvent::Invalidate { reason, .. } => Some(*reason),
                PunnuEvent::Insert { .. } | PunnuEvent::Update { .. } => None,
            };
            record_lru_size = true;

            let _ = self.inner.events.send(event);
            if let Some(reason) = eviction_reason {
                self.metrics_record_eviction(reason);
            }
        }

        if record_lru_size {
            self.metrics_record_lru_size(post_len);
        }
    }

    /// Issue the next sampled-LRU access epoch.
    ///
    /// Epochs are monotonic and saturating: once the underlying
    /// [`AtomicU64`] counter would advance past [`u64::MAX`], further
    /// reads keep returning `u64::MAX`. Saturation is deliberate.
    /// Wrap-around would let a freshly accessed entry's epoch wrap back
    /// near `0` and look *older* than an entry last touched billions of
    /// reads ago, which would invert sampled-LRU eviction priority
    /// against the intended "evict the least-recently-accessed sampled
    /// id" semantics. Saturating instead keeps the bound stable: once the
    /// clock is at the ceiling, every subsequent access epoch is also at
    /// the ceiling, so newly-accessed entries are never less-recent than
    /// older ones — the worst case becomes "all entries within the
    /// ceiling band are equivalent under sampled-LRU", which is harmless
    /// (eviction degrades to random sampling) instead of inverted.
    ///
    /// At one billion accesses per second, exhausting `u64` takes
    /// roughly 585 years, so saturation in production is purely
    /// theoretical. Tests near `u64::MAX` exercise the boundary
    /// deterministically through [`Self::seed_access_clock_for_test`].
    ///
    /// Implementation note: the read uses a single relaxed
    /// compare-and-exchange loop. Once the counter reaches `u64::MAX`,
    /// the loop exits immediately without contention because the CAS
    /// pre-check sees the ceiling and returns it. Ordinary access epoch
    /// reads remain as cheap as the previous wrapping `fetch_add`.
    fn next_access_epoch(&self) -> u64 {
        let mut current = self.inner.access_clock.load(Ordering::Relaxed);
        loop {
            if current == u64::MAX {
                return u64::MAX;
            }
            let next = current.saturating_add(1);
            match self.inner.access_clock.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(observed) => current = observed,
            }
        }
    }

    /// Test-only hook that pre-seeds the sampled-LRU access clock so
    /// boundary conditions near [`u64::MAX`] can be exercised
    /// deterministically without firing billions of accesses.
    #[cfg(test)]
    pub(crate) fn seed_access_clock_for_test(&self, seed: u64) {
        self.inner.access_clock.store(seed, Ordering::Relaxed);
    }

    // ---------------------------------------------------------------
    // Metrics helpers — internal `record_*` shims that no-op when
    // `PunnuConfig::metrics` is `None`. Wired from the call sites
    // above (`get`, `insert_arc_internal`, `invalidate_internal`,
    // `get_or_fetch`). The shim pattern:
    //   - returns `()` so call sites can `.metrics_record_*()` on
    //     `&self` with no error handling.
    //   - reads `type_name` once via `std::any::type_name::<T>()`
    //     (zero runtime cost; resolved at compile time per generic
    //     instantiation). `type_name` is a metrics label, not a stable
    //     cross-version protocol id; wire-format keys use a different
    //     identifier.
    //   - the `if let Some(m) = ...` guard ensures the no-op path
    //     compiles to a single null-check at the call site.
    // ---------------------------------------------------------------

    fn metrics_record_hit(&self, tier: CacheTier) {
        if let Some(m) = &self.inner.config.metrics {
            record_metric_safely(|| m.record_hit(std::any::type_name::<T>(), tier));
        }
    }

    fn metrics_record_miss(&self) {
        if let Some(m) = &self.inner.config.metrics {
            record_metric_safely(|| m.record_miss(std::any::type_name::<T>()));
        }
    }

    fn metrics_record_eviction(&self, reason: EventReason) {
        if let Some(m) = &self.inner.config.metrics {
            record_metric_safely(|| m.record_eviction(std::any::type_name::<T>(), reason));
        }
    }

    fn metrics_record_lru_size(&self, size: usize) {
        if let Some(m) = &self.inner.config.metrics {
            record_metric_safely(|| m.record_lru_size(std::any::type_name::<T>(), size));
        }
    }

    fn metrics_record_fetch_latency(&self, duration: Duration) {
        if let Some(m) = &self.inner.config.metrics {
            record_metric_safely(|| m.record_fetch_latency(std::any::type_name::<T>(), duration));
        }
    }

    #[cfg(feature = "serde")]
    fn metrics_record_backend_error(&self, err: &BackendError) {
        if let Some(m) = &self.inner.config.metrics {
            record_metric_safely(|| m.record_backend_error(std::any::type_name::<T>(), err));
        }
    }

    #[cfg(feature = "serde")]
    fn backend_keyspace(&self) -> BackendKeyspace {
        BackendKeyspace::for_type::<T>(self.inner.config.namespace.as_deref())
    }

    #[cfg(feature = "serde")]
    fn live_conflict_for_reject(&self, id: &T::Id) -> bool {
        if !matches!(self.inner.config.on_conflict, OnConflict::Reject) {
            return false;
        }
        self.contains_unexpired(id)
    }

    #[cfg(feature = "serde")]
    fn strict_backend_errors_enabled(&self) -> bool {
        self.inner.backend.is_some()
            && matches!(
                self.inner.config.backend_failure_mode,
                BackendFailureMode::Error
            )
    }

    #[cfg(feature = "serde")]
    async fn acquire_backend_strict_insert(&self, id: &T::Id) -> BackendStrictInsertGuard<T> {
        loop {
            let notified = self.inner.backend_strict_insert_released.notified();
            if let Some(guard) = self.try_acquire_backend_strict_insert(id) {
                return guard;
            }
            notified.await;
        }
    }

    #[cfg(feature = "serde")]
    fn try_acquire_backend_strict_insert(&self, id: &T::Id) -> Option<BackendStrictInsertGuard<T>> {
        let _write_guard =
            self.inner.write_coord.lock().expect(
                "Punnu L1 write coordinator poisoned — a previous panic interrupted a write",
            );
        let mut active = self
            .inner
            .backend_strict_insert_ids
            .lock()
            .expect("Punnu backend strict-insert table lock poisoned");
        if active.insert(id.clone()) {
            return Some(BackendStrictInsertGuard {
                inner: self.inner.clone(),
                id: id.clone(),
            });
        }
        None
    }

    #[cfg(all(test, feature = "serde"))]
    fn acquire_backend_strict_insert_for_test(&self, id: &T::Id) -> BackendStrictInsertGuard<T> {
        loop {
            if let Some(guard) = self.try_acquire_backend_strict_insert(id) {
                return guard;
            }
            std::thread::yield_now();
        }
    }

    #[cfg(feature = "serde")]
    async fn wait_for_backend_strict_insert(&self, id: &T::Id) {
        loop {
            let notified = self.inner.backend_strict_insert_released.notified();
            if !self.backend_strict_insert_reserved(id) {
                return;
            }
            notified.await;
        }
    }

    #[cfg(feature = "serde")]
    fn backend_strict_insert_reserved(&self, id: &T::Id) -> bool {
        self.inner
            .backend_strict_insert_ids
            .lock()
            .expect("Punnu backend strict-insert table lock poisoned")
            .contains(id)
    }

    #[cfg(feature = "serde")]
    pub(crate) async fn wait_for_backend_strict_inserts_empty(&self) {
        loop {
            let notified = self.inner.backend_strict_insert_released.notified();
            if self
                .inner
                .backend_strict_insert_ids
                .lock()
                .expect("Punnu backend strict-insert table lock poisoned")
                .is_empty()
            {
                return;
            }
            notified.await;
        }
    }

    #[cfg(feature = "serde")]
    async fn read_backend_with_policy(
        &self,
        backend: &dyn BackendRuntime<T>,
        keyspace: &BackendKeyspace,
        id: &T::Id,
    ) -> Result<Option<T>, BackendError> {
        match self.inner.config.backend_failure_mode {
            BackendFailureMode::Error => backend.get(keyspace, id).await,
            BackendFailureMode::L1Only => match backend.get(keyspace, id).await {
                Ok(value) => Ok(value),
                Err(err) => {
                    self.log_backend_error(&err);
                    self.metrics_record_backend_error(&err);
                    Ok(None)
                }
            },
            BackendFailureMode::Retry { attempts } => {
                match self
                    .retry_backend_get(backend, keyspace, id, attempts)
                    .await
                {
                    Ok(value) => Ok(value),
                    Err(err) => {
                        self.log_backend_error(&err);
                        self.metrics_record_backend_error(&err);
                        Ok(None)
                    }
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    async fn retry_backend_get(
        &self,
        backend: &dyn BackendRuntime<T>,
        keyspace: &BackendKeyspace,
        id: &T::Id,
        attempts: u8,
    ) -> Result<Option<T>, BackendError> {
        for attempt in 1..=attempts {
            if attempt > 1 {
                self.inner
                    .executor
                    .sleep(jittered_delay(retry_delay_for_attempt(attempt)))
                    .await;
            }
            match backend.get(keyspace, id).await {
                Ok(value) => return Ok(value),
                Err(err) if is_retryable_backend_error(&err) && attempt < attempts => {}
                Err(err) => return Err(err),
            }
        }
        Ok(None)
    }

    /// Write `value` to the backend, or remove the entry it replaces when it
    /// has no stored form. Returns whether the backend is free of older values.
    #[cfg(feature = "serde")]
    async fn write_backend_after_l1(
        &self,
        backend: &dyn BackendRuntime<T>,
        keyspace: &BackendKeyspace,
        id: &T::Id,
        value: &T,
        ttl: Option<Duration>,
    ) -> bool {
        let result = match self.inner.config.backend_failure_mode {
            BackendFailureMode::L1Only => backend.put(keyspace, id, value, ttl).await,
            BackendFailureMode::Retry { attempts } => {
                self.retry_backend_put(backend, keyspace, id, value, ttl, attempts)
                    .await
            }
            BackendFailureMode::Error => return false,
        };

        let Err(err) = result else {
            return true;
        };
        self.log_backend_error(&err);
        self.metrics_record_backend_error(&err);
        if !matches!(
            err,
            BackendError::WireFormat(_) | BackendError::Serialization(_)
        ) {
            return false;
        }
        // No later write of this value can succeed, so the entry it replaces
        // would be read as current until it expires.
        self.suppress_backend_read(id);
        self.invalidate_backend_after_l1(id).await
    }

    #[cfg(feature = "serde")]
    async fn invalidate_backend_after_l1(&self, id: &T::Id) -> bool {
        let Some(backend) = &self.inner.backend else {
            return true;
        };
        let keyspace = self.backend_keyspace();
        let result = match self.inner.config.backend_failure_mode {
            BackendFailureMode::Retry { attempts } => {
                self.retry_backend_invalidate(backend.as_ref(), &keyspace, id, attempts)
                    .await
            }
            BackendFailureMode::L1Only | BackendFailureMode::Error => {
                backend.invalidate(&keyspace, id).await
            }
        };

        match result {
            Ok(()) => true,
            Err(err) => {
                self.log_backend_error(&err);
                self.metrics_record_backend_error(&err);
                false
            }
        }
    }

    #[cfg(feature = "serde")]
    fn backend_read_suppressed(&self, id: &T::Id) -> bool {
        self.inner
            .backend_read_suppressed_ids
            .lock()
            .expect("Punnu backend read-suppression table lock poisoned")
            .contains(id)
    }

    #[cfg(feature = "serde")]
    fn suppress_backend_read(&self, id: &T::Id) {
        self.inner
            .backend_read_suppressed_ids
            .lock()
            .expect("Punnu backend read-suppression table lock poisoned")
            .insert(id.clone());
    }

    #[cfg(feature = "serde")]
    fn clear_backend_read_suppression(&self, id: &T::Id) {
        self.inner
            .backend_read_suppressed_ids
            .lock()
            .expect("Punnu backend read-suppression table lock poisoned")
            .remove(id);
    }

    #[cfg(feature = "serde")]
    async fn invalidate_backend_strict(&self, id: &T::Id) -> Result<(), BackendError> {
        let Some(backend) = &self.inner.backend else {
            return Ok(());
        };
        let keyspace = self.backend_keyspace();
        backend.invalidate(&keyspace, id).await
    }

    #[cfg(feature = "serde")]
    async fn retry_backend_put(
        &self,
        backend: &dyn BackendRuntime<T>,
        keyspace: &BackendKeyspace,
        id: &T::Id,
        value: &T,
        ttl: Option<Duration>,
        attempts: u8,
    ) -> Result<(), BackendError> {
        for attempt in 1..=attempts {
            if attempt > 1 {
                self.inner
                    .executor
                    .sleep(jittered_delay(retry_delay_for_attempt(attempt)))
                    .await;
            }
            match backend.put(keyspace, id, value, ttl).await {
                Ok(()) => return Ok(()),
                Err(err) if is_retryable_backend_error(&err) && attempt < attempts => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    #[cfg(feature = "serde")]
    async fn retry_backend_invalidate(
        &self,
        backend: &dyn BackendRuntime<T>,
        keyspace: &BackendKeyspace,
        id: &T::Id,
        attempts: u8,
    ) -> Result<(), BackendError> {
        for attempt in 1..=attempts {
            if attempt > 1 {
                self.inner
                    .executor
                    .sleep(jittered_delay(retry_delay_for_attempt(attempt)))
                    .await;
            }
            match backend.invalidate(keyspace, id).await {
                Ok(()) => return Ok(()),
                Err(err) if is_retryable_backend_error(&err) && attempt < attempts => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    #[cfg(feature = "serde")]
    fn log_backend_error(&self, err: &BackendError) {
        tracing::warn!(
            type_name = std::any::type_name::<T>(),
            error = %err,
            "sassi backend operation failed"
        );
    }

    /// Export the pool's current unexpired L1 entries as a postcard-backed
    /// snapshot.
    ///
    /// The output is a Sassi binary wire container with the entries kind:
    /// the shared header validates the cached type name and wire major,
    /// and the body contains a deterministic count-prefixed sequence of
    /// postcard-encoded entries sorted by `T::Id`. Expired entries are
    /// skipped; TTL deadlines, LRU epochs, and other process-local state
    /// are not exported. The export captures one immutable L1 snapshot
    /// by cloning `Arc<T>` handles, so concurrent inserts or
    /// invalidations cannot disturb in-progress serialization.
    ///
    /// # Errors
    ///
    /// Returns [`WireFormatError::Codec`] if more than `u32::MAX` entries
    /// would need to be encoded, or if postcard fails to serialize an
    /// individual entry. Returns [`WireFormatError::MalformedHeader`] if
    /// `T::cache_type_name()` exceeds the header's `u16` length budget.
    #[cfg(feature = "serde")]
    pub fn export_entries_postcard(&self) -> Result<Vec<u8>, WireFormatError>
    where
        T: WireForm,
    {
        let mut entries = self.snapshot_unexpired();
        entries.sort_by_key(|entry| entry.id());
        let borrowed = entries.iter().map(Arc::as_ref).collect::<Vec<_>>();
        crate::wire::encode_punnu_entries::<T>(&borrowed)
    }

    /// Replace this pool's L1 entries from a postcard-backed entries snapshot.
    ///
    /// Restore is L1-only and synchronous. The receiving pool's
    /// [`PunnuConfig::default_ttl`] applies to every restored entry, LRU
    /// epochs are issued from the local access clock, and L1 events
    /// fire after the restored snapshot is published. Restore does not
    /// write through to L2 — callers that need to seed a backend from
    /// the same snapshot must use the existing async backend APIs.
    ///
    /// Restore validates the snapshot before mutating any L1 state:
    /// duplicate ids, type-name mismatch, malformed bytes, oversize
    /// entry counts, and in-flight strict backend writes are all
    /// rejected before the new snapshot is prepared. The strict
    /// backend-write check is repeated inside the write coordinator so
    /// a reservation that arrives between validation and publish still
    /// blocks the restore. Here "strict" means an active backend write
    /// reservation from a pool using [`BackendFailureMode::Error`]; it is
    /// a race guard, not a backend-seeding mechanism.
    ///
    /// Snapshot restore treats the incoming entries as authoritative
    /// whole-L1 state. It replaces same-id resident entries even when the
    /// receiving pool uses [`OnConflict::Reject`]; that conflict policy
    /// applies to ordinary inserts, not to restore.
    ///
    /// # Errors
    ///
    /// - [`PunnuSnapshotError::WireFormat`] if the byte stream is not a
    ///   valid Sassi entries snapshot for `T`.
    /// - [`PunnuSnapshotError::DuplicateId`] if the snapshot contains
    ///   the same id more than once.
    /// - [`PunnuSnapshotError::TooManyEntries`] if the snapshot
    ///   contains more entries than [`PunnuConfig::lru_size`].
    /// - [`PunnuSnapshotError::BackendWriteInFlight`] if any strict
    ///   backend write is in flight when the restore would publish.
    ///
    /// [`PunnuConfig::default_ttl`]: crate::punnu::PunnuConfig::default_ttl
    /// [`PunnuConfig::lru_size`]: crate::punnu::PunnuConfig::lru_size
    #[cfg(feature = "serde")]
    pub fn restore_entries_postcard(
        &self,
        bytes: &[u8],
    ) -> Result<PunnuRestoreStats, PunnuSnapshotError>
    where
        T: WireForm,
    {
        let (entry_count, body) = crate::wire::decode_punnu_entries_len::<T>(bytes)?;
        if entry_count > self.inner.config.lru_size {
            return Err(PunnuSnapshotError::TooManyEntries {
                entries: entry_count,
                limit: self.inner.config.lru_size,
            });
        }
        let entries = crate::wire::decode_punnu_entries_body::<T>(body, entry_count)?;
        let normalized = self.normalize_entries_restore(entries)?;

        #[cfg(test)]
        self.run_before_restore_enter_coord_hook();

        self.try_with_write_coordinator(|state| {
            let reserved = self.backend_strict_insert_count();
            if reserved > 0 {
                return Err(PunnuSnapshotError::BackendWriteInFlight { reserved });
            }
            Ok(self.prepare_entries_restore(state, normalized))
        })
    }

    /// Validate snapshot shape (capacity, duplicates) before any L1
    /// state is touched. Returned `BTreeMap` is canonicalized by id so
    /// the prepare path can iterate deterministically.
    #[cfg(feature = "serde")]
    fn normalize_entries_restore(
        &self,
        items: Vec<T>,
    ) -> Result<BTreeMap<T::Id, T>, PunnuSnapshotError> {
        if items.len() > self.inner.config.lru_size {
            return Err(PunnuSnapshotError::TooManyEntries {
                entries: items.len(),
                limit: self.inner.config.lru_size,
            });
        }

        let mut normalized = BTreeMap::new();
        for value in items {
            if normalized.insert(value.id(), value).is_some() {
                return Err(PunnuSnapshotError::DuplicateId);
            }
        }
        Ok(normalized)
    }

    /// Build the post-restore L1 state and event vector from a
    /// validated snapshot. Whole-pool replace semantics: ids absent
    /// from the snapshot are removed; ids present are inserted with
    /// fresh target-pool TTL/LRU epochs.
    #[cfg(feature = "serde")]
    fn prepare_entries_restore(
        &self,
        mut state: L1State<T>,
        normalized: BTreeMap<T::Id, T>,
    ) -> PreparedWrite<T, PunnuRestoreStats> {
        let now = self.inner.executor.now();
        let mut events = Vec::new();
        let mut removed = 0;
        let mut inserted = 0;
        let mut updated = 0;

        for id in state.keys.iter().cloned().collect::<Vec<_>>() {
            if normalized.contains_key(&id) {
                continue;
            }
            if Self::remove_expired_entry(&mut state, &id, now) {
                continue;
            }
            if state.remove_entry(&id).is_some() {
                removed += 1;
                events.push(PunnuEvent::Invalidate {
                    id,
                    reason: EventReason::Manual,
                });
            }
        }

        for (id, value) in normalized {
            Self::remove_expired_entry(&mut state, &id, now);
            let old = state.get(&id).map(|entry| entry.value.clone());
            let arc = Arc::new(value);
            let expires_at = self.expiry_deadline(self.inner.config.default_ttl);
            let epoch = self.next_access_epoch();
            state.insert_entry(
                id.clone(),
                Arc::new(Entry::new(arc.clone(), expires_at, epoch)),
            );
            match (old, self.inner.config.on_conflict) {
                (Some(old), OnConflict::Update) => {
                    updated += 1;
                    events.push(PunnuEvent::Update {
                        old,
                        new: arc.clone(),
                    });
                }
                (Some(_), _) => {
                    updated += 1;
                    events.push(PunnuEvent::Insert { value: arc.clone() });
                }
                (None, _) => {
                    inserted += 1;
                    events.push(PunnuEvent::Insert { value: arc.clone() });
                }
            }
        }

        debug_assert!(state.len() <= self.inner.config.lru_size);
        PreparedWrite::new(
            state,
            events,
            PunnuRestoreStats {
                inserted,
                updated,
                removed,
            },
        )
    }

    /// Snapshot the whole [`Punnu<T>`] cache for cross-process or
    /// cross-restart hydration.
    ///
    /// This is the entry point most adopters should use. The default
    /// [`SnapshotMode::EntriesOnly`] mode produces the same byte stream
    /// as [`Punnu::export_entries_postcard`] — values only, no
    /// process-local metadata — and is the right choice for routine
    /// "save my cached values" workflows. The opt-in
    /// [`SnapshotMode::WithInternalState`] mode additionally serializes
    /// per-entry hints (remaining TTL, relative LRU recency) so a
    /// receiving pool can preserve eviction priority and freshness
    /// across the snapshot boundary.
    ///
    /// What is *not* serialized in either mode:
    ///
    /// - Executor handles (`runtime-tokio` / `runtime-wasm` are
    ///   process-local).
    /// - Backend handles, backend invalidation listeners, and backend
    ///   strict-insert reservations.
    /// - Single-flight in-flight registry entries (active fetcher
    ///   futures).
    /// - Event broadcast subscribers.
    /// - [`crate::DeltaRefreshHandle`] and
    ///   [`crate::RefreshHandle`] state. Refresh handles are owned by
    ///   the consumer that called `start_periodic_refresh` /
    ///   `start_delta_refresh`; they hold their own watermark, recovery
    ///   queue, and single-flight slot which the pool itself does not
    ///   own. Restored pools receive no refresh handles; the consumer
    ///   re-attaches them after restore as needed.
    ///
    /// # Errors
    ///
    /// Returns [`WireFormatError`] for the same reasons
    /// [`Punnu::export_entries_postcard`] can fail: header overflow on a
    /// pathologically long type name, or postcard serialization failure
    /// for an entry. The with-hints mode adds no new failure modes
    /// beyond those.
    ///
    /// [`SnapshotMode::EntriesOnly`]: crate::SnapshotMode::EntriesOnly
    /// [`SnapshotMode::WithInternalState`]: crate::SnapshotMode::WithInternalState
    #[cfg(feature = "serde")]
    pub fn snapshot_postcard(&self, mode: SnapshotMode) -> Result<Vec<u8>, WireFormatError>
    where
        T: WireForm,
    {
        match mode {
            SnapshotMode::EntriesOnly => self.export_entries_postcard(),
            SnapshotMode::WithInternalState => self.export_entries_with_hints(),
        }
    }

    /// Restore from a Sassi snapshot byte stream produced by
    /// [`Punnu::snapshot_postcard`] (either mode).
    ///
    /// This is the inverse of [`Punnu::snapshot_postcard`]: it inspects
    /// the wire kind and dispatches to the appropriate restore path.
    /// Bytes from [`SnapshotMode::EntriesOnly`] are restored as if by
    /// [`Punnu::restore_entries_postcard`]; bytes from
    /// [`SnapshotMode::WithInternalState`] additionally apply the
    /// per-entry remaining-TTL and relative LRU hints.
    ///
    /// Restore is L1-only and synchronous in both modes, so it does not
    /// publish backend invalidations or write through to L2.
    ///
    /// # Errors
    ///
    /// In addition to the [`Punnu::restore_entries_postcard`] failure
    /// modes, restoring a with-hints snapshot can return
    /// [`PunnuSnapshotError::WireFormat`] with
    /// [`WireFormatError::Codec`] when the internal-state envelope
    /// version is incompatible with the current implementation, when
    /// the per-entry hint metadata is truncated, or when a hint tag
    /// byte is unknown. Type-name, kind, version, capacity,
    /// duplicate-id, and strict-backend-write-in-flight rejections
    /// share the same shape as the entries-only path.
    ///
    /// [`SnapshotMode::EntriesOnly`]: crate::SnapshotMode::EntriesOnly
    /// [`SnapshotMode::WithInternalState`]: crate::SnapshotMode::WithInternalState
    #[cfg(feature = "serde")]
    pub fn restore_postcard(&self, bytes: &[u8]) -> Result<PunnuRestoreStats, PunnuSnapshotError>
    where
        T: WireForm,
    {
        match crate::wire::peek_kind(bytes)? {
            crate::wire::KIND_PUNNU_ENTRIES => self.restore_entries_postcard(bytes),
            crate::wire::KIND_PUNNU_ENTRIES_WITH_HINTS => self.restore_entries_with_hints(bytes),
            other => Err(PunnuSnapshotError::WireFormat(
                WireFormatError::KindMismatch {
                    got: other,
                    expected: crate::wire::KIND_PUNNU_ENTRIES,
                },
            )),
        }
    }

    /// Encode the receiving pool's unexpired L1 entries plus per-entry
    /// internal-state hints (remaining TTL, relative LRU recency).
    ///
    /// The body envelope after the shared wire header is:
    ///
    /// ```text
    /// envelope_version: u16 LE   // PUNNU_INTERNAL_SNAPSHOT_VERSION
    /// count:             u32 LE
    /// for each entry (sorted by id):
    ///     postcard(T)              // value
    ///     remaining_ttl_tag: u8    // 0 = none, 1 = remaining millis follow
    ///     remaining_ttl_ms:  u64 LE  // 0 when tag = 0
    ///     relative_lru_epoch: u32 LE // dense rank in [0, count); 0 = oldest
    /// ```
    ///
    /// The envelope version is independent of
    /// [`crate::wire::WIRE_FORMAT_MAJOR`]: the wire major guards the
    /// shared header (magic, kind set, type name), while the envelope
    /// version guards the body shape so internal-state evolution does
    /// not require a wire-major bump that would also reject
    /// entries-only snapshots.
    #[cfg(feature = "serde")]
    fn export_entries_with_hints(&self) -> Result<Vec<u8>, WireFormatError>
    where
        T: WireForm,
    {
        let now = self.inner.executor.now();
        let snapshot = self.inner.l1.load_full();

        let mut entries: Vec<(Arc<T>, Option<Duration>, u64)> = snapshot
            .iter()
            .filter(|(_, entry)| !entry.is_expired_at(now))
            .map(|(_, entry)| {
                let remaining = entry
                    .expires_at
                    .and_then(|deadline| deadline.checked_duration_since(now));
                (entry.value.clone(), remaining, entry.access_epoch())
            })
            .collect();

        entries.sort_by_key(|entry| entry.0.id());

        // Compress the source pool's u64 access epochs into a dense
        // rank space [0, count) so the receiving pool does not need to
        // know the source's clock state to preserve relative recency.
        // Equal source epochs must remain equal — especially in the
        // saturation regime where every access epoch can be `u64::MAX`.
        // The id/index tie-breaker below only makes the byte stream
        // deterministic; it must not invent recency among equal epochs.
        let mut indexed: Vec<(usize, u64)> = entries
            .iter()
            .enumerate()
            .map(|(idx, entry)| (idx, entry.2))
            .collect();
        indexed.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let mut ranks = vec![0_u32; entries.len()];
        let mut current_rank = 0_u32;
        let mut previous_epoch = None;
        for (idx, epoch) in indexed {
            if let Some(previous) = previous_epoch
                && epoch != previous
            {
                current_rank = current_rank
                    .checked_add(1)
                    .ok_or_else(|| WireFormatError::Codec("entry rank overflow u32".into()))?;
            }
            ranks[idx] = current_rank;
            previous_epoch = Some(epoch);
        }

        let mut out = Vec::new();
        crate::wire::encode_punnu_entries_with_hints_header::<T>(&mut out)?;
        out.extend_from_slice(&PUNNU_INTERNAL_SNAPSHOT_VERSION.to_le_bytes());
        let count = u32::try_from(entries.len())
            .map_err(|_| WireFormatError::Codec("too many punnu entries".into()))?;
        out.extend_from_slice(&count.to_le_bytes());
        for ((value, remaining, _epoch), rank) in entries.iter().zip(ranks.iter()) {
            crate::wire::append_value(value.as_ref(), &mut out)?;
            match remaining {
                Some(duration) => {
                    out.push(REMAINING_TTL_TAG_MILLIS);
                    let ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
                    out.extend_from_slice(&ms.to_le_bytes());
                }
                None => {
                    out.push(REMAINING_TTL_TAG_NONE);
                    out.extend_from_slice(&0_u64.to_le_bytes());
                }
            }
            out.extend_from_slice(&rank.to_le_bytes());
        }
        Ok(out)
    }

    /// Restore L1 entries from an internal-state snapshot byte stream.
    ///
    /// Decodes the envelope header, validates the envelope version,
    /// pre-screens entry count against [`PunnuConfig::lru_size`], then
    /// decodes per-entry hint metadata. The hints are applied during
    /// the same write coordinator pass used by the entries-only restore
    /// so the strict-backend-write-in-flight contract still applies.
    ///
    /// Hints are advisory: the receiving pool's `default_ttl` is
    /// ignored when an explicit remaining TTL is present; remaining
    /// TTLs of `0` collapse to "expires immediately" and the entry will
    /// look absent on the next read. Relative LRU ranks seed the
    /// receiving pool's [`Punnu::seed_access_clock_for_test`]-equivalent
    /// internal counter so subsequent accesses still order correctly
    /// past the restored ranks.
    ///
    /// [`PunnuConfig::lru_size`]: crate::punnu::PunnuConfig::lru_size
    #[cfg(feature = "serde")]
    fn restore_entries_with_hints(
        &self,
        bytes: &[u8],
    ) -> Result<PunnuRestoreStats, PunnuSnapshotError>
    where
        T: WireForm,
    {
        let body = crate::wire::decode_punnu_entries_with_hints::<T>(bytes)?;
        if body.len() < 6 {
            return Err(PunnuSnapshotError::WireFormat(WireFormatError::Codec(
                "punnu internal-state body missing envelope header".into(),
            )));
        }
        let envelope_version = u16::from_le_bytes(
            body[..2]
                .try_into()
                .expect("slice length checked for envelope version"),
        );
        if envelope_version != PUNNU_INTERNAL_SNAPSHOT_VERSION {
            return Err(PunnuSnapshotError::WireFormat(WireFormatError::Codec(
                format!(
                    "punnu internal-state envelope version mismatch: got {envelope_version}, expected {PUNNU_INTERNAL_SNAPSHOT_VERSION}"
                ),
            )));
        }
        let entry_count = u32::from_le_bytes(
            body[2..6]
                .try_into()
                .expect("slice length checked for entry count"),
        ) as usize;
        if entry_count > self.inner.config.lru_size {
            return Err(PunnuSnapshotError::TooManyEntries {
                entries: entry_count,
                limit: self.inner.config.lru_size,
            });
        }
        let mut tail = &body[6..];

        let mut hinted: Vec<(T, Option<Duration>, u32)> = Vec::new();
        hinted.try_reserve_exact(entry_count).map_err(|err| {
            PunnuSnapshotError::WireFormat(WireFormatError::Codec(format!(
                "could not reserve capacity for {entry_count} hinted entries: {err}"
            )))
        })?;
        for _ in 0..entry_count {
            let (value, rest) = crate::wire::take_value::<T>(tail)?;
            tail = rest;
            if tail.len() < HINT_METADATA_LEN {
                return Err(PunnuSnapshotError::WireFormat(WireFormatError::Codec(
                    "punnu internal-state hint metadata truncated".into(),
                )));
            }
            let tag = tail[0];
            let ms = u64::from_le_bytes(
                tail[1..9]
                    .try_into()
                    .expect("slice length checked for hint ms"),
            );
            let remaining = match tag {
                REMAINING_TTL_TAG_NONE => None,
                REMAINING_TTL_TAG_MILLIS => Some(Duration::from_millis(ms)),
                other => {
                    return Err(PunnuSnapshotError::WireFormat(WireFormatError::Codec(
                        format!("unknown punnu hint TTL tag {other}"),
                    )));
                }
            };
            let rank = u32::from_le_bytes(
                tail[9..13]
                    .try_into()
                    .expect("slice length checked for rank"),
            );
            if usize::try_from(rank)
                .ok()
                .is_none_or(|rank| rank >= entry_count)
            {
                return Err(PunnuSnapshotError::WireFormat(WireFormatError::Codec(
                    format!(
                        "punnu internal-state LRU rank {rank} outside valid range 0..{entry_count}"
                    ),
                )));
            }
            tail = &tail[HINT_METADATA_LEN..];
            hinted.push((value, remaining, rank));
        }
        if !tail.is_empty() {
            return Err(PunnuSnapshotError::WireFormat(WireFormatError::Codec(
                "trailing bytes after punnu internal-state body".into(),
            )));
        }

        // Reject duplicate ids before any L1 mutation — same contract as the
        // entries-only path.
        let mut seen = std::collections::BTreeSet::<T::Id>::new();
        for (value, _, _) in &hinted {
            if !seen.insert(value.id()) {
                return Err(PunnuSnapshotError::DuplicateId);
            }
        }

        // Advance the receiving pool's access clock past every restored
        // rank so future accesses keep ordering correctly. We do this
        // before the write coordinator runs because the access clock is
        // monotonic and saturating; it cannot regress, so the seed is
        // safe to commit even if the restore is later rejected by the
        // strict-backend-write check inside the coordinator.
        let max_rank = hinted.iter().map(|(_, _, r)| *r).max().unwrap_or(0);
        let bump_target = u64::from(max_rank).saturating_add(1);
        self.advance_access_clock_to(bump_target);

        #[cfg(test)]
        self.run_before_restore_enter_coord_hook();

        self.try_with_write_coordinator(|state| {
            let reserved = self.backend_strict_insert_count();
            if reserved > 0 {
                return Err(PunnuSnapshotError::BackendWriteInFlight { reserved });
            }
            Ok(self.prepare_entries_restore_with_hints(state, hinted))
        })
    }

    /// Advance the access clock to at least `target` if it is below.
    /// Saturates at [`u64::MAX`]; relaxed CAS keeps ordinary reads cheap.
    #[cfg(feature = "serde")]
    fn advance_access_clock_to(&self, target: u64) {
        let mut current = self.inner.access_clock.load(Ordering::Relaxed);
        while current < target {
            match self.inner.access_clock.compare_exchange_weak(
                current,
                target,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(observed) => current = observed,
            }
        }
    }

    /// Build the post-restore L1 state from a validated with-hints
    /// snapshot. Same whole-pool replace semantics as
    /// [`Punnu::prepare_entries_restore`], but each restored entry uses
    /// the snapshot's remaining-TTL hint and the relative LRU rank from
    /// the hinted body instead of the receiving pool's `default_ttl`
    /// and a fresh epoch.
    #[cfg(feature = "serde")]
    fn prepare_entries_restore_with_hints(
        &self,
        mut state: L1State<T>,
        hinted: Vec<(T, Option<Duration>, u32)>,
    ) -> PreparedWrite<T, PunnuRestoreStats> {
        let now = self.inner.executor.now();
        let mut events = Vec::new();
        let mut removed = 0;
        let mut inserted = 0;
        let mut updated = 0;

        let mut by_id: BTreeMap<T::Id, (T, Option<Duration>, u32)> = BTreeMap::new();
        for (value, remaining, rank) in hinted {
            by_id.insert(value.id(), (value, remaining, rank));
        }

        for id in state.keys.iter().cloned().collect::<Vec<_>>() {
            if by_id.contains_key(&id) {
                continue;
            }
            if Self::remove_expired_entry(&mut state, &id, now) {
                continue;
            }
            if state.remove_entry(&id).is_some() {
                removed += 1;
                events.push(PunnuEvent::Invalidate {
                    id,
                    reason: EventReason::Manual,
                });
            }
        }

        for (id, (value, remaining, rank)) in by_id {
            Self::remove_expired_entry(&mut state, &id, now);
            let old = state.get(&id).map(|entry| entry.value.clone());
            let arc = Arc::new(value);
            let expires_at = remaining.and_then(|d| now.checked_add(d));
            // Use the decoded dense rank directly. Because we already
            // advanced `access_clock` past `max_rank` before entering
            // the write coordinator, future ordinary accesses still
            // issue epochs newer than every restored entry while equal
            // source ranks remain equal after restore.
            let epoch = u64::from(rank);
            state.insert_entry(
                id.clone(),
                Arc::new(Entry::new(arc.clone(), expires_at, epoch)),
            );
            match (old, self.inner.config.on_conflict) {
                (Some(old), OnConflict::Update) => {
                    updated += 1;
                    events.push(PunnuEvent::Update {
                        old,
                        new: arc.clone(),
                    });
                }
                (Some(_), _) => {
                    updated += 1;
                    events.push(PunnuEvent::Insert { value: arc.clone() });
                }
                (None, _) => {
                    inserted += 1;
                    events.push(PunnuEvent::Insert { value: arc.clone() });
                }
            }
        }

        debug_assert!(state.len() <= self.inner.config.lru_size);
        PreparedWrite::new(
            state,
            events,
            PunnuRestoreStats {
                inserted,
                updated,
                removed,
            },
        )
    }

    /// Number of strict-backend-insert reservations currently active.
    /// Used by `restore_entries_postcard` to reject when a strict L2
    /// write is in flight, so a synchronous L1 replace cannot race a
    /// pending backend mutation.
    #[cfg(feature = "serde")]
    fn backend_strict_insert_count(&self) -> usize {
        self.inner
            .backend_strict_insert_ids
            .lock()
            .expect("Punnu backend strict-insert table lock poisoned")
            .len()
    }

    /// Variant of [`Punnu::with_write_coordinator`] that lets the
    /// preparation closure abort the write without publishing.
    ///
    /// Used by restore so the strict-reservation re-check that happens
    /// inside the write coordinator can return [`PunnuSnapshotError`]
    /// instead of mutating L1.
    #[cfg(feature = "serde")]
    fn try_with_write_coordinator<R, E>(
        &self,
        prepare: impl FnOnce(L1State<T>) -> Result<PreparedWrite<T, R>, E>,
    ) -> Result<R, E> {
        let _commit_guard = self.inner.commit_coord.lock().expect(
            "Punnu L1 commit coordinator poisoned — a previous panic interrupted event emission",
        );
        let (events, result, post_len) = {
            let _guard = self.inner.write_coord.lock().expect(
                "Punnu L1 write coordinator poisoned — a previous panic interrupted a write",
            );
            let current = self.inner.l1.load_full();
            let prepared = prepare((*current).clone())?;
            #[cfg(debug_assertions)]
            prepared.state().assert_invariants();
            #[cfg(test)]
            self.run_before_l1_store_hook();
            let post_len = prepared.state().len();
            let (state, events, result) = prepared.into_parts();
            self.inner.l1.store(Arc::new(state));
            (events, result, post_len)
        };

        #[cfg(test)]
        self.run_after_publish_hook();
        self.emit_committed_events(events, post_len);
        Ok(result)
    }

    #[cfg(all(test, feature = "serde"))]
    fn set_before_restore_enter_coord_hook(&self, hook: Option<BeforeRestoreEnterCoordHook>) {
        *self
            .inner
            .before_restore_enter_coord_hook
            .lock()
            .expect("Punnu before-restore-enter-coord test hook lock poisoned") = hook;
    }

    #[cfg(all(test, feature = "serde"))]
    fn run_before_restore_enter_coord_hook(&self) {
        let hook = self
            .inner
            .before_restore_enter_coord_hook
            .lock()
            .expect("Punnu before-restore-enter-coord test hook lock poisoned")
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[cfg(any(
    all(feature = "runtime-tokio", not(target_arch = "wasm32")),
    all(feature = "runtime-wasm", target_arch = "wasm32"),
))]
impl<T: Cacheable> PunnuInner<T> {
    /// Prepare and publish a TTL sweep from candidate ids collected
    /// from an earlier snapshot.
    ///
    /// Returns `false` only when a coordinator lock was poisoned; the
    /// sweep task treats that as a terminal condition and exits.
    pub(crate) fn sweep_expired(&self, candidate_ids: Vec<T::Id>) -> bool {
        let _commit_guard = match self.commit_coord.lock() {
            Ok(guard) => guard,
            Err(_) => return false,
        };

        let (removed_ids, post_len) = {
            let _guard = match self.write_coord.lock() {
                Ok(guard) => guard,
                Err(_) => return false,
            };
            let now = self.executor.now();
            let mut state = (*self.l1.load_full()).clone();
            let mut removed_ids = Vec::new();

            for id in candidate_ids {
                if state.get(&id).is_some_and(|entry| entry.is_expired_at(now)) {
                    state.remove_entry(&id);
                    removed_ids.push(id);
                }
            }

            if removed_ids.is_empty() {
                (removed_ids, state.len())
            } else {
                #[cfg(debug_assertions)]
                state.assert_invariants();
                let post_len = state.len();
                self.l1.store(Arc::new(state));
                (removed_ids, post_len)
            }
        };

        let removed_count = removed_ids.len();
        for id in removed_ids {
            let _ = self.events.send(PunnuEvent::Invalidate {
                id,
                reason: EventReason::TtlExpired,
            });
            if let Some(m) = &self.config.metrics {
                record_metric_safely(|| {
                    m.record_eviction(std::any::type_name::<T>(), EventReason::TtlExpired);
                });
            }
        }

        if removed_count > 0
            && let Some(m) = &self.config.metrics
        {
            record_metric_safely(|| m.record_lru_size(std::any::type_name::<T>(), post_len));
        }

        true
    }

    #[cfg(all(
        test,
        any(
            all(feature = "runtime-tokio", not(target_arch = "wasm32")),
            all(feature = "runtime-wasm", target_arch = "wasm32"),
        )
    ))]
    pub(crate) async fn pause_next_sweep_after_candidates_for_test(&self, has_candidates: bool) {
        if !has_candidates {
            return;
        }

        let pause = {
            let mut hook = self
                .sweep_candidate_pause
                .lock()
                .expect("Punnu sweep-candidate test hook lock poisoned");
            hook.take()
        };

        if let Some(pause) = pause {
            pause.collected.notify_one();
            pause.resume.notified().await;
        }
    }
}

async fn run_periodic_refresh<T, F>(
    weak: Weak<PunnuInner<T>>,
    fetcher: Arc<F>,
    interval: Duration,
    mode: RefreshMode,
    mut cancel: watch::Receiver<bool>,
    mut triggers: mpsc::Receiver<oneshot::Sender<Result<(), FetchError>>>,
) where
    T: Cacheable,
    F: PunnuFetcher<T>,
{
    loop {
        if refresh_cancelled(&cancel) {
            reply_stopped_to_queued_triggers(&mut triggers);
            break;
        }

        let Some(executor) = weak.upgrade().map(|inner| inner.executor.clone()) else {
            reply_stopped_to_queued_triggers(&mut triggers);
            break;
        };
        let sleep = executor.sleep(interval);

        tokio::select! {
            biased;
            changed = cancel.changed() => {
                let _ = changed;
                reply_stopped_to_queued_triggers(&mut triggers);
                break;
            }
            reply = triggers.recv() => {
                let Some(reply) = reply else {
                    break;
                };
                if refresh_cancelled(&cancel) || weak.upgrade().is_none() {
                    let _ = reply.send(Err(refresh_task_stopped_error()));
                    break;
                }
                let result = run_refresh_once(&weak, fetcher.as_ref(), mode, &mut cancel).await;
                let stopped = refresh_cancelled(&cancel) || weak.upgrade().is_none();
                let _ = reply.send(result);
                if stopped {
                    reply_stopped_to_queued_triggers(&mut triggers);
                    break;
                }
            }
            _ = sleep => {
                if refresh_cancelled(&cancel) || weak.upgrade().is_none() {
                    break;
                }
                let result = run_refresh_once(&weak, fetcher.as_ref(), mode, &mut cancel).await;
                if refresh_cancelled(&cancel) || weak.upgrade().is_none() {
                    reply_stopped_to_queued_triggers(&mut triggers);
                    break;
                }
                if let Err(err) = result {
                    tracing::warn!(error = %err, "periodic refresh failed");
                }
            }
        }
    }
}

async fn run_refresh_once<T, F>(
    weak: &Weak<PunnuInner<T>>,
    fetcher: &F,
    mode: RefreshMode,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), FetchError>
where
    T: Cacheable,
    F: PunnuFetcher<T>,
{
    if refresh_cancelled(cancel) {
        return Err(refresh_task_stopped_error());
    }

    let items = tokio::select! {
        biased;
        changed = cancel.changed() => {
            let _ = changed;
            return Err(refresh_task_stopped_error());
        }
        result = fetcher.fetch() => result?,
    };

    if refresh_cancelled(cancel) {
        return Err(refresh_task_stopped_error());
    }

    let Some(inner) = weak.upgrade() else {
        return Err(refresh_task_stopped_error());
    };
    let punnu = Punnu { inner };
    #[cfg(feature = "serde")]
    punnu.wait_for_backend_strict_inserts_empty().await;
    if punnu.apply_refresh_items(items, mode) {
        return Err(FetchError::Serialization(
            "refresh deferred because a strict backend insert reserved one of its ids".to_owned(),
        ));
    }
    Ok(())
}

fn refresh_task_stopped_error() -> FetchError {
    FetchError::Serialization("refresh task stopped".to_owned())
}

fn refresh_cancelled(cancel: &watch::Receiver<bool>) -> bool {
    *cancel.borrow() || cancel.has_changed().is_err()
}

fn reply_stopped_to_queued_triggers(
    triggers: &mut mpsc::Receiver<oneshot::Sender<Result<(), FetchError>>>,
) {
    while let Ok(reply) = triggers.try_recv() {
        let _ = reply.send(Err(refresh_task_stopped_error()));
    }
}

/// Builder for [`Punnu<T>`]. Construct via [`Punnu::builder`].
///
/// The builder pattern keeps construction explicit while leaving room for
/// future configuration without widening [`Punnu::builder`] itself. Active
/// configuration paths are `.config(c)`, which captures a
/// fully-formed [`PunnuConfig`], and `.backend(b)` when the `serde`
/// feature is enabled.
pub struct PunnuBuilder<T: Cacheable> {
    config: PunnuConfig,
    #[cfg(feature = "serde")]
    backend: Option<Arc<dyn BackendRuntime<T>>>,
    _marker: std::marker::PhantomData<fn() -> T>,
}

impl<T: Cacheable> PunnuBuilder<T> {
    /// Fresh builder with default configuration. Most consumers
    /// reach this via [`Punnu::builder`].
    pub fn new() -> Self {
        Self {
            config: PunnuConfig::default(),
            #[cfg(feature = "serde")]
            backend: None,
            _marker: std::marker::PhantomData,
        }
    }

    /// Replace the captured configuration wholesale. Use struct-update
    /// syntax to override individual fields:
    ///
    /// ```
    /// # use sassi::{Punnu, PunnuConfig};
    /// # struct User { id: i64 }
    /// # impl sassi::Cacheable for User {
    /// #     type Id = i64;
    /// #     type Fields = UserFields;
    /// #     fn id(&self) -> i64 { self.id }
    /// #     fn fields() -> UserFields { UserFields }
    /// # }
    /// # #[derive(Default)] struct UserFields;
    /// let pool: Punnu<User> = Punnu::builder()
    ///     .config(PunnuConfig { lru_size: 128, ..Default::default() })
    ///     .build();
    /// ```
    pub fn config(mut self, config: PunnuConfig) -> Self {
        self.config = config;
        self
    }

    /// Attach an L2 cache backend.
    ///
    /// The backend receives keyspaces derived from this Punnu's
    /// [`PunnuConfig::namespace`] and [`Cacheable::cache_type_name`]. It must
    /// not use a separate namespace source.
    #[cfg(feature = "serde")]
    pub fn backend<B>(mut self, backend: B) -> Self
    where
        T: WireForm,
        T::Id: Serialize + DeserializeOwned,
        B: CacheBackend<T> + 'static,
    {
        self.backend = Some(crate::backend::erase_backend::<T, B>(backend));
        self
    }

    /// Finalize the builder.
    ///
    /// If [`PunnuConfig::ttl_sweep_interval`] is `Some`, spawns a
    /// background task that scans the L1 every interval tick for
    /// TTL-expired entries (gated behind `runtime-tokio` on native
    /// builds or `runtime-wasm` on WASM builds). The sweep task uses
    /// [`std::sync::Weak`] to detect drop of every `Punnu<T>` clone
    /// — when the strong count of `PunnuInner<T>` falls to zero,
    /// the upgrade fails, and the loop exits cleanly. No explicit
    /// shutdown handle.
    ///
    /// # Panics
    ///
    /// Panics if any of the following config invariants is violated;
    /// the builder catches the bad shape at construction time so the
    /// failure surfaces with a clear message instead of a cryptic panic
    /// from a downstream primitive (`tokio::time::interval(0)` or
    /// `broadcast::channel(0)`):
    ///
    /// - `config.lru_size == 0` — a zero-capacity LRU evicts every
    ///   insert immediately, which is a programmer error.
    /// - `config.ttl_sweep_interval == Some(Duration::ZERO)` — would
    ///   reach the executor's `sleep(0)` in a tight loop. Use `None`
    ///   to disable the sweep.
    /// - `config.event_channel_capacity == 0` — would reach
    ///   `broadcast::channel(0)` and panic at runtime. The minimum
    ///   sensible value is `1`.
    /// - `config.namespace == Some(String::new())` — an empty string
    ///   would silently prefix L2 backend keys with a leading
    ///   separator and could collide with un-namespaced deployments.
    ///   Use `None` to disable namespacing.
    /// - on native `runtime-tokio` builds, attaching a backend or
    ///   enabling `ttl_sweep_interval` requires calling `build()`
    ///   inside an active Tokio runtime. Both features spawn
    ///   background tasks immediately so invalidation and sweep work
    ///   cannot silently be dropped.
    pub fn build(self) -> Punnu<T> {
        if self.config.lru_size == 0 {
            panic!(
                "PunnuConfig::lru_size must be non-zero (got 0); \
                 a zero-capacity LRU evicts every insert immediately"
            )
        }
        if let Some(d) = self.config.ttl_sweep_interval {
            assert!(
                !d.is_zero(),
                "PunnuConfig::ttl_sweep_interval must be greater than Duration::ZERO; \
                 use None to disable the background sweep"
            );
            // Without a runtime feature, we have no spawn primitive
            // for the sweep task. Silently no-op'ing the user's opt-in
            // would mean expired entries never evict and the sweep's
            // promised events / metrics never fire — the spec would
            // be lying to the consumer. Fail loudly at build time
            // with a clear remediation pointer.
            #[cfg(not(any(
                all(feature = "runtime-tokio", not(target_arch = "wasm32")),
                all(feature = "runtime-wasm", target_arch = "wasm32"),
            )))]
            {
                let _ = d;
                panic!(
                    "PunnuConfig::ttl_sweep_interval requires `runtime-tokio` on native \
                     targets or `runtime-wasm` on wasm32. Without a target-compatible \
                     runtime, sassi has no spawn primitive to drive the sweep task and \
                     silently discarding the opt-in would lie about TTL behavior. Enable \
                     the runtime feature for this target or set `ttl_sweep_interval` to \
                     `None` for lazy-only TTL expiry on `get`."
                );
            }
        }
        assert!(
            self.config.event_channel_capacity > 0,
            "PunnuConfig::event_channel_capacity must be greater than 0; \
             the broadcast channel rejects a zero capacity"
        );
        if let Some(ns) = &self.config.namespace {
            assert!(
                !ns.is_empty(),
                "PunnuConfig::namespace must be non-empty when set; \
                 use None to disable namespacing. An empty string would silently \
                 prefix L2 backend keys with a leading separator and could collide \
                 with un-namespaced deployments."
            );
        }
        if matches!(
            self.config.backend_failure_mode,
            BackendFailureMode::Retry { attempts: 0 }
        ) {
            panic!("BackendFailureMode::Retry requires attempts >= 1");
        }
        #[cfg(all(
            feature = "serde",
            not(any(
                all(feature = "runtime-tokio", not(target_arch = "wasm32")),
                all(feature = "runtime-wasm", target_arch = "wasm32"),
            ))
        ))]
        if self.backend.is_some() {
            panic!(
                "PunnuBuilder::backend requires `runtime-tokio` on native targets or \
                 `runtime-wasm` on wasm32 so sassi can drive the backend invalidation stream"
            );
        }
        let sweep_interval = self.config.ttl_sweep_interval;
        #[cfg(all(feature = "runtime-tokio", not(target_arch = "wasm32")))]
        {
            #[cfg(feature = "serde")]
            let backend_attached = self.backend.is_some();
            #[cfg(not(feature = "serde"))]
            let backend_attached = false;
            if (sweep_interval.is_some() || backend_attached)
                && tokio::runtime::Handle::try_current().is_err()
            {
                panic!(
                    "PunnuBuilder::build requires an active Tokio runtime when a backend \
                     is attached or ttl_sweep_interval is configured"
                );
            }
        }
        let (events, _) = broadcast::channel(self.config.event_channel_capacity);
        let executor: Arc<dyn PunnuExecutor> = Arc::new(DefaultExecutor);
        #[cfg(feature = "serde")]
        let backend = self.backend;

        #[cfg(any(
            all(feature = "runtime-tokio", not(target_arch = "wasm32")),
            all(feature = "runtime-wasm", target_arch = "wasm32"),
        ))]
        let sweep_initialised = sweep_interval.map(|_| Arc::new(Notify::new()));

        let inner = Arc::new(PunnuInner {
            l1: ArcSwap::from_pointee(L1State::empty()),
            commit_coord: Mutex::new(()),
            write_coord: Mutex::new(()),
            #[cfg(test)]
            after_publish_hook: Mutex::new(None),
            #[cfg(test)]
            before_l1_store_hook: Mutex::new(None),
            #[cfg(test)]
            before_fetch_l1_commit_hook: Mutex::new(None),
            #[cfg(all(test, feature = "serde"))]
            before_restore_enter_coord_hook: Mutex::new(None),
            access_clock: AtomicU64::new(0),
            eviction_rng: Mutex::new(fastrand::Rng::new()),
            events,
            config: self.config,
            executor,
            #[cfg(feature = "serde")]
            backend,
            #[cfg(feature = "serde")]
            backend_strict_insert_ids: Mutex::new(BTreeSet::new()),
            #[cfg(feature = "serde")]
            backend_strict_insert_released: Notify::new(),
            #[cfg(feature = "serde")]
            backend_read_suppressed_ids: Mutex::new(BTreeSet::new()),
            #[cfg(any(
                all(feature = "runtime-tokio", not(target_arch = "wasm32")),
                all(feature = "runtime-wasm", target_arch = "wasm32"),
            ))]
            sweep_initialised: sweep_initialised.clone(),
            #[cfg(all(
                test,
                any(
                    all(feature = "runtime-tokio", not(target_arch = "wasm32")),
                    all(feature = "runtime-wasm", target_arch = "wasm32"),
                )
            ))]
            sweep_candidate_pause: Mutex::new(None),
            in_flight: InFlightRegistry::new(),
        });

        // Spawn the sweep before constructing the public handle so
        // the weak ref is captured against the same `Arc` we hand
        // back. With both runtime features off, the call site is a no-op.
        #[cfg(any(
            all(feature = "runtime-tokio", not(target_arch = "wasm32")),
            all(feature = "runtime-wasm", target_arch = "wasm32"),
        ))]
        spawn_sweep_if_configured(&inner, sweep_interval, sweep_initialised);
        #[cfg(feature = "serde")]
        spawn_backend_listener_if_configured(&inner);
        #[cfg(not(any(
            all(feature = "runtime-tokio", not(target_arch = "wasm32")),
            all(feature = "runtime-wasm", target_arch = "wasm32"),
        )))]
        {
            let _ = sweep_interval; // avoid unused warning
        }

        Punnu { inner }
    }
}

/// Spawn the TTL-sweep task when both the feature is enabled and the
/// config requested a sweep interval. Pulled out of `build()` so the
/// `cfg` gate is a single statement instead of branching the body.
///
/// `sweep_initialised` is the readiness handshake the sweep fires on
/// first poll; tests await it before advancing virtual time. `Some`
/// iff `interval` is `Some` (1:1 invariant established at the call
/// site in [`PunnuBuilder::build`]).
#[cfg(any(
    all(feature = "runtime-tokio", not(target_arch = "wasm32")),
    all(feature = "runtime-wasm", target_arch = "wasm32"),
))]
fn spawn_sweep_if_configured<T: Cacheable>(
    inner: &Arc<PunnuInner<T>>,
    interval: Option<Duration>,
    sweep_initialised: Option<Arc<Notify>>,
) {
    if let (Some(interval), Some(notify)) = (interval, sweep_initialised) {
        spawn_sweep(Arc::downgrade(inner), interval, notify);
    }
}

#[cfg(feature = "serde")]
fn spawn_backend_listener_if_configured<T: Cacheable>(inner: &Arc<PunnuInner<T>>) {
    let Some(backend) = inner.backend.clone() else {
        return;
    };
    let keyspace = BackendKeyspace::for_type::<T>(inner.config.namespace.as_deref());
    let weak = Arc::downgrade(inner);
    let executor = inner.executor.clone();
    let exec_for_loop = executor.clone();
    executor.spawn(Box::pin(async move {
        let mut stream = backend.invalidation_stream(keyspace);
        loop {
            let next_message = stream.next().fuse();
            let owner_check = exec_for_loop
                .sleep(BACKEND_LISTENER_OWNER_CHECK_INTERVAL)
                .fuse();
            futures::pin_mut!(next_message, owner_check);

            let message = futures::select_biased! {
                message = next_message => message,
                () = owner_check => {
                    if weak.upgrade().is_none() {
                        break;
                    }
                    continue;
                }
            };

            let Some(message) = message else {
                break;
            };
            let Some(inner) = weak.upgrade() else {
                break;
            };
            match message {
                Ok(BackendInvalidation::Id(id)) => {
                    Punnu { inner }
                        .invalidate_internal(&id, EventReason::BackendInvalidation)
                        .await;
                }
                Ok(BackendInvalidation::All) => {
                    Punnu { inner }
                        .invalidate_all_internal(EventReason::BackendInvalidation)
                        .await;
                }
                Err(err) => {
                    tracing::warn!(
                        type_name = std::any::type_name::<T>(),
                        error = %err,
                        "sassi backend invalidation stream error"
                    );
                    if let Some(m) = &inner.config.metrics {
                        record_metric_safely(|| {
                            m.record_backend_error(std::any::type_name::<T>(), &err);
                        });
                    }
                }
            }
        }
    }));
}

#[cfg(feature = "serde")]
fn is_retryable_backend_error(err: &BackendError) -> bool {
    matches!(err, BackendError::Network(_) | BackendError::Other(_))
}

#[cfg(feature = "serde")]
fn jittered_delay(base: Duration) -> Duration {
    if base.is_zero() {
        return base;
    }
    let jitter_cap_micros = (base.as_micros() / 4).min(u64::MAX as u128) as u64;
    if jitter_cap_micros == 0 {
        return base;
    }
    base + Duration::from_micros(fastrand::u64(..=jitter_cap_micros))
}

#[cfg(feature = "serde")]
struct BackendStrictInsertGuard<T: Cacheable> {
    inner: Arc<PunnuInner<T>>,
    id: T::Id,
}

#[cfg(feature = "serde")]
impl<T: Cacheable> Drop for BackendStrictInsertGuard<T> {
    fn drop(&mut self) {
        self.inner
            .backend_strict_insert_ids
            .lock()
            .expect("Punnu backend strict-insert table lock poisoned")
            .remove(&self.id);
        self.inner.backend_strict_insert_released.notify_waiters();
    }
}

#[cfg_attr(not(feature = "serde"), allow(dead_code))]
enum FetchInsertResult<T: Cacheable> {
    Ready(Arc<T>),
    Blocked(T::Id),
}

#[cfg_attr(not(feature = "serde"), allow(dead_code))]
enum FetchManyInsertResult<T: Cacheable> {
    Ready(Result<Vec<Arc<T>>, InsertError>),
    Blocked(T::Id),
}

impl<T: Cacheable> Default for PunnuBuilder<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod commit_order_tests {
    use super::*;
    use crate::cacheable::Field;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Condvar, Mutex as StdMutex};
    use std::thread;
    use std::time::{Duration as StdDuration, Instant as StdInstant};
    #[cfg(all(feature = "runtime-tokio", not(target_arch = "wasm32")))]
    use tokio::sync::Notify;
    use tokio::sync::broadcast::error::TryRecvError;

    #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
    #[derive(Debug, Clone)]
    struct EventOrderItem {
        id: i64,
    }

    #[derive(Default)]
    struct EventOrderFields {
        _id: Field<EventOrderItem, i64>,
    }

    impl Cacheable for EventOrderItem {
        type Id = i64;
        type Fields = EventOrderFields;

        fn id(&self) -> Self::Id {
            self.id
        }

        fn fields() -> Self::Fields {
            EventOrderFields {
                _id: Field::new("id", |item| &item.id),
            }
        }
    }

    #[cfg(feature = "serde")]
    impl crate::wire::WireForm for EventOrderItem {}

    struct Gate {
        state: StdMutex<GateState>,
        cvar: Condvar,
    }

    struct GateState {
        entered: bool,
        release: bool,
    }

    impl Gate {
        fn new() -> Self {
            Self {
                state: StdMutex::new(GateState {
                    entered: false,
                    release: false,
                }),
                cvar: Condvar::new(),
            }
        }

        fn enter_and_wait(&self) {
            let mut state = self.state.lock().expect("gate lock poisoned");
            state.entered = true;
            self.cvar.notify_all();
            while !state.release {
                state = self.cvar.wait(state).expect("gate lock poisoned");
            }
        }

        fn wait_until_entered(&self) {
            let mut state = self.state.lock().expect("gate lock poisoned");
            while !state.entered {
                state = self.cvar.wait(state).expect("gate lock poisoned");
            }
        }

        fn release(&self) {
            let mut state = self.state.lock().expect("gate lock poisoned");
            state.release = true;
            self.cvar.notify_all();
        }
    }

    fn insert_event_id(event: PunnuEvent<EventOrderItem>) -> i64 {
        match event {
            PunnuEvent::Insert { value } => value.id,
            other => panic!("expected insert event, got {other:?}"),
        }
    }

    #[test]
    fn commit_events_are_emitted_before_a_later_writer_can_publish() {
        let punnu = Punnu::<EventOrderItem>::builder().build();
        let mut rx = punnu.events();
        let gate = Arc::new(Gate::new());
        let first_publish = Arc::new(AtomicBool::new(true));

        let gate_for_hook = gate.clone();
        let first_publish_for_hook = first_publish.clone();
        punnu.set_after_publish_hook(Some(Arc::new(move || {
            if first_publish_for_hook.swap(false, Ordering::SeqCst) {
                gate_for_hook.enter_and_wait();
            }
        })));

        let punnu_for_first = punnu.clone();
        let first = thread::spawn(move || {
            futures::executor::block_on(async {
                punnu_for_first
                    .insert(EventOrderItem { id: 1 })
                    .await
                    .unwrap();
            });
        });

        gate.wait_until_entered();

        let second_finished = Arc::new(AtomicBool::new(false));
        let punnu_for_second = punnu.clone();
        let second_finished_for_thread = second_finished.clone();
        let second = thread::spawn(move || {
            futures::executor::block_on(async {
                punnu_for_second
                    .insert(EventOrderItem { id: 2 })
                    .await
                    .unwrap();
            });
            second_finished_for_thread.store(true, Ordering::SeqCst);
        });

        let deadline = StdInstant::now() + StdDuration::from_millis(100);
        while !second_finished.load(Ordering::SeqCst) && StdInstant::now() < deadline {
            thread::yield_now();
        }

        assert!(
            !second_finished.load(Ordering::SeqCst),
            "later writer completed while an earlier publish was still awaiting event emission"
        );
        assert!(
            matches!(rx.try_recv(), Err(TryRecvError::Empty)),
            "no event should be observable before the earliest committed writer emits"
        );

        gate.release();
        first.join().expect("first writer thread panicked");
        second.join().expect("second writer thread panicked");

        assert_eq!(insert_event_id(rx.try_recv().unwrap()), 1);
        assert_eq!(insert_event_id(rx.try_recv().unwrap()), 2);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn strict_reservation_acquisition_waits_for_in_flight_l1_store() {
        let punnu = Punnu::<EventOrderItem>::builder().build();
        let fired = Arc::new(AtomicBool::new(false));
        let attempted = Arc::new(AtomicBool::new(false));
        let acquired = Arc::new(AtomicBool::new(false));
        let handle_slot = Arc::new(StdMutex::new(None));
        let id = 3;

        let punnu_for_hook = punnu.clone();
        let fired_for_hook = fired.clone();
        let attempted_for_hook = attempted.clone();
        let acquired_for_hook = acquired.clone();
        let handle_slot_for_hook = handle_slot.clone();
        punnu.set_before_l1_store_hook(Some(Arc::new(move || {
            if fired_for_hook.swap(true, Ordering::SeqCst) {
                return;
            }

            let punnu_for_thread = punnu_for_hook.clone();
            let attempted_for_thread = attempted_for_hook.clone();
            let acquired_for_thread = acquired_for_hook.clone();
            let handle = thread::spawn(move || {
                attempted_for_thread.store(true, Ordering::SeqCst);
                let _guard = punnu_for_thread.acquire_backend_strict_insert_for_test(&id);
                acquired_for_thread.store(true, Ordering::SeqCst);
            });
            *handle_slot_for_hook
                .lock()
                .expect("handle slot lock poisoned") = Some(handle);

            let deadline = StdInstant::now() + StdDuration::from_millis(100);
            while !attempted_for_hook.load(Ordering::SeqCst) && StdInstant::now() < deadline {
                thread::yield_now();
            }
            assert!(
                attempted_for_hook.load(Ordering::SeqCst),
                "reservation thread did not attempt to acquire the strict reservation"
            );

            thread::sleep(StdDuration::from_millis(50));
            assert!(
                !acquired_for_hook.load(Ordering::SeqCst),
                "strict reservation was acquired while an L1 store held the write coordinator"
            );
        })));

        futures::executor::block_on(async {
            punnu.insert(EventOrderItem { id: 1 }).await.unwrap();
        });

        let deadline = StdInstant::now() + StdDuration::from_secs(1);
        while !acquired.load(Ordering::SeqCst) && StdInstant::now() < deadline {
            thread::yield_now();
        }
        assert!(
            acquired.load(Ordering::SeqCst),
            "reservation should acquire after the L1 store releases the write coordinator"
        );

        let handle = handle_slot
            .lock()
            .expect("handle slot lock poisoned")
            .take()
            .expect("reservation thread should have been spawned");
        handle.join().expect("reservation thread panicked");
    }

    #[cfg(all(feature = "runtime-tokio", not(target_arch = "wasm32")))]
    #[tokio::test(start_paused = true)]
    async fn sweep_rechecks_expiry_before_removing_stale_candidate() {
        let punnu = Punnu::<EventOrderItem>::builder()
            .config(PunnuConfig {
                default_ttl: Some(Duration::from_secs(5)),
                ttl_sweep_interval: Some(Duration::from_secs(1)),
                ..Default::default()
            })
            .build();
        let mut rx = punnu.events();

        punnu.insert(EventOrderItem { id: 1 }).await.unwrap();
        let notify = punnu
            ._test_sweep_initialised()
            .expect("tokio sweep should expose readiness hook in tests");
        notify.notified().await;

        let candidates_collected = Arc::new(Notify::new());
        let resume_prepare = Arc::new(Notify::new());
        punnu.pause_next_sweep_after_candidates_for_test(
            candidates_collected.clone(),
            resume_prepare.clone(),
        );

        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        candidates_collected.notified().await;

        punnu
            .insert_with_ttl(EventOrderItem { id: 1 }, Duration::from_secs(60))
            .await
            .expect("newer same-id write should commit before sweep prepare resumes");

        resume_prepare.notify_one();
        for _ in 0..2 {
            tokio::task::yield_now().await;
        }

        assert!(
            punnu.get(&1).is_some(),
            "sweep must not evict a newer same-id value that replaced an expired candidate"
        );
        assert_eq!(punnu.len(), 1);

        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(
                    ev,
                    PunnuEvent::Invalidate {
                        id: 1,
                        reason: EventReason::TtlExpired,
                    }
                ),
                "stale candidate should not emit a TtlExpired event for the newer value"
            );
        }
    }

    #[cfg(all(
        feature = "serde",
        feature = "runtime-tokio",
        not(target_arch = "wasm32")
    ))]
    #[tokio::test]
    async fn get_or_fetch_retries_when_strict_reservation_appears_before_l1_commit() {
        let punnu = Punnu::<EventOrderItem>::builder().build();
        let fired = Arc::new(AtomicBool::new(false));
        let id = 30;

        let punnu_for_hook = punnu.clone();
        let fired_for_hook = fired.clone();
        punnu.set_before_fetch_l1_commit_hook(Some(Arc::new(move || {
            if !fired_for_hook.swap(true, Ordering::SeqCst) {
                punnu_for_hook
                    .inner
                    .backend_strict_insert_ids
                    .lock()
                    .expect("strict insert table lock poisoned")
                    .insert(id);
            }
        })));

        let fetch = {
            let punnu = punnu.clone();
            tokio::spawn(async move {
                punnu
                    .get_or_fetch(&id, |id| async move {
                        Ok::<_, FetchError>(Some(EventOrderItem { id }))
                    })
                    .await
            })
        };

        assert!(
            tokio::time::timeout(Duration::from_millis(50), async {
                while !fetch.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .is_err(),
            "fetch returned before the strict reservation was released"
        );
        assert!(punnu.get(&id).is_none());

        punnu
            .inner
            .backend_strict_insert_ids
            .lock()
            .expect("strict insert table lock poisoned")
            .remove(&id);
        punnu.inner.backend_strict_insert_released.notify_waiters();

        let fetched = fetch.await.unwrap().unwrap().unwrap();
        assert_eq!(fetched.id, id);
        assert_eq!(punnu.get(&id).unwrap().id, id);
    }

    #[cfg(all(
        feature = "serde",
        feature = "runtime-tokio",
        not(target_arch = "wasm32")
    ))]
    #[tokio::test]
    async fn batch_fetch_retries_when_strict_reservation_appears_before_l1_commit() {
        let punnu = Punnu::<EventOrderItem>::builder().build();
        let fired = Arc::new(AtomicBool::new(false));
        let blocked_id = 41;

        let punnu_for_hook = punnu.clone();
        let fired_for_hook = fired.clone();
        punnu.set_before_fetch_l1_commit_hook(Some(Arc::new(move || {
            if !fired_for_hook.swap(true, Ordering::SeqCst) {
                punnu_for_hook
                    .inner
                    .backend_strict_insert_ids
                    .lock()
                    .expect("strict insert table lock poisoned")
                    .insert(blocked_id);
            }
        })));

        let fetch = {
            let punnu = punnu.clone();
            tokio::spawn(async move {
                punnu
                    .get_or_fetch_many(&[40, blocked_id], |ids| async move {
                        Ok::<_, FetchError>(
                            ids.into_iter()
                                .map(|id| EventOrderItem { id })
                                .collect::<Vec<_>>(),
                        )
                    })
                    .await
            })
        };

        assert!(
            tokio::time::timeout(Duration::from_millis(50), async {
                while !fetch.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .is_err(),
            "batch fetch returned before the strict reservation was released"
        );
        assert!(punnu.get(&40).is_none());
        assert!(punnu.get(&blocked_id).is_none());

        punnu
            .inner
            .backend_strict_insert_ids
            .lock()
            .expect("strict insert table lock poisoned")
            .remove(&blocked_id);
        punnu.inner.backend_strict_insert_released.notify_waiters();

        let fetched = fetch.await.unwrap().unwrap();
        assert_eq!(fetched.len(), 2);
        assert!(punnu.get(&40).is_some());
        assert!(punnu.get(&blocked_id).is_some());
    }

    /// Strict-backend-write reservation that arrives between snapshot
    /// validation and the restore's checked write coordinator must
    /// still be observed and reject the publish, not just one that
    /// pre-dates the call. Uses the test-only
    /// `before_restore_enter_coord_hook` to acquire a reservation in
    /// that exact window so the rejection cannot be explained by the
    /// pre-call check alone.
    #[cfg(feature = "serde")]
    #[test]
    fn restore_entries_postcard_rechecks_strict_backend_write_in_flight_inside_write_coordinator() {
        use crate::error::PunnuSnapshotError;

        let punnu = Punnu::<EventOrderItem>::builder().build();
        // Seed L1 with a pre-existing entry so we can detect any stray
        // mutation: a successful publish would remove `id = 7` because
        // the snapshot we restore is empty.
        futures::executor::block_on(async {
            punnu.insert(EventOrderItem { id: 7 }).await.unwrap();
        });

        // Empty snapshot — would replace L1 to empty if it ever got
        // through the strict-reservation re-check.
        let empty_pool: Punnu<EventOrderItem> = Punnu::<EventOrderItem>::builder().build();
        let bytes = empty_pool.export_entries_postcard().unwrap();

        let punnu_for_hook = punnu.clone();
        let guard_slot: Arc<StdMutex<Option<BackendStrictInsertGuard<EventOrderItem>>>> =
            Arc::new(StdMutex::new(None));
        let guard_slot_for_hook = guard_slot.clone();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_for_hook = fired.clone();
        punnu.set_before_restore_enter_coord_hook(Some(Arc::new(move || {
            if fired_for_hook.swap(true, Ordering::SeqCst) {
                return;
            }
            let guard = punnu_for_hook.acquire_backend_strict_insert_for_test(&999);
            *guard_slot_for_hook
                .lock()
                .expect("guard slot lock poisoned") = Some(guard);
        })));

        let err = punnu.restore_entries_postcard(&bytes).unwrap_err();

        match err {
            PunnuSnapshotError::BackendWriteInFlight { reserved } => {
                assert_eq!(reserved, 1, "exactly one reservation should be observed");
            }
            other => panic!("expected BackendWriteInFlight, got {other:?}"),
        }
        assert!(
            punnu.get(&7).is_some(),
            "pre-existing entry must remain after rejected restore"
        );

        // Drop the guard so the reservation releases cleanly.
        drop(guard_slot.lock().expect("guard slot lock poisoned").take());
    }
}

/// Sampled-LRU access-clock saturation tests.
///
/// The access clock is monotonic and saturating at [`u64::MAX`] so a
/// wrap-around can never make a freshly-accessed entry look older than
/// an entry last touched epochs ago. These tests exercise the boundary
/// near `u64::MAX` deterministically through
/// [`Punnu::seed_access_clock_for_test`] — no sleeps, no flakes, no
/// reliance on real time.
#[cfg(test)]
mod access_clock_tests {
    use super::*;
    use crate::cacheable::Field;

    #[derive(Debug, Clone)]
    #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
    struct Item {
        id: i64,
    }

    #[derive(Default)]
    struct ItemFields {
        _id: Field<Item, i64>,
    }

    impl Cacheable for Item {
        type Id = i64;
        type Fields = ItemFields;

        fn id(&self) -> Self::Id {
            self.id
        }

        fn fields() -> Self::Fields {
            ItemFields {
                _id: Field::new("id", |item| &item.id),
            }
        }
    }

    #[cfg(feature = "serde")]
    impl crate::wire::WireForm for Item {}

    /// At the saturation ceiling, every subsequent epoch read returns
    /// `u64::MAX`. The clock never wraps back to `0`, so a "fresh"
    /// entry's epoch can never be smaller than an "old" entry's epoch.
    #[test]
    fn next_access_epoch_saturates_at_u64_max() {
        let punnu = Punnu::<Item>::builder().build();
        punnu.seed_access_clock_for_test(u64::MAX - 2);

        assert_eq!(punnu.next_access_epoch(), u64::MAX - 1);
        assert_eq!(punnu.next_access_epoch(), u64::MAX);
        // Subsequent reads keep returning the ceiling instead of
        // wrapping back to `0`.
        for _ in 0..32 {
            assert_eq!(punnu.next_access_epoch(), u64::MAX);
        }
    }

    /// Once the clock saturates, sampled-LRU eviction may compare equal
    /// epochs but it can never invert recency. Insert one entry, drive
    /// the clock to the ceiling, insert another entry, and confirm the
    /// older entry is at most as recent as the newer entry.
    #[tokio::test]
    async fn saturated_clock_does_not_invert_lru_priority() {
        let punnu = Punnu::<Item>::builder().build();

        // Touch the first entry at epoch 1.
        punnu.insert(Item { id: 1 }).await.unwrap();
        let snapshot = punnu.inner.l1.load_full();
        let oldest_epoch = snapshot
            .get(&1)
            .expect("entry must be resident")
            .access_epoch();

        // Drive the clock to its ceiling and insert a second entry.
        // Without saturation, the wrap-around would make the new entry
        // appear older than the resident entry; with saturation it
        // simply pins to `u64::MAX`.
        punnu.seed_access_clock_for_test(u64::MAX - 1);
        punnu.insert(Item { id: 2 }).await.unwrap();
        let snapshot = punnu.inner.l1.load_full();
        let newest_epoch = snapshot
            .get(&2)
            .expect("entry must be resident")
            .access_epoch();

        assert!(
            newest_epoch >= oldest_epoch,
            "saturated clock must keep newer epochs >= older epochs (got newest={newest_epoch}, oldest={oldest_epoch})"
        );
    }

    /// Concurrent access readers see the saturation ceiling without
    /// races back to `0`. We pre-seed near the ceiling, fire many
    /// concurrent reads, and verify every observed epoch is in
    /// `[seed, u64::MAX]` — never below `seed`, never wrapping.
    #[tokio::test]
    async fn next_access_epoch_under_concurrent_load_never_regresses_below_seed() {
        let punnu = Punnu::<Item>::builder().build();
        punnu.insert(Item { id: 1 }).await.unwrap();

        let seed = u64::MAX - 1024;
        punnu.seed_access_clock_for_test(seed);

        let mut handles = Vec::new();
        for _ in 0..16 {
            let punnu = punnu.clone();
            handles.push(tokio::spawn(async move {
                let mut observed = Vec::new();
                for _ in 0..256 {
                    let epoch = punnu.next_access_epoch();
                    assert!(epoch >= seed, "epoch {epoch} regressed below seed {seed}");
                    observed.push(epoch);
                }
                observed
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }
    }

    /// With-internal-state snapshots preserve equality as well as
    /// ordering. Once the access clock has saturated, every source
    /// entry can legitimately carry the same `u64::MAX` epoch; export
    /// must not invent a deterministic-but-false ordering among those
    /// equal epochs.
    #[cfg(feature = "serde")]
    #[test]
    fn with_hints_snapshot_preserves_equal_lru_epochs() {
        futures::executor::block_on(async {
            let donor = Punnu::<Item>::builder().build();
            donor.seed_access_clock_for_test(u64::MAX);
            for id in [1, 2, 3] {
                donor.insert(Item { id }).await.unwrap();
            }

            let bytes = donor
                .snapshot_postcard(SnapshotMode::WithInternalState)
                .unwrap();

            let restored = Punnu::<Item>::builder().build();
            restored.restore_postcard(&bytes).unwrap();
            let snapshot = restored.inner.l1.load_full();
            let epochs = [1, 2, 3].map(|id| {
                snapshot
                    .get(&id)
                    .expect("entry must restore")
                    .access_epoch()
            });

            assert_eq!(epochs, [0, 0, 0]);
        });
    }

    /// Rank values in a with-hints snapshot are untrusted wire input.
    /// Reject ranks outside the documented `[0, count)` range before
    /// publishing any L1 mutation or advancing eviction semantics with
    /// a hostile rank.
    #[cfg(feature = "serde")]
    #[test]
    fn restore_with_hints_rejects_rank_outside_entry_count() {
        let mut bytes = Vec::new();
        crate::wire::encode_punnu_entries_with_hints_header::<Item>(&mut bytes).unwrap();
        bytes.extend_from_slice(&PUNNU_INTERNAL_SNAPSHOT_VERSION.to_le_bytes());
        bytes.extend_from_slice(&1_u32.to_le_bytes());
        let item = postcard::to_allocvec(&Item { id: 1 }).unwrap();
        bytes.extend_from_slice(&item);
        bytes.push(REMAINING_TTL_TAG_NONE);
        bytes.extend_from_slice(&0_u64.to_le_bytes());
        bytes.extend_from_slice(&1_u32.to_le_bytes());

        let punnu = Punnu::<Item>::builder().build();
        let err = punnu.restore_postcard(&bytes).unwrap_err();
        match err {
            PunnuSnapshotError::WireFormat(WireFormatError::Codec(message)) => {
                assert!(
                    message.contains("LRU rank"),
                    "expected rank validation error, got {message}"
                );
            }
            other => panic!("expected wire-format codec error, got {other:?}"),
        }
        assert!(punnu.is_empty());
    }
}
