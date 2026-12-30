use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Least recently used map bounded by the total size of its values.
pub struct MemoryLru<V>
{
    capacity_bytes: usize,
    used_bytes: usize,
    tick: u64,
    entries: HashMap<u128, MemoryEntry<V>>,
    recency: BTreeMap<u64, u128>,
}

struct MemoryEntry<V>
{
    value: Arc<V>,
    size: usize,
    tick: u64,
}

impl<V> MemoryLru<V>
{
    pub fn new(capacity_bytes: usize) -> Self
    {
        Self {
            capacity_bytes,
            used_bytes: 0,
            tick: 0,
            entries: HashMap::new(),
            recency: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize
    {
        self.entries.len()
    }

    pub fn get(&mut self, key: u128) -> Option<Arc<V>>
    {
        let tick = self.next_tick();
        let entry = self.entries.get_mut(&key)?;
        self.recency.remove(&entry.tick);
        entry.tick = tick;
        self.recency.insert(tick, key);
        Some(entry.value.clone())
    }

    /// Inserts the value, evicting the least recently used entries; returns false when the value exceeds the capacity.
    pub fn insert(&mut self, key: u128, value: Arc<V>, size: usize) -> bool
    {
        if size > self.capacity_bytes {
            return false;
        }

        self.remove(key);
        while self.used_bytes + size > self.capacity_bytes {
            let Some((_, oldest)) = self.recency.pop_first() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.used_bytes -= evicted.size;
            }
        }

        let tick = self.next_tick();
        self.recency.insert(tick, key);
        self.entries.insert(key, MemoryEntry { value, size, tick });
        self.used_bytes += size;
        true
    }

    fn remove(&mut self, key: u128)
    {
        if let Some(entry) = self.entries.remove(&key) {
            self.recency.remove(&entry.tick);
            self.used_bytes -= entry.size;
        }
    }

    fn next_tick(&mut self) -> u64
    {
        self.tick += 1;
        self.tick
    }
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    fn evicts_least_recently_used_entry_when_full()
    {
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
    fn evicts_as_many_entries_as_needed_for_a_large_value()
    {
        let mut lru = MemoryLru::new(30);
        lru.insert(1, Arc::new("a"), 10);
        lru.insert(2, Arc::new("b"), 10);
        lru.insert(3, Arc::new("c"), 10);

        assert!(lru.insert(4, Arc::new("d"), 25));

        assert_eq!(lru.len(), 1);
        assert!(lru.get(4).is_some());
    }

    #[test]
    fn rejects_value_larger_than_capacity()
    {
        let mut lru = MemoryLru::new(30);
        lru.insert(1, Arc::new("a"), 10);

        assert!(!lru.insert(2, Arc::new("b"), 31));

        assert!(lru.get(1).is_some());
        assert!(lru.get(2).is_none());
    }

    #[test]
    fn replacing_a_key_releases_its_previous_size()
    {
        let mut lru = MemoryLru::new(30);
        lru.insert(1, Arc::new("a"), 20);
        lru.insert(1, Arc::new("b"), 20);

        assert!(lru.insert(2, Arc::new("c"), 10));

        assert_eq!(*lru.get(1).unwrap(), "b");
        assert!(lru.get(2).is_some());
    }
}
