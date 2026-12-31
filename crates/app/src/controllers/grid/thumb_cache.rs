//! Byte-accounted LRU thumbnail cache (ADR 0021).
//!
//! Uses a monotonic stamp queue for O(1) amortized access/eviction with zero
//! `unsafe` and zero extra crate dependencies. Entries whose [`FileId`] is in
//! the caller-supplied `pinned` set (currently visible tiles) are never evicted.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet, VecDeque};

use albumen_core_api::model::FileId;

/// Default UI/CPU thumbnail cache budget: 32 MiB.
///
/// FemtoVG keeps both the CPU `SharedPixelBuffer` and an uploaded GL texture
/// per `slint::Image`, so 32 MiB CPU bounds combined thumbnail memory around
/// ~64 MiB — holding ~327 tiles at 160×160 RGBA8 (~6–9 screens at 1200×800)
/// with generous headroom beneath the 200 MB process working-set budget.
pub(crate) const DEFAULT_THUMB_CACHE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug)]
struct CacheEntry<V> {
    value: V,
    byte_size: usize,
    stamp: u64,
}

/// Byte-bounded LRU cache keyed by [`FileId`].
#[derive(Debug)]
pub(crate) struct ByteLruCache<V> {
    entries: HashMap<FileId, CacheEntry<V>>,
    order: VecDeque<(FileId, u64)>,
    next_stamp: u64,
    used_bytes: usize,
    budget_bytes: usize,
}

impl<V> ByteLruCache<V> {
    pub(crate) fn new(budget_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            next_stamp: 1,
            used_bytes: 0,
            budget_bytes,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, id: FileId) -> bool {
        self.entries.contains_key(&id)
    }

