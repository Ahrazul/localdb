//! Integration tests for durability, index reconstruction across restarts, and crash/corruption detection.

use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use localdb::record::FILE_HEADER_LEN;
use localdb::{DbError, StorageEngine};

/// Isolated temporary directory guard that deletes all test database files on `Drop`.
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
            "localdb_persistence_it_{}_{}_{}",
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
fn reopen_empty_database_preserves_header_and_accepts_subsequent_writes() {
    let tmp = TempDbDir::new();
    let db_path = tmp.file("empty_reopen.db");

    {
        let mut db = StorageEngine::open(&db_path).unwrap();
        assert!(db.is_empty());
        db.sync().unwrap();
    }

    {
        let mut db = StorageEngine::open(&db_path).unwrap();
        assert!(db.is_empty());
        assert_eq!(db.len(), 0);
        db.put(b"first_key", b"first_value").unwrap();
        db.sync().unwrap();
    }

    let mut db = StorageEngine::open(&db_path).unwrap();
    assert_eq!(db.len(), 1);
    assert_eq!(db.get(b"first_key").unwrap(), Some(b"first_value".to_vec()));
}

#[test]
fn close_and_reopen_persists_inserts_updates_deletions_empty_values_and_resurrections() {
    let tmp = TempDbDir::new();
    let db_path = tmp.file("lifecycle.db");
    let binary_key = [0x00, 0xFF, 0x42, 0x00];
    let binary_val = [0xDE, 0xAD, 0xBE, 0xEF];

    // Session 1: exercise inserts, multiple overwrites, tombstone deletes, resurrection, and sync()
    {
        let mut db = StorageEngine::open(&db_path).unwrap();
        db.put(b"k_deleted", b"will_be_removed").unwrap();
        db.put(b"k_updated", b"v1").unwrap();
        db.put(b"k_updated", b"v2").unwrap();
        db.put(b"k_updated", b"v3_latest").unwrap();
        db.put(b"k_empty", b"").unwrap();
        db.put(&binary_key, &binary_val).unwrap();

        // Insert -> delete -> re-insert ("resurrection")
        db.put(b"k_resurrected", b"old_incarnation").unwrap();
        db.delete(b"k_resurrected").unwrap();
        db.put(b"k_resurrected", b"new_incarnation").unwrap();

        // Delete "k_deleted"
        db.delete(b"k_deleted").unwrap();

        db.sync().unwrap();
    }

    // Session 2: reopen, verify reconstructed index, then apply buffered (unsynced) mutations
    {
        let mut db = StorageEngine::open(&db_path).unwrap();
        assert_eq!(db.len(), 4);

        assert!(!db.contains(b"k_deleted").unwrap());
        assert_eq!(db.get(b"k_deleted").unwrap(), None);

        assert_eq!(db.get(b"k_updated").unwrap(), Some(b"v3_latest".to_vec()));
        assert!(db.contains(b"k_empty").unwrap());
        assert_eq!(db.get(b"k_empty").unwrap(), Some(Vec::new()));
        assert_eq!(db.get(&binary_key).unwrap(), Some(binary_val.to_vec()));
        assert_eq!(
            db.get(b"k_resurrected").unwrap(),
            Some(b"new_incarnation".to_vec())
        );

        // Apply mutations without calling sync() — OS page-cache flush still persists across clean close
        db.delete(b"k_updated").unwrap();
        db.put(b"k_session2", b"buffered_across_close").unwrap();
    }

    // Session 3: verify Session 2's mutations were reconstructed accurately
    let mut db = StorageEngine::open(&db_path).unwrap();
    assert_eq!(db.len(), 4);
    assert_eq!(db.get(b"k_updated").unwrap(), None);
    assert_eq!(
        db.get(b"k_session2").unwrap(),
        Some(b"buffered_across_close".to_vec())
    );
    assert_eq!(db.get(&binary_key).unwrap(), Some(binary_val.to_vec()));
}

