//! Bounded document, query and page limits for the search adapter.

use super::error::{SearchError, SearchErrorCode};

const DEFAULT_MAX_DOCUMENTS_PER_COLLECTION: usize = 512;
const DEFAULT_MAX_TITLE_BYTES: usize = 512;
const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024;
const DEFAULT_MAX_QUERY_BYTES: usize = 512;
const DEFAULT_MAX_QUERY_TERMS: usize = 16;
const DEFAULT_MAX_HIT_LIMIT: usize = 64;
const DEFAULT_MAX_OFFSET: usize = 4096;

/// Document, field, query and page bounds enforced by one search adapter.
///
/// Every bound is explicit and non-zero. A search without an explicit hit
/// limit uses `max_hit_limit`; a larger limit, an offset beyond `max_offset`,
/// a query beyond `max_query_bytes` or a query with more than
/// `max_query_terms` whitespace-separated terms is rejected fail-closed
/// instead of being silently clamped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchLimits {
    max_documents_per_collection: usize,
    max_title_bytes: usize,
    max_body_bytes: usize,
    max_query_bytes: usize,
    max_query_terms: usize,
    max_hit_limit: usize,
    max_offset: usize,
}

impl SearchLimits {
    /// Default maximum number of indexed documents in one collection.
    pub const DEFAULT_MAX_DOCUMENTS_PER_COLLECTION: usize = DEFAULT_MAX_DOCUMENTS_PER_COLLECTION;

    /// Default maximum UTF-8 byte length of one document title.
    pub const DEFAULT_MAX_TITLE_BYTES: usize = DEFAULT_MAX_TITLE_BYTES;

    /// Default maximum UTF-8 byte length of one document body.
    pub const DEFAULT_MAX_BODY_BYTES: usize = DEFAULT_MAX_BODY_BYTES;

    /// Default maximum UTF-8 byte length of one query.
    pub const DEFAULT_MAX_QUERY_BYTES: usize = DEFAULT_MAX_QUERY_BYTES;

    /// Default maximum number of whitespace-separated terms in one query.
    pub const DEFAULT_MAX_QUERY_TERMS: usize = DEFAULT_MAX_QUERY_TERMS;

    /// Default maximum number of hits returned by one search.
    pub const DEFAULT_MAX_HIT_LIMIT: usize = DEFAULT_MAX_HIT_LIMIT;

    /// Default maximum ranked offset in one search.
    pub const DEFAULT_MAX_OFFSET: usize = DEFAULT_MAX_OFFSET;

    /// Creates validated search limits.
    ///
    /// # Errors
    ///
    /// Returns [`SearchErrorCode::InvalidConfig`] when any bound is zero or
    /// the title and body bounds overflow the address space.
    pub fn new(
        max_documents_per_collection: usize,
        max_title_bytes: usize,
        max_body_bytes: usize,
        max_query_bytes: usize,
        max_query_terms: usize,
        max_hit_limit: usize,
        max_offset: usize,
    ) -> Result<Self, SearchError> {
        let limits = Self {
            max_documents_per_collection,
            max_title_bytes,
            max_body_bytes,
            max_query_bytes,
            max_query_terms,
            max_hit_limit,
            max_offset,
        };
        limits.validate()?;
        Ok(limits)
    }

    /// Validates that every configured bound can be enforced.
    ///
    /// # Errors
    ///
    /// Returns [`SearchErrorCode::InvalidConfig`] when any bound is zero or
    /// the title and body bounds overflow the address space.
    pub fn validate(&self) -> Result<(), SearchError> {
        if self.max_documents_per_collection == 0
            || self.max_title_bytes == 0
            || self.max_body_bytes == 0
            || self.max_query_bytes == 0
            || self.max_query_terms == 0
            || self.max_hit_limit == 0
            || self.max_offset == 0
        {
            return Err(SearchError::new(
                SearchErrorCode::InvalidConfig,
                "search document, title, body, query, term, hit and offset limits must all be greater than zero",
            ));
        }
        if self
            .max_title_bytes
            .checked_add(self.max_body_bytes)
            .is_none()
        {
            return Err(SearchError::new(
                SearchErrorCode::InvalidConfig,
                "the configured search document bounds overflow the address space",
            ));
        }
        Ok(())
    }

    /// Returns the maximum number of documents in one collection.
    pub const fn max_documents_per_collection(&self) -> usize {
        self.max_documents_per_collection
    }

    /// Returns the maximum byte length of one document title.
    pub const fn max_title_bytes(&self) -> usize {
        self.max_title_bytes
    }

    /// Returns the maximum byte length of one document body.
    pub const fn max_body_bytes(&self) -> usize {
        self.max_body_bytes
    }

    /// Returns the maximum byte length of one query.
    pub const fn max_query_bytes(&self) -> usize {
        self.max_query_bytes
    }

    /// Returns the maximum number of whitespace-separated query terms.
    pub const fn max_query_terms(&self) -> usize {
        self.max_query_terms
    }

    /// Returns the maximum number of hits returned by one search.
    pub const fn max_hit_limit(&self) -> usize {
        self.max_hit_limit
    }

    /// Returns the maximum ranked offset in one search.
    pub const fn max_offset(&self) -> usize {
        self.max_offset
    }
}

impl Default for SearchLimits {
    fn default() -> Self {
        Self {
            max_documents_per_collection: DEFAULT_MAX_DOCUMENTS_PER_COLLECTION,
            max_title_bytes: DEFAULT_MAX_TITLE_BYTES,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            max_query_bytes: DEFAULT_MAX_QUERY_BYTES,
            max_query_terms: DEFAULT_MAX_QUERY_TERMS,
            max_hit_limit: DEFAULT_MAX_HIT_LIMIT,
            max_offset: DEFAULT_MAX_OFFSET,
        }
    }
}
