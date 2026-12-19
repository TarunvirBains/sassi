//! Snapshot L1 state substrate for [`crate::punnu::Punnu`].
//!
//! `pool.rs` publishes this state through `ArcSwap`. This module owns
//! the `entries` / `keys` invariants and the small
//! mutation helpers used by coordinated snapshot writers.

#![allow(dead_code)]

use crate::cacheable::Cacheable;
use crate::time::Instant;
use rpds::{HashTrieMapSync, VectorSync};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// L1 storage cell holding a cached value and access metadata.
pub(crate) struct Entry<T> {
    /// Shared handle to the cached payload.
    pub(crate) value: Arc<T>,

    /// Absolute expiry deadline. `None` means no TTL expiry.
    pub(crate) expires_at: Option<Instant>,

    /// Monotonic access marker used by sampled-LRU eviction.
    last_access_epoch: AtomicU64,
}

impl<T> Entry<T> {
    /// Construct a new L1 entry.
    pub(crate) fn new(value: Arc<T>, expires_at: Option<Instant>, epoch: u64) -> Self {
        Self {
            value,
            expires_at,
            last_access_epoch: AtomicU64::new(epoch),
        }
    }

    /// Return whether the entry is expired at `now`.
    pub(crate) fn is_expired_at(&self, now: Instant) -> bool {
        match self.expires_at {
            Some(deadline) => deadline <= now,
            None => false,
        }
    }

    /// Set the sampled-LRU access epoch.
    pub(crate) fn bump_access_epoch(&self, epoch: u64) {
        self.last_access_epoch.store(epoch, Ordering::Relaxed);
    }

    /// Read the sampled-LRU access epoch.
    pub(crate) fn access_epoch(&self) -> u64 {
        self.last_access_epoch.load(Ordering::Relaxed)
    }
}

/// Immutable-snapshot-friendly L1 state.
///
/// Each map entry stores its slot in the sampling vector. Publishing the
/// payload and its slot together avoids a second persistent map update
/// on each write. Slots belong to the snapshot, never to a shared entry.
pub(crate) struct L1State<T: Cacheable> {
    entries: HashTrieMapSync<T::Id, (Arc<Entry<T>>, usize)>,
    pub(crate) keys: VectorSync<T::Id>,
}

impl<T: Cacheable> Clone for L1State<T> {
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            keys: self.keys.clone(),
        }
    }
}

impl<T: Cacheable> L1State<T> {
    /// Construct an empty L1 state snapshot.
    pub(crate) fn empty() -> Self {
        Self {
            entries: HashTrieMapSync::new_sync(),
            keys: VectorSync::new_sync(),
        }
    }

    /// Number of cached entries.
    pub(crate) fn len(&self) -> usize {
        self.entries.size()
    }

    /// Whether the state is empty.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return the entry for `id`, if present.
    pub(crate) fn get(&self, id: &T::Id) -> Option<&Arc<Entry<T>>> {
        self.entries.get(id).map(|(entry, _)| entry)
    }

    /// Iterate over payloads without exposing the sampling slots.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&T::Id, &Arc<Entry<T>>)> {
        self.entries.iter().map(|(id, (entry, _))| (id, entry))
    }

    /// Return whether `id` is present.
    pub(crate) fn contains_key(&self, id: &T::Id) -> bool {
        self.entries.contains_key(id)
    }

    /// Insert `entry` at `id`, returning the replaced entry if any.
    pub(crate) fn insert_entry(
        &mut self,
        id: T::Id,
        entry: Arc<Entry<T>>,
    ) -> Option<Arc<Entry<T>>> {
        assert!(
            id == entry.value.id(),
            "L1State invariant violated: insert key does not match entry payload id"
        );

        if let Some((old, _)) = self.entries.get_mut(&id) {
            return Some(std::mem::replace(old, entry));
        }
        let position = self.keys.len();
        self.keys.push_back_mut(id.clone());
        self.entries.insert_mut(id, (entry, position));
        None
    }

    /// Remove `id` with swap-remove semantics over `keys`.
    pub(crate) fn remove_entry(&mut self, id: &T::Id) -> Option<Arc<Entry<T>>> {
        let (removed, position) = self.entries.get(id)?.clone();
        debug_assert!(self.keys.get(position) == Some(id));
        self.entries.remove_mut(id);
        if position != self.keys.len() - 1 {
            let moved_id = self
                .keys
                .last()
                .expect("L1State invariant violated: last key missing")
                .clone();
            assert!(
                self.keys.set_mut(position, moved_id.clone()),
                "L1State invariant violated: missing key slot"
            );
            let (_, slot) = self
                .entries
                .get_mut(&moved_id)
                .expect("L1State invariant violated: moved key missing");
            *slot = position;
        }
        self.keys.drop_last_mut();
        Some(removed)
    }

    /// Assert that every sampling slot points back to its corresponding payload.
    pub(crate) fn assert_invariants(&self) {
        assert!(
            self.entries.size() == self.keys.len(),
            "L1State invariant violated: entries and keys lengths differ"
        );
        for (index, id) in self.keys.iter().enumerate() {
            let (entry, position) = self
                .entries
                .get(id)
                .expect("L1State invariant violated: sampled key missing");
            assert_eq!(
                *position, index,
                "L1State invariant violated: incorrect key slot"
            );
            let payload_id = entry.value.id();
            assert!(
                id == &payload_id,
                "L1State invariant violated: map key does not match entry payload id"
            );
        }
    }
}

