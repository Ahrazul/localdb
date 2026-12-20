# `localdb` Phase 1 Architecture

## 1. System Overview

`localdb` is a lightweight, persistent, single-threaded key-value database engine built from scratch in 100% safe Rust (`unsafe_code = "forbid"`) with zero external dependencies.

Phase 1 implements a simplified **Bitcask** log-structured hash table architecture designed as the storage core for a future shard-per-core database system.

```text
                  +---------------------------------------+
                  |            StorageEngine              |
                  | open / put / get / delete / contains  |
                  |                 sync                  |
                  +-------------------+-------------------+
                                      |
                 +--------------------+--------------------+
                 |                                         |
                 v                                         v
     +-----------------------+                 +-----------------------+
     |    In-Memory Index    |                 |      LogFile          |
     | HashMap<Vec<u8>,      |                 | [Header: "LDB1" v1  ] |
     |   IndexEntry (16 B)>  |                 | [Put k1 = "old"     ] |
     |                       | --------------> | [Put k2 = "active"  ] |
     | k2 -> offset 35       |   single seek   | [Del k1 (tombstone) ] |
     +-----------------------+                 +-----------------------+
```

---

## 2. Module Responsibilities

| Module | File | Responsibility |
| :--- | :--- | :--- |
| Crate Root | `src/lib.rs` | Public API exports, crate-level quick-start doc-test, and production no-`unwrap`/`expect`/`panic` lint gates. |
| Errors | `src/error.rs` | Custom `DbError` enum and `Result<T>` alias covering I/O, invalid paths, key/value bounds, invalid headers, truncation, malformed headers, and CRC32 mismatches. |
| Binary Codec | `src/record.rs` | `FileHeader` (`LDB1`), `RecordType`, `RecordHeader`, `Record`, compile-time IEEE 802.3 `Crc32Hasher`, pre-allocation length checks, and zero-value-allocation `scan_next_record_from`. |
| Key Directory | `src/index.rs` | `Index` (`HashMap<Vec<u8>, IndexEntry>`) and packed 16-byte `IndexEntry` storing `{ record_offset, key_len, val_len }` with zero-allocation lookups and in-place hot-key updates. |
| Engine & Log | `src/engine.rs` | `LogFile` (dual OS file handles, explicit write-coalescing buffer with partial-write rollback, startup scanner) and `StorageEngine` (`open`, `put`, `get`, `delete`, `contains`, `sync`). |

---

## 3. Core Database Internals

### 3.1 Write Path & Write-Before-Index Invariant

1. `put(key, value)` and `delete(key)` validate key/value bounds before performing any I/O.
2. For `delete(key)`, if `!index.contains(key)`, the engine returns `Ok(())` without writing a redundant tombstone—safe in Bitcask because the reconstructed in-memory `Index` holds the complete active key set.
3. Records are appended to `LogFile` **before** updating `Index`. If an I/O failure occurs, `LogFile` truncates any partial trailing bytes back to the prior committed `write_offset` (`File::set_len`) and returns `Err(DbError::Io(_))`, leaving `Index` consistent with disk.

### 3.2 Read Path

- `contains(key)` validates `key` and probes `Index` in $O(1)$ average RAM time with **zero disk I/O**.
- `get(key)` looks up `IndexEntry` in RAM (returning `Ok(None)` immediately on miss), seeks the independent `reader: File` handle to `entry.record_offset`, reads the record, verifies its **CRC32 checksum** and key/length metadata, and returns `Ok(Some(value))`.

### 3.3 Startup Index Reconstruction (`open`)

1. `LogFile::open` validates the target path, initializes or validates the 8-byte `LDB1` `FileHeader`, and opens independent OS reader and writer file handles.
2. `LogFile::rebuild_index` wraps `&mut reader` in a scoped 64 KiB `BufReader` and replays every record from offset `8` to `write_offset`:
   - `Put` inserts/overwrites `IndexEntry` in `Index`.
   - `Delete` removes the key from `Index`.
   - Values are streamed in 8 KiB stack chunks through `Crc32Hasher` so historical or multi-megabyte values are never allocated on the heap during startup.

---

## 4. Buffered Writes vs. Durable Writes

| Operation | Mechanism | Guarantee |
| :--- | :--- | :--- |
| **`put` / `delete` (Buffered Write)** | Coalesces record bytes in `LogFile::write_buf` and submits them to the **OS kernel page cache** via `File::write_all`. | Immediately visible to subsequent `get()` calls and persists across normal process exit / clean close, without paying per-write disk `fsync` latency. Vulnerable to OS crash or sudden power loss before the OS flushes dirty pages. |
| **`sync()` (Durable Write)** | Invokes `File::sync_all()` (`fsync` on Linux/macOS, `FlushFileBuffers` on Windows). | Flushes OS page-cache data and file metadata to non-volatile physical storage. Once `sync()` returns `Ok(())`, all preceding `put` and `delete` operations are crash-durable. |

---

## 5. Cross-Platform & Future Shard-Per-Core Readiness

- **Independent Engine Instances**: `StorageEngine` owns all state exclusively (`&mut self`) with zero global/static mutable state and zero lock contention. In future phases, an executor can pin one worker thread per CPU core, each owning its own `StorageEngine` instance and database file.
- **Portable Across Windows, macOS, and Linux**: Explicit little-endian wire encoding, independent OS reader/writer handles (avoiding `File::try_clone` shared-cursor hazards), and careful path validation work identically across all three desktop/server OSes.
