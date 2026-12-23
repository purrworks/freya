//! Bounded persisted record framing for one stored storage value.
//!
//! Each key is persisted as one complete record file:
//!
//! ```text
//! magic (4 bytes "FYS1")
//! key length (u32 big-endian)
//! value length (u32 big-endian)
//! checksum (u64 big-endian)
//! key bytes (UTF-8)
//! value bytes (opaque)
//! ```
//!
//! The magic identifies the `storage/v1` record shape. The lengths, exact file
//! size, key match and integrity checksum are all verified on decode: a
//! truncated record, trailing bytes, wrong magic, oversized length, foreign
//! key or corrupted byte fails closed with [`StorageErrorCode::InvalidData`]
//! rather than being returned as a value. The checksum is a deterministic
//! integrity check for corruption detection, not a cryptographic
//! authentication tag. Values are opaque bytes; this adapter attaches no
//! meaning, credential handling or host-value conversion to them.

use super::error::{StorageError, StorageErrorCode};
use super::limits::StorageLimits;

/// Magic prefix of one version 1 storage record.
const MAGIC: [u8; 4] = *b"FYS1";

/// Magic (4) plus key length (4), value length (4) and checksum (8).
pub(crate) const HEADER_LEN: usize = 4 + 4 + 4 + 8;

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Encodes one validated key and bounded value into a complete record.
///
/// # Errors
///
/// Returns [`StorageErrorCode::InvalidKey`] when the key does not fit
/// `limits`, [`StorageErrorCode::QuotaExceeded`] when the value exceeds
/// `limits`, and [`StorageErrorCode::InvalidConfig`] when the record bounds
/// cannot be represented.
pub(crate) fn encode_record(
    key: &str,
    value: &[u8],
    limits: &StorageLimits,
) -> Result<Vec<u8>, StorageError> {
    if key.is_empty() || key.len() > limits.max_key_bytes() {
        return Err(StorageError::new(
            StorageErrorCode::InvalidKey,
            format!(
                "the storage key must be 1 to {} UTF-8 bytes",
                limits.max_key_bytes()
            ),
        ));
    }
    if value.len() > limits.max_value_bytes() {
        return Err(StorageError::new(
            StorageErrorCode::QuotaExceeded,
            format!(
                "the storage value exceeds the {} byte per-value limit",
                limits.max_value_bytes()
            ),
        ));
    }
    let key_len = u32::try_from(key.len()).map_err(|_| {
        StorageError::new(
            StorageErrorCode::InvalidConfig,
            "the storage key length does not fit a persisted record length field",
        )
    })?;
    let value_len = u32::try_from(value.len()).map_err(|_| {
        StorageError::new(
            StorageErrorCode::InvalidConfig,
            "the storage value length does not fit a persisted record length field",
        )
    })?;
    let total = HEADER_LEN
        .checked_add(key.len())
        .and_then(|size| size.checked_add(value.len()))
        .filter(|size| *size <= limits.max_record_bytes())
        .ok_or_else(|| {
            StorageError::new(
                StorageErrorCode::InvalidConfig,
                "the encoded storage record exceeds the configured record bound",
            )
        })?;
    let checksum = checksum(key.as_bytes(), value);
    let mut record = Vec::with_capacity(total);
    record.extend_from_slice(&MAGIC);
    record.extend_from_slice(&key_len.to_be_bytes());
    record.extend_from_slice(&value_len.to_be_bytes());
    record.extend_from_slice(&checksum.to_be_bytes());
    record.extend_from_slice(key.as_bytes());
    record.extend_from_slice(value);
    Ok(record)
}

/// Decodes one bounded record and verifies it belongs to `key`.
///
/// # Errors
///
/// Returns [`StorageErrorCode::InvalidData`] when the record is truncated,
/// oversized, has trailing bytes, unknown magic, mismatched lengths, a
/// different stored key, invalid UTF-8 or a failing checksum.
pub(crate) fn decode_record(
    key: &str,
    record: &[u8],
    limits: &StorageLimits,
) -> Result<Vec<u8>, StorageError> {
    if record.len() < HEADER_LEN {
        return Err(invalid_data("the stored record is shorter than its header"));
    }
    if record[..4] != MAGIC {
        return Err(invalid_data(
            "the stored record has an unknown format magic",
        ));
    }
    let key_len = read_u32(&record[4..8]) as usize;
    let value_len = read_u32(&record[8..12]) as usize;
    if key_len == 0 || key_len > limits.max_key_bytes() {
        return Err(invalid_data(
            "the stored record key length is outside the configured key bound",
        ));
    }
    if value_len > limits.max_value_bytes() {
        return Err(invalid_data(
            "the stored record value length is outside the configured value bound",
        ));
    }
    let expected_len = HEADER_LEN
        .checked_add(key_len)
        .and_then(|size| size.checked_add(value_len))
        .ok_or_else(|| invalid_data("the stored record length overflows the address space"))?;
    if record.len() != expected_len {
        return Err(invalid_data(
            "the stored record does not match its declared key and value lengths",
        ));
    }
    let stored_checksum = read_u64(&record[12..20]);
    let stored_key = &record[HEADER_LEN..HEADER_LEN + key_len];
    let stored_value = &record[HEADER_LEN + key_len..];
    if stored_key != key.as_bytes() {
        return Err(invalid_data(
            "the stored record belongs to a different key than its path",
        ));
    }
    let actual_checksum = checksum(stored_key, stored_value);
    if actual_checksum != stored_checksum {
        return Err(invalid_data(
            "the stored record checksum does not match its content",
        ));
    }
    Ok(stored_value.to_vec())
}

fn checksum(key: &[u8], value: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for byte in key {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    for byte in value {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn read_u32(bytes: &[u8]) -> u32 {
    let mut array = [0u8; 4];
    array.copy_from_slice(bytes);
    u32::from_be_bytes(array)
}

fn read_u64(bytes: &[u8]) -> u64 {
    let mut array = [0u8; 8];
    array.copy_from_slice(bytes);
    u64::from_be_bytes(array)
}

fn invalid_data(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::InvalidData, message)
}
