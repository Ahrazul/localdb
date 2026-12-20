//! Binary file header, record definitions, CRC32 checksums, and serialization/deserialization.
//!
//! All multi-byte integers are encoded in **Little-Endian (LE)** byte order.
//! See `docs/storage_format.md` for the complete on-disk layout specification.

use std::io::{self, Cursor, Read, Write};

use crate::error::{DbError, Result};

/// 4-byte ASCII magic signature at byte offset `0` of every `localdb` file.
pub const FILE_MAGIC: [u8; 4] = *b"LDB1";

/// On-disk binary format version supported by this build.
pub const FORMAT_VERSION: u16 = 1;

/// Fixed byte length of the file header (`magic: 4B + version: 2B + reserved: 2B`).
pub const FILE_HEADER_LEN: usize = 8;

/// Fixed byte length of each record header (`crc32: 4B + type: 1B + key_len: 4B + val_len: 4B`).
pub const RECORD_HEADER_LEN: usize = 13;

/// Maximum permitted key length in bytes (`64 KiB`).
pub const MAX_KEY_LEN: usize = 64 * 1024;

/// Maximum permitted value length in bytes (`64 MiB`).
pub const MAX_VALUE_LEN: usize = 64 * 1024 * 1024;

/// Reflected IEEE 802.3 CRC32 polynomial (`0xEDB88320`).
const CRC32_POLYNOMIAL: u32 = 0xEDB8_8320;

/// Compile-time 256-entry lookup table for IEEE 802.3 CRC32.
const CRC32_TABLE: [u32; 256] = build_crc32_table();

const fn build_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ CRC32_POLYNOMIAL;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// Streaming IEEE 802.3 CRC32 checksum calculator.
///
/// Using a streaming hasher allows computing a record's checksum across its header fields,
/// key slice, and value slice without concatenating them into a temporary heap buffer.
#[derive(Debug, Clone, Copy)]
pub struct Crc32Hasher {
    state: u32,
}

impl Crc32Hasher {
    /// Creates a new CRC32 hasher initialized to the standard `0xFFFF_FFFF` seed.
    #[must_use]
    pub const fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    /// Feeds additional bytes into the running checksum.
    pub fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            let idx = ((self.state ^ u32::from(byte)) & 0xFF) as usize;
            self.state = (self.state >> 8) ^ CRC32_TABLE[idx];
        }
    }

    /// Finalizes and returns the 32-bit CRC32 digest.
    #[must_use]
    pub const fn finalize(self) -> u32 {
        self.state ^ 0xFFFF_FFFF
    }
}

impl Default for Crc32Hasher {
    fn default() -> Self {
        Self::new()
    }
}

/// Computes the IEEE 802.3 CRC32 checksum of a single contiguous byte slice.
#[must_use]
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut hasher = Crc32Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}

/// Computes the record CRC32 over `(record_type || key_len_le || val_len_le || key || value)`.
#[must_use]
pub fn compute_record_crc(
    record_type: RecordType,
    key_len: u32,
    val_len: u32,
    key: &[u8],
    value: &[u8],
) -> u32 {
    let mut hasher = Crc32Hasher::new();
    hasher.update(&[record_type.as_byte()]);
    hasher.update(&key_len.to_le_bytes());
    hasher.update(&val_len.to_le_bytes());
    hasher.update(key);
    hasher.update(value);
    hasher.finalize()
}

/// 8-byte header placed at byte offset `0` of every `localdb` data file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileHeader {
    /// Format version (`1` in Phase 1).
    pub version: u16,
    /// Reserved flags (`0` in Phase 1).
    pub reserved: u16,
}

