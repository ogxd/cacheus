use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::RwLock;

/// Identity hasher for keys that are already 128-bit `gxhash` digests.
#[derive(Default)]
struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut buf = [0u8; 8];
        let n = bytes.len().min(8);
        buf[..n].copy_from_slice(&bytes[..n]);
        self.0 = u64::from_ne_bytes(buf);
    }

    #[inline]
    fn write_u128(&mut self, i: u128) {
        // Mix upper and lower halves so sharding on low bits doesn't collide with bucket bits.
        self.0 = (i as u64) ^ ((i >> 64) as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<IdentityHasher>>;

struct MemoryEntry<V> {
    value: Arc<V>,
    size: usize,
    visited: AtomicBool,
}

/// SIEVE / second-chance cache shard bounded by byte capacity.
/// Reads only need `&self` (shared lock) and perform zero writes on hot keys.
pub struct MemoryLru<V> {
    #[cfg(test)]
    capacity_bytes: usize,
    used_bytes: usize,
    entries: FastMap<u128, MemoryEntry<V>>,
    order: VecDeque<u128>,
}

impl<V> MemoryLru<V> {
    pub fn new(_capacity_bytes: usize) -> Self {
        Self {
            #[cfg(test)]
            capacity_bytes: _capacity_bytes,
            used_bytes: 0,
            entries: FastMap::default(),
            order: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn get(&self, key: u128) -> Option<Arc<V>> {
        let entry = self.entries.get(&key)?;
        if !entry.visited.load(Ordering::Relaxed) {
            entry.visited.store(true, Ordering::Relaxed);
        }
        Some(Arc::clone(&entry.value))
    }

    /// Inserts the value, evicting unvisited entries in FIFO/SIEVE order; returns false when the value exceeds the capacity.
    #[cfg(test)]
    pub fn insert(&mut self, key: u128, value: Arc<V>, size: usize) -> bool {
        if size > self.capacity_bytes {
            return false;
        }

        self.remove(key);
        while self.used_bytes + size > self.capacity_bytes {
            if self.evict_one().is_none() {
                break;
            }
        }

        self.insert_unchecked(key, value, size);
        true
    }

    fn insert_unchecked(&mut self, key: u128, value: Arc<V>, size: usize) {
        self.order.push_back(key);
        self.entries.insert(
            key,
            MemoryEntry {
                value,
                size,
                visited: AtomicBool::new(false),
            },
        );
        self.used_bytes += size;
    }

    fn remove(&mut self, key: u128) -> usize {
        if let Some(entry) = self.entries.remove(&key) {
            self.used_bytes -= entry.size;
            entry.size
        } else {
            0
        }
    }

    /// Evicts one entry using SIEVE/second-chance and returns the freed byte count.
    fn evict_one(&mut self) -> Option<usize> {
        while let Some(candidate) = self.order.pop_front() {
            let Some(entry) = self.entries.get(&candidate) else {
                // Tombstone from a prior `remove` / replacement.
                continue;
            };
            if entry.visited.swap(false, Ordering::Relaxed) {
                self.order.push_back(candidate);
                continue;
            }
            if let Some(evicted) = self.entries.remove(&candidate) {
                self.used_bytes -= evicted.size;
                return Some(evicted.size);
            }
        }
        None
    }
}

const SHARDS: usize = 64;

/// 64-way sharded in-memory cache with shared-read locks and global byte budget.
pub struct ShardedMemory<V> {
    shards: [RwLock<MemoryLru<V>>; SHARDS],
    capacity_bytes: usize,
    used_bytes: AtomicUsize,
    evict_cursor: AtomicUsize,
}

impl<V> ShardedMemory<V> {
    pub fn new(capacity_bytes: usize) -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(MemoryLru::new(usize::MAX))),
            capacity_bytes,
            used_bytes: AtomicUsize::new(0),
            evict_cursor: AtomicUsize::new(0),
        }
    }

    #[inline]
    fn shard_index(key: u128) -> usize {
        (key as usize) & (SHARDS - 1)
    }

    #[inline]
    pub fn get(&self, key: u128) -> Option<Arc<V>> {
        self.shards[Self::shard_index(key)].read().get(key)
    }

    pub fn insert(&self, key: u128, value: Arc<V>, size: usize) -> bool {
        if size > self.capacity_bytes {
            return false;
        }

        let target_idx = Self::shard_index(key);
        {
            let mut shard = self.shards[target_idx].write();
            let freed = shard.remove(key);
            if freed > 0 {
                self.used_bytes.fetch_sub(freed, Ordering::Relaxed);
            }
        }

        // Evict across shards until the global byte budget has room.
        while self.used_bytes.load(Ordering::Relaxed) + size > self.capacity_bytes {
            let mut evicted_any = false;
            for _ in 0..SHARDS {
                let idx = self.evict_cursor.fetch_add(1, Ordering::Relaxed) & (SHARDS - 1);
                if let Some(freed) = self.shards[idx].write().evict_one() {
                    self.used_bytes.fetch_sub(freed, Ordering::Relaxed);
                    evicted_any = true;
                    if self.used_bytes.load(Ordering::Relaxed) + size <= self.capacity_bytes {
                        break;
                    }
                }
            }
            if !evicted_any {
                break;
            }
        }

        let mut shard = self.shards[target_idx].write();
        let freed = shard.remove(key);
        if freed > 0 {
            self.used_bytes.fetch_sub(freed, Ordering::Relaxed);
        }
        shard.insert_unchecked(key, value, size);
        self.used_bytes.fetch_add(size, Ordering::Relaxed);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_least_recently_used_entry_when_full() {
        let mut lru = MemoryLru::new(30);
        lru.insert(1, Arc::new("a"), 10);
        lru.insert(2, Arc::new("b"), 10);
        lru.insert(3, Arc::new("c"), 10);
        lru.get(1);

        lru.insert(4, Arc::new("d"), 10);

        assert!(lru.get(1).is_some());
        assert!(lru.get(2).is_none());
        assert!(lru.get(3).is_some());
        assert!(lru.get(4).is_some());
    }

    #[test]
    fn evicts_as_many_entries_as_needed_for_a_large_value() {
        let mut lru = MemoryLru::new(30);
        lru.insert(1, Arc::new("a"), 10);
        lru.insert(2, Arc::new("b"), 10);
        lru.insert(3, Arc::new("c"), 10);

        assert!(lru.insert(4, Arc::new("d"), 25));

        assert_eq!(lru.len(), 1);
        assert!(lru.get(4).is_some());
    }

    #[test]
    fn rejects_value_larger_than_capacity() {
        let mut lru = MemoryLru::new(30);
        lru.insert(1, Arc::new("a"), 10);

        assert!(!lru.insert(2, Arc::new("b"), 31));

        assert!(lru.get(1).is_some());
        assert!(lru.get(2).is_none());
    }

    #[test]
    fn replacing_a_key_releases_its_previous_size() {
        let mut lru = MemoryLru::new(30);
        lru.insert(1, Arc::new("a"), 20);
        lru.insert(1, Arc::new("b"), 20);

        assert!(lru.insert(2, Arc::new("c"), 10));

        assert_eq!(*lru.get(1).unwrap(), "b");
        assert!(lru.get(2).is_some());
    }
}
