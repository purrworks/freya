//! Host-configured skill roots and closed ordered policy.

use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use super::error::{SkillError, SkillErrorCode};
use super::limits::SkillLimits;

const MAX_ROOT_ID_BYTES: usize = 64;
const MAX_ROOT_PATH_BYTES: usize = 4096;
const MAX_ROOTS: usize = 16;

/// One host-configured, canonicalized skill root directory.
///
/// A root has a bounded lowercase ASCII id used in host policy and access
/// approval, and an absolute canonical directory path. The path is intentionally
/// not exposed by this type or by [`SkillEntry`](super::SkillEntry) /
/// [`SkillAccess`](super::SkillAccess): host composition owns the path, while
/// callers receive only bounded entry data and opaque authority. A root path
/// with `.` or `..` components or a symbolic link at the final component is
/// rejected, and the canonical directory must exist.
#[derive(Clone)]
pub struct SkillRoot {
    id: String,
    path: PathBuf,
}

impl SkillRoot {
    /// Creates a validated host skill root.
    ///
    /// The path must be absolute, UTF-8, control-free, at most 4096 bytes, and
    /// free of `.` or `..` components. The final path component must be a real
    /// directory rather than a symbolic link, and the path must exist.
    ///
    /// # Errors
    ///
    /// Returns [`SkillErrorCode::InvalidRoot`] for an invalid root id, an
    /// empty, relative, oversized, non-UTF-8 or control-containing path, a
    /// missing path or a non-directory, and
    /// [`SkillErrorCode::PathEscape`] for traversal components, a root-only
    /// path or a symbolic link root.
    pub fn new(id: impl Into<String>, path: impl Into<PathBuf>) -> Result<Self, SkillError> {
        let id = id.into();
        validate_root_id(&id)?;
        let requested = path.into();
        let canonical = canonicalize_root(&requested)?;
        Ok(Self {
            id,
            path: canonical,
        })
    }

    /// Returns the bounded host-configured root id.
    pub fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl fmt::Debug for SkillRoot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SkillRoot")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Host-owned ordered skill roots and bounded limits.
///
/// Roots are evaluated in the order they were added. All configured roots are
/// validated and discovered fail-closed, while a skill name offered by more
/// than one root resolves to the first root in policy order for an access that
/// approves those roots. A policy must contain at least one root before a
/// [`SkillAdapter`](super::SkillAdapter) accepts it.
#[derive(Clone, Debug)]
pub struct SkillPolicy {
    limits: SkillLimits,
    roots: Vec<SkillRoot>,
}

impl SkillPolicy {
    /// Creates an empty skill policy with validated limits.
    ///
    /// At least one root must be added before an adapter accepts the policy.
    ///
    /// # Errors
    ///
    /// Returns [`SkillErrorCode::InvalidConfig`] when the limits are unusable.
    pub fn new(limits: SkillLimits) -> Result<Self, SkillError> {
        limits.validate()?;
        Ok(Self {
            limits,
            roots: Vec::new(),
        })
    }

    /// Adds one host skill root in precedence order.
    ///
    /// # Errors
    ///
    /// Returns [`SkillErrorCode::InvalidConfig`] when a root with the same id
    /// is already configured or the policy would exceed the maximum root
    /// count.
    pub fn with_root(mut self, root: SkillRoot) -> Result<Self, SkillError> {
        if self.roots.iter().any(|existing| existing.id == root.id) {
            return Err(SkillError::new(
                SkillErrorCode::InvalidConfig,
                format!("skill root id `{}` is already configured", root.id),
            ));
        }
        if self.roots.len() >= MAX_ROOTS {
            return Err(SkillError::new(
                SkillErrorCode::InvalidConfig,
                format!("a skill policy may configure at most {MAX_ROOTS} roots"),
            ));
        }
        self.roots.push(root);
        Ok(self)
    }

    /// Returns the configured skill limits.
    pub const fn limits(&self) -> &SkillLimits {
        &self.limits
    }

    /// Returns the configured root ids in precedence order.
    pub fn root_ids(&self) -> Vec<&str> {
        self.roots.iter().map(|root| root.id.as_str()).collect()
    }

    /// Returns whether `root_id` is configured in this policy.
    pub fn allows_root(&self, root_id: &str) -> bool {
        self.roots.iter().any(|root| root.id == root_id)
    }

    pub(crate) fn roots(&self) -> &[SkillRoot] {
        &self.roots
    }

