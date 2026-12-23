//! Bounded search collections, document identifiers, documents and queries.

use std::fmt;

use crate::authority::validate_identifier;

use super::error::{SearchError, SearchErrorCode};

const MAX_COLLECTION_BYTES: usize = 64;
const MAX_DOCUMENT_ID_BYTES: usize = 128;

/// One validated bounded search collection identifier.
///
/// The id is a dot-separated lowercase ASCII identifier of 1 to 64 bytes,
/// where each segment starts and ends with a letter or digit and may contain
/// `_` or `-`. Collection identifiers name isolated host index namespaces and
/// are never filesystem paths.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SearchCollection(String);

impl SearchCollection {
    /// Maximum UTF-8 byte length of one collection id.
    pub const MAX_BYTES: usize = MAX_COLLECTION_BYTES;

    /// Creates a validated search collection id.
    ///
    /// # Errors
    ///
    /// Returns [`SearchErrorCode::InvalidIdentifier`] when the id is empty,
    /// too long or does not follow the bounded identifier grammar.
    pub fn new(value: impl Into<String>) -> Result<Self, SearchError> {
        let value = value.into();
        validate_identifier("search collection id", &value, Self::MAX_BYTES).map_err(|error| {
            SearchError::new(SearchErrorCode::InvalidIdentifier, error.to_string())
        })?;
        Ok(Self(value))
    }

    /// Returns the validated collection id.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SearchCollection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One validated bounded search document identifier.
///
/// The id is a dot-separated lowercase ASCII identifier of 1 to 128 bytes,
/// where each segment starts and ends with a letter or digit and may contain
/// `_` or `-`. Document identifiers are unique within one collection and are
/// never filesystem paths.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SearchDocumentId(String);

impl SearchDocumentId {
    /// Maximum UTF-8 byte length of one document id.
    pub const MAX_BYTES: usize = MAX_DOCUMENT_ID_BYTES;

    /// Creates a validated search document id.
    ///
    /// # Errors
    ///
    /// Returns [`SearchErrorCode::InvalidIdentifier`] when the id is empty,
    /// too long or does not follow the bounded identifier grammar.
    pub fn new(value: impl Into<String>) -> Result<Self, SearchError> {
        let value = value.into();
        validate_identifier("search document id", &value, Self::MAX_BYTES).map_err(|error| {
            SearchError::new(SearchErrorCode::InvalidIdentifier, error.to_string())
        })?;
        Ok(Self(value))
    }

    /// Returns the validated document id.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SearchDocumentId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One bounded host-local search document in one exact collection.
///
/// The document carries a validated collection and id plus bounded `title`
/// and `body` text. Title and body must be non-empty and free of disallowed
/// control characters; the adapter enforces the configured byte bounds when
/// indexing. The title is indexed with purr-kit BM25's name weight (three
/// times the body description weight). No document carries a filesystem path,
/// remote location or host capability object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchDocument {
    collection: SearchCollection,
    id: SearchDocumentId,
    title: String,
    body: String,
}

impl SearchDocument {
    /// Creates a structurally validated search document.
    ///
    /// Structural validation rejects an empty or whitespace-only title or
    /// body, control characters in the title, and disallowed control
    /// characters in the body (tab, line feed and carriage return are
    /// allowed). Configured byte bounds are enforced when the document is
    /// indexed.
    ///
    /// # Errors
    ///
    /// Returns [`SearchErrorCode::InvalidDocument`] when the title or body
    /// violates the structural rules.
    pub fn new(
        collection: SearchCollection,
        id: SearchDocumentId,
        title: impl Into<String>,
        body: impl Into<String>,
    ) -> Result<Self, SearchError> {
        let title = title.into();
        let body = body.into();
        if title.trim().is_empty() {
            return Err(invalid_document(
                "a search document needs a non-empty title",
            ));
        }
        if title.chars().any(char::is_control) {
            return Err(invalid_document(
                "a search document title must not contain control characters",
            ));
        }
        if body.trim().is_empty() {
            return Err(invalid_document("a search document needs a non-empty body"));
        }
        if body
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\t' | '\n' | '\r'))
        {
            return Err(invalid_document(
                "a search document body must not contain disallowed control characters",
            ));
        }
        Ok(Self {
            collection,
            id,
            title,
            body,
        })
    }

    /// Returns the exact collection this document belongs to.
    pub fn collection(&self) -> &SearchCollection {
        &self.collection
    }

    /// Returns the document id.
    pub fn id(&self) -> &SearchDocumentId {
        &self.id
    }

    /// Returns the document title.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Returns the document body.
    pub fn body(&self) -> &str {
        &self.body
    }
}

/// One bounded search or listing request over one authorized collection.
///
/// An empty or whitespace-only text lists the authorized collection in
/// document id order with no score. A non-empty text ranks matching documents
/// with purr-kit's BM25 index: the title carries three times the body weight,
/// exact terms outrank prefixes, CJK characters plus adjacent pairs are
/// indexed, and equal scores keep document id order because the collection is
/// indexed in sorted id order. Query terms are whitespace-separated tokens.
///
/// `limit` of `None` means the adapter's bounded `max_hit_limit`; an explicit
/// limit larger than that bound is rejected. `limit` of `Some(0)` returns no
/// hits. `offset` skips into the deterministic listed or ranked order up to
/// the configured `max_offset`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchRequest {
    collection: SearchCollection,
    text: String,
    limit: Option<usize>,
    offset: usize,
}

impl SearchRequest {
    /// Creates a request for one collection with no explicit limit or offset.
    pub fn new(collection: SearchCollection, text: impl Into<String>) -> Self {
        Self {
            collection,
            text: text.into(),
            limit: None,
            offset: 0,
        }
    }

    /// Creates a request that lists the authorized collection in id order.
    pub fn all(collection: SearchCollection) -> Self {
        Self::new(collection, "")
    }

    /// Selects at most `limit` hits for this request.
    #[must_use]
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Skips `offset` listed or ranked hits before applying the limit.
    #[must_use]
    pub fn offset(mut self, offset: usize) -> Self {
        self.offset = offset;
        self
    }

    /// Returns the exact target collection.
    pub fn collection(&self) -> &SearchCollection {
        &self.collection
    }

    /// Returns the query text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Returns the explicitly selected hit limit, when one was set.
    pub const fn limit_value(&self) -> Option<usize> {
        self.limit
    }

    /// Returns the number of hits to skip.
    pub const fn offset_value(&self) -> usize {
        self.offset
    }
}

/// One search hit: the matching document and its optional ranking score.
///
/// A blank-query listing has no score (`None`). A ranked text query carries
/// the positive BM25 score returned by purr-kit (`Some(score)`), so absence of
/// a score is distinct from a zero score.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    document: SearchDocument,
    score: Option<f64>,
}

impl SearchHit {
    pub(crate) fn new(document: SearchDocument, score: Option<f64>) -> Self {
        Self { document, score }
    }

    /// Returns the matching document.
    pub fn document(&self) -> &SearchDocument {
        &self.document
    }

    /// Returns the ranking score, or `None` for a blank-query listing.
    pub const fn score(&self) -> Option<f64> {
        self.score
    }

    /// Consumes the hit into its document.
    pub fn into_document(self) -> SearchDocument {
        self.document
    }
}

fn invalid_document(message: impl Into<String>) -> SearchError {
    SearchError::new(SearchErrorCode::InvalidDocument, message)
}
