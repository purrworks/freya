//! Bounded skill catalog entries and search or list queries.

use std::collections::BTreeMap;

/// One bounded skill catalog entry.
///
/// The entry carries only validated Agent Skills metadata: its name, one-line
/// description, optional license and compatibility strings and bounded scalar
/// metadata. It never carries a raw host root path, skill directory path or
/// filesystem handle; bodies and resources are read separately through the
/// issuing [`SkillBackend`](super::SkillBackend) with the same host-issued
/// authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillEntry {
    name: String,
    description: String,
    license: Option<String>,
    compatibility: Option<String>,
    metadata: BTreeMap<String, String>,
}

impl SkillEntry {
    pub(crate) fn new(
        name: String,
        description: String,
        license: Option<String>,
        compatibility: Option<String>,
        metadata: BTreeMap<String, String>,
    ) -> Self {
        Self {
            name,
            description,
            license,
            compatibility,
            metadata,
        }
    }

    /// Returns the validated Agent Skills name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the bounded skill description.
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Returns the optional license field.
    pub fn license(&self) -> Option<&str> {
        self.license.as_deref()
    }

    /// Returns the optional compatibility field.
    pub fn compatibility(&self) -> Option<&str> {
        self.compatibility.as_deref()
    }

    /// Returns the bounded scalar metadata entries.
    pub fn metadata(&self) -> &BTreeMap<String, String> {
        &self.metadata
    }

    /// Returns one metadata value by key, when present.
    pub fn metadata_value(&self, key: &str) -> Option<&str> {
        self.metadata.get(key).map(String::as_str)
    }
}

/// One bounded search or listing request over the authorized skill catalog.
///
/// An empty or whitespace-only text lists the authorized catalog in skill name
/// order. A non-empty text ranks matching skills with purr-kit's BM25 index
/// over the name (weighted three times) and description, with exact terms
/// outranking prefixes and CJK characters plus adjacent pairs indexed. Equal
/// scores keep catalogue order, which is skill name order.
///
/// `limit` of `None` means the adapter's bounded default page size
/// ([`SkillLimits::max_search_entries`](super::SkillLimits::max_search_entries));
/// an explicit limit larger than that bound is rejected fail-closed. `limit`
/// of `Some(0)` returns no entries. `offset` skips into the deterministic
/// listed or ranked order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillQuery {
    text: String,
    limit: Option<usize>,
    offset: usize,
}

impl SkillQuery {
    /// Creates a query with no explicit limit or offset.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            limit: None,
            offset: 0,
        }
    }

    /// Creates a query that lists the authorized catalog in name order.
    pub fn all() -> Self {
        Self::new("")
    }

    /// Selects at most `limit` entries for this query.
    #[must_use]
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Skips `offset` listed or ranked entries before applying the limit.
    #[must_use]
    pub fn offset(mut self, offset: usize) -> Self {
        self.offset = offset;
        self
    }

    /// Returns the query text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Returns the explicitly selected limit, when one was set.
    pub const fn limit_value(&self) -> Option<usize> {
        self.limit
    }

    /// Returns the number of entries to skip.
    pub const fn offset_value(&self) -> usize {
        self.offset
    }
}
