//! Replaceable backend boundary for app-private storage.
//!
//! [`StorageBackend`] is the storage capability port. A backend issues
//! non-forgeable [`StorageAccess`] tokens only from host-controlled
//! authorization, enforces namespace, path, quota, integrity and lifecycle
//! rules, and returns structured [`StorageError`] failures. It never executes
//! Lua, calls a model provider, consults a frontend or holds a lock across an
//! await; all operations are synchronous and bounded.

use super::access::{StorageAccess, StorageScope};
use super::error::StorageError;

/// One key and stored value length returned by a bounded list read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageEntry {
    key: String,
    value_bytes: usize,
}

impl StorageEntry {
    pub(crate) fn new(key: String, value_bytes: usize) -> Self {
        Self { key, value_bytes }
    }

    /// Returns the complete storage key relative to its namespace.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Returns the stored value payload length in bytes.
    pub const fn value_bytes(&self) -> usize {
        self.value_bytes
    }
}

/// Replaceable app-private storage backend.
///
/// The backend owns namespace isolation and persistence mechanics only.
/// Capability policy belongs to the host: the runtime declares and approves
/// `capability/v1` storage grants in the Host Capability Broker and only then
/// calls [`StorageBackend::issue_access`] with the exact resolved app package
/// identity, app instance identity and approved scope. An access
/// for [`StorageScope::App`] never satisfies or reaches
/// [`StorageScope::Instance`] storage and vice versa, and stopping an app
/// instance revokes its access tokens and clears its ephemeral namespace while
/// preserving app-persistent storage for a fresh authorized instance.
pub trait StorageBackend: Send + Sync {
    /// Issues a host-issued, non-forgeable access for one exact namespace.
    ///
    /// This is the host-authority issuance step; it must be called only after
    /// a host approves the matching storage capability for the resolved app
    /// package, app instance and scope. Issuance creates or verifies the
    /// confined namespace directory and fails closed when it cannot be
    /// enforced. A stopped instance identity stays permanently revoked and
    /// cannot be issued again.
    ///
    /// # Errors
    ///
    /// Returns [`StorageErrorCode::InvalidNamespace`](super::StorageErrorCode::InvalidNamespace)
    /// for an invalid app or instance identity,
    /// [`StorageErrorCode::Revoked`](super::StorageErrorCode::Revoked) for a
    /// stopped instance identity,
    /// [`StorageErrorCode::PathEscape`](super::StorageErrorCode::PathEscape)
    /// for a symbolic link or escaping namespace component, and
    /// [`StorageErrorCode::Unavailable`](super::StorageErrorCode::Unavailable)
    /// when the namespace directory cannot be created or verified.
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        scope: StorageScope,
    ) -> Result<StorageAccess, StorageError>;

    /// Revokes one issued access token, such as on plugin unload or reload.
    ///
    /// Returns `true` when this backend held the access as active and it is
    /// now revoked, and `false` for an unknown, foreign, already revoked or
    /// mismatched token. Revocation is terminal for that token; a new host
    /// issuance for the same still-live instance is a distinct access.
    fn revoke_access(&self, access: &StorageAccess) -> bool;

    /// Stops one app instance: permanently revokes every access issued for
    /// that app and instance and clears its ephemeral namespace.
    ///
    /// App-persistent data is preserved. Returns the number of active accesses
    /// newly revoked; repeated stops are idempotent. If ephemeral directory
    /// cleanup fails after revocation, the error is reported fail-closed while
    /// revocation remains in effect.
    ///
    /// # Errors
    ///
    /// Returns [`StorageErrorCode::InvalidNamespace`](super::StorageErrorCode::InvalidNamespace)
    /// for invalid identities,
    /// [`StorageErrorCode::PathEscape`](super::StorageErrorCode::PathEscape)
    /// for a symbolic link in the ephemeral namespace path,
    /// [`StorageErrorCode::InvalidData`](super::StorageErrorCode::InvalidData)
    /// for an unexpected entry type in the namespace layout, and
    /// [`StorageErrorCode::Unavailable`](super::StorageErrorCode::Unavailable)
    /// when the ephemeral directory cannot be removed.
    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, StorageError>;

    /// Reads one key, returning `None` when it is absent.
    ///
    /// # Errors
    ///
    /// Returns access-authority failures, invalid-key and path-escape
    /// failures, [`StorageErrorCode::InvalidData`](super::StorageErrorCode::InvalidData)
    /// for malformed persisted records and
    /// [`StorageErrorCode::Unavailable`](super::StorageErrorCode::Unavailable)
    /// for filesystem failures.
    fn read(&self, access: &StorageAccess, key: &str) -> Result<Option<Vec<u8>>, StorageError>;

    /// Writes one key atomically, replacing any previous value.
    ///
    /// Writes go through a bounded temporary record, `sync_all` and an atomic
    /// rename so a failed write leaves the previous value intact. A rejected
    /// quota, invalid key or path escape changes nothing in the namespace.
    ///
    /// # Errors
    ///
    /// Returns [`StorageErrorCode::QuotaExceeded`](super::StorageErrorCode::QuotaExceeded)
    /// when a value, namespace byte or key quota would be exceeded,
    /// [`StorageErrorCode::KeyConflict`](super::StorageErrorCode::KeyConflict)
    /// when the key conflicts with a directory or file component, plus the
    /// access, key, path, data and filesystem failures shared with [`Self::read`].
    fn write(&self, access: &StorageAccess, key: &str, value: &[u8]) -> Result<(), StorageError>;

    /// Deletes one key, returning `true` when a stored value was removed.
    ///
    /// # Errors
    ///
    /// Returns access-authority, key, path, conflict, data and filesystem
    /// failures equivalent to [`Self::read`].
    fn delete(&self, access: &StorageAccess, key: &str) -> Result<bool, StorageError>;

    /// Returns whether one exact key is stored.
    ///
    /// Unlike [`Self::read`], this bounded existence check does not decode the
    /// value payload.
    ///
    /// # Errors
    ///
    /// Returns access-authority, key, path, conflict, data and filesystem
    /// failures equivalent to [`Self::read`].
    fn exists(&self, access: &StorageAccess, key: &str) -> Result<bool, StorageError>;

    /// Lists stored keys with an optional literal key prefix.
    ///
    /// Results are sorted by key and bounded by `limit`, which must be between
    /// one and [`StorageLimits::max_list_entries`](super::StorageLimits::max_list_entries).
    /// Every stored entry scanned is validated fail-closed before results are
    /// returned.
    ///
    /// # Errors
    ///
    /// Returns [`StorageErrorCode::InvalidArgument`](super::StorageErrorCode::InvalidArgument)
    /// when `limit` is out of bounds,
    /// [`StorageErrorCode::InvalidKey`](super::StorageErrorCode::InvalidKey)
    /// or [`StorageErrorCode::PathEscape`](super::StorageErrorCode::PathEscape)
    /// for an invalid prefix, plus the access, path, quota, data and
    /// filesystem failures shared with [`Self::read`].
    fn list(
        &self,
        access: &StorageAccess,
        prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<StorageEntry>, StorageError>;
}
