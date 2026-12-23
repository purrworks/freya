//! Stable structured errors returned by the host-local search adapter.

use std::fmt;

/// Stable classification of a host-local search adapter failure.
///
/// Every variant has an uppercase `SEARCH_*` spelling that stays stable for
/// host composition, diagnostics and future runtime error mapping. The adapter
/// never collapses authority, collection, document, query or limit failures
/// into an unclassified string or an empty result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchErrorCode {
    /// The configured search limits or policy are unusable or cannot be
    /// enforced.
    InvalidConfig,
    /// An app package identity or app instance identity is not a valid
    /// namespace identity.
    InvalidIdentity,
    /// A collection id or document id is not a valid bounded identifier.
    InvalidIdentifier,
    /// A search request, issuance argument or operational argument is
    /// malformed or out of bounds.
    InvalidRequest,
    /// The access authority was not issued by this adapter, belongs to another
    /// adapter or names a different subject or approved collection set.
    AccessDenied,
    /// The access authority was revoked or its app instance stopped.
    Revoked,
    /// The requested collection is not in the host-configured policy or the
    /// access authority's approved collection scope.
    CollectionDenied,
    /// A search document is structurally invalid, empty or contains
    /// disallowed control characters.
    InvalidDocument,
    /// A search document field exceeds a configured byte bound.
    DocumentTooLarge,
    /// A document with the same id already exists in the target collection.
    DuplicateDocument,
    /// The requested document does not exist in the authorized collection.
    DocumentNotFound,
    /// Indexing a document would exceed the configured collection document
    /// quota.
    QuotaExceeded,
    /// A search query is malformed or contains disallowed control characters.
    InvalidQuery,
    /// A search query exceeds the configured byte, term, hit limit or offset
    /// bound.
    QueryTooLarge,
    /// The operation was cancelled through the host cancellation token.
    Cancelled,
    /// The adapter could not allocate an authority identity or otherwise
    /// perform the operation.
    Unavailable,
}

impl SearchErrorCode {
    /// Returns the stable uppercase spelling used in diagnostics and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidConfig => "SEARCH_INVALID_CONFIG",
            Self::InvalidIdentity => "SEARCH_INVALID_IDENTITY",
            Self::InvalidIdentifier => "SEARCH_INVALID_IDENTIFIER",
            Self::InvalidRequest => "SEARCH_INVALID_REQUEST",
            Self::AccessDenied => "SEARCH_ACCESS_DENIED",
            Self::Revoked => "SEARCH_REVOKED",
            Self::CollectionDenied => "SEARCH_COLLECTION_DENIED",
            Self::InvalidDocument => "SEARCH_INVALID_DOCUMENT",
            Self::DocumentTooLarge => "SEARCH_DOCUMENT_TOO_LARGE",
            Self::DuplicateDocument => "SEARCH_DUPLICATE_DOCUMENT",
            Self::DocumentNotFound => "SEARCH_DOCUMENT_NOT_FOUND",
            Self::QuotaExceeded => "SEARCH_QUOTA_EXCEEDED",
            Self::InvalidQuery => "SEARCH_INVALID_QUERY",
            Self::QueryTooLarge => "SEARCH_QUERY_TOO_LARGE",
            Self::Cancelled => "SEARCH_CANCELLED",
            Self::Unavailable => "SEARCH_UNAVAILABLE",
        }
    }
}

impl fmt::Display for SearchErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One structured host-local search adapter failure.
///
/// A message names the failed rule or operation and never includes document
/// body bytes or query text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchError {
    code: SearchErrorCode,
    message: String,
}

impl SearchError {
    /// Creates an error with a stable code and a human-readable message.
    pub fn new(code: SearchErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Returns the stable failure classification.
    pub const fn code(&self) -> SearchErrorCode {
        self.code
    }

    /// Returns the human-readable failure message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SearchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for SearchError {}
