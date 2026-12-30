use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

const TEMP_EXTENSION: &str = "tmp";
const FOYER_FILE_PREFIX: &str = "foyer-storage-";

/// Directory holding one file per entry, bounded by the total size of its files.
pub struct DiskStore
{
    directory: PathBuf,
    capacity_bytes: u64,
    temp_counter: AtomicU64,
    index: Mutex<DiskIndex>,
}

#[derive(Default)]
struct DiskIndex
{
    used_bytes: u64,
    sequence: u64,
    files: HashMap<u128, DiskFile>,
}

struct DiskFile
{
    size: u64,
    sequence: u64,
}

impl DiskStore
{
    /// Opens the directory and indexes the entries it already holds.
    pub fn open(directory: impl Into<PathBuf>, capacity_bytes: u64) -> io::Result<Self>
    {
        let directory = directory.into();
        fs::create_dir_all(&directory)?;

        let mut found = Vec::new();
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let path = entry.path();
            if is_leftover(&path) {
                fs::remove_file(&path)?;
                continue;
            }
            let Some(key) = parse_key(&path) else {
                continue;
            };
            let metadata = entry.metadata()?;
            found.push((metadata.modified()?, key, metadata.len()));
        }
        found.sort();

        let mut index = DiskIndex::default();
        for (_, key, size) in found {
            index.add(key, size);
        }
        info!("Disk store '{}' holds {} entries ({} bytes)", directory.display(), index.files.len(), index.used_bytes);

