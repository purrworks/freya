//! Entry path validation and package-root confinement.
//!
//! The [`EntryPath`] DTO enforces only bounded string shape. This module
//! validates the closed relative POSIX path grammar a manifest may declare and
//! resolves the entry against a package root before any package code runs.
//! Resolution fails closed when the package root is missing or not a
//! directory, when the entry is missing or not a regular file, or when a
//! symlink or other path resolution escapes the canonical package root.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{RuntimeError, RuntimeErrorCode};

use super::identity::EntryPath;
use super::package::PackageManifest;

/// A resolved manifest entry path confined to a package root.
///
/// The wrapped path is canonical and names an existing regular file inside the
/// canonical package root that [`EntryPath::resolve_under`] checked. A
/// [`ResolvedEntryPath`] is host-side resolved data; it never crosses the Lua
/// or UI contract.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedEntryPath {
    path: PathBuf,
}

impl ResolvedEntryPath {
    /// Returns the canonical resolved entry file path inside the package root.
    pub fn as_path(&self) -> &Path {
        &self.path
    }
}

impl EntryPath {
    /// Validates that this entry path is a confined relative POSIX-style path.
    ///
    /// The path must be relative and use `/` separators only. Absolute paths,
    /// `..` segments and Windows drive prefixes are rejected as path escapes.
    /// Empty, `.`, trailing-slash, backslash, `:` and surrounding-whitespace
    /// components are rejected as invalid path shape.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ManifestPathEscape`] when the path is
    /// absolute, carries a drive prefix or contains a `..` segment, and
    /// [`RuntimeErrorCode::ManifestInvalid`] when a component or separator is
    /// invalid.
    pub fn validate_relative(&self) -> Result<(), RuntimeError> {
        let path = self.as_str();
        if path.starts_with('/') || path.starts_with('\\') {
            return Err(path_escape(format!(
                "entry path `{path}` must be relative to the package root"
            )));
        }
        let bytes = path.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return Err(path_escape(format!(
                "entry path `{path}` must not carry a drive prefix"
            )));
        }
        if path.bytes().any(|byte| byte.is_ascii_control()) {
            return Err(path_invalid(format!(
                "entry path `{path}` must not contain control characters"
            )));
        }
        if path.trim() != path {
            return Err(path_invalid(format!(
                "entry path `{path}` must not start or end with whitespace"
            )));
        }
        for segment in path.split('/') {
            if segment.is_empty() {
                return Err(path_invalid(format!(
                    "entry path `{path}` must not contain empty components"
                )));
            }
            if segment == "." {
                return Err(path_invalid(format!(
                    "entry path `{path}` must not contain `.` components"
                )));
            }
            if segment == ".." {
                return Err(path_escape(format!(
                    "entry path `{path}` must not contain `..` traversal"
                )));
            }
            if segment.contains('\\') || segment.contains(':') {
                return Err(path_invalid(format!(
                    "entry path `{path}` must use `/` separators and no `:` characters"
                )));
            }
            if segment.trim() != segment {
                return Err(path_invalid(format!(
                    "entry path `{path}` must not have components with surrounding whitespace"
                )));
            }
        }
        Ok(())
    }

    /// Resolves and confines this entry path under `package_root`.
    ///
    /// The method validates the relative path shape first, canonicalizes the
    /// package root (which must exist and be a directory), joins every
    /// segment and canonicalizes the entry. A missing root, missing entry or
    /// non-file target fails with [`RuntimeErrorCode::ManifestInvalid`]. A
    /// resolved path outside the canonical package root, including through a
    /// symlink or nested symlink directory, fails with
    /// [`RuntimeErrorCode::ManifestPathEscape`].
    ///
    /// Resolution happens before package code runs. The returned path is a
    /// verified snapshot; a later loader must still avoid following a changed
    /// path after this check.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ManifestPathEscape`] for absolute paths,
    /// parent traversal or a resolved target outside the package root, and
    /// [`RuntimeErrorCode::ManifestInvalid`] for invalid path shape,
    /// unavailable roots, missing entries or non-file entries.
    pub fn resolve_under(&self, package_root: &Path) -> Result<ResolvedEntryPath, RuntimeError> {
        self.validate_relative()?;
        let canonical_root = fs::canonicalize(package_root).map_err(|error| {
            path_invalid(format!(
                "package root `{}` is unavailable: {error}",
                package_root.display()
            ))
        })?;
        let root_metadata = fs::metadata(&canonical_root).map_err(|error| {
            path_invalid(format!(
                "package root `{}` is unavailable: {error}",
                package_root.display()
            ))
        })?;
        if !root_metadata.is_dir() {
            return Err(path_invalid(format!(
                "package root `{}` is not a directory",
                package_root.display()
            )));
        }
        let mut candidate = canonical_root.clone();
        for segment in self.as_str().split('/') {
            candidate.push(segment);
        }
        let canonical_entry = fs::canonicalize(&candidate).map_err(|error| {
            path_invalid(format!(
                "entry `{}` is unavailable under package root `{}`: {error}",
                self.as_str(),
                package_root.display()
            ))
        })?;
        if !canonical_entry.starts_with(&canonical_root) {
            return Err(path_escape(format!(
                "entry `{}` resolves outside package root `{}`",
                self.as_str(),
                package_root.display()
            )));
        }
        let entry_metadata = fs::metadata(&canonical_entry).map_err(|error| {
            path_invalid(format!(
                "entry `{}` is unavailable under package root `{}`: {error}",
                self.as_str(),
                package_root.display()
            ))
        })?;
        if !entry_metadata.is_file() {
            return Err(path_invalid(format!(
                "entry `{}` must resolve to a regular file",
                self.as_str()
            )));
        }
        Ok(ResolvedEntryPath {
            path: canonical_entry,
        })
    }
}

impl PackageManifest {
    /// Resolves the manifest's declared entry path under `package_root`.
    ///
    /// This convenience delegates to [`EntryPath::resolve_under`] and applies
    /// the same fail-closed confinement rules. It performs no package
    /// discovery and executes no package code.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ManifestPathEscape`] when the entry is
    /// absolute, traverses parent directories or resolves outside the package
    /// root, and [`RuntimeErrorCode::ManifestInvalid`] when the entry or
    /// package root is invalid or unavailable.
    pub fn resolve_entry(&self, package_root: &Path) -> Result<ResolvedEntryPath, RuntimeError> {
        self.entry().resolve_under(package_root)
    }
}

fn path_invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ManifestInvalid, message)
}

fn path_escape(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ManifestPathEscape, message)
}