#[test]
fn reopen_reconstructs_thousands_of_records_and_multi_megabyte_values() {
    let tmp = TempDbDir::new();
    let db_path = tmp.file("scale_recovery.db");

    let large_val: Vec<u8> = (0..(3 * 1024 * 1024))
        .map(|i| ((i * 29 + 11) & 0xFF) as u8)
        .collect();

    {
        let mut db = StorageEngine::open(&db_path).unwrap();
        for i in 0u32..2_500 {
            let key = format!("key:{i:05}");
            let val = format!("v1:{i}");
            db.put(key.as_bytes(), val.as_bytes()).unwrap();
        }
        // Update 0..800
        for i in 0u32..800 {
            let key = format!("key:{i:05}");
            let val = format!("v2:{i}");
            db.put(key.as_bytes(), val.as_bytes()).unwrap();
        }
        // Delete 500..1_000 (overlaps both updated and non-updated keys!)
        for i in 500u32..1_000 {
            let key = format!("key:{i:05}");
            db.delete(key.as_bytes()).unwrap();
        }
        db.put(b"blob:3mib", &large_val).unwrap();
        db.sync().unwrap();
    }

    let mut reopened = StorageEngine::open(&db_path).unwrap();
    // 2,500 initial - 500 deleted + 1 large blob = 2,001 active keys
    assert_eq!(reopened.len(), 2_001);

    for i in 0u32..500 {
        let key = format!("key:{i:05}");
        assert_eq!(
            reopened.get(key.as_bytes()).unwrap(),
            Some(format!("v2:{i}").into_bytes())
        );
    }
    for i in 500u32..1_000 {
        let key = format!("key:{i:05}");
        assert_eq!(reopened.get(key.as_bytes()).unwrap(), None);
    }
    for i in 1_000u32..2_500 {
        let key = format!("key:{i:05}");
        assert_eq!(
            reopened.get(key.as_bytes()).unwrap(),
            Some(format!("v1:{i}").into_bytes())
        );
    }
    assert_eq!(
        reopened.get(b"blob:3mib").unwrap().as_deref(),
        Some(large_val.as_slice())
    );
}

#[test]
fn reopen_detects_truncated_malformed_and_corrupted_records() {
    let tmp = TempDbDir::new();
    let master_path = tmp.file("master.db");

    // Write records including a 24 KiB payload (spans multiple 8 KiB streaming CRC chunks)
    {
        let mut db = StorageEngine::open(&master_path).unwrap();
        db.put(b"alpha", b"first_record").unwrap();
        let multi_chunk = vec![0xA5u8; 24 * 1024];
        db.put(b"beta", &multi_chunk).unwrap();
        db.sync().unwrap();
    }
    let clean_bytes = fs::read(&master_path).unwrap();

    // 1. Truncated trailing payload (simulated torn write / power loss mid-append)
    let truncated_path = tmp.file("truncated.db");
    fs::write(&truncated_path, &clean_bytes[..clean_bytes.len() - 7]).unwrap();
    assert!(matches!(
        StorageEngine::open(&truncated_path),
        Err(DbError::IncompleteRecord(_))
    ));

    // 2. Truncated partial record header right after the 8-byte file header
    let partial_hdr_path = tmp.file("partial_hdr.db");
    fs::write(&partial_hdr_path, &clean_bytes[..FILE_HEADER_LEN + 5]).unwrap();
    assert!(matches!(
        StorageEngine::open(&partial_hdr_path),
        Err(DbError::IncompleteRecord(_))
    ));

    // 3. Bit flip inside the 24 KiB value payload -> caught by streaming CRC32 during rebuild_index
    let corrupted_val_path = tmp.file("corrupted_val.db");
    let mut bad_crc_bytes = clean_bytes.clone();
    let last = bad_crc_bytes.len() - 10;
    bad_crc_bytes[last] ^= 0x04;
    fs::write(&corrupted_val_path, &bad_crc_bytes).unwrap();
    assert!(matches!(
        StorageEngine::open(&corrupted_val_path),
        Err(DbError::CorruptedRecord { .. })
    ));

    // 4. Invalid record_type tag byte in the first record header (offset 8 + 4 = 12)
    let malformed_path = tmp.file("malformed.db");
    let mut bad_type_bytes = clean_bytes;
    bad_type_bytes[FILE_HEADER_LEN + 4] = 0xFE;
    fs::write(&malformed_path, &bad_type_bytes).unwrap();
    assert!(matches!(
        StorageEngine::open(&malformed_path),
        Err(DbError::MalformedRecord(_))
    ));

    // 5. File truncated via set_len to 0 bytes re-initializes cleanly as a brand-new empty DB
    let zero_path = tmp.file("zero.db");
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&zero_path)
        .unwrap();
    let db = StorageEngine::open(&zero_path).unwrap();
    assert!(db.is_empty());
}

