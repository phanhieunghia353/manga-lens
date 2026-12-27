//! Finished page results on disk: `.runtime/cache/<sha256>.json`.
//!
//! Limits: at most 100 entries and 256 MiB (temporary files count), entries expire one day after
//! their last use, and the least recently used go first. Symlinks and other
//! non-files in the folder are never read or followed.
//!
//! Cache errors never fail a translation: callers log them and go on.
//! Operations block on file I/O; async callers run them on a blocking thread.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::fsx;

/// Part of every key. Changing it drops every entry written before.
/// Bump when the cached schema or device-keying rules change, or when old pages
/// may hold a fault that is fixed now.
pub const CACHE_SCHEMA_VERSION: &str = "modules-v13-rust";
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 100;
pub const TTL: Duration = Duration::from_hours(24);
/// A temporary file this old belongs to a write that died.
const STALE_TEMPORARY: Duration = Duration::from_hours(1);

#[derive(Debug, Error)]
pub enum CacheError {
    #[error("cache I/O: {0}")]
    Io(#[from] io::Error),
    #[error("cache encoding: {0}")]
    Encode(#[from] serde_json::Error),
}

/// A cache key: sha256 of everything that can change a result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key(String);

impl Key {
    /// # Errors
    /// `identity` cannot be serialized.
    pub fn new(identity: &impl Serialize) -> Result<Self, CacheError> {
        let bytes = serde_json::to_vec(&(CACHE_SCHEMA_VERSION, identity))?;
        Ok(Self(hex::encode(Sha256::digest(bytes))))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_key(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `<key>.json`
fn entry_name(name: &str) -> bool {
    name.strip_suffix(".json").is_some_and(is_key)
}

/// `<key>.<id>.tmp`, or `<key>.<pid>.<uuid>.tmp` (optionally dot-prefixed).
fn temporary_name(name: &str) -> bool {
    let name = name.strip_prefix('.').unwrap_or(name);
    let Some(rest) = name.strip_suffix(".tmp") else { return false };
    let Some((key, id)) = rest.split_once('.') else { return false };
    let id = match id.split_once('.') {
        Some((pid, id)) if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) => id,
        _ => id,
    };
    is_key(key) && !id.is_empty() && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
}

struct Entry {
    path: PathBuf,
    name: String,
    bytes: u64,
    last_use: SystemTime,
}

fn age(time: SystemTime) -> Duration {
    // A time in the future (clock moved back) counts as just used.
    SystemTime::now().duration_since(time).unwrap_or_default()
}

fn expired(metadata: &fs::Metadata) -> bool {
    metadata.len() > MAX_BYTES || metadata.modified().is_ok_and(|time| age(time) >= TTL)
}

fn touch(path: &Path) {
    let refreshed = File::options().write(true).open(path).and_then(|file| file.set_modified(SystemTime::now()));
    if let Err(error) = refreshed {
        // Only the eviction order suffers.
        tracing::debug!(%error, "cache: last use not updated");
    }
}

/// Removes a file, logging failures; `true` when it is gone.
fn discard(path: &Path) -> bool {
    match fsx::remove_if_exists(path) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, file = %path.display(), "cache: entry not removed");
            false
        }
    }
}

pub struct DiskCache {
    directory: PathBuf,
    /// One operation at a time: trimming must see the writes before it.
    gate: Mutex<()>,
}

impl DiskCache {
    #[must_use]
    pub fn new(directory: PathBuf) -> Self {
        Self { directory, gate: Mutex::new(()) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        // The guarded state is the folder, which every operation re-reads, so a
        // panic in another holder leaves nothing inconsistent behind.
        self.gate.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn path(&self, key: &Key) -> PathBuf {
        self.directory.join(format!("{}.json", key.as_str()))
    }

    /// A fresh entry for `key`. Expired or unreadable entries are removed.
    ///
    /// # Errors
    /// I/O errors other than a missing entry.
    pub fn get<T: DeserializeOwned>(&self, key: &Key) -> Result<Option<T>, CacheError> {
        let _gate = self.lock();
        let path = self.path(key);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() {
            return Ok(None);
        }
        if expired(&metadata) {
            discard(&path);
            return Ok(None);
        }
        let Some(bytes) = fsx::read_limited(&path, MAX_BYTES)? else { return Ok(None) };
        match serde_json::from_slice(&bytes) {
            Ok(value) => {
                touch(&path);
                Ok(Some(value))
            }
            Err(error) => {
                tracing::debug!(%error, "cache: unreadable entry removed");
                discard(&path);
                Ok(None)
            }
        }
    }

    /// Stores `value`, evicting the least recently used entries to make room.
    /// `Ok(false)` when it cannot fit or the name is taken by something that is not a file.
    ///
    /// # Errors
    /// I/O or encoding errors.
    pub fn put<T: Serialize>(&self, key: &Key, value: &T) -> Result<bool, CacheError> {
        // Kept data: every `Msg` in every language, whatever scope the caller is in.
        let raw = crate::i18n::serialize_kept(|| serde_json::to_vec(value))?;
        let length = u64::try_from(raw.len()).unwrap_or(u64::MAX);
        if length > MAX_BYTES {
            return Ok(false);
        }
        let _gate = self.lock();
        fs::create_dir_all(&self.directory)?;
        let path = self.path(key);
        match fs::symlink_metadata(&path) {
            Ok(previous) if !previous.is_file() => return Ok(false),
            Ok(_) => fsx::remove_if_exists(&path)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if !self.trim(length, 1)? {
            return Ok(false);
        }
        let temporary = self.directory.join(format!("{}.{}.tmp", key.as_str(), Uuid::new_v4().simple()));
        let written = fsx::create_new_private(&temporary).and_then(|mut file| file.write_all(&raw)).and_then(|()| fs::rename(&temporary, &path));
        if let Err(error) = written {
            discard(&temporary);
            return Err(error.into());
        }
        self.trim(0, 0)?;
        Ok(true)
    }

    /// Removes expired entries and stale temporary files, then enforces the limits.
    ///
    /// # Errors
    /// I/O errors listing the folder.
    pub fn sweep(&self) -> Result<(), CacheError> {
        let _gate = self.lock();
        self.trim(0, 0).map(|_| ())
    }

    /// Entries oldest-use first, plus the bytes and count of live temporary files.
    fn entries(&self) -> Result<(Vec<Entry>, u64, usize), CacheError> {
        let listing = match fs::read_dir(&self.directory) {
            Ok(listing) => listing,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0, 0)),
            Err(error) => return Err(error.into()),
        };
        let (mut entries, mut temporary_bytes, mut temporary_count) = (Vec::new(), 0_u64, 0_usize);
        for item in listing {
            let item = item?;
            let Ok(name) = item.file_name().into_string() else { continue };
            let (is_entry, is_temporary) = (entry_name(&name), temporary_name(&name));
            if !is_entry && !is_temporary {
                continue;
            }
            let metadata = match fs::symlink_metadata(item.path()) {
                Ok(metadata) if metadata.is_file() => metadata,
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let last_use = metadata.modified().unwrap_or_else(|_| SystemTime::now());
            if is_temporary {
                if age(last_use) >= STALE_TEMPORARY && discard(&item.path()) {
                    continue;
                }
                temporary_bytes = temporary_bytes.saturating_add(metadata.len());
                temporary_count += 1;
                continue;
            }
            if expired(&metadata) && discard(&item.path()) {
                continue;
            }
            entries.push(Entry { path: item.path(), name, bytes: metadata.len(), last_use });
        }
        entries.sort_by(|a, b| a.last_use.cmp(&b.last_use).then_with(|| a.name.cmp(&b.name)));
        Ok((entries, temporary_bytes, temporary_count))
    }

    /// Evicts until `reserve_bytes` and `reserve_entries` more would fit.
    fn trim(&self, reserve_bytes: u64, reserve_entries: usize) -> Result<bool, CacheError> {
        let (entries, temporary_bytes, temporary_count) = self.entries()?;
        let mut bytes = entries.iter().fold(temporary_bytes, |sum, entry| sum.saturating_add(entry.bytes));
        let mut count = temporary_count + entries.len();
        let fits = |bytes: u64, count: usize| bytes.saturating_add(reserve_bytes) <= MAX_BYTES && count + reserve_entries <= MAX_ENTRIES;
        for entry in entries {
            if fits(bytes, count) {
                break;
            }
            if discard(&entry.path) {
                bytes = bytes.saturating_sub(entry.bytes);
                count -= 1;
            }
        }
        Ok(fits(bytes, count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Page {
        regions: Vec<String>,
    }

    fn page(text: &str) -> Page {
        Page { regions: vec![text.to_owned()] }
    }

    fn key(n: usize) -> Key {
        Key::new(&n).unwrap()
    }

    fn set_age(path: &Path, age: Duration) {
        File::options().write(true).open(path).unwrap().set_modified(SystemTime::now() - age).unwrap();
    }

    #[test]
    fn keys_include_the_schema_version() {
        let key = Key::new(&("image", "vi")).unwrap();
        // Schema version includes device keying and per-language warnings.
        let expected = hex::encode(Sha256::digest(br#"["modules-v13-rust",["image","vi"]]"#));
        assert_eq!(key.as_str(), expected);
    }

    #[test]
    fn round_trip_and_invalid_entries_are_dropped() {
        let folder = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(folder.path().join("cache"));
        assert!(cache.get::<Page>(&key(1)).unwrap().is_none());
        assert!(cache.put(&key(1), &page("a")).unwrap());
        assert_eq!(cache.get::<Page>(&key(1)).unwrap(), Some(page("a")));

        fs::write(cache.path(&key(2)), b"{\"other\":1}").unwrap();
        assert!(cache.get::<Page>(&key(2)).unwrap().is_none());
        assert!(!cache.path(&key(2)).exists(), "an entry of the wrong shape is removed");
    }

    #[test]
    fn expired_entries_and_stale_temporaries_go_away() {
        let folder = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(folder.path().to_path_buf());
        cache.put(&key(1), &page("a")).unwrap();
        set_age(&cache.path(&key(1)), TTL);
        assert!(cache.get::<Page>(&key(1)).unwrap().is_none());

        let old = folder.path().join(format!(".{}.1234.0f9e-ab.tmp", key(3).as_str()));
        let fresh = folder.path().join(format!("{}.{}.tmp", key(4).as_str(), Uuid::new_v4().simple()));
        fs::write(&old, b"x").unwrap();
        fs::write(&fresh, b"x").unwrap();
        set_age(&old, STALE_TEMPORARY);
        cache.sweep().unwrap();
        assert!(!old.exists() && fresh.exists());
    }

    #[test]
    fn least_recently_used_entries_are_evicted_first() {
        let folder = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(folder.path().to_path_buf());
        for n in 0..MAX_ENTRIES {
            cache.put(&key(n), &page("x")).unwrap();
            set_age(&cache.path(&key(n)), Duration::from_secs(u64::try_from(MAX_ENTRIES - n).unwrap() * 60));
        }
        // Reading entry 0 makes it the most recently used.
        assert!(cache.get::<Page>(&key(0)).unwrap().is_some());
        cache.put(&key(MAX_ENTRIES), &page("new")).unwrap();
        assert!(cache.path(&key(0)).exists());
        assert!(!cache.path(&key(1)).exists(), "the oldest unused entry made room");
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), MAX_ENTRIES);
    }

    #[test]
    fn names_that_are_not_cache_files_are_left_alone() {
        let folder = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(folder.path().to_path_buf());
        let unrelated = folder.path().join("notes.txt");
        fs::write(&unrelated, b"x").unwrap();
        set_age(&unrelated, TTL * 2);
        cache.sweep().unwrap();
        assert!(unrelated.exists());
        assert!(!temporary_name(&format!("{}.ABC.tmp", key(1).as_str())));
        assert!(temporary_name(&format!("{}.{}.tmp", key(1).as_str(), Uuid::new_v4().simple())));
    }

    #[test]
    fn a_folder_in_place_of_an_entry_is_not_replaced() {
        let folder = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(folder.path().to_path_buf());
        fs::create_dir(cache.path(&key(1))).unwrap();
        assert!(!cache.put(&key(1), &page("a")).unwrap());
        assert!(cache.get::<Page>(&key(1)).unwrap().is_none());
    }
}
