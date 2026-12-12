//! The capacity and the eviction of the per-thread query-text caches: the compiled scripts
//! (`script/ast_cache.rs`) and the prepared GQL queries (`gql/cache.rs`).
//!
//! **Capacity.** One process-wide number of entries per thread and cache, [`DEFAULT_CAPACITY`]
//! at start, changed at any time through [`crate::exec::set_query_cache_capacity`] (a server
//! applies it from its settings without a restart). A thread reads it at every insert, so a
//! change reaches a running thread at its next miss: a larger value lets the cache grow, a
//! smaller one makes that insert evict down to the new size. `0` turns the caches off (nothing
//! is kept; a lookup always misses).
//!
//! **Eviction.** Least recently used: every hit and every insert stamps the entry with a
//! per-cache clock, and a full cache evicts the entry with the oldest stamp, so the hot texts of
//! a workload stay when a stream of one-off texts passes by. A hit costs one counter increment
//! and a store (no list to relink); the eviction scans the entries once, which a miss (a parse,
//! a compile) dwarfs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::error::TraverserError;

/// How many texts a thread keeps per cache until [`set_query_cache_capacity`] says otherwise.
pub(crate) const DEFAULT_CAPACITY: usize = 256;

/// The largest capacity [`set_query_cache_capacity`] accepts.
pub(crate) const MAX_CAPACITY: usize = 1 << 20;

/// The `InvalidOption` key of the setting.
const KEY: &str = "query_cache.capacity";

static CAPACITY: AtomicUsize = AtomicUsize::new(DEFAULT_CAPACITY);

/// The capacity in effect, as the caches read it.
pub(crate) fn capacity() -> usize {
    CAPACITY.load(Ordering::Relaxed)
}

/// The number of entries each thread keeps per query-text cache now
/// ([`set_query_cache_capacity`]). Returns `Result` so a check can be added later; it does not
/// fail today.
pub fn query_cache_capacity() -> Result<usize, Box<TraverserError>> {
    Ok(capacity())
}

/// Sets how many compiled scripts and prepared GQL queries each thread keeps, per cache (the
/// default is 256), without a restart: a thread applies the new value at its next insert, a
/// smaller one evicts the least recently used entries down to it. `0` turns the caches off
/// (every call compiles or prepares afresh); the largest value is 1 048 576. The setting is
/// process-wide and shared by every graph: the caches are per thread, not per database.
/// Returns `Result` so a check can be added later; it fails today for a value over the largest.
///
/// ```
/// use graphersal::exec;
/// exec::set_query_cache_capacity(512).unwrap();
/// assert_eq!(exec::query_cache_capacity().unwrap(), 512);
/// exec::set_query_cache_capacity(256).unwrap();
/// assert!(exec::set_query_cache_capacity(usize::MAX).is_err());
/// ```
pub fn set_query_cache_capacity(entries: usize) -> Result<(), Box<TraverserError>> {
    if entries > MAX_CAPACITY {
        return Err(Box::new(TraverserError::InvalidOption {
            key: KEY.to_string(),
            reason: format!("expected 0 (caches off) to {MAX_CAPACITY} entries, got {entries}"),
        }));
    }
    CAPACITY.store(entries, Ordering::Relaxed);
    Ok(())
}

/// One cached value and when it was last used.
struct Slot<V> {
    value: V,
    used: u64,
}

/// A text-keyed cache with least-recently-used eviction (module docs).
pub(crate) struct Lru<V> {
    map: HashMap<Box<str>, Slot<V>>,
    clock: u64,
}

impl<V> Default for Lru<V> {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            clock: 0,
        }
    }
}

impl<V> Lru<V> {
    /// The value of `key`, which counts as used now.
    pub(crate) fn get(&mut self, key: &str) -> Option<&V> {
        let slot = self.map.get_mut(key)?;
        self.clock += 1;
        slot.used = self.clock;
        Some(&slot.value)
    }

