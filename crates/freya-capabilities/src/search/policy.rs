//! Host-configured search collection allowlist and policy.

use super::document::SearchCollection;
use super::error::{SearchError, SearchErrorCode};
use super::limits::SearchLimits;

const MAX_COLLECTIONS: usize = 32;

/// Host-owned search policy: bounded limits and an exact collection
/// allowlist.
///
/// A policy starts with no allowed collections and must have at least one
/// collection before a [`SearchAdapter`](super::SearchAdapter) accepts it.
/// Issuance and every operation require an exact approved collection match;
/// there is no wildcard or prefix matching. The allowlist is host-owned and
/// never accepted from Lua or a document.
#[derive(Clone, Debug)]
pub struct SearchPolicy {
    limits: SearchLimits,
    collections: Vec<SearchCollection>,
}

impl SearchPolicy {
    /// Creates an empty search policy with validated limits.
    ///
    /// # Errors
    ///
    /// Returns [`SearchErrorCode::InvalidConfig`] when the limits are unusable.
    pub fn new(limits: SearchLimits) -> Result<Self, SearchError> {
        limits.validate()?;
        Ok(Self {
            limits,
            collections: Vec::new(),
        })
    }

    /// Adds one exact allowed collection in stable sorted order.
    ///
    /// # Errors
    ///
    /// Returns [`SearchErrorCode::InvalidConfig`] for a duplicate collection
    /// or when the policy would exceed the maximum collection count.
    pub fn with_collection(mut self, collection: SearchCollection) -> Result<Self, SearchError> {
        match self.collections.binary_search(&collection) {
            Ok(_) => Err(SearchError::new(
                SearchErrorCode::InvalidConfig,
                format!("search collection `{collection}` is already configured"),
            )),
            Err(index) => {
                if self.collections.len() >= MAX_COLLECTIONS {
                    return Err(SearchError::new(
                        SearchErrorCode::InvalidConfig,
                        format!("a search policy may allow at most {MAX_COLLECTIONS} collections"),
                    ));
                }
                self.collections.insert(index, collection);
                Ok(self)
            }
        }
    }

    /// Returns the configured search limits.
    pub const fn limits(&self) -> &SearchLimits {
        &self.limits
    }

    /// Returns the allowed collections in stable sorted order.
    pub fn collections(&self) -> &[SearchCollection] {
        &self.collections
    }

    /// Returns whether `collection` is exactly one of the allowed collections.
    pub fn allows_collection(&self, collection: &SearchCollection) -> bool {
        self.collections.binary_search(collection).is_ok()
    }

    pub(crate) fn validate_complete(&self) -> Result<(), SearchError> {
        if self.collections.is_empty() {
            return Err(SearchError::new(
                SearchErrorCode::InvalidConfig,
                "a search policy requires at least one allowed collection",
            ));
        }
        Ok(())
    }
}
