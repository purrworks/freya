//! Host-issued, non-forgeable process authority tokens.
//!
//! A [`ProcessAccess`] value binds one host-resolved app package identity, one
//! app instance identity and the exact approved program-key set that
//! constitutes the process scope within the host-configured executable
//! allowlist. Its fields are private and code outside this crate cannot
//! construct it: only a [`ProcessBackend`](super::ProcessBackend) issues access
//! through [`ProcessBackend::issue_access`](super::ProcessBackend::issue_access),
//! and that host-only call must happen after the matching `capability/v1`
//! process grant is approved for the resolved subject. Lua packages never
//! receive or name an access token, executable path or policy. Cloning shares
//! authority to the same program set and revocation still invalidates every
//! clone.

use crate::authority::{validate_app_id, validate_instance_id};

use super::error::{ProcessError, ProcessErrorCode};

/// A host-issued authority for one exact subject and approved program set.
///
/// The token is plain identity data, not an OS handle: it carries the adapter
/// identity, access id, app package id, app instance id and exact approved
/// program keys issued by a host. Holding a token grants nothing without the
/// issuing [`ProcessBackend`](super::ProcessBackend), which validates the
/// adapter identity, the exact authority record and revocation state on every
/// operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessAccess {
    backend_id: u64,
    access_id: u64,
    app_id: String,
    instance_id: String,
    approved_programs: Vec<String>,
}

impl ProcessAccess {
    pub(crate) fn new(
        backend_id: u64,
        access_id: u64,
        app_id: String,
        instance_id: String,
        approved_programs: Vec<String>,
    ) -> Self {
        Self {
            backend_id,
            access_id,
            app_id,
            instance_id,
            approved_programs,
        }
    }

    /// Returns the app package identity that owns this process authority.
    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// Returns the app instance identity bound to this access.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Returns the approved program keys in stable sorted order.
    pub fn approved_programs(&self) -> &[String] {
        &self.approved_programs
    }

    /// Returns whether `program` is exactly one of the approved program keys.
    pub fn allows_program(&self, program: &str) -> bool {
        self.approved_programs
            .binary_search_by(|candidate| candidate.as_str().cmp(program))
            .is_ok()
    }

    pub(crate) const fn backend_id(&self) -> u64 {
        self.backend_id
    }

    pub(crate) const fn access_id(&self) -> u64 {
        self.access_id
    }
}

pub(crate) fn validate_identity(app_id: &str, instance_id: &str) -> Result<(), ProcessError> {
    validate_app_id(app_id)
        .map_err(|error| ProcessError::new(ProcessErrorCode::InvalidIdentity, error.to_string()))?;
    validate_instance_id(instance_id)
        .map_err(|error| ProcessError::new(ProcessErrorCode::InvalidIdentity, error.to_string()))
}
