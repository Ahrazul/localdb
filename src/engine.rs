//! Persistent Bitcask-style storage engine components.
//!
//! - [`LogFile`] manages the append-only binary record file, file header, buffered writes,
//!   random-access offset reads, and explicit disk synchronization.
//! - [`StorageEngine`] coordinates [`LogFile`] and the in-memory [`Index`] to provide
//!   persistent key-value operations (`open`, `put`, `get`, `delete`, `contains`, and `sync`)
//!   with automatic startup index reconstruction.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::{DbError, Result};
use crate::index::{Index, IndexEntry};
use crate::record::{
    FILE_HEADER_LEN, FileHeader, RECORD_HEADER_LEN, Record, RecordType, compute_record_crc,
    scan_next_record_from, validate_key, validate_kv_lengths,
};

/// Maximum value size coalesced into `LogFile`'s reusable user-space write buffer (`64 KiB`).
///
/// Values larger than this threshold are written directly from the caller's slice after the
/// coalesced `(header + key)` write, avoiding multi-megabyte intermediate memory copies.
const INLINE_WRITE_COALESCE_LIMIT: usize = 64 * 1024;

/// Validates that `path` can plausibly name a regular database file before attempting I/O.
fn validate_db_path(path: &Path) -> Result<()> {
    let raw = path.as_os_str().as_encoded_bytes();
    if raw.is_empty() {
        return Err(DbError::InvalidPath("path cannot be empty".to_string()));
    }
    if raw.contains(&0) {
        return Err(DbError::InvalidPath(
            "path cannot contain embedded NUL bytes".to_string(),
        ));
    }
    if raw.ends_with(b"/") || raw.ends_with(b"\\") {
        return Err(DbError::InvalidPath(format!(
            "'{}' ends with a directory separator, expected a file path",
            path.display()
        )));
    }
    if path.is_dir() {
        return Err(DbError::InvalidPath(format!(
            "'{}' is a directory, expected a file path",
            path.display()
        )));
    }
    if path.file_name().is_none() {
        return Err(DbError::InvalidPath(format!(
            "'{}' does not specify a file name",
            path.display()
        )));
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        if !parent.exists() {
            return Err(DbError::InvalidPath(format!(
                "parent directory '{}' does not exist",
                parent.display()
            )));
        }
        if !parent.is_dir() {
            return Err(DbError::InvalidPath(format!(
                "parent path '{}' is not a directory",
                parent.display()
            )));
        }
    }

    Ok(())
}

/// On-disk byte coordinates of a serialized record inside a [`LogFile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordLocation {
    /// Byte offset from the start of the file where the 13-byte record header begins.
    pub offset: u64,
    /// Total serialized record size in bytes (`13 + key_len + val_len`).
    pub length: u64,
}

/// Low-level append-only binary data file managing sequential writes and random-access reads.
///
/// `LogFile` maintains two independent OS file handles to the same underlying file:
/// - `writer`: a writable [`File`] paired with an explicit user-space coalescing buffer
///   (`write_buf`). Unlike [`std::io::BufWriter`], an explicit buffer never silently flushes
///   half-encoded bytes on `Drop` after an I/O error and enables best-effort tail rollback via
///   [`File::set_len`] if an OS write fails mid-record.
/// - `reader`: an unbuffered [`File`] with its own OS seek cursor so random-access reads
///   never disturb write offsets and never serve stale user-space read buffers.
#[derive(Debug)]
pub struct LogFile {
    path: PathBuf,
    writer: File,
    write_buf: Vec<u8>,
    reader: File,
    write_offset: u64,
}

impl LogFile {
    /// Opens an existing `localdb` log file or initializes a new one at `path`.
    ///
    /// - If the file is newly created (or `0` bytes), writes the 8-byte `LDB1`
    ///   [`FileHeader`] and sets `write_offset` to `8`.
    /// - If the file already contains data, validates the 8-byte [`FileHeader`] and positions
    ///   the writer cursor at the current end of file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path_ref = path.as_ref();
        validate_db_path(path_ref)?;

