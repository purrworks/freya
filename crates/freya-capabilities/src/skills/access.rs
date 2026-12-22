//! Host-issued, non-forgeable skill catalog authority tokens.
//!
//! A [`SkillAccess`] value binds one host-resolved app package identity, one
//! app instance identity and the exact approved host skill root ids. Its fields
//! are private and code outside this crate cannot construct it: only a
//! [`SkillBackend`](super::SkillBackend) issues access through
//! [`SkillBackend::issue_access`](super::SkillBackend::issue_access), and that
//! host-only call must happen after host policy approves the roots for the
//! resolved subject. Lua packages never receive or name an access token, root
//! id, host path or catalog entry path, so no script can widen its roots or
//! read another app's skills. Cloning shares authority to the same approved
//! roots and revocation still invalidates every clone.

use crate::authority::{validate_app_id, validate_instance_id};

use super::error::{SkillError, SkillErrorCode};

/// A host-issued authority for one exact subject and approved skill roots.
///
/// The token is plain identity data, not an OS handle: it carries the adapter
/// identity, access id, app package id, app instance id and the exact approved
/// root ids that were issued by a host. Holding a token grants nothing without
/// the issuing [`SkillBackend`](super::SkillBackend), which validates the
/// adapter identity, the exact authority record and revocation state on every
/// operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillAccess {
    backend_id: u64,
    access_id: u64,
    app_id: String,
    instance_id: String,
    approved_roots: Vec<String>,
}

impl SkillAccess {
    pub(crate) fn new(
        backend_id: u64,
        access_id: u64,
        app_id: String,
        instance_id: String,
        approved_roots: Vec<String>,
    ) -> Self {
        Self {
            backend_id,
            access_id,
            app_id,
            instance_id,
            approved_roots,
        }
    }

    /// Returns the app package identity that owns this skill authority.
    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// Returns the app instance identity bound to this access.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Returns the approved root ids in stable sorted order.
    ///
    /// Root ids are host policy labels, never filesystem paths.
    pub fn approved_roots(&self) -> &[String] {
        &self.approved_roots
    }

    /// Returns whether `root_id` is exactly one of the approved root ids.
    pub fn allows_root(&self, root_id: &str) -> bool {
        self.approved_roots
            .binary_search_by(|candidate| candidate.as_str().cmp(root_id))
            .is_ok()
    }

    pub(crate) const fn backend_id(&self) -> u64 {
        self.backend_id
    }

    pub(crate) const fn access_id(&self) -> u64 {
        self.access_id
    }
}

pub(crate) fn validate_identity(app_id: &str, instance_id: &str) -> Result<(), SkillError> {
    validate_app_id(app_id).map_err(map_identity_error)?;
    validate_instance_id(instance_id).map_err(map_identity_error)
}

fn map_identity_error(error: impl ToString) -> SkillError {
    SkillError::new(SkillErrorCode::InvalidIdentity, error.to_string())
}
