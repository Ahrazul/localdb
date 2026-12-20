# Binary Storage Format Specification (`v1`)

This document specifies the on-disk binary format implemented by `localdb` Phase 1. The engine uses a simplified Bitcask-style append-only log designed for deterministic parsing, bounded memory allocation, and end-to-end CRC32 corruption detection.

---

## 1. Byte Order (Endianness)

All multi-byte integer fields (`u16`, `u32`) in both the file header and individual records use **Little-Endian (LE)** byte order (`to_le_bytes` / `from_le_bytes`).

- **Rationale**: `x86_64` and `aarch64` across Windows, macOS, and Linux are natively little-endian, making serialization zero-cost while remaining 100% deterministic and portable across platforms.

---

## 2. File Layout Overview

Every `localdb` database file begins with an **8-byte fixed File Header** at byte offset `0`, followed sequentially by zero or more variable-length **Records** starting at byte offset `8`:

```text
+------------------------+------------------+------------------+-----+------------------+
| File Header (8 bytes)  | Record 0         | Record 1         | ... | Record N         |
+------------------------+------------------+------------------+-----+------------------+
^ offset 0               ^ offset 8
```

### 2.1 File Header (8 bytes)

| Byte Offset | Field      | Type       | Size    | Value / Meaning                                               |
| :---------- | :--------- | :--------- | :------ | :------------------------------------------------------------ |
| `0..4`      | `magic`    | `[u8; 4]`  | 4 bytes | ASCII `"LDB1"` (`[0x4C, 0x44, 0x42, 0x31]`)                   |
| `4..6`      | `version`  | `u16` (LE) | 2 bytes | Format version (`1` -> `[0x01, 0x00]`)                        |
| `6..8`      | `reserved` | `u16` (LE) | 2 bytes | Reserved header flags (`0` -> `[0x00, 0x00]`)                 |

- When `StorageEngine::open(path)` creates a brand-new or `0`-byte file, it writes this 8-byte header immediately (`write_offset = 8`).
- When opening an existing non-empty file, these 8 bytes are validated before any record scanning:
  - Fewer than 8 bytes -> `DbError::IncompleteRecord("truncated file header")`
  - Wrong `magic` -> `DbError::InvalidFileHeader("magic bytes do not match LDB1")`
  - `version != 1` -> `DbError::UnsupportedVersion(version)`
  - `reserved != 0` -> `DbError::InvalidFileHeader("non-zero reserved header flags")`

---

## 3. Binary Record Format

Every `put` and `delete` operation appends one immutable record to the end of the file. Each record consists of a **13-byte fixed header** (`RECORD_HEADER_LEN = 13`) followed by `key_len` key bytes and `val_len` value bytes:

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                         crc32 (u32 LE)                        |  Bytes 0..4
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|  record_type  |                 key_len (bytes 0..3)          |  Bytes 4..8
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|key_len (b. 3) |                 val_len (bytes 0..3)          |  Bytes 8..12
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|val_len (b. 3) |                                               |  Byte 12..
+-+-+-+-+-+-+-+-+                                               +
|                     key ([u8; key_len])                       |  Bytes 13..(13 + key_len)
+                                                               +
|                                                               |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                    value ([u8; val_len])                      |  Bytes (13 + key_len)..(13 + key_len + val_len)
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

### 3.1 Field Definitions

| Header Offset | Field         | Type       | Size             | Rules & Semantics |
| :------------ | :------------ | :--------- | :--------------- | :---------------- |
| `0..4`        | `crc32`       | `u32` (LE) | 4 bytes          | IEEE 802.3 CRC32 (`0xEDB88320` reflected polynomial) computed over `record_type \|\| key_len \|\| val_len \|\| key \|\| value`. |
| `4..5`        | `record_type` | `u8`       | 1 byte           | `0x01` = `Put` (active key-value), `0x02` = `Delete` (tombstone). Any other byte -> `DbError::MalformedRecord`. |
| `5..9`        | `key_len`     | `u32` (LE) | 4 bytes          | Byte length of `key`. Must satisfy `1 <= key_len <= MAX_KEY_LEN` (`64 KiB`). |
| `9..13`       | `val_len`     | `u32` (LE) | 4 bytes          | Byte length of `value`. Must satisfy `0 <= val_len <= MAX_VALUE_LEN` (`64 MiB`), and `val_len == 0` when `record_type == Delete`. |
| `13..13+K`    | `key`         | `[u8]`     | `key_len` (`K`)  | Arbitrary raw binary key bytes. |
| `13+K..13+K+V`| `value`       | `[u8]`     | `val_len` (`V`)  | Arbitrary raw binary value bytes (`0` bytes for `Delete`). |

