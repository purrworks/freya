//! Host-issued, non-forgeable network authority tokens.
//!
//! A [`NetworkAccess`] value binds one host-resolved app package identity, one
//! app instance identity and the exact approved [`NetworkHost`] allowlist that
//! constitutes the network scope. Its fields are private and code outside this
//! crate cannot construct it: only a
//! [`NetworkBackend`](super::NetworkBackend) issues access through
//! [`NetworkBackend::issue_access`](super::NetworkBackend::issue_access), and
//! that host-only call must happen after a matching `capability/v1` network
//! grant is approved for the resolved subject. Lua packages never receive or
//! name an access token, host allowlist or transport, so no script can widen
//! its hosts or reach another app's authority. Cloning shares authority to the
//! same allowlist and revocation still invalidates every clone.

use crate::authority::{validate_app_id, validate_instance_id};

use super::error::{NetworkError, NetworkErrorCode};
use super::host::NetworkHost;

/// A host-issued authority for one exact subject and host allowlist.
///
/// The token is plain identity data, not an OS handle: it carries the adapter
/// identity, access id, app package id, app instance id and exact approved
/// hosts that were issued by a host. Holding a token grants nothing without the
/// issuing [`NetworkBackend`](super::NetworkBackend), which validates the
/// adapter identity, the exact authority record and revocation state on every
/// operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkAccess {
    backend_id: u64,
    access_id: u64,
    app_id: String,
    instance_id: String,
    allowed_hosts: Vec<NetworkHost>,
}

impl NetworkAccess {
    pub(crate) fn new(
        backend_id: u64,
        access_id: u64,
        app_id: String,
        instance_id: String,
        allowed_hosts: Vec<NetworkHost>,
    ) -> Self {
        Self {
            backend_id,
            access_id,
            app_id,
            instance_id,
            allowed_hosts,
        }
    }

    /// Returns the app package identity that owns this network authority.
    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// Returns the app instance identity bound to this access.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Returns the exact approved host allowlist in stable sorted order.
    pub fn allowed_hosts(&self) -> &[NetworkHost] {
        &self.allowed_hosts
    }

    /// Returns whether `host` is exactly one of the approved hosts.
    ///
    /// Matching is exact and never admits a subdomain or sibling host.
    pub fn allows_host(&self, host: &NetworkHost) -> bool {
        self.allowed_hosts.binary_search(host).is_ok()
    }

    pub(crate) const fn backend_id(&self) -> u64 {
        self.backend_id
    }

    pub(crate) const fn access_id(&self) -> u64 {
        self.access_id
    }
}

pub(crate) fn map_identity_error(error: impl ToString) -> NetworkError {
    NetworkError::new(NetworkErrorCode::InvalidIdentity, error.to_string())
}

pub(crate) fn validate_identity(app_id: &str, instance_id: &str) -> Result<(), NetworkError> {
    validate_app_id(app_id).map_err(map_identity_error)?;
    validate_instance_id(instance_id).map_err(map_identity_error)
}
