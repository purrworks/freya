//! Host-issued, non-forgeable storage namespace authority.
//!
//! A [`StorageAccess`] value binds one host-resolved app package identity, one
//! app instance identity and one exact [`StorageScope`]. Its fields are private
//! and code outside this crate cannot construct it: only a
//! [`StorageBackend`](super::StorageBackend) issues access through
//! [`StorageBackend::issue_access`](super::StorageBackend::issue_access), and
//! that host-only call must happen after capability authorization. Lua packages
//! never receive or name a namespace, root or access token, so no script can
//! widen its scope or choose another app's storage. The runtime storage
//! authority maps a broker-approved `CapabilityRequest::Storage(scope)` subject
//! to this exact `(app_id, instance_id, scope)` issuance and revokes it on
//! lifecycle edges.

use std::fmt;

use super::error::{StorageError, StorageErrorCode};

const MAX_APP_ID_BYTES: usize = 256;
const MAX_INSTANCE_ID_BYTES: usize = 256;

/// The namespace scope of an app-private storage access.
///
/// The stable lowercase spelling matches the closed `capability/v1` vocabulary
/// (`app` or `instance`) one-to-one. `freya-capabilities` stays independent of
/// `freya-runtime`, so host composition maps the runtime
/// `StorageScope` onto this adapter value at the wiring seam.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StorageScope {
    /// App-private persistent storage shared by instances of one app.
    App,
    /// Ephemeral storage isolated to one app instance.
    Instance,
}

impl StorageScope {
    /// Returns the stable lowercase scope spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Instance => "instance",
        }
    }
}

impl fmt::Display for StorageScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A host-issued authority for one exact storage namespace.
///
/// The token is plain identity data, not an OS handle: it carries the adapter
/// identity, access id, app package id, app instance id and exact scope that
/// were issued by a host. Its fields are private so scripts and external code
/// cannot forge or widen an access; holding a token grants nothing without the
/// issuing [`StorageBackend`](super::StorageBackend), which validates the
/// adapter identity, the exact namespace record and revocation state on every
/// operation. Cloning shares authority to the same namespace and revocation
/// still invalidates every clone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageAccess {
    backend_id: u64,
    access_id: u64,
    app_id: String,
    instance_id: String,
    scope: StorageScope,
}

impl StorageAccess {
    pub(crate) fn new(
        backend_id: u64,
        access_id: u64,
        app_id: String,
        instance_id: String,
        scope: StorageScope,
    ) -> Self {
        Self {
            backend_id,
            access_id,
            app_id,
            instance_id,
            scope,
        }
    }

    /// Returns the app package identity that owns this namespace.
    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// Returns the app instance identity bound to this access.
    ///
    /// App-scoped storage is shared across instances of the app, but the
    /// access token still binds the instance identity so stopping that
    /// instance revokes the token while the persistent namespace remains.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Returns the exact storage scope this access was issued for.
    pub const fn scope(&self) -> StorageScope {
        self.scope
    }

    pub(crate) const fn backend_id(&self) -> u64 {
        self.backend_id
    }

    pub(crate) const fn access_id(&self) -> u64 {
        self.access_id
    }
}

pub(crate) fn validate_app_id(app_id: &str) -> Result<(), StorageError> {
    validate_identity("app id", app_id, MAX_APP_ID_BYTES)
}

pub(crate) fn validate_instance_id(instance_id: &str) -> Result<(), StorageError> {
    validate_identity("app instance id", instance_id, MAX_INSTANCE_ID_BYTES)
}

fn validate_identity(kind: &str, value: &str, max_bytes: usize) -> Result<(), StorageError> {
    if value.is_empty() || value.len() > max_bytes {
        return Err(StorageError::new(
            StorageErrorCode::InvalidNamespace,
            format!("the storage {kind} must be 1 to {max_bytes} UTF-8 bytes"),
        ));
    }
    let valid = value.split('.').all(|segment| {
        if segment.is_empty() {
            return false;
        }
        let bytes = segment.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        is_identity_edge(first)
            && is_identity_edge(last)
            && bytes.iter().all(|&byte| is_identity_body(byte))
    });
    if !valid {
        return Err(StorageError::new(
            StorageErrorCode::InvalidNamespace,
            format!(
                "the storage {kind} must be dot-separated lowercase ASCII segments of letters, digits, `_` or `-`, each starting and ending with a letter or digit"
            ),
        ));
    }
    Ok(())
}

const fn is_identity_edge(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

const fn is_identity_body(byte: u8) -> bool {
    is_identity_edge(byte) || byte == b'_' || byte == b'-'
}