impl FileHeader {
    /// Constructs the current v1 `FileHeader`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            version: FORMAT_VERSION,
            reserved: 0,
        }
    }

    /// Serializes this 8-byte file header to `writer`.
    pub fn encode_into<W: Write>(&self, writer: &mut W) -> Result<()> {
        let mut buf = [0u8; FILE_HEADER_LEN];
        buf[0..4].copy_from_slice(&FILE_MAGIC);
        buf[4..6].copy_from_slice(&self.version.to_le_bytes());
        buf[6..8].copy_from_slice(&self.reserved.to_le_bytes());
        writer.write_all(&buf)?;
        Ok(())
    }

    /// Reads and validates an 8-byte `FileHeader` from `reader`.
    pub fn decode_from<R: Read>(reader: &mut R) -> Result<Self> {
        let mut buf = [0u8; FILE_HEADER_LEN];
        read_exact_checked(reader, &mut buf, "truncated file header")?;

        if buf[0..4] != FILE_MAGIC {
            return Err(DbError::InvalidFileHeader("magic bytes do not match LDB1"));
        }

        let version = u16::from_le_bytes([buf[4], buf[5]]);
        if version != FORMAT_VERSION {
            return Err(DbError::UnsupportedVersion(version));
        }

        let reserved = u16::from_le_bytes([buf[6], buf[7]]);
        if reserved != 0 {
            return Err(DbError::InvalidFileHeader("non-zero reserved header flags"));
        }

        Ok(Self { version, reserved })
    }
}

impl Default for FileHeader {
    fn default() -> Self {
        Self::new()
    }
}

/// Tag identifying whether an on-disk record stores a live value or a deletion tombstone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RecordType {
    /// Inserts or overwrites a key-value entry (`0x01`).
    Put = 0x01,
    /// Marks a key as deleted via an append-only tombstone (`0x02`).
    Delete = 0x02,
}

impl RecordType {
    /// Returns the single-byte wire representation of this `RecordType`.
    #[must_use]
    pub const fn as_byte(self) -> u8 {
        self as u8
    }

    /// Parses a single wire byte into a `RecordType`.
    pub const fn from_byte(byte: u8) -> Result<Self> {
        match byte {
            0x01 => Ok(Self::Put),
            0x02 => Ok(Self::Delete),
            _ => Err(DbError::MalformedRecord("unknown record type tag")),
        }
    }
}

/// Validated metadata parsed from a 13-byte on-disk record header prior to payload allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordHeader {
    /// Stored IEEE 802.3 CRC32 checksum covering header metadata and payload bytes.
    pub crc32: u32,
    /// Operation type (`Put` or `Delete`).
    pub record_type: RecordType,
    /// Validated key length in bytes (`1..=MAX_KEY_LEN`).
    pub key_len: u32,
    /// Validated value length in bytes (`0..=MAX_VALUE_LEN`, and `0` for `Delete`).
    pub val_len: u32,
}

impl RecordHeader {
    /// Total on-disk byte size of this record (13-byte header + key + value).
    #[must_use]
    pub const fn total_record_len(&self) -> u64 {
        RECORD_HEADER_LEN as u64 + self.key_len as u64 + self.val_len as u64
    }

    /// Total payload byte size following the 13-byte header (`key_len + val_len`).
    #[must_use]
    pub const fn payload_len(&self) -> u64 {
        self.key_len as u64 + self.val_len as u64
    }

    /// Parses and validates a 13-byte raw header buffer before any payload memory is allocated.
    pub fn from_raw_bytes(buf: [u8; RECORD_HEADER_LEN]) -> Result<Self> {
        let crc32 = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let record_type = RecordType::from_byte(buf[4])?;
        let key_len = u32::from_le_bytes([buf[5], buf[6], buf[7], buf[8]]);
        let val_len = u32::from_le_bytes([buf[9], buf[10], buf[11], buf[12]]);

        if key_len == 0 {
            return Err(DbError::MalformedRecord("record key length cannot be zero"));
        }
        if (key_len as usize) > MAX_KEY_LEN {
            return Err(DbError::MalformedRecord(
                "record key length exceeds MAX_KEY_LEN",
            ));
        }
        if (val_len as usize) > MAX_VALUE_LEN {
            return Err(DbError::MalformedRecord(
                "record value length exceeds MAX_VALUE_LEN",
            ));
        }
        if record_type == RecordType::Delete && val_len != 0 {
            return Err(DbError::MalformedRecord(
                "delete tombstone must have zero value length",
            ));
        }

        Ok(Self {
            crc32,
            record_type,
            key_len,
            val_len,
        })
    }
}