#[test]
fn invalid_paths_and_read_only_io_errors_surface_cleanly() {
    let tmp = TempDbDir::new();

    // Empty path, NUL byte, trailing slash, directory target, missing parent, file-as-parent
    assert!(matches!(
        StorageEngine::open(""),
        Err(DbError::InvalidPath(_))
    ));
    assert!(matches!(
        StorageEngine::open("bad\0name.db"),
        Err(DbError::InvalidPath(_))
    ));
    assert!(matches!(
        StorageEngine::open("trailing_slash/"),
        Err(DbError::InvalidPath(_))
    ));
    assert!(matches!(
        StorageEngine::open(&tmp.path),
        Err(DbError::InvalidPath(_))
    ));
    assert!(matches!(
        StorageEngine::open(tmp.path.join("nonexistent_parent").join("child.db")),
        Err(DbError::InvalidPath(_))
    ));

    let regular_file = tmp.file("regular.db");
    {
        let mut db = StorageEngine::open(&regular_file).unwrap();
        db.put(b"k", b"v").unwrap();
        db.sync().unwrap();
    }
    assert!(matches!(
        StorageEngine::open(regular_file.join("nested_under_file.db")),
        Err(DbError::InvalidPath(_))
    ));

    // Read-only file triggers DbError::Io when attempting to open for read/write
    let original_perms = fs::metadata(&regular_file).unwrap().permissions();
    let mut ro_perms = original_perms.clone();
    ro_perms.set_readonly(true);
    fs::set_permissions(&regular_file, ro_perms).unwrap();

    let ro_result = StorageEngine::open(&regular_file);
    // Restore original write permissions immediately so TempDbDir cleanup succeeds on Windows
    fs::set_permissions(&regular_file, original_perms).unwrap();

    assert!(matches!(ro_result, Err(DbError::Io(_))));
}

#[test]
fn corruption_in_overwritten_historical_records_and_live_open_files_is_detected() {
    let tmp = TempDbDir::new();
    let hist_path = tmp.file("historical_corrupt.db");

    // Record 0 at offset 8 will be overwritten by Record 1, yet startup scan must still verify Record 0's CRC
    {
        let mut db = StorageEngine::open(&hist_path).unwrap();
        db.put(b"hot", b"old_version").unwrap();
        db.put(b"hot", b"new_version").unwrap();
        db.sync().unwrap();
    }
    let mut raw = fs::read(&hist_path).unwrap();
    // Offset 8 (header) + 13 + 3 ("hot") = byte 24 is inside "old_version"
    raw[24] ^= 0xFF;
    fs::write(&hist_path, &raw).unwrap();
    assert!(matches!(
        StorageEngine::open(&hist_path),
        Err(DbError::CorruptedRecord { .. })
    ));

    // Runtime bit-rot and external truncation while StorageEngine is already open
    let live_path = tmp.file("live_tamper.db");
    let mut db = StorageEngine::open(&live_path).unwrap();
    db.put(b"key1", b"intact_value").unwrap();
    db.sync().unwrap();

    // Flip 1 bit in the live file on disk while `db` remains open
    let mut live_bytes = fs::read(&live_path).unwrap();
    let last_idx = live_bytes.len() - 1;
    live_bytes[last_idx] ^= 0x01;
    fs::write(&live_path, &live_bytes).unwrap();
    assert!(matches!(
        db.get(b"key1"),
        Err(DbError::CorruptedRecord { .. })
    ));

    // Externally truncate the live file while `db` remains open
    let f = OpenOptions::new().write(true).open(&live_path).unwrap();
    f.set_len(FILE_HEADER_LEN as u64 + 4).unwrap();
    drop(f);
    assert!(matches!(db.get(b"key1"), Err(DbError::IncompleteRecord(_))));
}

