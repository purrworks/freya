//! Validated host-resolved filesystem scope paths for the sandbox adapter.

use std::fmt;
use std::path::{Component, Path, PathBuf};

use super::error::{SandboxError, SandboxErrorCode};

const MAX_PATH_BYTES: usize = 4096;

/// One host-resolved, confined filesystem scope path.
///
/// A value is an absolute UTF-8 path with at least one normal component, no
/// `.` or `..` components, no NUL or control bytes and no wildcard characters.
/// Relative paths, parent traversal, root-only paths, wildcards and oversized
/// paths are rejected, so a scope can never widen to the whole filesystem or
/// spell an implicit pattern. The host composition resolves and canonicalizes
/// the path before constructing it; the adapter validates the resulting
/// lexical scope and never resolves symlinks itself.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SandboxPath(String);

impl SandboxPath {
    /// Maximum UTF-8 byte length of one sandbox path.
    pub const MAX_PATH_BYTES: usize = MAX_PATH_BYTES;

    /// Creates a validated, host-resolved filesystem scope path.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidPath`] when the path is empty,
    /// relative, longer than [`SandboxPath::MAX_PATH_BYTES`] bytes, not valid
    /// UTF-8, contains NUL or control bytes or wildcard characters, contains
    /// `.` or `..` components, or names only the filesystem root.
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, SandboxError> {
        validate_path(&path.into())
            .map(Self)
            .map_err(|message| SandboxError::new(SandboxErrorCode::InvalidPath, message))
    }

    /// Returns the validated path as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the validated path as a `Path`.
    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl fmt::Display for SandboxPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn validate_path(path: &Path) -> Result<String, String> {
    if path.as_os_str().is_empty() {
        return Err("a sandbox path must not be empty".to_owned());
    }
    let Some(text) = path.to_str() else {
        return Err("a sandbox path must be valid UTF-8".to_owned());
    };
    if text.len() > SandboxPath::MAX_PATH_BYTES {
        return Err(format!(
            "a sandbox path must not exceed {} UTF-8 bytes",
            SandboxPath::MAX_PATH_BYTES
        ));
    }
    if text
        .bytes()
        .any(|byte| byte == 0 || byte < 0x20 || byte == 0x7F)
    {
        return Err("a sandbox path must not contain NUL or control bytes".to_owned());
    }
    if !path.is_absolute() {
        return Err("a sandbox path must be absolute and host-resolved".to_owned());
    }
    if text
        .split(['/', '\\'])
        .any(|segment| segment == "." || segment == "..")
    {
        return Err("a sandbox path must not contain `.` or `..` components".to_owned());
    }
    if text
        .bytes()
        .any(|byte| matches!(byte, b'*' | b'?' | b'[' | b']'))
    {
        return Err("a sandbox path must not contain wildcard characters".to_owned());
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {}
            Component::CurDir | Component::ParentDir => {
                return Err("a sandbox path must not contain `.` or `..` components".to_owned());
            }
            Component::Normal(_) => has_normal = true,
        }
    }
    if !has_normal {
        return Err(
            "a sandbox path must name a confined path below the filesystem root".to_owned(),
        );
    }
    Ok(text.to_owned())
}
