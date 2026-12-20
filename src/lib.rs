//! `localdb` — A lightweight, persistent, Bitcask-style key-value storage engine.
//!
//! Phase 1 implements a single-file, append-only binary storage engine backed by
//! an in-memory key directory (`HashMap`), built purely on the Rust standard library
//! with `#![forbid(unsafe_code)]` and zero external dependencies.
//!
//! # Quick Start
//!
//! ```
//! use localdb::StorageEngine;
//!
//! # let dir = std::env::temp_dir().join(format!("localdb_doctest_{}", std::process::id()));
//! # std::fs::create_dir_all(&dir)?;
//! # let db_path = dir.join("example.db");
//! {
//!     let mut db = StorageEngine::open(&db_path)?;
//!     db.put(b"user:100", b"Ada Lovelace")?;
//!     db.put(b"role:100", b"Mathematician")?;
//!     db.delete(b"role:100")?;
//!     db.sync()?;
//!
//!     assert_eq!(db.get(b"user:100")?, Some(b"Ada Lovelace".to_vec()));
//!     assert!(!db.contains(b"role:100")?);
//! }
//!
//! // Reopen to verify automatic index reconstruction from the append-only log:
//! {
//!     let mut reopened = StorageEngine::open(&db_path)?;
//!     assert_eq!(reopened.get(b"user:100")?, Some(b"Ada Lovelace".to_vec()));
//!     assert_eq!(reopened.get(b"role:100")?, None);
//! }
//! # let _ = std::fs::remove_dir_all(&dir);
//! # Ok::<(), localdb::DbError>(())
//! ```

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod engine;
pub mod error;
pub mod index;
pub mod record;

pub use engine::StorageEngine;
pub use error::{DbError, Result};
pub use index::{Index, IndexEntry};
pub use record::{Record, RecordType};