/// Validates a caller-supplied key slice against API and format rules.
///
/// Returns `key.len()` narrowed safely to `u32`.
pub fn validate_key(key: &[u8]) -> Result<u32> {
    if key.is_empty() {
        return Err(DbError::EmptyKey);
    }
    if key.len() > MAX_KEY_LEN {
        return Err(DbError::KeyTooLarge {
            len: key.len(),
            max: MAX_KEY_LEN,
        });
    }
    // Safe cast: MAX_KEY_LEN (64 KiB) fits well within u32::MAX.
    Ok(key.len() as u32)
}

/// Validates caller-supplied key and value slices against API and format rules.
///
/// Returns `(key_len, val_len)` narrowed safely to `u32`.
pub fn validate_kv_lengths(
    record_type: RecordType,
    key: &[u8],
    value: &[u8],
) -> Result<(u32, u32)> {
    let key_len = validate_key(key)?;
    if value.len() > MAX_VALUE_LEN {
        return Err(DbError::ValueTooLarge {
            len: value.len(),
            max: MAX_VALUE_LEN,
        });
    }
    if record_type == RecordType::Delete && !value.is_empty() {
        return Err(DbError::MalformedRecord(
            "delete tombstone cannot carry a non-empty value",
        ));
    }

    // Safe cast: MAX_VALUE_LEN (64 MiB) fits well within u32::MAX.
    Ok((key_len, value.len() as u32))
}

/// Encodes a record directly from borrowed key/value slices into `writer` without cloning payloads.
///
/// Returns the total number of bytes written (`13 + key.len() + value.len()`).
pub fn encode_record<W: Write>(
    writer: &mut W,
    record_type: RecordType,
    key: &[u8],
    value: &[u8],
) -> Result<u64> {
    let (key_len, val_len) = validate_kv_lengths(record_type, key, value)?;
    let crc = compute_record_crc(record_type, key_len, val_len, key, value);

    let mut header = [0u8; RECORD_HEADER_LEN];
    header[0..4].copy_from_slice(&crc.to_le_bytes());
    header[4] = record_type.as_byte();
    header[5..9].copy_from_slice(&key_len.to_le_bytes());
    header[9..13].copy_from_slice(&val_len.to_le_bytes());

    writer.write_all(&header)?;
    writer.write_all(key)?;
    if !value.is_empty() {
        writer.write_all(value)?;
    }

    Ok(RECORD_HEADER_LEN as u64 + u64::from(key_len) + u64::from(val_len))
}

/// An owned in-memory representation of a database log record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Operation tag (`Put` or `Delete`).
    pub record_type: RecordType,
    /// Raw binary key (`1..=MAX_KEY_LEN` bytes).
    pub key: Vec<u8>,
    /// Raw binary value (`0..=MAX_VALUE_LEN` bytes; always empty for `Delete`).
    pub value: Vec<u8>,
}

impl Record {
    /// Creates a validated `Put` record.
    pub fn put(key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> Result<Self> {
        let key = key.into();
        let value = value.into();
        validate_kv_lengths(RecordType::Put, &key, &value)?;
        Ok(Self {
            record_type: RecordType::Put,
            key,
            value,
        })
    }

    /// Creates a validated `Delete` tombstone record.
    pub fn delete(key: impl Into<Vec<u8>>) -> Result<Self> {
        let key = key.into();
        validate_kv_lengths(RecordType::Delete, &key, &[])?;
        Ok(Self {
            record_type: RecordType::Delete,
            key,
            value: Vec::new(),
        })
    }

    /// Returns the total serialized byte size of this record on disk.
    #[must_use]
    pub fn encoded_len(&self) -> u64 {
        RECORD_HEADER_LEN as u64 + self.key.len() as u64 + self.value.len() as u64
    }

    /// Serializes this record into `writer`, returning the number of bytes written.
    pub fn encode_into<W: Write>(&self, writer: &mut W) -> Result<u64> {
        encode_record(writer, self.record_type, &self.key, &self.value)
    }

    /// Serializes this record into a newly allocated byte vector.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let capacity = RECORD_HEADER_LEN + self.key.len() + self.value.len();
        let mut buf = Vec::with_capacity(capacity);
        self.encode_into(&mut buf)?;
        Ok(buf)
    }

