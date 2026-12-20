# localdb

A lightweight, persistent, Bitcask-style file-based key-value database engine built from scratch in 100% safe Rust using only the Rust standard library.

## Features (Phase 1)

- **Pure Safe Rust, Zero Dependencies**: Built strictly on `std` with `unsafe_code = "forbid"` and compile-time `deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)` in library code.
- **Bitcask Log-Structured Storage**: Sequential append-only binary log (`LDB1` file header + 13-byte Little-Endian CRC32-protected records) paired with an $O(1)$ in-memory `HashMap` key directory (`Index`).
- **Compact In-Memory Index**: Only keys and packed 16-byte `IndexEntry` descriptors (`record_offset`, `key_len`, `val_len`) live in RAM; values stay on disk and are fetched in a single seek.
- **Bounded-Memory Crash & Corruption Detection**: Pre-allocation header validation prevents OOM allocations on corrupted lengths, and startup index reconstruction streams values through an 8 KiB stack buffer to verify every record's IEEE CRC32 checksum with zero value heap allocations.
- **Explicit Durability Control**: Cleanly separates OS page-cache buffered writes (`put`, `delete`) from physical crash-durable synchronization (`sync` via `fsync` / `FlushFileBuffers`).
- **Cross-Platform & Shard-Ready**: Tested and portable across Windows, macOS, and Linux, with zero shared global state so multiple independent `StorageEngine` instances can run side-by-side in a future shard-per-core architecture.

## API Overview

| Method | Signature | Description |
| :--- | :--- | :--- |
| `open` | `StorageEngine::open(path) -> Result<StorageEngine>` | Opens an existing database (reconstructing and verifying the index) or creates a new one. |
| `put` | `db.put(key: &[u8], value: &[u8]) -> Result<()>` | Appends and indexes a byte-oriented key-value pair (`1 B..=64 KiB` key, `0 B..=64 MiB` value). |
| `get` | `db.get(key: &[u8]) -> Result<Option<Vec<u8>>>` | Retrieves and CRC32-verifies the latest value for `key`, or `Ok(None)` if absent. |
| `delete` | `db.delete(key: &[u8]) -> Result<()>` | Deletes an active key by appending a tombstone and evicting it from the index (idempotent on missing keys). |
| `contains` | `db.contains(key: &[u8]) -> Result<bool>` | Checks key existence in $O(1)$ memory time with zero disk I/O. |
| `sync` | `db.sync() -> Result<()>` | Flushes OS page-cache writes and metadata to non-volatile physical disk. |

## Quick Example

```rust
use localdb::{Result, StorageEngine};

fn main() -> Result<()> {
    let mut db = StorageEngine::open("my_data.db")?;

    db.put(b"user:1", b"Ada Lovelace")?;
    db.put(b"flag:verified", b"")?; // Empty values are supported; empty keys are rejected
    db.sync()?; // Guarantee crash durability on physical disk

    assert_eq!(db.get(b"user:1")?, Some(b"Ada Lovelace".to_vec()));
    assert!(db.contains(b"flag:verified")?);

    db.delete(b"user:1")?;
    assert_eq!(db.get(b"user:1")?, None);

    Ok(())
}
```

## Project Structure

```text
localdb/
├── Cargo.toml
├── README.md
├── src/
│   ├── lib.rs          # Crate root, exports, lint gates, and doc-test
│   ├── engine.rs       # LogFile append-only storage & StorageEngine API
│   ├── record.rs       # FileHeader, Record codec, and pure-Rust IEEE CRC32
│   ├── index.rs        # In-memory HashMap index and 16-byte IndexEntry
│   └── error.rs        # Custom DbError taxonomy and Result alias
├── tests/
│   ├── storage_tests.rs      # Core KV, overwrite, tombstone, binary, scale & multi-shard tests
│   └── persistence_tests.rs  # Restart recovery, corruption, truncation & path/I/O error tests
└── docs/
    ├── architecture.md       # System design, read/write/recovery paths & durability model
    └── storage_format.md     # Exact byte-level v1 binary specification & trade-offs
```

## Running Tests, Formatting & Lints

```bash
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

## Documentation

- [Architecture Overview](docs/architecture.md)
- [Binary Storage Format Specification](docs/storage_format.md)