        Ok(Self {
            directory,
            capacity_bytes,
            temp_counter: AtomicU64::new(0),
            index: Mutex::new(index),
        })
    }

    #[cfg(test)]
    pub fn len(&self) -> usize
    {
        self.index.lock().unwrap().files.len()
    }

    /// Opens the file of the entry, or returns None when the entry is not on disk.
    pub fn open_entry(&self, key: u128) -> io::Result<Option<File>>
    {
        if !self.index.lock().unwrap().files.contains_key(&key) {
            return Ok(None);
        }
        match File::open(self.entry_path(key)) {
            Ok(file) => Ok(Some(file)),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.index.lock().unwrap().remove(key);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Writes the entry through a temporary file, then evicts the oldest entries above the capacity.
    pub fn write<F>(&self, key: u128, encode: F) -> io::Result<()>
    where
        F: FnOnce(&mut BufWriter<File>) -> io::Result<()>,
    {
        let temp_path = self.directory.join(format!(
            "{:032x}.{}.{}",
            key,
            self.temp_counter.fetch_add(1, Ordering::Relaxed),
            TEMP_EXTENSION
        ));

        let size = match write_file(&temp_path, encode) {
            Ok(size) if size <= self.capacity_bytes => size,
            Ok(size) => {
                fs::remove_file(&temp_path)?;
                return Err(io::Error::other(format!(
                    "Entry of {} bytes exceeds the disk capacity of {} bytes",
                    size, self.capacity_bytes
                )));
            }
            Err(e) => {
                let _ = fs::remove_file(&temp_path);
                return Err(e);
            }
        };
        fs::rename(&temp_path, self.entry_path(key))?;

        let mut index = self.index.lock().unwrap();
        index.remove(key);
        index.add(key, size);
        while index.used_bytes > self.capacity_bytes {
            let Some(oldest) = index.oldest_key_except(key) else {
                break;
            };
            index.remove(oldest);
            if let Err(e) = fs::remove_file(self.entry_path(oldest)) {
                warn!("Could not evict disk entry {:032x}: {}", oldest, e);
            }
        }
        Ok(())
    }

    pub fn remove(&self, key: u128) -> io::Result<()>
    {
        self.index.lock().unwrap().remove(key);
        match fs::remove_file(self.entry_path(key)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn entry_path(&self, key: u128) -> PathBuf
    {
        self.directory.join(format!("{:032x}", key))
    }
}

impl DiskIndex
{
    fn add(&mut self, key: u128, size: u64)
    {
        self.sequence += 1;
        self.used_bytes += size;
        self.files.insert(key, DiskFile { size, sequence: self.sequence });
    }

    fn remove(&mut self, key: u128)
    {
        if let Some(file) = self.files.remove(&key) {
            self.used_bytes -= file.size;
        }
    }

    fn oldest_key_except(&self, key: u128) -> Option<u128>
    {
        self.files
            .iter()
            .filter(|(k, _)| **k != key)
            .min_by_key(|(_, file)| file.sequence)
            .map(|(k, _)| *k)
    }
}

fn write_file<F>(path: &Path, encode: F) -> io::Result<u64>
where
    F: FnOnce(&mut BufWriter<File>) -> io::Result<()>,
{
    let mut writer = BufWriter::new(File::create(path)?);
    encode(&mut writer)?;
    writer.flush()?;
    let file = writer.into_inner().map_err(|e| e.into_error())?;
    file.sync_all()?;
    Ok(file.metadata()?.len())
}

/// Tells whether the file is a partial write or a file of the former foyer store.
fn is_leftover(path: &Path) -> bool
{
    path.extension().is_some_and(|extension| extension == TEMP_EXTENSION)
        || path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with(FOYER_FILE_PREFIX))
}

fn parse_key(path: &Path) -> Option<u128>
{
    let name = path.file_name()?.to_str()?;
    if name.len() != 32 {
        return None;
    }
    u128::from_str_radix(name, 16).ok()
}

#[cfg(test)]
mod tests
{
    use std::io::Read;

    use super::*;

    fn write_bytes(store: &DiskStore, key: u128, bytes: &[u8]) -> io::Result<()>
    {
        store.write(key, |writer| writer.write_all(bytes))
    }

    fn read_bytes(store: &DiskStore, key: u128) -> Option<Vec<u8>>
    {
        let mut file = store.open_entry(key).unwrap()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        Some(bytes)
    }

    #[test]
    fn entries_survive_a_reopen()
    {
        let directory = tempfile::tempdir().unwrap();
        let store = DiskStore::open(directory.path(), 1024).unwrap();
        write_bytes(&store, 42, b"persisted").unwrap();
        drop(store);

        let reopened = DiskStore::open(directory.path(), 1024).unwrap();

        assert_eq!(reopened.len(), 1);
        assert_eq!(read_bytes(&reopened, 42).unwrap(), b"persisted");
    }

    #[test]
    fn evicts_oldest_entries_above_capacity()
    {
        let directory = tempfile::tempdir().unwrap();
        let store = DiskStore::open(directory.path(), 25).unwrap();
        write_bytes(&store, 1, &[0u8; 10]).unwrap();
        write_bytes(&store, 2, &[0u8; 10]).unwrap();

        write_bytes(&store, 3, &[0u8; 10]).unwrap();

        assert!(read_bytes(&store, 1).is_none());
        assert!(read_bytes(&store, 2).is_some());
        assert!(read_bytes(&store, 3).is_some());
        assert!(!directory.path().join(format!("{:032x}", 1)).exists());
    }

    #[test]
    fn rejects_entry_larger_than_capacity()
    {
        let directory = tempfile::tempdir().unwrap();
        let store = DiskStore::open(directory.path(), 25).unwrap();
        write_bytes(&store, 1, &[0u8; 10]).unwrap();

        assert!(write_bytes(&store, 2, &[0u8; 26]).is_err());

        assert!(read_bytes(&store, 1).is_some());
        assert!(read_bytes(&store, 2).is_none());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn open_removes_temporary_files_and_ignores_unknown_files()
    {
        let directory = tempfile::tempdir().unwrap();
        let temp_file = directory.path().join(format!("{:032x}.0.{}", 1, TEMP_EXTENSION));
        let unknown_file = directory.path().join("unknown");
        fs::write(&temp_file, b"partial").unwrap();
        fs::write(&unknown_file, b"other").unwrap();

        let store = DiskStore::open(directory.path(), 1024).unwrap();

        assert_eq!(store.len(), 0);
        assert!(!temp_file.exists());
        assert!(unknown_file.exists());
    }

    #[test]
    fn open_removes_foyer_files()
    {
        let directory = tempfile::tempdir().unwrap();
        let foyer_file = directory.path().join(format!("{}direct-fs-00000000", FOYER_FILE_PREFIX));
        fs::write(&foyer_file, b"foyer").unwrap();

        let store = DiskStore::open(directory.path(), 1024).unwrap();

        assert_eq!(store.len(), 0);
        assert!(!foyer_file.exists());
    }
}
