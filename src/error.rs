//! Custom error types and `Result` alias for `localdb`.

use std::error::Error;
use std::fmt;
use std::io;

/// Convenience `Result` alias for all fallible `localdb` operations.
pub type Result<T> = std::result::Result<T, DbError>;

/// Errors returned by the `localdb` storage engine and binary codec.
#[derive(Debug)]
pub enum DbError {
    /// An underlying filesystem or stream I/O error occurred.
    Io(io::Error),

    /// The supplied database file path is invalid (e.g., empty or points to a directory).
    InvalidPath(String),

    /// An operation attempted to use an empty (`0`-byte) key.
    EmptyKey,

    /// A key exceeded the format's maximum allowed key size (`MAX_KEY_LEN`).
    KeyTooLarge {
        /// Actual key size in bytes.
        len: usize,
        /// Maximum supported key size in bytes.
        max: usize,
    },

    /// A value exceeded the format's maximum allowed value size (`MAX_VALUE_LEN`).
    ValueTooLarge {
        /// Actual value size in bytes.
        len: usize,
        /// Maximum supported value size in bytes.
        max: usize,
    },

    /// The file does not carry a valid `localdb` file header (magic bytes or flags invalid).
    InvalidFileHeader(&'static str),

    /// The file header specifies an unsupported on-disk format version.
    UnsupportedVersion(u16),

    /// A file header or record ended prematurely before all expected bytes were read.
    IncompleteRecord(&'static str),

    /// A record header violated structural format rules (invalid tag, out-of-bounds length, etc.).
    MalformedRecord(&'static str),

    /// A record's computed CRC32 checksum did not match its stored checksum.
    CorruptedRecord {
        /// Checksum stored in the on-disk record header.
        expected_crc: u32,
        /// Checksum computed over the decoded record contents.
        actual_crc: u32,
    },
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::InvalidPath(msg) => write!(f, "invalid database path: {msg}"),
            Self::EmptyKey => write!(f, "key must not be empty"),
            Self::KeyTooLarge { len, max } => {
                write!(f, "key length {len} bytes exceeds maximum {max} bytes")
            }
            Self::ValueTooLarge { len, max } => {
                write!(f, "value length {len} bytes exceeds maximum {max} bytes")
            }
            Self::InvalidFileHeader(reason) => write!(f, "invalid file header: {reason}"),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported database format version: {version}")
            }
            Self::IncompleteRecord(reason) => write!(f, "incomplete record: {reason}"),
            Self::MalformedRecord(reason) => write!(f, "malformed record: {reason}"),
            Self::CorruptedRecord {
                expected_crc,
                actual_crc,
            } => write!(
                f,
                "corrupted record: expected CRC32 {expected_crc:#010x}, computed {actual_crc:#010x}"
            ),
        }
    }
}

impl Error for DbError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for DbError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_error_converts_and_exposes_source() {
        let raw = io::Error::new(io::ErrorKind::PermissionDenied, "access denied");
        let db_err = DbError::from(raw);
        assert!(matches!(db_err, DbError::Io(_)));
        assert!(db_err.to_string().contains("access denied"));
        assert!(db_err.source().is_some());
    }

    #[test]
    fn non_io_errors_format_cleanly_without_source() {
        let err = DbError::CorruptedRecord {
            expected_crc: 0xDEAD_BEEF,
            actual_crc: 0x1234_5678,
        };
        assert_eq!(
            err.to_string(),
            "corrupted record: expected CRC32 0xdeadbeef, computed 0x12345678"
        );
        assert!(err.source().is_none());
    }
}