    /// Decodes a single record from `reader` where a record is expected to exist at the cursor.
    ///
    /// Unlike [`Record::decode_next_from`], an immediate EOF at the first byte of the header
    /// is treated as [`DbError::IncompleteRecord`].
    pub fn decode_from<R: Read>(reader: &mut R) -> Result<Self> {
        match Self::decode_next_from(reader, None)? {
            Some(record) => Ok(record),
            None => Err(DbError::IncompleteRecord(
                "unexpected EOF at expected record offset",
            )),
        }
    }

    /// Decodes the next sequential record from `reader`, returning `Ok(None)` on clean EOF
    /// at a record boundary.
    ///
    /// If `remaining_stream_bytes` (the total bytes left in the file starting from the first
    /// byte of this record's header) is provided, payload lengths are checked against the
    /// remaining file size **before** allocating key or value buffers.
    pub fn decode_next_from<R: Read>(
        reader: &mut R,
        remaining_stream_bytes: Option<u64>,
    ) -> Result<Option<Self>> {
        if let Some(0) = remaining_stream_bytes {
            return Ok(None);
        }
        if let Some(rem) = remaining_stream_bytes
            && rem < RECORD_HEADER_LEN as u64
        {
            return Err(DbError::IncompleteRecord("truncated record header"));
        }

        let mut raw_header = [0u8; RECORD_HEADER_LEN];
        if !read_exact_or_clean_eof(reader, &mut raw_header, "truncated record header")? {
            return Ok(None);
        }

        // Validate record type and length bounds BEFORE allocating heap memory.
        let header = RecordHeader::from_raw_bytes(raw_header)?;

        if let Some(rem) = remaining_stream_bytes
            && rem < header.total_record_len()
        {
            return Err(DbError::IncompleteRecord(
                "record payload exceeds remaining file length",
            ));
        }

        let mut key = vec![0u8; header.key_len as usize];
        read_exact_checked(reader, &mut key, "truncated record key")?;

        let mut value = vec![0u8; header.val_len as usize];
        if !value.is_empty() {
            read_exact_checked(reader, &mut value, "truncated record value")?;
        }

        let actual_crc = compute_record_crc(
            header.record_type,
            header.key_len,
            header.val_len,
            &key,
            &value,
        );
        if actual_crc != header.crc32 {
            return Err(DbError::CorruptedRecord {
                expected_crc: header.crc32,
                actual_crc,
            });
        }

        Ok(Some(Self {
            record_type: header.record_type,
            key,
            value,
        }))
    }

    /// Decodes a single record from an exact in-memory byte slice.
    ///
    /// Rejects trailing unconsumed bytes as [`DbError::MalformedRecord`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let total_len = bytes.len() as u64;
        let mut cursor = Cursor::new(bytes);
        let record = match Self::decode_next_from(&mut cursor, Some(total_len))? {
            Some(rec) => rec,
            None => {
                return Err(DbError::IncompleteRecord(
                    "cannot decode record from empty byte slice",
                ));
            }
        };

        if cursor.position() != total_len {
            return Err(DbError::MalformedRecord(
                "unexpected trailing bytes after record",
            ));
        }

        Ok(record)
    }
}

/// Header metadata and owned key decoded during sequential startup index reconstruction,
/// without allocating heap memory for the record's value payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedRecord {
    /// Validated 13-byte record header metadata.
    pub header: RecordHeader,
    /// Raw binary key (`1..=MAX_KEY_LEN` bytes).
    pub key: Vec<u8>,
}

