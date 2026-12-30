mod disk;
mod inflight;
mod memory;
mod retry;

use std::io::BufReader;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::task::JoinHandle;

use crate::config::cache::CachedResponse;
use disk::DiskStore;
use memory::ShardedMemory;
pub use inflight::{wait, FetchGuard, InflightTracker, Join};
pub use retry::RetryTracker;

/// Cache entries held in memory and, when a disk store is configured, persisted to disk.
pub struct CacheStore
{
    name: String,
    memory: ShardedMemory<CachedResponse>,
    /// Incremented on every in-memory write/eviction so per-connection L0 slots stay coherent.
    version: AtomicU64,
    disk: Option<Arc<DiskStore>>,
    // Concurrent misses after a restart would otherwise each load the same large entry in memory
    disk_load: tokio::sync::Mutex<()>,
    retry: RetryTracker,
    inflight: InflightTracker,
}

impl CacheStore
{
    pub fn in_memory(name: &str, memory_size_bytes: usize) -> Self
    {
        Self {
            name: name.to_string(),
            memory: ShardedMemory::new(memory_size_bytes),
            version: AtomicU64::new(1),
            disk: None,
            disk_load: tokio::sync::Mutex::new(()),
            retry: RetryTracker::default(),
            inflight: InflightTracker::default(),
        }
    }

    /// Creates a store persisted under the path, or a memory-only store when the path is not usable.
    pub fn hybrid(name: &str, memory_size_bytes: usize, path: &str, disk_size_bytes: u64) -> Self
    {
        let disk = match DiskStore::open(path, disk_size_bytes) {
            Ok(disk) => Some(Arc::new(disk)),
            Err(e) => {
                error!("Cache '{}': could not open disk store '{}', running in memory only: {}", name, path, e);
                None
            }
        };
        Self {
            name: name.to_string(),
            memory: ShardedMemory::new(memory_size_bytes),
            version: AtomicU64::new(1),
            disk,
            disk_load: tokio::sync::Mutex::new(()),
            retry: RetryTracker::default(),
            inflight: InflightTracker::default(),
        }
    }

    #[inline]
    pub fn version(&self) -> u64
    {
        self.version.load(Ordering::Acquire)
    }

    pub fn retry(&self) -> &RetryTracker
    {
        &self.retry
    }

    pub fn inflight(&self) -> &InflightTracker
    {
        &self.inflight
    }

    /// Synchronous in-memory lookup without awaiting.
    #[inline]
    pub fn get_memory(&self, key: u128) -> Option<Arc<CachedResponse>>
    {
        self.memory.get(key)
    }

    /// Returns the entry from memory, or loads it from disk into memory.
    pub async fn get(&self, key: u128) -> Option<Arc<CachedResponse>>
    {
        if let Some(entry) = self.memory.get(key) {
            return Some(entry);
        }

        let disk = self.disk.clone()?;
        let _disk_load = self.disk_load.lock().await;
        if let Some(entry) = self.memory.get(key) {
            return Some(entry);
        }
        let loaded = tokio::task::spawn_blocking(move || -> std::io::Result<Option<CachedResponse>> {
            match disk.open_entry(key)? {
                Some(file) => match CachedResponse::decode(&mut BufReader::new(file)) {
                    Ok(entry) => Ok(Some(entry)),
                    Err(e) => {
                        disk.remove(key)?;
                        Err(e)
                    }
                },
                None => Ok(None),
            }
        })
        .await;

        match loaded {
            Ok(Ok(Some(entry))) => {
                debug!("Cache '{}': entry {:032x} loaded from disk", self.name, key);
                let entry = Arc::new(entry);
                self.insert_in_memory(key, entry.clone());
                Some(entry)
            }
            Ok(Ok(None)) => None,
            Ok(Err(e)) => {
                warn!("Cache '{}': could not read entry {:032x} from disk: {}", self.name, key, e);
                None
            }
            Err(e) => {
                warn!("Cache '{}': disk read task failed: {}", self.name, e);
                None
            }
        }
    }

    /// Inserts the entry in memory and starts its write to disk, whose handle is returned.
    pub fn insert(&self, key: u128, entry: CachedResponse) -> Option<JoinHandle<()>>
    {
        let entry = Arc::new(entry);
        self.insert_in_memory(key, entry.clone());

        let disk = self.disk.clone()?;
        let name = self.name.clone();
        Some(tokio::task::spawn_blocking(move || {
            if let Err(e) = disk.write(key, |writer| entry.encode(writer)) {
                warn!("Cache '{}': could not write entry {:032x} to disk: {}", name, key, e);
            }
        }))
    }

    fn insert_in_memory(&self, key: u128, entry: Arc<CachedResponse>)
    {
        let size = entry.size();
        if self.memory.insert(key, entry, size) {
            self.version.fetch_add(1, Ordering::Release);
        } else {
            warn!("Cache '{}': entry {:032x} of {} bytes exceeds the memory capacity and is not kept in memory", self.name, key, size);
        }
    }
}

#[cfg(test)]
mod tests
{
    use hyper::Response;

    use super::*;
    use crate::buffered_body::BufferedBody;

    const MIB: usize = 1024 * 1024;

    fn entry(body: &[u8]) -> CachedResponse
    {
        CachedResponse::new(1, Response::builder().status(200).body(BufferedBody::from_body(body)).unwrap())
    }

    fn store_at(path: &std::path::Path) -> CacheStore
    {
        CacheStore::hybrid("test", 256 * MIB, path.to_str().unwrap(), 512 * MIB as u64)
    }

    #[tokio::test]
    async fn entry_larger_than_64_mib_survives_a_restart()
    {
        let directory = tempfile::tempdir().unwrap();
        let body = vec![7u8; 80 * MIB];
        store_at(directory.path()).insert(1, entry(&body)).unwrap().await.unwrap();

        let restarted = store_at(directory.path());
        let loaded = restarted.get(1).await.expect("Entry should be loaded from disk");

        assert_eq!(loaded.response.body().body_bytes(), body.as_slice());
        assert!(restarted.memory.get(1).is_some(), "Loaded entry should be kept in memory");
    }

    #[tokio::test]
    async fn entry_larger_than_memory_is_still_served_from_disk()
    {
        let directory = tempfile::tempdir().unwrap();
        let store = CacheStore::hybrid("test", 10, directory.path().to_str().unwrap(), MIB as u64);

        store.insert(1, entry(b"larger than ten bytes")).unwrap().await.unwrap();

        assert_eq!(store.get(1).await.unwrap().response.body().body_bytes(), b"larger than ten bytes");
    }

    #[tokio::test]
    async fn corrupted_disk_entry_is_a_miss_and_is_removed()
    {
        let directory = tempfile::tempdir().unwrap();
        store_at(directory.path()).insert(1, entry(b"hello")).unwrap().await.unwrap();
        let entry_path = directory.path().join(format!("{:032x}", 1));
        std::fs::write(&entry_path, b"corrupted").unwrap();

        assert!(store_at(directory.path()).get(1).await.is_none());
        assert!(!entry_path.exists());
    }

    #[tokio::test]
    async fn unusable_path_falls_back_to_memory()
    {
        let directory = tempfile::tempdir().unwrap();
        let file_path = directory.path().join("file");
        std::fs::write(&file_path, b"not a directory").unwrap();

        let store = store_at(&file_path);

        assert!(store.disk.is_none());
        assert!(store.insert(1, entry(b"hello")).is_none());
        assert!(store.get(1).await.is_some());
    }
}
