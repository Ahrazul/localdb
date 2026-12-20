//! Integration tests for `StorageEngine` key-value operations.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use localdb::engine::LogFile;
use localdb::record::{FILE_HEADER_LEN, MAX_KEY_LEN, MAX_VALUE_LEN, RECORD_HEADER_LEN};
use localdb::{DbError, RecordType, StorageEngine};

/// Isolated temporary directory guard that removes all test artifacts on `Drop`.
struct TempDbDir {
    path: PathBuf,
}

impl TempDbDir {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir_name = format!(
            "localdb_storage_it_{}_{}_{}",
            std::process::id(),
            nanos,
            seq
        );
        let path = std::env::temp_dir().join(dir_name);
        fs::create_dir_all(&path).expect("failed to create temp test directory");
        Self { path }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDbDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn create_new_database_and_put_get_contains_basic_records() {
    let tmp = TempDbDir::new();
    let db_path = tmp.file("basic.db");

    let mut db = StorageEngine::open(&db_path).unwrap();
    assert!(db.is_empty());
    assert_eq!(db.len(), 0);
    assert_eq!(db.path(), db_path.as_path());

    // Nonexistent key returns None / false
    assert_eq!(db.get(b"missing").unwrap(), None);
    assert!(!db.contains(b"missing").unwrap());

    db.put(b"city", b"Waterloo").unwrap();
    db.put(b"country", b"Canada").unwrap();

    assert_eq!(db.len(), 2);
    assert!(!db.is_empty());
    assert!(db.contains(b"city").unwrap());
    assert_eq!(db.get(b"city").unwrap(), Some(b"Waterloo".to_vec()));
    assert_eq!(db.get(b"country").unwrap(), Some(b"Canada".to_vec()));
    assert_eq!(db.get(b"province").unwrap(), None);

    db.sync().unwrap();
}

#[test]
fn updating_existing_key_returns_latest_value_and_grows_append_only_file() {
    let tmp = TempDbDir::new();
    let db_path = tmp.file("updates.db");
    let mut db = StorageEngine::open(&db_path).unwrap();

    db.put(b"counter", b"1").unwrap();
    let size_after_first = fs::metadata(&db_path).unwrap().len();

    db.put(b"counter", b"2").unwrap();
    let size_after_second = fs::metadata(&db_path).unwrap().len();

    db.put(b"counter", b"3_latest").unwrap();
    let size_after_third = fs::metadata(&db_path).unwrap().len();

    assert!(size_after_second > size_after_first);
    assert!(size_after_third > size_after_second);
    assert_eq!(db.len(), 1);
    assert_eq!(db.get(b"counter").unwrap(), Some(b"3_latest".to_vec()));
}

#[test]
fn empty_values_are_supported_and_empty_or_oversized_keys_are_rejected() {
    let tmp = TempDbDir::new();
    let mut db = StorageEngine::open(tmp.file("rules.db")).unwrap();

    // Empty value is valid
    db.put(b"presence_flag", b"").unwrap();
    assert!(db.contains(b"presence_flag").unwrap());
    assert_eq!(db.get(b"presence_flag").unwrap(), Some(Vec::new()));

    // Empty key is rejected uniformly across put, get, delete, and contains
    assert!(matches!(db.put(b"", b"data"), Err(DbError::EmptyKey)));
    assert!(matches!(db.get(b""), Err(DbError::EmptyKey)));
    assert!(matches!(db.delete(b""), Err(DbError::EmptyKey)));
    assert!(matches!(db.contains(b""), Err(DbError::EmptyKey)));

    // Oversized key is rejected uniformly
    let huge_key = vec![b'k'; MAX_KEY_LEN + 1];
    assert!(matches!(
        db.put(&huge_key, b"v"),
        Err(DbError::KeyTooLarge { .. })
    ));
    assert!(matches!(
        db.get(&huge_key),
        Err(DbError::KeyTooLarge { .. })
    ));
    assert!(matches!(
        db.delete(&huge_key),
        Err(DbError::KeyTooLarge { .. })
    ));
    assert!(matches!(
        db.contains(&huge_key),
        Err(DbError::KeyTooLarge { .. })
    ));

    // Oversized value is rejected without corrupting existing data
    let huge_val = vec![0u8; MAX_VALUE_LEN + 1];
    assert!(matches!(
        db.put(b"too_big", &huge_val),
        Err(DbError::ValueTooLarge { .. })
    ));
    assert!(!db.contains(b"too_big").unwrap());
}

#[test]
fn binary_keys_large_values_thousands_of_records_and_independent_files() {
    let tmp = TempDbDir::new();
    let mut db_a = StorageEngine::open(tmp.file("shard_a.db")).unwrap();
    let mut db_b = StorageEngine::open(tmp.file("shard_b.db")).unwrap();

    // Binary key + 4 MiB deterministic binary payload in shard A
    let bin_key = [0x00, 0xFF, 0x10, 0x00, 0x80];
    let large_val: Vec<u8> = (0..(4 * 1024 * 1024))
        .map(|i| ((i * 17 + 3) & 0xFF) as u8)
        .collect();

    db_a.put(&bin_key, &large_val).unwrap();
    assert!(!db_b.contains(&bin_key).unwrap());
    assert_eq!(
        db_a.get(&bin_key).unwrap().as_deref(),
        Some(large_val.as_slice())
    );

    // Insert 3,000 records into shard B and overwrite the first 500
    for i in 0u32..3_000 {
        let key = i.to_be_bytes();
        let val = format!("initial-value-{i}");
        db_b.put(&key, val.as_bytes()).unwrap();
    }
    for i in 0u32..500 {
        let key = i.to_be_bytes();
        let val = format!("updated-value-{i}");
        db_b.put(&key, val.as_bytes()).unwrap();
    }
    db_b.sync().unwrap();

    assert_eq!(db_a.len(), 1);
    assert_eq!(db_b.len(), 3_000);

    for i in [0u32, 249, 499, 500, 1_999, 2_999] {
        let key = i.to_be_bytes();
        let expected = if i < 500 {
            format!("updated-value-{i}")
        } else {
            format!("initial-value-{i}")
        };
        assert_eq!(db_b.get(&key).unwrap(), Some(expected.into_bytes()));
    }
}

#[test]
fn delete_appends_tombstone_evicts_key_handles_missing_keys_and_allows_resurrection() {
    let tmp = TempDbDir::new();
    let db_path = tmp.file("tombstones.db");
    let mut db = StorageEngine::open(&db_path).unwrap();

    // Deleting a nonexistent key on an empty database is a no-op and writes no tombstone
    let initial_size = fs::metadata(&db_path).unwrap().len();
    assert_eq!(initial_size, FILE_HEADER_LEN as u64);
    db.delete(b"ghost").unwrap();
    assert_eq!(fs::metadata(&db_path).unwrap().len(), initial_size);

    // Insert two keys (including one with an empty value)
    db.put(b"session:1", b"active").unwrap();
    db.put(b"empty_flag", b"").unwrap();
    assert_eq!(db.len(), 2);

    let size_before_delete = fs::metadata(&db_path).unwrap().len();

    // Delete "session:1": appends a tombstone (13-byte header + 9-byte key = 22 bytes)
    db.delete(b"session:1").unwrap();
    let size_after_delete = fs::metadata(&db_path).unwrap().len();
    assert_eq!(
        size_after_delete,
        size_before_delete + (RECORD_HEADER_LEN + b"session:1".len()) as u64
    );
    assert!(!db.contains(b"session:1").unwrap());
    assert_eq!(db.get(b"session:1").unwrap(), None);
    assert_eq!(db.len(), 1);

    // Repeating delete on already-deleted key is idempotent and does not bloat the file
    db.delete(b"session:1").unwrap();
    assert_eq!(fs::metadata(&db_path).unwrap().len(), size_after_delete);

    // Delete the empty-value key as well
    db.delete(b"empty_flag").unwrap();
    assert!(!db.contains(b"empty_flag").unwrap());
    assert_eq!(db.get(b"empty_flag").unwrap(), None);
    assert!(db.is_empty());

    // Resurrect "session:1" with a new value after deletion
    db.put(b"session:1", b"recreated").unwrap();
    assert!(db.contains(b"session:1").unwrap());
    assert_eq!(db.get(b"session:1").unwrap(), Some(b"recreated".to_vec()));
    assert_eq!(db.len(), 1);
    db.sync().unwrap();
    drop(db);

    // Verify the physical on-disk record at size_before_delete is indeed a Delete tombstone
    let mut raw_log = LogFile::open(&db_path).unwrap();
    let tombstone_rec = raw_log.read_at(size_before_delete).unwrap();
    assert_eq!(tombstone_rec.record_type, RecordType::Delete);
    assert_eq!(tombstone_rec.key, b"session:1");
    assert!(tombstone_rec.value.is_empty());
}

#[test]
fn boundary_sizes_and_multiple_independent_shard_engines_persist_cleanly() {
    let tmp = TempDbDir::new();

    // Exercise exact boundary sizes: 1-byte key, MAX_KEY_LEN (64 KiB) key,
    // 64 KiB value (inline coalesce threshold), and 64 KiB + 1 value (direct write branch).
    let boundary_path = tmp.file("boundaries.db");
    let min_key = [0x00u8];
    let max_key = vec![0xABu8; MAX_KEY_LEN];
    let exact_coalesce_val = vec![0x5Au8; 64 * 1024];
    let over_coalesce_val = vec![0xC3u8; 64 * 1024 + 1];

    {
        let mut db = StorageEngine::open(&boundary_path).unwrap();
        db.put(&min_key, &exact_coalesce_val).unwrap();
        db.put(&max_key, &over_coalesce_val).unwrap();
        db.sync().unwrap();
    }
    {
        let mut db = StorageEngine::open(&boundary_path).unwrap();
        assert_eq!(db.len(), 2);
        assert_eq!(db.get(&min_key).unwrap(), Some(exact_coalesce_val));
        assert_eq!(db.get(&max_key).unwrap(), Some(over_coalesce_val));
    }

    // Instantiate 4 independent StorageEngine instances simultaneously with overlapping keys
    // (validating future shard-per-core isolation).
    let paths: Vec<PathBuf> = (0..4).map(|s| tmp.file(&format!("shard_{s}.db"))).collect();
    {
        let mut shards: Vec<StorageEngine> = paths
            .iter()
            .map(|p| StorageEngine::open(p).unwrap())
            .collect();

        for (shard_id, shard) in shards.iter_mut().enumerate() {
            let v = format!("owned-by-shard-{shard_id}");
            shard.put(b"shared_key_name", v.as_bytes()).unwrap();
            shard
                .put(format!("unique:{shard_id}").as_bytes(), b"present")
                .unwrap();
            if shard_id % 2 == 1 {
                shard.delete(b"shared_key_name").unwrap();
            }
            shard.sync().unwrap();
        }
    }

    for (shard_id, path) in paths.iter().enumerate() {
        let mut shard = StorageEngine::open(path).unwrap();
        assert!(
            shard
                .contains(format!("unique:{shard_id}").as_bytes())
                .unwrap()
        );
        if shard_id % 2 == 1 {
            assert_eq!(shard.get(b"shared_key_name").unwrap(), None);
            assert_eq!(shard.len(), 1);
        } else {
            let expected = format!("owned-by-shard-{shard_id}").into_bytes();
            assert_eq!(shard.get(b"shared_key_name").unwrap(), Some(expected));
            assert_eq!(shard.len(), 2);
        }
    }
}