        let mut writer = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path_ref)?;

        let mut reader = OpenOptions::new().read(true).open(path_ref)?;
        let file_len = reader.metadata()?.len();

        let write_offset = if file_len == 0 {
            FileHeader::new().encode_into(&mut writer)?;
            FILE_HEADER_LEN as u64
        } else {
            reader.seek(SeekFrom::Start(0))?;
            FileHeader::decode_from(&mut reader)?;
            writer.seek(SeekFrom::Start(file_len))?;
            file_len
        };

        Ok(Self {
            path: path_ref.to_path_buf(),
            writer,
            write_buf: Vec::with_capacity(8 * 1024),
            reader,
            write_offset,
        })
    }

    /// Appends a new record from borrowed `key` and `value` slices to the end of the log.
    ///
    /// Coalesces header, key, and small/medium values in `write_buf` so the write enters the
    /// OS kernel page cache in a single `write()` syscall, making it immediately readable and
    /// persistent across normal process exit. If an OS write error occurs mid-append, rolls
    /// back any partial trailing bytes back to `self.write_offset`.
    pub fn append(
        &mut self,
        record_type: RecordType,
        key: &[u8],
        value: &[u8],
    ) -> Result<RecordLocation> {
        let (key_len, val_len) = validate_kv_lengths(record_type, key, value)?;
        let crc = compute_record_crc(record_type, key_len, val_len, key, value);
        let offset = self.write_offset;

        self.write_buf.clear();
        self.write_buf.extend_from_slice(&crc.to_le_bytes());
        self.write_buf.push(record_type.as_byte());
        self.write_buf.extend_from_slice(&key_len.to_le_bytes());
        self.write_buf.extend_from_slice(&val_len.to_le_bytes());
        self.write_buf.extend_from_slice(key);

        let write_result = if value.len() <= INLINE_WRITE_COALESCE_LIMIT {
            self.write_buf.extend_from_slice(value);
            self.writer.write_all(&self.write_buf)
        } else {
            self.writer
                .write_all(&self.write_buf)
                .and_then(|()| self.writer.write_all(value))
        };

        if self.write_buf.capacity() > 2 * INLINE_WRITE_COALESCE_LIMIT {
            self.write_buf.clear();
            self.write_buf.shrink_to(INLINE_WRITE_COALESCE_LIMIT);
        }

        if let Err(err) = write_result {
            self.rollback_to(offset);
            return Err(DbError::Io(err));
        }

        let total_len = RECORD_HEADER_LEN as u64 + u64::from(key_len) + u64::from(val_len);
        self.write_offset += total_len;

        Ok(RecordLocation {
            offset,
            length: total_len,
        })
    }

    /// Best-effort rollback of any partial trailing bytes written before an I/O failure.
    fn rollback_to(&mut self, offset: u64) {
        let _ = self.writer.set_len(offset);
        let _ = self.writer.seek(SeekFrom::Start(offset));
    }

    /// Appends an owned [`Record`] to the end of the log.
    pub fn append_record(&mut self, record: &Record) -> Result<RecordLocation> {
        self.append(record.record_type, &record.key, &record.value)
    }

    /// Reads, validates, and CRC32-verifies the record beginning at byte `offset`.
    pub fn read_at(&mut self, offset: u64) -> Result<Record> {
        if offset < FILE_HEADER_LEN as u64 {
            return Err(DbError::MalformedRecord(
                "record offset cannot point inside the 8-byte file header",
            ));
        }
        if offset >= self.write_offset {
            return Err(DbError::IncompleteRecord(
                "record offset is at or beyond end of log",
            ));
        }

        self.reader.seek(SeekFrom::Start(offset))?;
        let remaining = self.write_offset - offset;
        match Record::decode_next_from(&mut self.reader, Some(remaining))? {
            Some(record) => Ok(record),
            None => Err(DbError::IncompleteRecord(
                "unexpected EOF while reading record at offset",
            )),
        }
    }

    /// Synchronizes all OS page-cache data and file metadata to non-volatile physical storage
    /// (`fsync` on Unix, `FlushFileBuffers` on Windows).
    pub fn sync(&mut self) -> Result<()> {
        self.writer.sync_all()?;
        Ok(())
    }

    /// Scans the append-only log sequentially from byte offset `8` (`FILE_HEADER_LEN`) to
    /// `self.write_offset`, validating every record's structure and CRC32 checksum while
    /// reconstructing the in-memory [`Index`].
    ///
    /// Uses a temporary 64 KiB [`BufReader`] to batch sequential OS reads and streams values
    /// through a fixed stack buffer so multi-megabyte values are never allocated on the heap
    /// during startup recovery.
    pub fn rebuild_index(&mut self) -> Result<Index> {
        let mut index = Index::new();
        if self.write_offset <= FILE_HEADER_LEN as u64 {
            return Ok(index);
        }

        self.reader.seek(SeekFrom::Start(FILE_HEADER_LEN as u64))?;
        let end_offset = self.write_offset;
        let mut cursor = FILE_HEADER_LEN as u64;
        let mut buffered_reader = BufReader::with_capacity(64 * 1024, &mut self.reader);

        while cursor < end_offset {
            let remaining = end_offset - cursor;
            let Some(scanned) = scan_next_record_from(&mut buffered_reader, Some(remaining))?
            else {
                return Err(DbError::IncompleteRecord(
                    "unexpected EOF before reaching end of log",
                ));
            };

            let record_len = scanned.header.total_record_len();
            match scanned.header.record_type {
                RecordType::Put => {
                    index.insert_owned(
                        scanned.key,
                        IndexEntry::new(cursor, scanned.header.key_len, scanned.header.val_len),
                    );
                }
                RecordType::Delete => {
                    index.remove(&scanned.key);
                }
            }

            cursor += record_len;
        }

        Ok(index)
    }

    /// Returns the current end-of-log byte offset where the next appended record will start.
    #[must_use]
    pub const fn write_offset(&self) -> u64 {
        self.write_offset
    }

    /// Returns the filesystem path of this log file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Persistent, single-threaded Bitcask-style key-value storage engine.
