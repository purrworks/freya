//! Replaceable backend boundary for host-issued host-local document search.
//!
//! [`SearchBackend`] is the search capability port. A backend issues
//! non-forgeable [`SearchAccess`] tokens only from host-controlled policy,
//! enforces exact collection isolation, bounded document and query limits,
//! deterministic ranking, cancellation observation and post-operation
//! revalidation, and returns structured [`SearchError`] failures. It never
//! scans host filesystems, opens a network connection, executes Lua, calls a
//! model provider or consults a frontend. A future network-backed search
//! driver may implement this async trait, but no transport or vendor
//! dependency is compiled in here.

use async_trait::async_trait;
use freya_kernel::Cancellation;

use super::access::SearchAccess;
use super::document::{
    SearchCollection, SearchDocument, SearchDocumentId, SearchHit, SearchRequest,
};
use super::error::SearchError;

/// Replaceable host-issued host-local search backend.
///
/// Capability policy belongs to the host: a future runtime wiring approves the
/// applicable host policy or grants and only then calls
/// [`SearchBackend::issue_access`] with the exact resolved app package
/// identity, app instance identity and approved collections. No Lua binding,
/// script-reachable token, collection list or transport is defined here.
/// Stopping an app instance permanently revokes every access for that instance.
#[async_trait]
pub trait SearchBackend: Send + Sync {
    /// Issues a host-issued, non-forgeable access for one exact subject and
    /// approved collection set.
    ///
    /// This is the host-authority issuance step; it must be called only after
    /// host policy approves the collections for the resolved app package and
    /// app instance. Issuance fails closed for an invalid identity, an empty
    /// or duplicate collection set, a collection outside the policy allowlist
    /// or a stopped instance.
    ///
    /// # Errors
    ///
    /// Returns [`SearchErrorCode::InvalidIdentity`](super::SearchErrorCode::InvalidIdentity),
    /// [`SearchErrorCode::InvalidRequest`](super::SearchErrorCode::InvalidRequest),
    /// [`SearchErrorCode::CollectionDenied`](super::SearchErrorCode::CollectionDenied),
    /// [`SearchErrorCode::Revoked`](super::SearchErrorCode::Revoked) or
    /// [`SearchErrorCode::Unavailable`](super::SearchErrorCode::Unavailable).
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        approved_collections: &[SearchCollection],
    ) -> Result<SearchAccess, SearchError>;

    /// Revokes one issued access token, such as on plugin unload or reload.
    ///
    /// Returns `true` when this backend held the access as active and it is
    /// now revoked, and `false` for an unknown, foreign, already revoked or
    /// mismatched token. Revocation is terminal for that token.
    fn revoke_access(&self, access: &SearchAccess) -> bool;

    /// Stops one app instance: permanently revokes every search access issued
    /// for that app and instance.
    ///
    /// Returns the number of active accesses newly revoked; repeated stops are
    /// idempotent. The stopped identity cannot receive a new access.
    ///
    /// # Errors
    ///
    /// Returns [`SearchErrorCode::InvalidIdentity`](super::SearchErrorCode::InvalidIdentity)
    /// for invalid identities.
    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, SearchError>;

    /// Indexes one bounded document into its exact authorized collection.
    ///
    /// The collection must be approved by the access authority; title and
    /// body byte bounds, duplicate ids and the per-collection document quota
    /// are enforced fail-closed. Cancellation is observed before and after the
    /// operation and authority is revalidated before success is returned.
    ///
    /// # Errors
    ///
    /// Returns access, revocation, collection, document size, duplicate,
    /// quota, cancellation or adapter failures with stable
    /// [`SearchErrorCode`](super::SearchErrorCode) values.
    async fn index_document(
        &self,
        access: &SearchAccess,
        document: SearchDocument,
        cancellation: Option<&Cancellation>,
    ) -> Result<(), SearchError>;

    /// Removes one document from its exact authorized collection.
    ///
    /// A missing document fails closed with
    /// [`SearchErrorCode::DocumentNotFound`](super::SearchErrorCode::DocumentNotFound);
    /// cancellation is observed before and after the operation and authority
    /// is revalidated before success is returned.
    ///
    /// # Errors
    ///
    /// Returns access, revocation, collection denial, document-not-found,
    /// cancellation or adapter failures with stable
    /// [`SearchErrorCode`](super::SearchErrorCode) values.
    async fn remove_document(
        &self,
        access: &SearchAccess,
        collection: &SearchCollection,
        id: &SearchDocumentId,
        cancellation: Option<&Cancellation>,
    ) -> Result<(), SearchError>;

    /// Searches or lists one exact authorized collection with bounded paging.
    ///
    /// Results are deterministic: a blank query lists documents in id order
    /// with no score, a non-empty query returns BM25-ranked matches with
    /// equal scores in id order, and offset/limit apply after ranking or
    /// listing. Cancellation and authority revocation are observed before and
    /// after the operation.
    ///
    /// # Errors
    ///
    /// Returns access, revocation, collection denial, query, limit,
    /// cancellation or adapter failures with stable
    /// [`SearchErrorCode`](super::SearchErrorCode) values.
    async fn search(
        &self,
        access: &SearchAccess,
        request: SearchRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<Vec<SearchHit>, SearchError>;
}
