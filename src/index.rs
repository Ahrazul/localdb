//! In-memory hash index (`KeyDir`) mapping active byte keys to their latest on-disk record locations.
//!
//! Following the Bitcask storage model, [`Index`] stores **only** keys and compact 16-byte
//! [`IndexEntry`] descriptors in RAM—never the values themselves.

use std::collections::HashMap;

use crate::record::RECORD_HEADER_LEN;

/// Compact on-disk location metadata for the latest active version of a key.
///
/// The fields are ordered so `IndexEntry` packs into **16 bytes** with zero struct padding
/// (`8B u64 + 4B u32 + 4B u32`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexEntry {
    /// Byte offset in the database file where the 13-byte record header begins.
    pub record_offset: u64,
    /// Byte length of the record's key (`1..=MAX_KEY_LEN`).
    pub key_len: u32,
    /// Byte length of the record's value (`0..=MAX_VALUE_LEN`).
    pub val_len: u32,
}

impl IndexEntry {
    /// Constructs a new `IndexEntry` for a `Put` record written at `record_offset`.
    #[must_use]
    pub const fn new(record_offset: u64, key_len: u32, val_len: u32) -> Self {
        Self {
            record_offset,
            key_len,
            val_len,
        }
    }

    /// Computes the exact byte offset where the value payload starts inside the file.
    #[must_use]
    pub const fn value_offset(self) -> u64 {
        self.record_offset + RECORD_HEADER_LEN as u64 + self.key_len as u64
    }

    /// Computes the total serialized byte length of the record (`13 + key_len + val_len`).
    #[must_use]
    pub const fn record_len(self) -> u64 {
        RECORD_HEADER_LEN as u64 + self.key_len as u64 + self.val_len as u64
    }
}

/// Bitcask-style in-memory key directory mapping each live key to its latest [`IndexEntry`].
///
/// Deleted keys are removed from the map entirely (their tombstones remain on disk so
/// startup replay can reproduce the deletion).
#[derive(Debug, Default)]
pub struct Index {
    entries: HashMap<Vec<u8>, IndexEntry>,
}