#[test]
fn open_rejects_all_header_and_pre_allocation_malformed_variants_on_disk() {
    let tmp = TempDbDir::new();

    // 1. Unsupported format version in file header (v99)
    let bad_ver = tmp.file("v99.db");
    let mut ver_bytes = b"LDB1\x00\x00\x00\x00".to_vec();
    ver_bytes[4..6].copy_from_slice(&99u16.to_le_bytes());
    fs::write(&bad_ver, &ver_bytes).unwrap();
    assert!(matches!(
        StorageEngine::open(&bad_ver),
        Err(DbError::UnsupportedVersion(99))
    ));

    // 2. Non-zero reserved flags in file header
    let bad_flags = tmp.file("flags.db");
    fs::write(&bad_flags, b"LDB1\x01\x00\xFF\x00").unwrap();
    assert!(matches!(
        StorageEngine::open(&bad_flags),
        Err(DbError::InvalidFileHeader(_))
    ));

    let valid_file_hdr = b"LDB1\x01\x00\x00\x00";

    // 3. Record on disk with key_len == 0
    let zero_key_path = tmp.file("zero_key.db");
    let mut buf = valid_file_hdr.to_vec();
    let mut rec_hdr = [0u8; 13];
    rec_hdr[4] = 0x01; // Put, key_len = 0, val_len = 0
    buf.extend_from_slice(&rec_hdr);
    fs::write(&zero_key_path, &buf).unwrap();
    assert!(matches!(
        StorageEngine::open(&zero_key_path),
        Err(DbError::MalformedRecord(_))
    ));

    // 4. Record on disk with u32::MAX key_len (rejected before 4 GiB allocation!)
    let huge_key_path = tmp.file("huge_key.db");
    let mut buf = valid_file_hdr.to_vec();
    let mut rec_hdr = [0u8; 13];
    rec_hdr[4] = 0x01;
    rec_hdr[5..9].copy_from_slice(&u32::MAX.to_le_bytes());
    buf.extend_from_slice(&rec_hdr);
    fs::write(&huge_key_path, &buf).unwrap();
    assert!(matches!(
        StorageEngine::open(&huge_key_path),
        Err(DbError::MalformedRecord(_))
    ));

    // 5. Record on disk with u32::MAX val_len (rejected before 4 GiB allocation!)
    let huge_val_path = tmp.file("huge_val.db");
    let mut buf = valid_file_hdr.to_vec();
    let mut rec_hdr = [0u8; 13];
    rec_hdr[4] = 0x01;
    rec_hdr[5..9].copy_from_slice(&4u32.to_le_bytes());
    rec_hdr[9..13].copy_from_slice(&u32::MAX.to_le_bytes());
    buf.extend_from_slice(&rec_hdr);
    fs::write(&huge_val_path, &buf).unwrap();
    assert!(matches!(
        StorageEngine::open(&huge_val_path),
        Err(DbError::MalformedRecord(_))
    ));

    // 6. Delete tombstone on disk with non-zero val_len
    let bad_del_path = tmp.file("bad_del.db");
    let mut buf = valid_file_hdr.to_vec();
    let mut rec_hdr = [0u8; 13];
    rec_hdr[4] = 0x02; // Delete
    rec_hdr[5..9].copy_from_slice(&3u32.to_le_bytes());
    rec_hdr[9..13].copy_from_slice(&5u32.to_le_bytes());
    buf.extend_from_slice(&rec_hdr);
    buf.extend_from_slice(b"keyvalue");
    fs::write(&bad_del_path, &buf).unwrap();
    assert!(matches!(
        StorageEngine::open(&bad_del_path),
        Err(DbError::MalformedRecord(_))
    ));

    // 7. Legal-range val_len (16 MiB) exceeding remaining file length -> IncompleteRecord pre-allocation
    let short_claim_path = tmp.file("short_claim.db");
    let mut buf = valid_file_hdr.to_vec();
    let mut rec_hdr = [0u8; 13];
    rec_hdr[4] = 0x01;
    rec_hdr[5..9].copy_from_slice(&4u32.to_le_bytes());
    rec_hdr[9..13].copy_from_slice(&(16 * 1024 * 1024u32).to_le_bytes());
    buf.extend_from_slice(&rec_hdr);
    buf.extend_from_slice(b"key!");
    fs::write(&short_claim_path, &buf).unwrap();
    assert!(matches!(
        StorageEngine::open(&short_claim_path),
        Err(DbError::IncompleteRecord(_))
    ));
}