///
/// Each `StorageEngine` instance owns an exclusive append-only [`LogFile`] and an in-memory
/// [`Index`] (`HashMap<Vec<u8>, IndexEntry>`). Only active keys and 16-byte offset descriptors
/// reside in RAM; values are retrieved on demand from disk via single-seek reads.
///
/// # Durability Semantics
/// - [`StorageEngine::put`] flushes writes to the **OS page cache** (`BufWriter::flush`),
///   making records immediately readable and persistent across normal process exit.
/// - [`StorageEngine::sync`] invokes `fsync` / `FlushFileBuffers` (`File::sync_all`),
///   guaranteeing durability across OS crashes and sudden power loss.
#[derive(Debug)]
pub struct StorageEngine {
    log: LogFile,
    index: Index,
}

impl StorageEngine {
    /// Opens an existing database file (reconstructing its in-memory index by scanning and
    /// verifying the append-only log) or creates a new database file at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut log = LogFile::open(path)?;
        let index = log.rebuild_index()?;
        Ok(Self { log, index })
    }

    /// Inserts or overwrites a byte-oriented `key` / `value` pair.
    ///
    /// Appends a `Put` record to the log **before** updating the in-memory index so an
    /// I/O failure never leaves the in-memory index pointing to an unwritten record.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let (key_len, val_len) = validate_kv_lengths(RecordType::Put, key, value)?;
        let location = self.log.append(RecordType::Put, key, value)?;
        self.index
            .insert(key, IndexEntry::new(location.offset, key_len, val_len));
        Ok(())
    }

    /// Retrieves the latest value associated with `key`, or `Ok(None)` if `key` is absent.
    ///
    /// Performs an $O(1)$ average-time lookup in the in-memory index; if present, seeks to
    /// the latest record offset, verifies the record's CRC32 checksum and metadata, and
    /// returns the owned value bytes.
    pub fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        validate_key(key)?;
        let Some(entry) = self.index.get(key) else {
            return Ok(None);
        };

        let record = self.log.read_at(entry.record_offset)?;
        if record.record_type != RecordType::Put
            || record.key != key
            || record.value.len() != entry.val_len as usize
        {
            return Err(DbError::MalformedRecord(
                "on-disk record metadata does not match in-memory index entry",
            ));
        }

        Ok(Some(record.value))
    }

    /// Returns `Ok(true)` if `key` currently exists in the database, without performing disk I/O.
    pub fn contains(&self, key: &[u8]) -> Result<bool> {
        validate_key(key)?;
        Ok(self.index.contains(key))
    }

    /// Deletes `key` from the database by appending a `Delete` tombstone record and removing
    /// the key from the in-memory index.
    ///
    /// - Deleting a nonexistent (or already-deleted) key is idempotent and returns `Ok(())`
    ///   without appending a redundant tombstone to the log, because the Bitcask in-memory
    ///   [`Index`] holds the complete set of active keys.
    /// - When `key` is active, the tombstone is appended and flushed to the log **before**
    ///   evicting the key from the in-memory index.
    pub fn delete(&mut self, key: &[u8]) -> Result<()> {
        validate_key(key)?;
        if !self.index.contains(key) {
            return Ok(());
        }

        self.log.append(RecordType::Delete, key, &[])?;
        self.index.remove(key);
        Ok(())
    }

    /// Synchronizes all pending OS page-cache writes and metadata to physical storage.
    pub fn sync(&mut self) -> Result<()> {
        self.log.sync()
    }

    /// Returns the number of active keys currently tracked in the database.
    #[must_use]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// Returns `true` if the database currently holds zero active keys.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Returns the filesystem path of the underlying database file.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.log.path()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// RAII temporary directory guard that deletes its directory tree on `Drop`.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir_name = format!("localdb_step4_{}_{}_{}", std::process::id(), nanos, seq);
            let path = std::env::temp_dir().join(dir_name);
            fs::create_dir_all(&path).expect("failed to create isolated temp dir");
            Self { path }
        }

        fn db_path(&self, filename: &str) -> PathBuf {
            self.path.join(filename)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn open_creates_new_file_with_valid_8_byte_header() {
        let tmp = TempDir::new();
        let path = tmp.db_path("init.db");

        let log = LogFile::open(&path).unwrap();
        assert_eq!(log.write_offset(), FILE_HEADER_LEN as u64);
        assert_eq!(log.path(), path.as_path());
        drop(log);

        let raw_bytes = fs::read(&path).unwrap();
        assert_eq!(raw_bytes, b"LDB1\x01\x00\x00\x00");
    }

    #[test]
    fn append_writes_sequentially_without_overwriting_historical_records() {
        let tmp = TempDir::new();
        let path = tmp.db_path("append.db");
        let mut log = LogFile::open(&path).unwrap();

        let loc1 = log.append(RecordType::Put, b"user:1", b"v1").unwrap();
        let loc2 = log
            .append(RecordType::Put, b"user:1", b"v2_updated")
            .unwrap();
        let loc3 = log.append(RecordType::Delete, b"user:1", b"").unwrap();

        // Offsets must advance strictly sequentially without overwriting prior versions
        assert_eq!(loc1.offset, 8);
        assert_eq!(loc2.offset, loc1.offset + loc1.length);
        assert_eq!(loc3.offset, loc2.offset + loc2.length);
        assert_eq!(log.write_offset(), loc3.offset + loc3.length);

        // All three historical records remain intact and addressable by offset
        assert_eq!(
            log.read_at(loc1.offset).unwrap(),
            Record::put(b"user:1".as_slice(), b"v1".as_slice()).unwrap()
        );
        assert_eq!(
            log.read_at(loc2.offset).unwrap(),
            Record::put(b"user:1".as_slice(), b"v2_updated".as_slice()).unwrap()
        );
        assert_eq!(
            log.read_at(loc3.offset).unwrap(),
            Record::delete(b"user:1".as_slice()).unwrap()
        );
    }

    #[test]
    fn sync_close_and_reopen_preserves_records_and_continues_appending() {
        let tmp = TempDir::new();
        let path = tmp.db_path("persist.db");

        let (loc1, loc2, end_offset) = {
            let mut log = LogFile::open(&path).unwrap();
            let r1 = Record::put(vec![0x00, 0xFF, 0x42], vec![1, 2, 3, 4]).unwrap();
            let loc1 = log.append_record(&r1).unwrap();
            let loc2 = log.append(RecordType::Put, b"empty_val", b"").unwrap();
            log.sync().unwrap();
            (loc1, loc2, log.write_offset())
        };

        // Reopen existing log file and verify existing records + subsequent append
        let mut reopened = LogFile::open(&path).unwrap();
        assert_eq!(reopened.write_offset(), end_offset);

        let rec1 = reopened.read_at(loc1.offset).unwrap();
        assert_eq!(rec1.key, vec![0x00, 0xFF, 0x42]);
        assert_eq!(rec1.value, vec![1, 2, 3, 4]);

        let rec2 = reopened.read_at(loc2.offset).unwrap();
        assert_eq!(rec2.key, b"empty_val");
        assert!(rec2.value.is_empty());

        let loc3 = reopened
            .append(RecordType::Put, b"after", b"reopen")
            .unwrap();
        assert_eq!(loc3.offset, end_offset);
        assert_eq!(
            reopened.read_at(loc3.offset).unwrap(),
            Record::put(b"after".as_slice(), b"reopen".as_slice()).unwrap()
        );
    }

    #[test]
    fn open_rejects_invalid_paths_and_non_database_files() {
        let tmp = TempDir::new();

        // Empty path
        assert!(matches!(LogFile::open(""), Err(DbError::InvalidPath(_))));

        // Directory path instead of file
        assert!(matches!(
            LogFile::open(&tmp.path),
            Err(DbError::InvalidPath(_))
        ));

        // Unrelated non-database text file
        let text_file = tmp.db_path("not_a_db.txt");
        fs::write(&text_file, b"plain ascii text file").unwrap();
        assert!(matches!(
            LogFile::open(&text_file),
            Err(DbError::InvalidFileHeader(_))
        ));

        // Truncated 3-byte file header
        let short_file = tmp.db_path("truncated_header.db");
        fs::write(&short_file, b"LDB").unwrap();
        assert!(matches!(
            LogFile::open(&short_file),
            Err(DbError::IncompleteRecord(_))
        ));
    }

    #[test]
    fn read_at_rejects_invalid_offsets_and_detects_on_disk_bit_corruption() {
        let tmp = TempDir::new();
        let path = tmp.db_path("corrupt.db");

        let loc = {
            let mut log = LogFile::open(&path).unwrap();
            let loc = log
                .append(RecordType::Put, b"important", b"payload")
                .unwrap();

            // Offsets inside the 8-byte header or at/beyond write_offset must error
            assert!(matches!(log.read_at(0), Err(DbError::MalformedRecord(_))));
            assert!(matches!(log.read_at(7), Err(DbError::MalformedRecord(_))));
            assert!(matches!(
                log.read_at(log.write_offset()),
                Err(DbError::IncompleteRecord(_))
            ));
            log.sync().unwrap();
            loc
        };

        // Flip 1 bit inside the value byte on disk, reopen, and verify CRC32 catches it
        let mut bytes = fs::read(&path).unwrap();
        let last_idx = bytes.len() - 1;
        bytes[last_idx] ^= 0x01;
        fs::write(&path, &bytes).unwrap();

        let mut reopened = LogFile::open(&path).unwrap();
        assert!(matches!(
            reopened.read_at(loc.offset),
            Err(DbError::CorruptedRecord { .. })
        ));
    }
}
