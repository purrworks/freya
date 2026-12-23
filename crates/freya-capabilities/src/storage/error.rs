//! Stable structured errors returned by the storage capability adapter.

use std::fmt;

/// Stable classification of an app-private storage adapter failure.
///
/// Every variant has an uppercase `STORAGE_*` spelling that stays stable for
/// host composition, diagnostics and future runtime error mapping. The adapter
/// never collapses an authority, path, quota or persistence failure into an
/// unclassified string or an empty result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageErrorCode {
    /// The adapter root or configured limits are unusable or cannot be
    /// enforced.
    InvalidConfig,
    /// An app package identity, app instance identity or storage scope is not
    /// a valid namespace identity.
    InvalidNamespace,
    /// A storage key, key prefix or key component is malformed.
    InvalidKey,
    /// A list read limit or another operational argument is out of bounds.
    InvalidArgument,
    /// A key, namespace path or root component would escape through an
    /// absolute path, parent traversal, symlink or foreign namespace.
    PathEscape,
    /// The access authority was not issued by this adapter, belongs to another
    /// adapter or names a different namespace.
    AccessDenied,
    /// The access authority was revoked or its app instance stopped.
    Revoked,
    /// A key conflicts with an existing directory or a directory needed for a
    /// key path conflicts with an existing key file.
    KeyConflict,
    /// A namespace byte, value, key or list quota would be exceeded.
    QuotaExceeded,
    /// Persisted data is malformed, truncated, corrupted or foreign to the
    /// requested key.
    InvalidData,
    /// The backing filesystem could not be read, written, synced or atomically
    /// replaced.
    Unavailable,
}

impl StorageErrorCode {
    /// Returns the stable uppercase spelling used in diagnostics and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidConfig => "STORAGE_INVALID_CONFIG",
            Self::InvalidNamespace => "STORAGE_INVALID_NAMESPACE",
            Self::InvalidKey => "STORAGE_INVALID_KEY",
            Self::InvalidArgument => "STORAGE_INVALID_ARGUMENT",
            Self::PathEscape => "STORAGE_PATH_ESCAPE",
            Self::AccessDenied => "STORAGE_ACCESS_DENIED",
            Self::Revoked => "STORAGE_REVOKED",
            Self::KeyConflict => "STORAGE_KEY_CONFLICT",
            Self::QuotaExceeded => "STORAGE_QUOTA_EXCEEDED",
            Self::InvalidData => "STORAGE_INVALID_DATA",
            Self::Unavailable => "STORAGE_UNAVAILABLE",
        }
    }
}

impl fmt::Display for StorageErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One structured storage adapter failure.
///
/// A message names the failed rule or operation and never includes stored
/// value bytes or credentials. Persisted values are opaque bytes to this
/// adapter, so it cannot leak their content through diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageError {
    code: StorageErrorCode,
    message: String,
}

impl StorageError {
    /// Creates an error with a stable code and a human-readable message.
    pub fn new(code: StorageErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Returns the stable failure classification.
    pub const fn code(&self) -> StorageErrorCode {
        self.code
    }

    /// Returns the human-readable failure message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for StorageError {}
