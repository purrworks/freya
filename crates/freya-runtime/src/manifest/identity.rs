//! Bounded manifest identities, versions, entry paths, service names and keys.

use std::fmt;

use crate::error::{RuntimeError, RuntimeErrorCode};

const MAX_PACKAGE_ID_BYTES: usize = 256;
const MAX_PACKAGE_VERSION_BYTES: usize = 128;
const MAX_ENTRY_PATH_BYTES: usize = 512;
const MAX_SERVICE_NAME_BYTES: usize = 256;
const MAX_SETTING_KEY_BYTES: usize = 128;

/// Identity of one installable package.
///
/// A package id is a lowercase ASCII identifier: dot-separated non-empty
/// segments of lowercase ASCII letters, digits, `_` and `-`, each starting and
/// ending with a lowercase ASCII letter or digit. It is at most
/// [`PackageId::MAX_BYTES`] UTF-8 bytes and carries no whitespace, path
/// separator or empty segment. It carries no runtime authority; repository
/// package discovery, installation store layout and LuaRocks adapter live in
/// [`crate::package`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageId(String);

impl PackageId {
    /// Maximum UTF-8 byte length of a package identity.
    pub const MAX_BYTES: usize = MAX_PACKAGE_ID_BYTES;

    /// Creates a validated package identity.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `id` is empty, longer
    /// than [`PackageId::MAX_BYTES`] UTF-8 bytes, or not a lowercase
    /// dot-separated ASCII identifier.
    pub fn new(id: impl Into<String>) -> Result<Self, RuntimeError> {
        let id = id.into();
        validate_identifier("package id", &id, Self::MAX_BYTES)?;
        Ok(Self(id))
    }

    /// Returns the package identity text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PackageId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Bounded version token of one package release.
///
/// A package version is a non-empty printable, non-whitespace ASCII token of
/// at most [`PackageVersion::MAX_BYTES`] bytes (for example `0.1.0` or
/// `1.0.0-alpha.1+local`). The kernel compares package versions for
/// diagnostics only; compatibility, migration and ordering policy belong to
/// the host that installs the package.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageVersion(String);

impl PackageVersion {
    /// Maximum UTF-8 byte length of a package version token.
    pub const MAX_BYTES: usize = MAX_PACKAGE_VERSION_BYTES;

    /// Creates a validated package version token.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `version` is empty,
    /// longer than [`PackageVersion::MAX_BYTES`] UTF-8 bytes, or contains
    /// whitespace, control or non-ASCII characters.
    pub fn new(version: impl Into<String>) -> Result<Self, RuntimeError> {
        let version = version.into();
        validate_token("package version", &version, Self::MAX_BYTES)?;
        Ok(Self(version))
    }

    /// Returns the package version text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PackageVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Bounded manifest entry path shape.
///
/// The value is the package-relative entry source path string declared by a
/// manifest (for example `host/init.lua`). This constructor enforces only
/// schema shape: non-empty, at most [`EntryPath::MAX_BYTES`] UTF-8 bytes and no
/// ASCII control characters. Path confinement belongs to
/// [`EntryPath::validate_relative`] and [`EntryPath::resolve_under`]: they
/// validate relative POSIX-style path segments, reject absolute paths, `..`,
/// empty and invalid segments and escapes outside the package root, and verify
/// the entry is a regular file before any Lua code runs. This DTO resolves no
/// path and opens no file.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntryPath(String);

impl EntryPath {
    /// Maximum UTF-8 byte length of an entry path string.
    pub const MAX_BYTES: usize = MAX_ENTRY_PATH_BYTES;

    /// Creates a shape-validated entry path.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `path` is empty or
    /// whitespace only, longer than [`EntryPath::MAX_BYTES`] UTF-8 bytes, or
    /// contains an ASCII control character.
    pub fn new(path: impl Into<String>) -> Result<Self, RuntimeError> {
        let path = path.into();
        validate_entry_path(&path, Self::MAX_BYTES)?;
        Ok(Self(path))
    }