    pub(crate) fn validate_complete(&self) -> Result<(), SkillError> {
        if self.roots.is_empty() {
            return Err(SkillError::new(
                SkillErrorCode::InvalidConfig,
                "a skill policy requires at least one host-configured root",
            ));
        }
        Ok(())
    }
}

fn validate_root_id(id: &str) -> Result<(), SkillError> {
    if id.is_empty() || id.len() > MAX_ROOT_ID_BYTES {
        return Err(SkillError::new(
            SkillErrorCode::InvalidRoot,
            format!("a skill root id must be 1 to {MAX_ROOT_ID_BYTES} UTF-8 bytes"),
        ));
    }
    let bytes = id.as_bytes();
    let valid_edges = bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit();
    let valid_last =
        bytes[bytes.len() - 1].is_ascii_lowercase() || bytes[bytes.len() - 1].is_ascii_digit();
    let valid_body = bytes.iter().all(|&byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
    });
    if !(valid_edges && valid_last && valid_body) {
        return Err(SkillError::new(
            SkillErrorCode::InvalidRoot,
            "a skill root id must be lowercase ASCII letters, digits, `_` or `-`, starting and ending with a letter or digit",
        ));
    }
    Ok(())
}

fn canonicalize_root(requested: &Path) -> Result<PathBuf, SkillError> {
    if requested.as_os_str().is_empty() {
        return Err(SkillError::new(
            SkillErrorCode::InvalidRoot,
            "a skill root path must not be empty",
        ));
    }
    let Some(text) = requested.to_str() else {
        return Err(SkillError::new(
            SkillErrorCode::InvalidRoot,
            "a skill root path must be valid UTF-8",
        ));
    };
    if text.len() > MAX_ROOT_PATH_BYTES {
        return Err(SkillError::new(
            SkillErrorCode::InvalidRoot,
            format!("a skill root path must not exceed {MAX_ROOT_PATH_BYTES} UTF-8 bytes"),
        ));
    }
    if text.chars().any(char::is_control) {
        return Err(SkillError::new(
            SkillErrorCode::InvalidRoot,
            "a skill root path must not contain control characters",
        ));
    }
    if !requested.is_absolute() {
        return Err(SkillError::new(
            SkillErrorCode::InvalidRoot,
            "a skill root path must be absolute and host-resolved",
        ));
    }
    if requested
        .components()
        .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(SkillError::new(
            SkillErrorCode::PathEscape,
            "a skill root path must not contain `.` or `..` components",
        ));
    }
    let mut has_normal = false;
    for component in requested.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {}
            Component::Normal(_) => has_normal = true,
            Component::CurDir | Component::ParentDir => {
                return Err(SkillError::new(
                    SkillErrorCode::PathEscape,
                    "a skill root path must not contain `.` or `..` components",
                ));
            }
        }
    }
    if !has_normal {
        return Err(SkillError::new(
            SkillErrorCode::PathEscape,
            "a skill root path must name a confined directory below the filesystem root",
        ));
    }
    match fs::symlink_metadata(requested) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(SkillError::new(
                SkillErrorCode::PathEscape,
                "a skill root path must not be a symbolic link",
            ));
        }
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(SkillError::new(
                SkillErrorCode::InvalidRoot,
                "a skill root path is not a directory",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(SkillError::new(
                SkillErrorCode::InvalidRoot,
                "a skill root path does not exist",
            ));
        }
        Err(_) => {
            return Err(SkillError::new(
                SkillErrorCode::InvalidRoot,
                "a skill root path cannot be inspected",
            ));
        }
    }
    let canonical = fs::canonicalize(requested).map_err(|_| {
        SkillError::new(
            SkillErrorCode::InvalidRoot,
            "a skill root path cannot be resolved",
        )
    })?;
    let metadata = fs::metadata(&canonical).map_err(|_| {
        SkillError::new(
            SkillErrorCode::InvalidRoot,
            "a skill root path cannot be inspected after resolution",
        )
    })?;
    if !metadata.is_dir() {
        return Err(SkillError::new(
            SkillErrorCode::InvalidRoot,
            "a skill root path is not a directory",
        ));
    }
    let Some(canonical_text) = canonical.to_str() else {
        return Err(SkillError::new(
            SkillErrorCode::InvalidRoot,
            "the resolved skill root path must be valid UTF-8",
        ));
    };
    if canonical_text.len() > MAX_ROOT_PATH_BYTES {
        return Err(SkillError::new(
            SkillErrorCode::InvalidRoot,
            format!(
                "the resolved skill root path must not exceed {MAX_ROOT_PATH_BYTES} UTF-8 bytes"
            ),
        ));
    }
    Ok(canonical)
}