Total serialized record length: **`13 + key_len + val_len` bytes**.

### 3.2 Bounds & Empty Key/Value Rules

- **`MAX_KEY_LEN`**: `65_536` bytes (`64 KiB`).
- **`MAX_VALUE_LEN`**: `67_108_864` bytes (`64 MiB`).
- **Empty keys (`b""`, `key_len == 0`)**: **Disallowed**. Rejected with `DbError::EmptyKey` on `put`, `get`, `delete`, and `contains`, and rejected as `DbError::MalformedRecord` if encountered on disk.
- **Empty values (`b""`, `val_len == 0`)**: **Allowed on `Put`**. Stored with `record_type = 0x01` and `val_len = 0`, which is distinct from `Delete` (`record_type = 0x02`, `val_len = 0`). Because `record_type` is included inside the CRC32 digest, a 1-bit flip between `0x01` and `0x02` is caught as `DbError::CorruptedRecord`.

---

## 4. Encoding & Decoding Algorithms

### 4.1 Encoding (`LogFile::append` / `encode_record`)

1. Validate `1 <= key.len() <= MAX_KEY_LEN` and `value.len() <= MAX_VALUE_LEN` (`value.is_empty()` for `Delete`).
2. Compute the streaming IEEE CRC32 digest across `[record_type]`, `key_len.to_le_bytes()`, `val_len.to_le_bytes()`, `key`, and `value` without concatenating them into a temporary heap vector.
3. Coalesce `crc32 || record_type || key_len || val_len || key` (plus `value` when `value.len() <= 64 KiB`) into `LogFile`'s reusable `write_buf` and submit to the OS page cache via `File::write_all`. Larger values (`> 64 KiB`) are written directly from the caller's slice immediately after `(header + key)`.
4. If an OS write error occurs mid-record, `LogFile::rollback_to` truncates any partial trailing bytes back to `write_offset` via `File::set_len`.

### 4.2 Decoding & Startup Scanning

- **Random-Access Read (`Record::decode_next_from` via `LogFile::read_at`)**:
  1. Read the 13-byte header into a stack array `[u8; 13]`.
  2. Validate `record_type`, `key_len`, `val_len`, tombstone `val_len == 0`, and `remaining_stream_bytes >= 13 + key_len + val_len` **before** allocating heap memory for `key` or `value`.
  3. Read `key` and `value`, recompute CRC32, and verify `actual_crc == header.crc32`.
- **Bounded-Memory Startup Scan (`scan_next_record_from` via `LogFile::rebuild_index`)**:
  - Performs identical pre-allocation header and remaining-file-length validation, allocates only `key` (`<= 64 KiB`), and streams `val_len` bytes through a fixed **8 KiB stack buffer** (`[u8; 8192]`) into `Crc32Hasher`. Even 64 MiB historical values are checksum-verified during startup with zero value heap allocations.

---

## 5. Limitations & Trade-Offs

1. **Monotonic File Growth Until Compaction**: Overwrites and tombstones append new records without reclaiming dead space. Compaction is deferred to a future phase.
2. **Active Key Set Must Fit in RAM**: `Index` holds all live keys and 16-byte `IndexEntry` values in memory while keeping values on disk.
3. **$O(N_{\text{records}})$ Startup Scan**: Without hint/checkpoint files, `open()` scans the full log sequentially.
4. **Fail-Stop Integrity Policy**: Truncated (`IncompleteRecord`), structurally invalid (`MalformedRecord`), and checksum-mismatched (`CorruptedRecord`) records fail `open()` and `get()` explicitly rather than silently discarding data.
