//! Byte-budgeted O(1)-amortized LRU cache for thumbnail buffers (ADR 0021).

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

#[derive(Debug)]
struct CacheEntry<V> {
    value: V,
    byte_len: usize,
    stamp: u64,
}

/// Safe, zero-`unsafe` LRU cache evicting least-recently-used entries whenever
/// total tracked bytes exceed `max_bytes`.
#[derive(Debug)]
pub struct ByteLruCache<K, V> {
    max_bytes: usize,
    current_bytes: usize,
    next_stamp: u64,
    entries: HashMap<K, CacheEntry<V>>,
    order: VecDeque<(K, u64)>,
}

impl<K, V> ByteLruCache<K, V>
where
    K: Eq + Hash + Clone,
{
    /// Creates an empty cache capped at `max_bytes`.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            current_bytes: 0,
            next_stamp: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Returns the configured byte budget.
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Returns the sum of `byte_len` values currently cached.
    pub const fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    /// Returns the number of cached entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Looks up `key` and marks it as most-recently used.
    pub fn get(&mut self, key: &K) -> Option<&V> {
        let stamp = self.bump_stamp();
        let entry = self.entries.get_mut(key)?;
        entry.stamp = stamp;
        self.order.push_back((key.clone(), stamp));
        Self::compact_order(&self.entries, &mut self.order);
        Some(&self.entries.get(key)?.value)
    }

    /// Inserts or replaces `key` with `value` occupying `byte_len` bytes,
    /// evicting LRU entries as needed.
    ///
    /// Entries larger than `max_bytes` are not cached (existing entries remain
    /// intact); if `key` already existed, it is removed.
    pub fn insert(&mut self, key: K, value: V, byte_len: usize) {
        if let Some(prev) = self.entries.remove(&key) {
            self.current_bytes = self.current_bytes.saturating_sub(prev.byte_len);
        }
        if byte_len > self.max_bytes {
            return;
        }

        while self.current_bytes.saturating_add(byte_len) > self.max_bytes {
            if !self.evict_one() {
                break;
            }
        }

        let stamp = self.bump_stamp();
        self.order.push_back((key.clone(), stamp));
        self.entries.insert(
            key,
            CacheEntry {
                value,
                byte_len,
                stamp,
            },
        );
        self.current_bytes = self.current_bytes.saturating_add(byte_len);
        self.maybe_compact_order();
    }

    /// Removes `key` from the cache if present.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        let prev = self.entries.remove(key)?;
        self.current_bytes = self.current_bytes.saturating_sub(prev.byte_len);
        Some(prev.value)
    }

    /// Drops all cached entries.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.current_bytes = 0;
    }

    fn bump_stamp(&mut self) -> u64 {
        let s = self.next_stamp;
        self.next_stamp = self.next_stamp.wrapping_add(1);
        s
    }

    fn evict_one(&mut self) -> bool {
        while let Some((candidate, stamp)) = self.order.pop_front() {
            let is_live = self
                .entries
                .get(&candidate)
                .is_some_and(|e| e.stamp == stamp);
            if is_live && let Some(removed) = self.entries.remove(&candidate) {
                self.current_bytes = self.current_bytes.saturating_sub(removed.byte_len);
                return true;
            }
        }
        false
    }

    fn maybe_compact_order(&mut self) {
        Self::compact_order(&self.entries, &mut self.order);
    }

    fn compact_order(entries: &HashMap<K, CacheEntry<V>>, order: &mut VecDeque<(K, u64)>) {
        if order.len() <= entries.len().saturating_mul(2).saturating_add(64) {
            return;
        }
        order.retain(|(k, stamp)| entries.get(k).is_some_and(|e| e.stamp == *stamp));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_least_recently_used_by_byte_budget() {
        let mut cache = ByteLruCache::new(10);
        cache.insert("a", vec![1u8; 4], 4);
        cache.insert("b", vec![2u8; 4], 4);
        assert_eq!(cache.current_bytes(), 8);

        // Touch `a` so `b` becomes least-recently used.
        assert_eq!(
            cache.get(&"a").map(Vec::as_slice),
            Some([1u8; 4].as_slice())
        );

        cache.insert("c", vec![3u8; 4], 4);
        assert_eq!(cache.current_bytes(), 8);
        assert!(cache.get(&"b").is_none());
        assert!(cache.get(&"a").is_some());
        assert!(cache.get(&"c").is_some());

        // Oversized entry is ignored without flushing existing entries.
        cache.insert("huge", vec![9u8; 20], 20);
        assert_eq!(cache.current_bytes(), 8);
        assert!(cache.get(&"huge").is_none());
        assert_eq!(cache.len(), 2);

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.current_bytes(), 0);
    }
}