impl Index {
    /// Creates an empty in-memory index.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// Creates an empty in-memory index pre-allocated for at least `capacity` keys.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: HashMap::with_capacity(capacity),
        }
    }

    /// Looks up the latest on-disk [`IndexEntry`] for `key` without allocating memory.
    #[must_use]
    pub fn get(&self, key: &[u8]) -> Option<IndexEntry> {
        self.entries.get(key).copied()
    }

    /// Returns `true` if `key` currently exists in the index.
    #[must_use]
    pub fn contains(&self, key: &[u8]) -> bool {
        self.entries.contains_key(key)
    }

    /// Inserts or updates `key` from a borrowed byte slice, returning the displaced [`IndexEntry`]
    /// if the key was already present.
    ///
    /// When updating an existing key, mutates the [`IndexEntry`] in place to avoid allocating a
    /// duplicate `Vec<u8>` key buffer on the heap.
    pub fn insert(&mut self, key: &[u8], entry: IndexEntry) -> Option<IndexEntry> {
        if let Some(existing) = self.entries.get_mut(key) {
            let previous = *existing;
            *existing = entry;
            Some(previous)
        } else {
            self.entries.insert(key.to_vec(), entry)
        }
    }

    /// Inserts or updates an already-owned `Vec<u8>` key (used during sequential log replay
    /// when the key buffer has already been allocated while decoding a record from disk).
    pub fn insert_owned(&mut self, key: Vec<u8>, entry: IndexEntry) -> Option<IndexEntry> {
        self.entries.insert(key, entry)
    }

    /// Removes `key` from the active index (e.g., upon writing or replaying a `Delete` tombstone),
    /// returning its previous [`IndexEntry`] if it was present.
    pub fn remove(&mut self, key: &[u8]) -> Option<IndexEntry> {
        self.entries.remove(key)
    }

    /// Returns the number of currently active (non-deleted) keys in the index.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the index contains no active keys.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Removes all entries from the in-memory index.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn index_entry_is_16_bytes_and_computes_exact_offsets() {
        assert_eq!(size_of::<IndexEntry>(), 16);

        let entry = IndexEntry::new(8, 6, 100);
        assert_eq!(entry.record_offset, 8);
        // 8 (record start) + 13 (header) + 6 (key) = 27
        assert_eq!(entry.value_offset(), 27);
        // 13 (header) + 6 (key) + 100 (value) = 119
        assert_eq!(entry.record_len(), 119);
    }

    #[test]
    fn insert_get_and_contains_track_active_keys() {
        let mut index = Index::new();
        assert!(index.is_empty());
        assert_eq!(index.len(), 0);
        assert!(!index.contains(b"missing"));
        assert_eq!(index.get(b"missing"), None);

        let e1 = IndexEntry::new(8, 2, 10);
        assert_eq!(index.insert(b"k1", e1), None);

        assert!(!index.is_empty());
        assert_eq!(index.len(), 1);
        assert!(index.contains(b"k1"));
        assert_eq!(index.get(b"k1"), Some(e1));
        assert_eq!(index.get(b"k2"), None);
    }

    #[test]
    fn overwriting_existing_key_updates_entry_in_place_and_preserves_len() {
        let mut index = Index::with_capacity(4);
        let first = IndexEntry::new(8, 4, 12);
        let second = IndexEntry::new(37, 4, 250);
        let third = IndexEntry::new(304, 4, 0);

        assert_eq!(index.insert(b"user", first), None);
        assert_eq!(index.insert(b"user", second), Some(first));
        assert_eq!(index.insert_owned(b"user".to_vec(), third), Some(second));

        assert_eq!(index.len(), 1);
        assert_eq!(index.get(b"user"), Some(third));
    }

    #[test]
    fn remove_evicts_active_key_and_handles_nonexistent_keys() {
        let mut index = Index::new();
        let entry = IndexEntry::new(8, 7, 32);
        index.insert(b"session", entry);

        // Removing existing key returns old entry and leaves map empty
        assert_eq!(index.remove(b"session"), Some(entry));
        assert!(!index.contains(b"session"));
        assert_eq!(index.get(b"session"), None);
        assert!(index.is_empty());

        // Removing already-deleted or never-inserted key returns None cleanly
        assert_eq!(index.remove(b"session"), None);
        assert_eq!(index.remove(b"never_existed"), None);
    }

    #[test]
    fn handles_binary_keys_thousands_of_entries_and_clear() {
        let mut index = Index::with_capacity(2_000);

        for i in 0u32..2_000 {
            // Binary key containing embedded null bytes and raw little-endian bytes
            let mut key = vec![0x00, 0xFF];
            key.extend_from_slice(&i.to_le_bytes());
            let entry = IndexEntry::new(8 + u64::from(i) * 64, key.len() as u32, 1024);
            index.insert(&key, entry);
        }
        assert_eq!(index.len(), 2_000);

        // Remove all odd keys and update all even keys
        for i in 0u32..2_000 {
            let mut key = vec![0x00, 0xFF];
            key.extend_from_slice(&i.to_le_bytes());
            if i % 2 == 1 {
                assert!(index.remove(&key).is_some());
            } else {
                let updated = IndexEntry::new(200_000 + u64::from(i) * 32, key.len() as u32, 8);
                assert!(index.insert(&key, updated).is_some());
            }
        }

        assert_eq!(index.len(), 1_000);
        let probe_even = [0x00, 0xFF, 42, 0, 0, 0];
        let probe_odd = [0x00, 0xFF, 43, 0, 0, 0];
        assert_eq!(
            index.get(&probe_even),
            Some(IndexEntry::new(200_000 + 42 * 32, 6, 8))
        );
        assert_eq!(index.get(&probe_odd), None);

        index.clear();
        assert!(index.is_empty());
    }
}
