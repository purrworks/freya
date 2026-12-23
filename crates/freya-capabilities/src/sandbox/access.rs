//! Host-issued, non-forgeable sandbox authority tokens.
//!
//! A [`SandboxAccess`] value binds one host-resolved app package identity, one
//! app instance identity and the exact approved program, filesystem read/write
//! scope and network host allowlists that constitute the sandbox scope. Its
//! fields are private and code outside this crate cannot construct it: only a
//! [`SandboxBackend`](super::SandboxBackend) issues access through
//! [`SandboxBackend::issue_access`](super::SandboxBackend::issue_access), and
//! that host-only call must happen after the matching `capability/v1` storage,
//! network and process grants are approved for the resolved subject. Lua
//! packages never receive or name an access token, policy, path, host or
//! enforcer. Cloning shares authority to the same scope and revocation still
//! invalidates every clone.

use super::error::{SandboxError, SandboxErrorCode};
use super::path::SandboxPath;
use super::scope::SandboxScope;
use crate::authority::{validate_app_id, validate_instance_id};
use crate::network::NetworkHost;

/// A host-issued authority for one exact subject and sandbox resource scope.
///
/// The token is plain identity data, not an OS handle: it carries the adapter
/// identity, access id, app package id, app instance id and exact approved
/// programs, read/write scopes and network hosts issued by a host. Holding a
/// token grants nothing without the issuing
/// [`SandboxBackend`](super::SandboxBackend), which validates the adapter
/// identity, the exact authority record and revocation state on every
/// operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxAccess {
    backend_id: u64,
    access_id: u64,
    app_id: String,
    instance_id: String,
    scope: SandboxScope,
}

impl SandboxAccess {
    pub(crate) fn new(
        backend_id: u64,
        access_id: u64,
        app_id: String,
        instance_id: String,
        scope: SandboxScope,
    ) -> Self {
        Self {
            backend_id,
            access_id,
            app_id,
            instance_id,
            scope,
        }
    }

    /// Returns the app package identity that owns this sandbox authority.
    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// Returns the app instance identity bound to this access.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Returns the approved program keys in stable sorted order.
    pub fn approved_programs(&self) -> &[String] {
        self.scope.programs()
    }

    /// Returns the approved filesystem read scopes in stable sorted order.
    pub fn read_scopes(&self) -> &[SandboxPath] {
        self.scope.read_scopes()
    }

    /// Returns the approved filesystem write scopes in stable sorted order.
    pub fn write_scopes(&self) -> &[SandboxPath] {
        self.scope.write_scopes()
    }

    /// Returns the approved exact network hosts in stable sorted order.
    pub fn network_hosts(&self) -> &[NetworkHost] {
        self.scope.network_hosts()
    }

    /// Returns whether `program` is exactly one of the approved program keys.
    pub fn allows_program(&self, program: &str) -> bool {
        self.scope
            .programs()
            .binary_search_by(|candidate| candidate.as_str().cmp(program))
            .is_ok()
    }

    /// Returns whether `scope` is exactly one of the approved read scopes.
    pub fn allows_read_scope(&self, scope: &SandboxPath) -> bool {
        self.scope.read_scopes().binary_search(scope).is_ok()
    }

    /// Returns whether `scope` is exactly one of the approved write scopes.
    pub fn allows_write_scope(&self, scope: &SandboxPath) -> bool {
        self.scope.write_scopes().binary_search(scope).is_ok()
    }

    /// Returns whether `host` is exactly one of the approved network hosts.
    ///
    /// Matching is exact and never admits a subdomain or sibling host.
    pub fn allows_host(&self, host: &NetworkHost) -> bool {
        self.scope.network_hosts().binary_search(host).is_ok()
    }

    pub(crate) const fn backend_id(&self) -> u64 {
        self.backend_id
    }

    pub(crate) const fn access_id(&self) -> u64 {
        self.access_id
    }

    pub(crate) fn scope(&self) -> &SandboxScope {
        &self.scope
    }
}

pub(crate) fn validate_identity(app_id: &str, instance_id: &str) -> Result<(), SandboxError> {
    validate_app_id(app_id).map_err(map_identity_error)?;
    validate_instance_id(instance_id).map_err(map_identity_error)
}

fn map_identity_error(error: impl ToString) -> SandboxError {
    SandboxError::new(SandboxErrorCode::InvalidIdentity, error.to_string())
}
