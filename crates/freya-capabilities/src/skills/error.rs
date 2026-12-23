//! Stable structured errors returned by the local skill catalog adapter.

use std::fmt;

/// Stable classification of a local skill catalog adapter failure.
///
/// Every variant has an uppercase `SKILL_*` spelling that stays stable for
/// host composition, diagnostics and future runtime error mapping. The adapter
/// never collapses authority, path, parsing or limit failures into an
/// unclassified string or an empty result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillErrorCode {
    /// The configured skill limits or policy are unusable or cannot be
    /// enforced.
    InvalidConfig,
    /// An app package identity or app instance identity is not a valid
    /// namespace identity.
    InvalidIdentity,
    /// A host-configured skill root id or path is malformed, missing, not a
    /// directory or cannot be resolved.
    InvalidRoot,
    /// A skill request, query, resource path or issuance argument is malformed
    /// or out of bounds.
    InvalidRequest,
    /// The access authority was not issued by this adapter, belongs to another
    /// adapter or names a different subject or approved root set.
    AccessDenied,
    /// The access authority was revoked or its app instance stopped.
    Revoked,
    /// The requested root id is not present in the host-configured skill
    /// policy.
    RootDenied,
    /// The skill name is not a valid Agent Skills name or disagrees with the
    /// skill directory name.
    InvalidName,
    /// The skill description is missing, empty, too long or contains
    /// disallowed control characters.
    InvalidDescription,
    /// The bounded closed frontmatter is malformed, has an unknown or
    /// duplicate field, or is missing a required field.
    InvalidFrontmatter,
    /// The optional metadata block is malformed, duplicated, nested or outside
    /// its scalar bounds.
    InvalidMetadata,
    /// A folder entry, skill file or resource is not valid bounded UTF-8
    /// skill data.
    InvalidData,
    /// A skill path would escape its confined root or skill directory through
    /// traversal, an absolute path or a symbolic link.
    PathEscape,
    /// The requested skill, `SKILL.md` entry point or resource is missing.
    NotFound,
    /// A skill file, frontmatter block, body, resource or metadata entry
    /// exceeds a configured bound.
    LimitExceeded,
    /// A skill query exceeds the configured query byte or search entry bound.
    QueryTooLarge,
    /// A skill query contains disallowed control characters.
    InvalidQuery,
    /// The operation was cancelled through the host cancellation token.
    Cancelled,
    /// The backing filesystem could not be inspected or read, or the adapter
    /// could not allocate an authority identity.
    Unavailable,
}

impl SkillErrorCode {
    /// Returns the stable uppercase spelling used in diagnostics and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidConfig => "SKILL_INVALID_CONFIG",
            Self::InvalidIdentity => "SKILL_INVALID_IDENTITY",
            Self::InvalidRoot => "SKILL_INVALID_ROOT",
            Self::InvalidRequest => "SKILL_INVALID_REQUEST",
            Self::AccessDenied => "SKILL_ACCESS_DENIED",
            Self::Revoked => "SKILL_REVOKED",
            Self::RootDenied => "SKILL_ROOT_DENIED",
            Self::InvalidName => "SKILL_INVALID_NAME",
            Self::InvalidDescription => "SKILL_INVALID_DESCRIPTION",
            Self::InvalidFrontmatter => "SKILL_INVALID_FRONTMATTER",
            Self::InvalidMetadata => "SKILL_INVALID_METADATA",
            Self::InvalidData => "SKILL_INVALID_DATA",
            Self::PathEscape => "SKILL_PATH_ESCAPE",
            Self::NotFound => "SKILL_NOT_FOUND",
            Self::LimitExceeded => "SKILL_LIMIT_EXCEEDED",
            Self::QueryTooLarge => "SKILL_QUERY_TOO_LARGE",
            Self::InvalidQuery => "SKILL_INVALID_QUERY",
            Self::Cancelled => "SKILL_CANCELLED",
            Self::Unavailable => "SKILL_UNAVAILABLE",
        }
    }
}

impl fmt::Display for SkillErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One structured local skill catalog adapter failure.
///
/// A message names the failed rule or operation and never includes raw host
/// root paths, file bytes or metadata values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillError {
    code: SkillErrorCode,
    message: String,
}

impl SkillError {
    /// Creates an error with a stable code and a human-readable message.
    pub fn new(code: SkillErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Returns the stable failure classification.
    pub const fn code(&self) -> SkillErrorCode {
        self.code
    }

    /// Returns the human-readable failure message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SkillError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for SkillError {}