/// Scans and CRC32-verifies the next sequential record from `reader` without allocating a
/// heap buffer for the record's value payload.
///
/// Value bytes are streamed through a fixed 8 KiB stack buffer into [`Crc32Hasher`], allowing
/// startup index reconstruction to verify multi-megabyte records in bounded memory.
pub fn scan_next_record_from<R: Read>(
    reader: &mut R,
    remaining_stream_bytes: Option<u64>,
) -> Result<Option<ScannedRecord>> {
    if let Some(0) = remaining_stream_bytes {
        return Ok(None);
    }
    if let Some(rem) = remaining_stream_bytes
        && rem < RECORD_HEADER_LEN as u64
    {
        return Err(DbError::IncompleteRecord("truncated record header"));
    }

    let mut raw_header = [0u8; RECORD_HEADER_LEN];
    if !read_exact_or_clean_eof(reader, &mut raw_header, "truncated record header")? {
        return Ok(None);
    }

    let header = RecordHeader::from_raw_bytes(raw_header)?;

    if let Some(rem) = remaining_stream_bytes
        && rem < header.total_record_len()
    {
        return Err(DbError::IncompleteRecord(
            "record payload exceeds remaining file length",
        ));
    }

    let mut key = vec![0u8; header.key_len as usize];
    read_exact_checked(reader, &mut key, "truncated record key")?;

    let mut hasher = Crc32Hasher::new();
    hasher.update(&[header.record_type.as_byte()]);
    hasher.update(&header.key_len.to_le_bytes());
    hasher.update(&header.val_len.to_le_bytes());
    hasher.update(&key);

    let mut remaining_val = header.val_len as usize;
    let mut scratch = [0u8; 8 * 1024];
    while remaining_val > 0 {
        let chunk_len = remaining_val.min(scratch.len());
        match reader.read(&mut scratch[..chunk_len]) {
            Ok(0) => return Err(DbError::IncompleteRecord("truncated record value")),
            Ok(n) => {
                hasher.update(&scratch[..n]);
                remaining_val -= n;
            }
            Err(ref err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(DbError::Io(err)),
        }
    }

    let actual_crc = hasher.finalize();
    if actual_crc != header.crc32 {
        return Err(DbError::CorruptedRecord {
            expected_crc: header.crc32,
            actual_crc,
        });
    }

    Ok(Some(ScannedRecord { header, key }))
}

/// Reads exactly `buf.len()` bytes, mapping `UnexpectedEof` to `DbError::IncompleteRecord`.
fn read_exact_checked<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    incomplete_reason: &'static str,
) -> Result<()> {
    reader.read_exact(buf).map_err(|err| {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            DbError::IncompleteRecord(incomplete_reason)
        } else {
            DbError::Io(err)
        }
    })
}

