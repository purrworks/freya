//! Bounded discovery, file, search and metadata limits for the skill catalog.

use super::error::{SkillError, SkillErrorCode};

const DEFAULT_MAX_SKILLS: usize = 256;
const DEFAULT_MAX_SKILL_FILE_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_FRONTMATTER_BYTES: usize = 16 * 1024;
const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_RESOURCE_BYTES: usize = 1024 * 1024;
const DEFAULT_MAX_SEARCH_ENTRIES: usize = 64;
const DEFAULT_MAX_QUERY_BYTES: usize = 256;

/// Capacity, file, query and page bounds enforced by one skill adapter.
///
/// Every bound is explicit and non-zero. Frontmatter and body bounds must not
/// exceed the whole-file bound so every configured limit is enforceable at
/// discovery and read time. A search without an explicit limit uses
/// `max_search_entries`; an explicit limit larger than it is rejected instead
/// of being silently clamped. Optional metadata entries are additionally
/// bounded by a fixed maximum of 32 entries per skill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkillLimits {
    max_skills: usize,
    max_skill_file_bytes: usize,
    max_frontmatter_bytes: usize,
    max_body_bytes: usize,
    max_resource_bytes: usize,
    max_search_entries: usize,
    max_query_bytes: usize,
}

impl SkillLimits {
    /// Default maximum number of skill directories discovered across all
    /// configured roots.
    pub const DEFAULT_MAX_SKILLS: usize = DEFAULT_MAX_SKILLS;

    /// Default maximum byte length of one `SKILL.md` file.
    pub const DEFAULT_MAX_SKILL_FILE_BYTES: usize = DEFAULT_MAX_SKILL_FILE_BYTES;

    /// Default maximum byte length of one frontmatter block.
    pub const DEFAULT_MAX_FRONTMATTER_BYTES: usize = DEFAULT_MAX_FRONTMATTER_BYTES;

    /// Default maximum byte length of one skill body.
    pub const DEFAULT_MAX_BODY_BYTES: usize = DEFAULT_MAX_BODY_BYTES;

    /// Default maximum byte length of one skill resource read.
    pub const DEFAULT_MAX_RESOURCE_BYTES: usize = DEFAULT_MAX_RESOURCE_BYTES;

    /// Default maximum number of entries returned by one search or list call.
    pub const DEFAULT_MAX_SEARCH_ENTRIES: usize = DEFAULT_MAX_SEARCH_ENTRIES;

    /// Default maximum UTF-8 byte length of one search query.
    pub const DEFAULT_MAX_QUERY_BYTES: usize = DEFAULT_MAX_QUERY_BYTES;

    /// Creates validated skill catalog limits.
    ///
    /// # Errors
    ///
    /// Returns [`SkillErrorCode::InvalidConfig`] when any bound is zero,
    /// frontmatter or body bounds exceed the whole-file bound, or the
    /// frontmatter and metadata bounds overflow the address space.
    pub fn new(
        max_skills: usize,
        max_skill_file_bytes: usize,
        max_frontmatter_bytes: usize,
        max_body_bytes: usize,
        max_resource_bytes: usize,
        max_search_entries: usize,
        max_query_bytes: usize,
    ) -> Result<Self, SkillError> {
        let limits = Self {
            max_skills,
            max_skill_file_bytes,
            max_frontmatter_bytes,
            max_body_bytes,
            max_resource_bytes,
            max_search_entries,
            max_query_bytes,
        };
        limits.validate()?;
        Ok(limits)
    }

    /// Validates that every configured bound can be enforced.
    ///
    /// # Errors
    ///
    /// Returns [`SkillErrorCode::InvalidConfig`] when any bound is zero,
    /// frontmatter or body bounds exceed the whole-file bound, or the
    /// frontmatter and metadata bounds overflow the address space.
    pub fn validate(&self) -> Result<(), SkillError> {
        if self.max_skills == 0
            || self.max_skill_file_bytes == 0
            || self.max_frontmatter_bytes == 0
            || self.max_body_bytes == 0
            || self.max_resource_bytes == 0
            || self.max_search_entries == 0
            || self.max_query_bytes == 0
        {
            return Err(SkillError::new(
                SkillErrorCode::InvalidConfig,
                "skill capacity, file, frontmatter, body, resource, search and query limits must all be greater than zero",
            ));
        }
        if self.max_frontmatter_bytes > self.max_skill_file_bytes {
            return Err(SkillError::new(
                SkillErrorCode::InvalidConfig,
                "the skill frontmatter limit must not exceed the whole-file limit",
            ));
        }
        if self.max_body_bytes > self.max_skill_file_bytes {
            return Err(SkillError::new(
                SkillErrorCode::InvalidConfig,
                "the skill body limit must not exceed the whole-file limit",
            ));
        }
        if self
            .max_frontmatter_bytes
            .checked_add(self.max_skill_file_bytes)
            .is_none()
        {
            return Err(SkillError::new(
                SkillErrorCode::InvalidConfig,
                "the configured skill bounds overflow the address space",
            ));
        }
        Ok(())
    }

    /// Returns the maximum number of skill directories discovered across all
    /// roots.
    pub const fn max_skills(&self) -> usize {
        self.max_skills
    }

    /// Returns the maximum byte length of one `SKILL.md` file.
    pub const fn max_skill_file_bytes(&self) -> usize {
        self.max_skill_file_bytes
    }

    /// Returns the maximum byte length of one frontmatter block.
    pub const fn max_frontmatter_bytes(&self) -> usize {
        self.max_frontmatter_bytes
    }

    /// Returns the maximum byte length of one skill body.
    pub const fn max_body_bytes(&self) -> usize {
        self.max_body_bytes
    }

    /// Returns the maximum byte length of one skill resource read.
    pub const fn max_resource_bytes(&self) -> usize {
        self.max_resource_bytes
    }

    /// Returns the maximum number of entries returned by one search or list
    /// call.
    pub const fn max_search_entries(&self) -> usize {
        self.max_search_entries
    }

    /// Returns the maximum UTF-8 byte length of one search query.
    pub const fn max_query_bytes(&self) -> usize {
        self.max_query_bytes
    }
}

impl Default for SkillLimits {
    fn default() -> Self {
        Self {
            max_skills: DEFAULT_MAX_SKILLS,
            max_skill_file_bytes: DEFAULT_MAX_SKILL_FILE_BYTES,
            max_frontmatter_bytes: DEFAULT_MAX_FRONTMATTER_BYTES,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            max_resource_bytes: DEFAULT_MAX_RESOURCE_BYTES,
            max_search_entries: DEFAULT_MAX_SEARCH_ENTRIES,
            max_query_bytes: DEFAULT_MAX_QUERY_BYTES,
        }
    }
}