// `proptest` is a native-only dev-dependency (its transitive
// `rusty-fork` -> `wait-timeout` graph does not build on
// `wasm32-unknown-unknown`). Skip the proptest section under wasm so
// `wasm-bindgen-test` builds the same crate cleanly. Native test
// coverage is unchanged.
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::cacheable::Cacheable;
    use crate::punnu::eviction::choose_sampled_lru_victim;
    use proptest::prelude::*;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    #[derive(Debug)]
    struct Item {
        id: i64,
    }

    #[derive(Default)]
    struct ItemFields;

    impl Cacheable for Item {
        type Id = i64;
        type Fields = ItemFields;

        fn id(&self) -> Self::Id {
            self.id
        }

        fn fields() -> Self::Fields {
            ItemFields
        }
    }

    fn entry(id: i64) -> Arc<Entry<Item>> {
        Arc::new(Entry::new(Arc::new(Item { id }), None, 0))
    }

    #[test]
    fn entry_new_should_initialize_access_epoch() {
        let entry = Entry::new(Arc::new(Item { id: 7 }), None, 42);

        assert_eq!(entry.access_epoch(), 42);
    }

    #[test]
    #[should_panic(
        expected = "L1State invariant violated: insert key does not match entry payload id"
    )]
    fn insert_entry_should_reject_mismatched_entry_identity() {
        let mut state = L1State::empty();

        state.insert_entry(1, entry(2));
    }

    #[test]
    fn published_snapshot_survives_replacement_swap_removal_and_growth() {
        let mut active = L1State::empty();
        for id in 0..257 {
            active.insert_entry(id, entry(id));
        }
        let original = active.clone();
        let replaced = active.insert_entry(32, entry(32)).unwrap();
        let removed = active.remove_entry(&1).unwrap();
        assert!(active.remove_entry(&1).is_none());
        active.insert_entry(257, entry(257));
        original.assert_invariants();
        active.assert_invariants();
        assert!(Arc::ptr_eq(original.get(&32).unwrap(), &replaced));
        assert!(Arc::ptr_eq(original.get(&1).unwrap(), &removed));
        assert!(Arc::ptr_eq(
            original.get(&128).unwrap(),
            active.get(&128).unwrap()
        ));
        assert!(!Arc::ptr_eq(active.get(&32).unwrap(), &replaced));
        assert!(original.get(&257).is_none());
        assert!(active.get(&1).is_none());
        assert_eq!(original.keys.get(1), Some(&1));
        assert_eq!(active.keys.get(1), Some(&256));
        assert_eq!(active.keys.last(), Some(&257));
    }

    #[test]
    fn insert_entry_should_replace_without_duplicating_keys() {
        let mut state = L1State::empty();
        let original = entry(7);
        let replacement = entry(7);

        assert!(state.insert_entry(7, original).is_none());
        let removed = state.insert_entry(7, replacement.clone());

        state.assert_invariants();
        assert!(removed.is_some());
        assert_eq!(state.len(), 1);
        assert_eq!(state.keys.iter().cloned().collect::<Vec<_>>(), vec![7]);
        assert!(Arc::ptr_eq(
            state.get(&7).expect("replacement entry should be present"),
            &replacement
        ));
    }

    #[test]
    fn remove_entry_should_swap_remove_and_update_moved_key_position() {
        let mut state = L1State::empty();
        state.insert_entry(1, entry(1));
        let removed = entry(2);
        state.insert_entry(2, removed.clone());
        state.insert_entry(3, entry(3));

        let actual = state.remove_entry(&2).expect("entry should be removed");

        state.assert_invariants();
        assert!(Arc::ptr_eq(&actual, &removed));
        assert_eq!(state.keys.iter().cloned().collect::<Vec<_>>(), vec![1, 3]);
        assert_eq!(state.entries.get(&3).map(|(_, index)| *index), Some(1));
        assert!(!state.contains_key(&2));
    }

    #[test]
    fn choose_sampled_lru_victim_should_return_none_for_empty_state() {
        let state = L1State::<Item>::empty();
        let mut rng = fastrand::Rng::with_seed(1);

        assert_eq!(choose_sampled_lru_victim(&state, &mut rng), None);
    }

    #[test]
    fn choose_sampled_lru_victim_should_choose_lowest_epoch_when_sample_covers_state() {
        let mut state = L1State::empty();
        let newest = entry(1);
        newest.bump_access_epoch(30);
        let oldest = entry(2);
        oldest.bump_access_epoch(5);
        let middle = entry(3);
        middle.bump_access_epoch(20);

        state.insert_entry(1, newest);
        state.insert_entry(2, oldest);
        state.insert_entry(3, middle);

        let mut rng = fastrand::Rng::with_seed(1);

        assert_eq!(choose_sampled_lru_victim(&state, &mut rng), Some(2));
    }

    proptest! {
        #[test]
        fn insert_remove_sequences_should_keep_state_invariants(
            operations in prop::collection::vec((any::<bool>(), -12_i64..=12), 0..200)
        ) {
            let mut state = L1State::empty();
            let mut expected_ids = BTreeSet::new();

            for (insert, id) in operations {
                if insert {
                    state.insert_entry(id, entry(id));
                    expected_ids.insert(id);
                } else {
                    state.remove_entry(&id);
                    expected_ids.remove(&id);
                }

                state.assert_invariants();
                prop_assert_eq!(state.len(), expected_ids.len());
                for expected_id in &expected_ids {
                    prop_assert!(state.contains_key(expected_id));
                }
            }
        }
    }
}