/// Attempts to fill `buf` completely.
///
/// - Returns `Ok(false)` if `reader` reaches clean EOF (`0` bytes read) on the very first byte.
/// - Returns `Err(DbError::IncompleteRecord)` if EOF occurs after reading `1..buf.len()` bytes.
/// - Returns `Ok(true)` once `buf` is completely filled.
fn read_exact_or_clean_eof<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    incomplete_reason: &'static str,
) -> Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return Ok(false);
                }
                return Err(DbError::IncompleteRecord(incomplete_reason));
            }
            Ok(n) => {
                filled += n;
            }
            Err(ref err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(DbError::Io(err)),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test helper that yields at most `chunk_size` bytes per `read()` call to exercise
    /// partial read handling across header and payload boundaries.
    struct ChunkedReader<'a> {
        data: &'a [u8],
        pos: usize,
        chunk_size: usize,
    }

    impl<'a> ChunkedReader<'a> {
        fn new(data: &'a [u8], chunk_size: usize) -> Self {
            Self {
                data,
                pos: 0,
                chunk_size,
            }
        }
    }

    impl Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let remaining = self.data.len() - self.pos;
            let to_copy = remaining.min(buf.len()).min(self.chunk_size);
            buf[..to_copy].copy_from_slice(&self.data[self.pos..self.pos + to_copy]);
            self.pos += to_copy;
            Ok(to_copy)
        }
    }

    #[test]
    fn crc32_matches_ieee_standard_check_vector() {
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);

        let mut streaming = Crc32Hasher::new();
        streaming.update(b"1234");
        streaming.update(b"56789");
        assert_eq!(streaming.finalize(), 0xCBF4_3926);
    }

    #[test]
    fn file_header_round_trip_and_wire_layout() {
        let header = FileHeader::new();
        let mut bytes = Vec::new();
        header.encode_into(&mut bytes).unwrap();

        assert_eq!(bytes, b"LDB1\x01\x00\x00\x00");

        let decoded = FileHeader::decode_from(&mut Cursor::new(&bytes)).unwrap();
        assert_eq!(decoded, header);
    }

    #[test]
    fn file_header_rejects_truncation_invalid_magic_version_and_flags() {
        // Truncated header
        let err = FileHeader::decode_from(&mut Cursor::new(b"LDB")).unwrap_err();
        assert!(matches!(err, DbError::IncompleteRecord(_)));

        // Wrong magic bytes
        let err = FileHeader::decode_from(&mut Cursor::new(b"SQLT\x01\x00\x00\x00")).unwrap_err();
        assert!(matches!(err, DbError::InvalidFileHeader(_)));

        // Unsupported version (v2)
        let err = FileHeader::decode_from(&mut Cursor::new(b"LDB1\x02\x00\x00\x00")).unwrap_err();
        assert!(matches!(err, DbError::UnsupportedVersion(2)));

        // Non-zero reserved flags
        let err = FileHeader::decode_from(&mut Cursor::new(b"LDB1\x01\x00\x01\x00")).unwrap_err();
        assert!(matches!(err, DbError::InvalidFileHeader(_)));
    }

    #[test]
    fn put_record_exact_little_endian_wire_format_and_round_trip() {
        let rec = Record::put(b"user:1".as_slice(), b"Ada".as_slice()).unwrap();
        let bytes = rec.to_bytes().unwrap();

        // Expected size: 13-byte header + 6-byte key + 3-byte value = 22 bytes
        assert_eq!(bytes.len(), 22);
        assert_eq!(rec.encoded_len(), 22);

        // Verify exact header field offsets and little-endian encoding
        assert_eq!(bytes[4], 0x01); // RecordType::Put
        assert_eq!(&bytes[5..9], &6u32.to_le_bytes());
        assert_eq!(&bytes[9..13], &3u32.to_le_bytes());
        assert_eq!(&bytes[13..19], b"user:1");
        assert_eq!(&bytes[19..22], b"Ada");

        let decoded = Record::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, rec);
    }

    #[test]
    fn empty_value_put_is_distinct_from_delete_tombstone() {
        let empty_put = Record::put(b"flag".as_slice(), b"".as_slice()).unwrap();
        let tombstone = Record::delete(b"flag".as_slice()).unwrap();

        let put_bytes = empty_put.to_bytes().unwrap();
        let del_bytes = tombstone.to_bytes().unwrap();

        assert_eq!(put_bytes.len(), RECORD_HEADER_LEN + 4);
        assert_eq!(del_bytes.len(), RECORD_HEADER_LEN + 4);
        assert_ne!(put_bytes, del_bytes);

        assert_eq!(Record::from_bytes(&put_bytes).unwrap(), empty_put);
        assert_eq!(Record::from_bytes(&del_bytes).unwrap(), tombstone);
    }

    #[test]
    fn arbitrary_binary_keys_and_large_values_round_trip() {
        let binary_key = vec![0x00, 0xFF, 0x7F, 0x80, 0x00, 0xFE];
        let large_value: Vec<u8> = (0..(2 * 1024 * 1024))
            .map(|i| ((i * 31 + 7) & 0xFF) as u8)
            .collect();

        let rec = Record::put(binary_key.clone(), large_value.clone()).unwrap();
        let bytes = rec.to_bytes().unwrap();
        let decoded = Record::from_bytes(&bytes).unwrap();

        assert_eq!(decoded.key, binary_key);
        assert_eq!(decoded.value, large_value);
    }

    #[test]
    fn max_key_len_boundary_succeeds_and_oversized_inputs_fail() {
        let max_key = vec![b'k'; MAX_KEY_LEN];
        let rec = Record::put(max_key, b"ok".as_slice()).unwrap();
        let decoded = Record::from_bytes(&rec.to_bytes().unwrap()).unwrap();
        assert_eq!(decoded.key.len(), MAX_KEY_LEN);

        // Empty key rejected
        assert!(matches!(
            Record::put(b"".as_slice(), b"v".as_slice()),
            Err(DbError::EmptyKey)
        ));
        assert!(matches!(
            Record::delete(b"".as_slice()),
            Err(DbError::EmptyKey)
        ));

        // Oversized key rejected
        let too_big_key = vec![b'k'; MAX_KEY_LEN + 1];
        assert!(matches!(
            Record::put(too_big_key, b"v".as_slice()),
            Err(DbError::KeyTooLarge {
                len: 65_537,
                max: MAX_KEY_LEN
            })
        ));

        // Oversized value rejected (tested via validate_kv_lengths with slice? No, allocate 64MiB+1)
        let too_big_val = vec![0u8; MAX_VALUE_LEN + 1];
        assert!(matches!(
            encode_record(&mut Vec::new(), RecordType::Put, b"k", &too_big_val),
            Err(DbError::ValueTooLarge {
                len: 67_108_865,
                max: MAX_VALUE_LEN
            })
        ));
    }

    #[test]
    fn sequential_stream_decoding_handles_one_byte_chunks_and_clean_eof() {
        let records = vec![
            Record::put(b"k1".as_slice(), b"first".as_slice()).unwrap(),
            Record::put(b"k2".as_slice(), b"".as_slice()).unwrap(),
            Record::delete(b"k1".as_slice()).unwrap(),
        ];

        let mut stream = Vec::new();
        for rec in &records {
            rec.encode_into(&mut stream).unwrap();
        }

        // Decode through a 1-byte-at-a-time ChunkedReader to verify partial read resilience
        let mut reader = ChunkedReader::new(&stream, 1);
        let mut decoded = Vec::new();
        while let Some(rec) = Record::decode_next_from(&mut reader, None).unwrap() {
            decoded.push(rec);
        }

        assert_eq!(decoded, records);
    }

    #[test]
    fn malformed_headers_are_rejected_before_payload_allocation() {
        // 1. Unknown record_type (0x99)
        let mut bad_type = [0u8; RECORD_HEADER_LEN];
        bad_type[4] = 0x99;
        bad_type[5..9].copy_from_slice(&4u32.to_le_bytes());
        assert!(matches!(
            Record::from_bytes(&bad_type),
            Err(DbError::MalformedRecord(_))
        ));

        // 2. key_len == 0 on disk
        let mut zero_key = [0u8; RECORD_HEADER_LEN];
        zero_key[4] = RecordType::Put.as_byte();
        assert!(matches!(
            Record::from_bytes(&zero_key),
            Err(DbError::MalformedRecord(_))
        ));

        // 3. Corrupted u32::MAX key_len (4 GiB) rejected before allocation
        let mut huge_key = [0u8; RECORD_HEADER_LEN];
        huge_key[4] = RecordType::Put.as_byte();
        huge_key[5..9].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            Record::decode_from(&mut Cursor::new(&huge_key)),
            Err(DbError::MalformedRecord(_))
        ));

        // 4. Corrupted u32::MAX val_len (4 GiB) rejected before allocation
        let mut huge_val = [0u8; RECORD_HEADER_LEN];
        huge_val[4] = RecordType::Put.as_byte();
        huge_val[5..9].copy_from_slice(&4u32.to_le_bytes());
        huge_val[9..13].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            Record::decode_from(&mut Cursor::new(&huge_val)),
            Err(DbError::MalformedRecord(_))
        ));

        // 5. Delete tombstone with non-zero val_len
        let mut bad_del = [0u8; RECORD_HEADER_LEN];
        bad_del[4] = RecordType::Delete.as_byte();
        bad_del[5..9].copy_from_slice(&4u32.to_le_bytes());
        bad_del[9..13].copy_from_slice(&2u32.to_le_bytes());
        assert!(matches!(
            Record::decode_from(&mut Cursor::new(&bad_del)),
            Err(DbError::MalformedRecord(_))
        ));
    }

    #[test]
    fn incomplete_records_are_detected_across_all_truncation_points() {
        let rec = Record::put(b"alpha".as_slice(), b"bravo".as_slice()).unwrap();
        let full = rec.to_bytes().unwrap();

        // Empty slice fails decode_from (expected record) but returns Ok(None) on decode_next_from
        assert!(matches!(
            Record::decode_from(&mut Cursor::new(&[])),
            Err(DbError::IncompleteRecord(_))
        ));
        assert_eq!(
            Record::decode_next_from(&mut Cursor::new(&[]), Some(0)).unwrap(),
            None
        );

        // Every prefix length 1..full.len() must fail as IncompleteRecord!
        for cut in 1..full.len() {
            let truncated = &full[..cut];
            let err = Record::decode_next_from(&mut Cursor::new(truncated), None).unwrap_err();
            assert!(
                matches!(err, DbError::IncompleteRecord(_)),
                "cut at byte {cut} produced unexpected error: {err}"
            );

            // Also test with known remaining_stream_bytes (pre-allocation truncation check)
            let err_known = Record::decode_next_from(&mut Cursor::new(truncated), Some(cut as u64))
                .unwrap_err();
            assert!(
                matches!(err_known, DbError::IncompleteRecord(_)),
                "known-length cut at byte {cut} produced unexpected error: {err_known}"
            );
        }
    }

    #[test]
    fn crc32_detects_corruption_in_header_key_and_value() {
        // Flipping Put (0x01) -> Delete (0x02) on an empty-value record is structurally valid
        // for both types, so ONLY the CRC32 covering record_type catches it!
        let empty_put = Record::put(b"flag".as_slice(), b"".as_slice()).unwrap();
        let mut flipped_type = empty_put.to_bytes().unwrap();
        flipped_type[4] = RecordType::Delete.as_byte();
        assert!(matches!(
            Record::from_bytes(&flipped_type),
            Err(DbError::CorruptedRecord { .. })
        ));

        // Flipping a bit in key or value or stored CRC is detected
        let rec = Record::put(b"account".as_slice(), b"balance:100".as_slice()).unwrap();
        let valid = rec.to_bytes().unwrap();

        for corrupt_idx in [0usize, 13, valid.len() - 1] {
            let mut corrupted = valid.clone();
            corrupted[corrupt_idx] ^= 0x01;
            assert!(
                matches!(
                    Record::from_bytes(&corrupted),
                    Err(DbError::CorruptedRecord { .. })
                ),
                "bit flip at index {corrupt_idx} was not detected as CorruptedRecord"
            );
        }
    }

    #[test]
    fn scan_next_record_from_streams_multi_chunk_values_and_detects_errors() {
        let large_val: Vec<u8> = (0..20_000).map(|i| ((i * 13 + 5) & 0xFF) as u8).collect();
        let r1 = Record::put(b"streamed_key".as_slice(), large_val).unwrap();
        let r2 = Record::delete(b"streamed_key".as_slice()).unwrap();

        let mut stream = Vec::new();
        r1.encode_into(&mut stream).unwrap();
        r2.encode_into(&mut stream).unwrap();

        // Stream via 7-byte chunks to exercise partial reads inside the 8 KiB value scratch loop
        let mut reader = ChunkedReader::new(&stream, 7);
        let s1 = scan_next_record_from(&mut reader, None).unwrap().unwrap();
        assert_eq!(s1.header.record_type, RecordType::Put);
        assert_eq!(s1.key, b"streamed_key");
        assert_eq!(s1.header.val_len, 20_000);

        let s2 = scan_next_record_from(&mut reader, None).unwrap().unwrap();
        assert_eq!(s2.header.record_type, RecordType::Delete);
        assert_eq!(s2.key, b"streamed_key");
        assert_eq!(s2.header.val_len, 0);

        assert!(scan_next_record_from(&mut reader, None).unwrap().is_none());

        // Corrupt a byte deep inside the 20_000-byte value and verify scan catches it
        let mut corrupted = stream.clone();
        corrupted[15_000] ^= 0x80;
        assert!(matches!(
            scan_next_record_from(&mut Cursor::new(&corrupted), Some(corrupted.len() as u64)),
            Err(DbError::CorruptedRecord { .. })
        ));
    }
}