    /// Returns the entry path text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EntryPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Bounded service name declared in a package manifest.
///
/// Service names use the same lowercase dot-separated identifier shape as a
/// package id, up to [`ServiceName::MAX_BYTES`] bytes. They name provided,
/// required and optional injected services only; a declaration never registers
/// a service or grants access to a provider.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServiceName(String);

impl ServiceName {
    /// Maximum UTF-8 byte length of a service name.
    pub const MAX_BYTES: usize = MAX_SERVICE_NAME_BYTES;

    /// Creates a validated service name.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `name` is empty,
    /// longer than [`ServiceName::MAX_BYTES`] UTF-8 bytes, or not a lowercase
    /// dot-separated ASCII identifier.
    pub fn new(name: impl Into<String>) -> Result<Self, RuntimeError> {
        let name = name.into();
        validate_identifier("service name", &name, Self::MAX_BYTES)?;
        Ok(Self(name))
    }

    /// Returns the service name text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ServiceName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Bounded key of one app-scoped configuration setting.
///
/// A setting key is a lowercase dot-separated ASCII identifier up to
/// [`SettingKey::MAX_BYTES`] bytes. The same key type names a setting declared
/// in a manifest [`ConfigSchema`](crate::manifest::ConfigSchema) and the value
/// stored in a profile app settings block; the value meaning and editing UI
/// belong to the owning Lua package.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SettingKey(String);

impl SettingKey {
    /// Maximum UTF-8 byte length of a setting key.
    pub const MAX_BYTES: usize = MAX_SETTING_KEY_BYTES;

    /// Creates a validated setting key.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `key` is empty,
    /// longer than [`SettingKey::MAX_BYTES`] UTF-8 bytes, or not a lowercase
    /// dot-separated ASCII identifier.
    pub fn new(key: impl Into<String>) -> Result<Self, RuntimeError> {
        let key = key.into();
        validate_identifier("setting key", &key, Self::MAX_BYTES)?;
        Ok(Self(key))
    }

    /// Returns the setting key text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SettingKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

pub(crate) fn validate_identifier(
    kind: &str,
    value: &str,
    max_bytes: usize,
) -> Result<(), RuntimeError> {
    if value.is_empty() || value.len() > max_bytes {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("{kind} must be 1 to {max_bytes} UTF-8 bytes"),
        ));
    }
    let valid = value.split('.').all(|segment| {
        if segment.is_empty() {
            return false;
        }
        let bytes = segment.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        is_identifier_edge(first)
            && is_identifier_edge(last)
            && bytes.iter().all(|&byte| is_identifier_body(byte))
    });
    if !valid {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!(
                "{kind} must be dot-separated lowercase ASCII segments of letters, digits, `_` or `-`, each starting and ending with a letter or digit"
            ),
        ));
    }
    Ok(())
}

pub(crate) fn validate_token(
    kind: &str,
    value: &str,
    max_bytes: usize,
) -> Result<(), RuntimeError> {
    if value.is_empty() || value.len() > max_bytes {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("{kind} must be 1 to {max_bytes} UTF-8 bytes"),
        ));
    }
    if !value.bytes().all(|byte| (0x21..=0x7E).contains(&byte)) {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("{kind} must contain only printable non-whitespace ASCII characters"),
        ));
    }
    Ok(())
}

pub(crate) fn validate_display_text(
    kind: &str,
    value: &str,
    max_bytes: usize,
) -> Result<(), RuntimeError> {
    if value.trim().is_empty() {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("{kind} must not be empty or whitespace only"),
        ));
    }
    if value.len() > max_bytes {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("{kind} must be at most {max_bytes} UTF-8 bytes"),
        ));
    }
    if value.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("{kind} must not contain ASCII control characters"),
        ));
    }
    Ok(())
}

fn validate_entry_path(path: &str, max_bytes: usize) -> Result<(), RuntimeError> {
    if path.trim().is_empty() {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            "entry path must not be empty or whitespace only",
        ));
    }
    if path.len() > max_bytes {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("entry path must be at most {max_bytes} UTF-8 bytes"),
        ));
    }
    if path.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            "entry path must not contain ASCII control characters",
        ));
    }
    Ok(())
}

const fn is_identifier_edge(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

const fn is_identifier_body(byte: u8) -> bool {
    is_identifier_edge(byte) || byte == b'_' || byte == b'-'
}
