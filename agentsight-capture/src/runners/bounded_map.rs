// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

/// Bounded insertion-order map that keeps its eviction queue strictly O(capacity)
/// across remove/reuse cycles and never lets a stale queue entry evict a reused key.
#[derive(Debug)]
pub(crate) struct BoundedOrderMap<K, V> {
    capacity: usize,
    next_gen: u64,
    entries: HashMap<K, (u64, V)>,
    order: VecDeque<(K, u64)>,
}

impl<K: Eq + Hash + Clone, V> BoundedOrderMap<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            next_gen: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn queue_len(&self) -> usize {
        self.order.len()
    }

    pub(crate) fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|(_, v)| v)
    }

    pub(crate) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.entries.get_mut(key).map(|(_, v)| v)
    }

    /// Update an existing entry in place (preserving its insertion position), or
    /// insert a new entry and evict the oldest live entry if at capacity.
    pub(crate) fn insert_or_update(&mut self, key: K, value: V) -> Option<V> {
        if let Some((_, existing)) = self.entries.get_mut(&key) {
            *existing = value;
            return None;
        }
        let evicted = self.evict_if_full();
        self.insert_fresh(key, value);
        evicted
    }

    /// Replace an existing entry (returning the replaced value and refreshing
    /// insertion order), or insert and evict the oldest live entry if at capacity.
    pub(crate) fn insert_replacing(&mut self, key: K, value: V) -> Option<V> {
        if self.entries.contains_key(&key) {
            return self.insert_fresh(key, value);
        }
        let evicted = self.evict_if_full();
        self.insert_fresh(key, value);
        evicted
    }

    fn insert_fresh(&mut self, key: K, value: V) -> Option<V> {
        let epoch = self.alloc_gen();
        let prev = self.entries.insert(key.clone(), (epoch, value)).map(|(_, v)| v);
        self.order.push_back((key, epoch));
        self.compact_if_needed();
        prev
    }

    pub(crate) fn remove(&mut self, key: &K) -> Option<V> {
        let removed = self.entries.remove(key).map(|(_, v)| v);
        if removed.is_some() {
            self.prune_stale_head();
        }
        removed
    }

    pub(crate) fn drain_values(&mut self) -> Vec<V> {
        self.order.clear();
        std::mem::take(&mut self.entries)
            .into_values()
            .map(|(_, v)| v)
            .collect()
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn alloc_gen(&mut self) -> u64 {
        if self.next_gen == u64::MAX {
            self.renumber_generations();
        }
        self.next_gen += 1;
        self.next_gen
    }

    fn renumber_generations(&mut self) {
        let mut live_order = VecDeque::with_capacity(self.entries.len());
        let mut next = 0_u64;
        for (key, gen_id) in std::mem::take(&mut self.order) {
            if let Some((cur_gen, _)) = self.entries.get_mut(&key) {
                if *cur_gen == gen_id {
                    next += 1;
                    *cur_gen = next;
                    live_order.push_back((key, next));
                }
            }
        }
        self.order = live_order;
        self.next_gen = next;
    }

    fn prune_stale_head(&mut self) {
        while let Some((front_key, front_gen)) = self.order.front() {
            if self
                .entries
                .get(front_key)
                .is_some_and(|(cur_gen, _)| cur_gen == front_gen)
            {
                break;
            }
            self.order.pop_front();
        }
    }

    fn compact_if_needed(&mut self) {
        if self.order.len() > self.capacity.saturating_mul(2) {
            self.order.retain(|(k, g)| {
                self.entries
                    .get(k)
                    .is_some_and(|(cur_gen, _)| cur_gen == g)
            });
        }
    }

    fn evict_if_full(&mut self) -> Option<V> {
        if self.entries.len() < self.capacity {
            return None;
        }
        self.prune_stale_head();
        while self.entries.len() >= self.capacity {
            let (oldest_key, oldest_gen) = self.order.pop_front()?;
            if self
                .entries
                .get(&oldest_key)
                .is_some_and(|(cur_gen, _)| *cur_gen == oldest_gen)
            {
                return self.entries.remove(&oldest_key).map(|(_, v)| v);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::BoundedOrderMap;

    #[test]
    fn repeated_insert_remove_cycles_keep_queue_bounded() {
        let mut map = BoundedOrderMap::new(2);
        assert_eq!(map.insert_or_update(1_u64, "pinned"), None);
        for i in 0_u64..100_000 {
            let key = 100 + i;
            assert_eq!(map.insert_or_update(key, "ephemeral"), None);
            assert_eq!(map.remove(&key), Some("ephemeral"));
        }
        assert_eq!(map.len(), 1);
        assert!(map.queue_len() <= 4, "queue grew to {}", map.queue_len());
        assert_eq!(map.get(&1), Some(&"pinned"));
    }

    #[test]
    fn reused_key_is_not_evicted_by_stale_queue_entry() {
        let mut map = BoundedOrderMap::new(2);
        assert_eq!(map.insert_or_update(0xA_u64, "a1"), None);
        assert_eq!(map.remove(&0xA), Some("a1"));
        assert_eq!(map.insert_or_update(0xB, "b1"), None);
        assert_eq!(map.insert_or_update(0xA, "a2"), None);
        assert_eq!(map.insert_or_update(0xC, "c1"), Some("b1"));
        assert!(!map.contains_key(&0xB));
        assert_eq!(map.get(&0xA), Some(&"a2"));
        assert_eq!(map.get(&0xC), Some(&"c1"));

        let mut map2 = BoundedOrderMap::new(3);
        map2.insert_replacing(1_u64, "x");
        map2.insert_replacing(2, "a1");
        assert_eq!(map2.remove(&2), Some("a1"));
        map2.insert_replacing(3, "b");
        map2.insert_replacing(2, "a2");
        assert_eq!(map2.insert_replacing(4, "c"), Some("x"));
        assert_eq!(map2.insert_replacing(5, "d"), Some("b"));
        assert_eq!(map2.get(&2), Some(&"a2"));
        if let Some(v) = map2.get_mut(&2) {
            *v = "a3";
        }
        assert_eq!(map2.drain_values().len(), 3);
        map2.clear();
        assert_eq!(map2.len(), 0);
    }

    #[test]
    fn generation_wraparound_renumbers_live_entries_without_collision() {
        let mut map = BoundedOrderMap::new(2);
        map.next_gen = u64::MAX - 1;
        assert_eq!(map.insert_or_update(1_u64, "first"), None);
        assert_eq!(map.insert_or_update(2_u64, "second"), None);
        assert_eq!(map.insert_or_update(3_u64, "third"), Some("first"));
        assert_eq!(map.get(&2), Some(&"second"));
        assert_eq!(map.get(&3), Some(&"third"));
    }
}