    /// Keeps `value` for `key` among at most `capacity` entries, evicting the least recently
    /// used ones to make room (all of them for `capacity` 0).
    pub(crate) fn insert(&mut self, key: &str, value: V, capacity: usize) {
        if capacity == 0 {
            self.map.clear();
            return;
        }
        self.clock += 1;
        let used = self.clock;
        if let Some(slot) = self.map.get_mut(key) {
            *slot = Slot { value, used };
            self.trim_to(capacity);
            return;
        }
        self.trim_to(capacity - 1);
        self.map.insert(key.into(), Slot { value, used });
    }

    /// Evicts the least recently used entries until at most `keep` are left.
    fn trim_to(&mut self, keep: usize) {
        let excess = self.map.len().saturating_sub(keep);
        match excess {
            0 => {}
            1 => {
                if let Some(oldest) = self.map.values().map(|slot| slot.used).min() {
                    self.map.retain(|_, slot| slot.used != oldest);
                }
            }
            _ => {
                let mut stamps: Vec<u64> = self.map.values().map(|slot| slot.used).collect();
                stamps.sort_unstable();
                let cutoff = stamps[excess - 1];
                self.map.retain(|_, slot| slot.used > cutoff);
            }
        }
    }

    /// The number of entries (tests).
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    /// Drops every entry (tests).
    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.map.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(cache: &Lru<u32>) -> Vec<String> {
        let mut keys: Vec<String> = cache.map.keys().map(|k| k.to_string()).collect();
        keys.sort();
        keys
    }

    #[test]
    fn the_least_recently_used_entry_goes_first() {
        let mut cache = Lru::default();
        for (i, key) in ["a", "b", "c"].into_iter().enumerate() {
            cache.insert(key, i as u32, 3);
        }
        assert_eq!(cache.get("a"), Some(&0), "a is hot now, b is the oldest");
        cache.insert("d", 3, 3);
        assert_eq!(keys(&cache), ["a", "c", "d"]);
        cache.insert("e", 4, 3);
        assert_eq!(keys(&cache), ["a", "d", "e"], "c was the oldest");
    }

    #[test]
    fn a_stream_of_one_off_texts_keeps_the_hot_ones() {
        let mut cache = Lru::default();
        cache.insert("hot", 1, 8);
        for i in 0..100 {
            assert!(cache.get("hot").is_some());
            cache.insert(&format!("once {i}"), 0, 8);
        }
        assert_eq!(cache.len(), 8);
        assert!(cache.get("hot").is_some());
    }

    #[test]
    fn a_text_already_held_is_replaced_not_duplicated() {
        let mut cache = Lru::default();
        cache.insert("a", 1, 2);
        cache.insert("b", 2, 2);
        cache.insert("a", 3, 2);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("a"), Some(&3));
        assert_eq!(cache.get("b"), Some(&2));
    }

    #[test]
    fn a_smaller_capacity_evicts_down_to_it_at_the_next_insert() {
        let mut cache = Lru::default();
        for i in 0..10u32 {
            cache.insert(&format!("k{i}"), i, 10);
        }
        cache.get("k0");
        cache.insert("new", 99, 4);
        assert_eq!(cache.len(), 4);
        assert_eq!(keys(&cache), ["k0", "k8", "k9", "new"]);
    }

    #[test]
    fn a_larger_capacity_lets_the_cache_grow() {
        let mut cache = Lru::default();
        for i in 0..4u32 {
            cache.insert(&format!("k{i}"), i, 4);
        }
        for i in 4..8u32 {
            cache.insert(&format!("k{i}"), i, 8);
        }
        assert_eq!(cache.len(), 8);
    }

    #[test]
    fn capacity_zero_keeps_nothing() {
        let mut cache = Lru::default();
        cache.insert("a", 1, 4);
        cache.insert("b", 2, 0);
        assert_eq!(cache.len(), 0);
        assert!(cache.get("a").is_none());
    }

    #[test]
    fn the_setting_is_validated_and_the_default_can_be_set_again() {
        let before = capacity();
        assert!(set_query_cache_capacity(MAX_CAPACITY + 1).is_err());
        assert_eq!(capacity(), before, "a refused value changes nothing");
        // Other tests of this process read the capacity: only the value they already see.
        set_query_cache_capacity(before).unwrap();
        assert_eq!(capacity(), before);
    }
}
