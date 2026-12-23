//! Host-issued, non-forgeable search collection authority tokens.
//!
//! A [`SearchAccess`] value binds one host-resolved app package identity, one
//! app instance identity and the exact approved [`SearchCollection`] set. Its
//! fields are private and code outside this crate cannot construct it: only a
//! [`SearchBackend`](super::SearchBackend) issues access through
//! [`SearchBackend::issue_access`](super::SearchBackend::issue_access), and
//! that host-only call must happen after host policy approves the collections
//! for the resolved subject. Lua packages never receive or name an access
//! token, collection list or document store, so no script can widen its
//! collections or reach another app's namespace. Cloning shares authority to
//! the same approved collections and revocation still invalidates every clone.

use crate::authority::{validate_app_id, validate_instance_id};

use super::document::SearchCollection;
use super::error::{SearchError, SearchErrorCode};

/// A host-issued authority for one exact subject and approved collections.
///
/// The token is plain identity data, not an OS handle or transport handle: it
/// carries the adapter identity, access id, app package id, app instance id
/// and exact approved collection ids issued by a host. Holding a token grants
/// nothing without the issuing [`SearchBackend`](super::SearchBackend), which
/// validates the adapter identity, the exact authority record and revocation
/// state on every operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchAccess {
    backend_id: u64,
    access_id: u64,
    app_id: String,
    instance_id: String,
    approved_collections: Vec<SearchCollection>,
}

impl SearchAccess {
    pub(crate) fn new(
        backend_id: u64,
        access_id: u64,
        app_id: String,
        instance_id: String,
        approved_collections: Vec<SearchCollection>,
    ) -> Self {
        Self {
            backend_id,
            access_id,
            app_id,
            instance_id,
            approved_collections,
        }
    }

    /// Returns the app package identity that owns this search authority.
    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// Returns the app instance identity bound to this access.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Returns the approved collections in stable sorted order.
    pub fn approved_collections(&self) -> &[SearchCollection] {
        &self.approved_collections
    }

    /// Returns whether `collection` is exactly one of the approved collections.
    pub fn allows_collection(&self, collection: &SearchCollection) -> bool {
        self.approved_collections.binary_search(collection).is_ok()
    }

    pub(crate) const fn backend_id(&self) -> u64 {
        self.backend_id
    }

    pub(crate) const fn access_id(&self) -> u64 {
        self.access_id
    }
}

pub(crate) fn validate_identity(app_id: &str, instance_id: &str) -> Result<(), SearchError> {
    validate_app_id(app_id).map_err(map_identity_error)?;
    validate_instance_id(instance_id).map_err(map_identity_error)
}

fn map_identity_error(error: impl ToString) -> SearchError {
    SearchError::new(SearchErrorCode::InvalidIdentity, error.to_string())
}