    /// Drops the entries that `keep` rejects.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(FileId, &mut V) -> bool) {
        let used_bytes = &mut self.used_bytes;
        self.entries.retain(|&id, entry| {
            let kept = keep(id, &mut entry.value);
            if !kept {
                *used_bytes = used_bytes.saturating_sub(entry.byte_size);
            }
            kept
        });
    }

    pub(crate) fn peek(&self, id: FileId) -> Option<&V> {
        self.entries.get(&id).map(|e| &e.value)
    }

    /// Returns a reference and marks `id` as most-recently used.
    pub(crate) fn get(&mut self, id: FileId) -> Option<&V> {
        if !self.entries.contains_key(&id) {
            return None;
        }
        let stamp = self.alloc_stamp();
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.stamp = stamp;
        }
        self.order.push_back((id, stamp));
        self.maybe_compact();
        self.entries.get(&id).map(|entry| &entry.value)
    }

    /// Inserts or replaces `id`, then evicts oldest unpinned entries until
    /// `used_bytes <= budget_bytes` (or only pinned entries remain).
    pub(crate) fn insert(
        &mut self,
        id: FileId,
        value: V,
        byte_size: usize,
        pinned: &HashSet<FileId>,
    ) {
        let stamp = self.alloc_stamp();
        if let Some(prev) = self.entries.insert(
            id,
            CacheEntry {
                value,
                byte_size,
                stamp,
            },
        ) {
            self.used_bytes = self.used_bytes.saturating_sub(prev.byte_size);
        }
        self.used_bytes = self.used_bytes.saturating_add(byte_size);
        self.order.push_back((id, stamp));
        self.evict_unpinned(pinned);
        self.maybe_compact();
    }

    /// Evicts oldest entries not present in `pinned` while over budget.
    pub(crate) fn evict_unpinned(&mut self, pinned: &HashSet<FileId>) {
        if self.used_bytes <= self.budget_bytes {
            return;
        }
        // Short-circuit when every resident entry is pinned so we never allocate
        // a temporary `Vec` or scan the queue in O(N^2) under 4K pinned overscan.
        let has_unpinned = self.entries.keys().any(|id| !pinned.contains(id));
        if !has_unpinned {
            return;
        }
        let mut skipped_pinned = Vec::new();
        while self.used_bytes > self.budget_bytes {
            let Some((id, stamp)) = self.order.pop_front() else {
                break;
            };
            let Some(entry) = self.entries.get(&id) else {
                continue;
            };
            if entry.stamp != stamp {
                // Stale queue record superseded by a newer access/insert.
                continue;
            }
            if pinned.contains(&id) {
                skipped_pinned.push((id, stamp));
                continue;
            }
            if let Some(removed) = self.entries.remove(&id) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.byte_size);
            }
        }
        // Requeue pinned entries at the front so their relative age is preserved.
        for item in skipped_pinned.into_iter().rev() {
            self.order.push_front(item);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.used_bytes = 0;
    }

    fn alloc_stamp(&mut self) -> u64 {
        let s = self.next_stamp;
        self.next_stamp = self.next_stamp.wrapping_add(1).max(1);
        s
    }

    fn maybe_compact(&mut self) {
        let threshold = self.entries.len().saturating_mul(4).saturating_add(64);
        if self.order.len() <= threshold {
            return;
        }
        self.order
            .retain(|(id, stamp)| self.entries.get(id).is_some_and(|e| e.stamp == *stamp));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_least_recently_used_by_bytes() {
        let mut cache = ByteLruCache::new(100);
        let pinned = HashSet::new();

        cache.insert(FileId(1), "a", 40, &pinned);
        cache.insert(FileId(2), "b", 40, &pinned);
        assert_eq!(cache.used_bytes(), 80);

        // Touch item 1 so item 2 becomes oldest.
        assert_eq!(cache.get(FileId(1)), Some(&"a"));
        cache.insert(FileId(3), "c", 40, &pinned);

        assert!(!cache.contains(FileId(2)));
        assert!(cache.contains(FileId(1)));
        assert!(cache.contains(FileId(3)));
        assert_eq!(cache.used_bytes(), 80);
    }

    #[test]
    fn pinned_entries_are_never_evicted() {
        let mut cache = ByteLruCache::new(60);
        let mut pinned = HashSet::new();
        pinned.insert(FileId(1));

        cache.insert(FileId(1), "vis", 40, &pinned);
        cache.insert(FileId(2), "old", 40, &pinned);
        // Item 1 is older but pinned, so item 2 is evicted instead.
        assert!(cache.contains(FileId(1)));
        assert!(!cache.contains(FileId(2)));
        assert_eq!(cache.used_bytes(), 40);

        // Even if all entries are pinned and exceed budget, none are dropped.
        pinned.insert(FileId(3));
        cache.insert(FileId(3), "vis2", 40, &pinned);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.used_bytes(), 80);

        // Once unpinned, eviction brings usage back under budget.
        pinned.remove(&FileId(1));
        cache.evict_unpinned(&pinned);
        assert!(!cache.contains(FileId(1)));
        assert!(cache.contains(FileId(3)));
        assert_eq!(cache.used_bytes(), 40);
    }

    #[test]
    fn overwrite_updates_byte_accounting() {
        let mut cache = ByteLruCache::new(100);
        let pinned = HashSet::new();

        cache.insert(FileId(1), "small", 30, &pinned);
        cache.insert(FileId(1), "larger", 70, &pinned);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.used_bytes(), 70);
        assert_eq!(cache.peek(FileId(1)), Some(&"larger"));
    }

    #[test]
    fn compacts_stale_order_records() {
        let mut cache = ByteLruCache::new(1024);
        let pinned = HashSet::new();
        cache.insert(FileId(1), 1_u32, 8, &pinned);
        for _ in 0..200 {
            let _ = cache.get(FileId(1));
        }
        assert_eq!(cache.len(), 1);
        assert!(cache.order.len() < 80);
    }

    #[test]
    fn pinned_only_eviction_short_circuits_and_clear_resets() {
        let mut cache = ByteLruCache::new(40);
        let mut pinned = HashSet::new();
        pinned.insert(FileId(1));
        pinned.insert(FileId(2));
        pinned.insert(FileId(999)); // unrelated id

        cache.insert(FileId(1), "a", 30, &pinned);
        cache.insert(FileId(2), "b", 30, &pinned);
        let order_len_before = cache.order.len();
        cache.evict_unpinned(&pinned);
        assert_eq!(cache.order.len(), order_len_before);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.used_bytes(), 60);

        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.used_bytes(), 0);
        assert!(!cache.contains(FileId(1)));
    }
}
