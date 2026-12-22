//! Bounded byte, key and entry quotas for one storage namespace.

use super::error::{StorageError, StorageErrorCode};
use super::record::HEADER_LEN;

const DEFAULT_MAX_NAMESPACE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_VALUE_BYTES: usize = 1024 * 1024;
const DEFAULT_MAX_KEY_BYTES: usize = 256;
const DEFAULT_MAX_KEYS: usize = 1024;
const DEFAULT_MAX_LIST_ENTRIES: usize = 256;

/// Capacity, value, key and list bounds enforced per storage namespace.
///
/// Every bound is explicit and non-zero, and limits that cannot be enforced
/// (zero limits, or a record header plus key and value bound that overflows
/// `usize` or a record length field) are rejected when constructed instead of
/// being silently ignored.
///
/// Quotas apply independently to each app-persistent namespace and each
/// instance-ephemeral namespace:
///
/// - `max_namespace_bytes` bounds the sum of stored value payload bytes in one
///   namespace;
/// - `max_value_bytes` bounds one stored value;
/// - `max_key_bytes` bounds one key;
/// - `max_keys` bounds how many keys one namespace may store; record metadata
///   is additionally bounded by `max_keys` times the maximum key and record
///   header size;
/// - `max_list_entries` bounds how many entries one list call may return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageLimits {
    max_namespace_bytes: usize,
    max_value_bytes: usize,
    max_key_bytes: usize,
    max_keys: usize,
    max_list_entries: usize,
}

impl StorageLimits {
    /// Default maximum total stored value bytes in one namespace.
    pub const DEFAULT_MAX_NAMESPACE_BYTES: usize = DEFAULT_MAX_NAMESPACE_BYTES;

    /// Default maximum byte length of one stored value.
    pub const DEFAULT_MAX_VALUE_BYTES: usize = DEFAULT_MAX_VALUE_BYTES;

    /// Default maximum UTF-8 byte length of one storage key.
    pub const DEFAULT_MAX_KEY_BYTES: usize = DEFAULT_MAX_KEY_BYTES;

    /// Default maximum number of keys stored in one namespace.
    pub const DEFAULT_MAX_KEYS: usize = DEFAULT_MAX_KEYS;

    /// Default maximum number of entries returned by one list call.
    pub const DEFAULT_MAX_LIST_ENTRIES: usize = DEFAULT_MAX_LIST_ENTRIES;

    /// Creates validated per-namespace storage limits.
    ///
    /// # Errors
    ///
    /// Returns [`StorageErrorCode::InvalidConfig`] when any bound is zero, a
    /// key or value bound does not fit in a persisted record length field, or
    /// the maximum record size overflows `usize`.
    pub fn new(
        max_namespace_bytes: usize,
        max_value_bytes: usize,
        max_key_bytes: usize,
        max_keys: usize,
        max_list_entries: usize,
    ) -> Result<Self, StorageError> {
        let limits = Self {
            max_namespace_bytes,
            max_value_bytes,
            max_key_bytes,
            max_keys,
            max_list_entries,
        };
        limits.validate()?;
        Ok(limits)
    }

    /// Validates that every configured bound can be enforced.
    ///
    /// # Errors
    ///
    /// Returns [`StorageErrorCode::InvalidConfig`] when any bound is zero, a
    /// key or value bound does not fit in a persisted record length field, or
    /// the maximum record size overflows `usize`.
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.max_namespace_bytes == 0
            || self.max_value_bytes == 0
            || self.max_key_bytes == 0
            || self.max_keys == 0
            || self.max_list_entries == 0
        {
            return Err(StorageError::new(
                StorageErrorCode::InvalidConfig,
                "storage byte, value, key, key count and list limits must all be greater than zero",
            ));
        }
        if u32::try_from(self.max_key_bytes).is_err()
            || u32::try_from(self.max_value_bytes).is_err()
        {
            return Err(StorageError::new(
                StorageErrorCode::InvalidConfig,
                "storage key and value limits must fit in a persisted record length field",
            ));
        }
        let record = HEADER_LEN
            .checked_add(self.max_key_bytes)
            .and_then(|size| size.checked_add(self.max_value_bytes));
        if record.is_none() {
            return Err(StorageError::new(
                StorageErrorCode::InvalidConfig,
                "the maximum storage record size overflows the address space",
            ));
        }
        Ok(())
    }

    /// Returns the maximum total stored value bytes in one namespace.
    pub const fn max_namespace_bytes(&self) -> usize {
        self.max_namespace_bytes
    }

    /// Returns the maximum byte length of one stored value.
    pub const fn max_value_bytes(&self) -> usize {
        self.max_value_bytes
    }

    /// Returns the maximum UTF-8 byte length of one storage key.
    pub const fn max_key_bytes(&self) -> usize {
        self.max_key_bytes
    }

    /// Returns the maximum number of keys stored in one namespace.
    pub const fn max_keys(&self) -> usize {
        self.max_keys
    }

    /// Returns the maximum number of entries returned by one list call.
    pub const fn max_list_entries(&self) -> usize {
        self.max_list_entries
    }

    /// Returns the maximum persisted record size for one value and its key.
    pub(crate) fn max_record_bytes(&self) -> usize {
        HEADER_LEN
            .saturating_add(self.max_key_bytes)
            .saturating_add(self.max_value_bytes)
    }
}

impl Default for StorageLimits {
    fn default() -> Self {
        Self {
            max_namespace_bytes: DEFAULT_MAX_NAMESPACE_BYTES,
            max_value_bytes: DEFAULT_MAX_VALUE_BYTES,
            max_key_bytes: DEFAULT_MAX_KEY_BYTES,
            max_keys: DEFAULT_MAX_KEYS,
            max_list_entries: DEFAULT_MAX_LIST_ENTRIES,
        }
    }
}
